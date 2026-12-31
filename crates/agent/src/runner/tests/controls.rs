//! What a run gives back before it ends (design 8.2.5, ADR-605), against the fictional engine
//! controller: procedures lowered from its definition run on a fake worker whose requests
//! `sim-ecu` answers, and the ECU's state says what is left.

use sim_ecu::{ControlledDid, EcuConfig, Fault, SimEcu};
use vci_service_interface::event_notification::EventData;

use super::*;
use crate::controls::CleanupDeadline;
use crate::inputs::ServiceSources;
use crate::journal::{NotReturned, OpenControl, Vin};

/// A simulated ECU behind a fake worker, with what it saw.
pub(super) struct Sim {
    ecu: SimEcu,
    /// Every request that reached the ECU, whole.
    requests: Vec<Vec<u8>>,
    /// The cancel to raise when a request starting with these bytes arrives.
    cancel_on: Option<(Vec<u8>, Arc<AtomicBool>)>,
    /// The worker's event stream ends when a request starting with these bytes arrives.
    die_on: Option<Vec<u8>>,
    /// A tester-present error follows the answer to a request starting with these bytes.
    tester_present_error_on: Option<Vec<u8>>,
    /// The worker refuses, once, to start a request with these bytes, as its queue is full.
    refuse_on: Option<Vec<u8>>,
    /// The clock advances by this when a request starting with these bytes arrives.
    advance_on: Option<(Vec<u8>, Arc<TestClock>, Duration)>,
    /// Whether a cleanup deadline was published when the first request starting with these
    /// bytes arrived.
    probe: Option<(Vec<u8>, CleanupDeadline, Option<bool>)>,
    /// What a kill would leave when a request starting with these bytes arrives.
    snapshot: Option<Snapshot>,
}

/// The journal as it stands when a request arrives, and the requests that reached the ECU
/// before it: what is left of a job whose agent died right there.
struct Snapshot {
    prefix: Vec<u8>,
    journal: PathBuf,
    to: PathBuf,
    /// The requests the ECU had taken then.
    sent: Option<usize>,
}

/// A clock that moves only when a `Wait` is polled, by [`TICK`], or when a test advances it,
/// so how long a run's requests take has no part in what expires.
#[derive(Debug)]
struct TestClock {
    base: tokio::time::Instant,
    elapsed: Mutex<Duration>,
}

const TICK: Duration = Duration::from_millis(100);

impl TestClock {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            base: tokio::time::Instant::now(),
            elapsed: Mutex::new(Duration::ZERO),
        })
    }

    fn advance(&self, by: Duration) {
        *self.elapsed.lock().unwrap() += by;
    }

    fn elapsed(&self) -> Duration {
        *self.elapsed.lock().unwrap()
    }
}

impl RunClock for TestClock {
    fn now(&self) -> tokio::time::Instant {
        self.base + self.elapsed()
    }

    fn waited(&self) {
        self.advance(TICK);
    }
}

/// The ECU of one or more fake workers: a worker started again reaches the same one.
#[derive(Clone)]
pub(super) struct Wire(Arc<Mutex<Sim>>);

impl Wire {
    /// The worker's refusal to start `request`, which then does not reach the ECU.
    pub(super) fn refusal(&self, request: &[u8]) -> Option<tonic::Status> {
        let mut sim = self.0.lock().unwrap();
        sim.refuse_on
            .take_if(|prefix| request.starts_with(prefix))?;
        let HostError::Rpc { status, .. } = queue_full() else {
            unreachable!("a full queue is a status of the worker");
        };
        Some(*status)
    }

    pub(super) fn answer(
        &self,
        request: &[u8],
        handle: vci_service_interface::ComPrimitiveHandle,
        events: &Mutex<Option<EventSender>>,
    ) {
        let mut sim = self.0.lock().unwrap();
        let before = sim.requests.len();
        if let Some(snapshot) = &mut sim.snapshot
            && snapshot.sent.is_none()
            && request.starts_with(&snapshot.prefix)
        {
            std::fs::copy(&snapshot.journal, &snapshot.to).unwrap();
            snapshot.sent = Some(before);
        }
        sim.requests.push(request.to_vec());
        if sim
            .cancel_on
            .as_ref()
            .is_some_and(|(prefix, _)| request.starts_with(prefix))
        {
            let (_, cancel) = sim.cancel_on.take().unwrap();
            cancel.store(true, Ordering::SeqCst);
        }
        if let Some((prefix, deadline, seen)) = &mut sim.probe
            && request.starts_with(prefix)
        {
            seen.get_or_insert(deadline.wait_until(Duration::ZERO).is_some());
        }
        let response = sim.ecu.request(request).to_bytes();
        if let Some((_, clock, by)) = sim
            .advance_on
            .as_ref()
            .filter(|(prefix, ..)| request.starts_with(prefix))
        {
            clock.advance(*by);
        }
        if sim
            .die_on
            .as_ref()
            .is_some_and(|prefix| request.starts_with(prefix))
        {
            sim.die_on = None;
            *events.lock().unwrap() = None;
            return;
        }
        let Some(sender) = events.lock().unwrap().clone() else {
            return;
        };
        let item = |cop_handle, data| {
            Ok(vci_service_interface::EventNotification {
                event_data: Some(EventData::Item(vci_service_interface::EventItem {
                    cop_handle,
                    data: Some(data),
                    ..Default::default()
                })),
                ..Default::default()
            })
        };
        use vci_service_interface::event_item::Data;
        let error = |event| {
            Data::ErrorData(vci_service_interface::ErrorData {
                error_event: event as i32,
                ..Default::default()
            })
        };
        let data = match response {
            Some(bytes) => Data::ResultData(vci_service_interface::ResultData {
                data_bytes: bytes,
                ..Default::default()
            }),
            None => error(vci_service_interface::PduErrorEvent::PduErrEvtRxTimeout),
        };
        let _ = sender.send(item(Some(handle), data));
        let finished =
            Data::CopStatus(vci_service_interface::PduComPrimitiveStatus::PduCopstFinished as i32);
        let _ = sender.send(item(Some(handle), finished));
        if sim
            .tester_present_error_on
            .as_ref()
            .is_some_and(|prefix| request.starts_with(prefix))
        {
            sim.tester_present_error_on = None;
            let lost = error(vci_service_interface::PduErrorEvent::PduErrEvtTesterPresentError);
            let _ = sender.send(item(None, lost));
        }
    }

    fn requests(&self) -> Vec<Vec<u8>> {
        self.0.lock().unwrap().requests.clone()
    }

    /// The requests that start with `prefix`.
    fn sent(&self, prefix: &[u8]) -> Vec<Vec<u8>> {
        let mut requests = self.requests();
        requests.retain(|request| request.starts_with(prefix));
        requests
    }

    fn controlled(&self) -> Vec<ControlledDid> {
        self.0.lock().unwrap().ecu.controlled_dids()
    }

    fn routines(&self) -> Vec<u16> {
        self.0.lock().unwrap().ecu.active_routines()
    }

    fn assert_nothing_held(&self) {
        assert!(self.controlled().is_empty(), "{:02X?}", self.requests());
        assert!(self.routines().is_empty(), "{:02X?}", self.requests());
    }

    fn inject(&self, prefix: &[u8], fault: Fault) {
        self.0.lock().unwrap().ecu.inject_for_request(prefix, fault);
    }
}

pub(super) fn simulator_version() -> vci_service_interface::VersionResponse {
    vci_service_interface::VersionResponse {
        version_data: Some(vci_service_interface::VersionData {
            hw_name: "NGR-SIM VCI".to_owned(),
            fw_name: "sim-vci 1".to_owned(),
            vendor_name: "j2534-0404".to_owned(),
            pdu_api_sw_name: "J2534".to_owned(),
            ..Default::default()
        }),
    }
}

fn vehicle() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../diag-frontend/examples/fictional-vehicle")
}

fn ecu_config() -> EcuConfig {
    let text = std::fs::read_to_string(vehicle().join("sim/ecm.json")).unwrap();
    let mut config: EcuConfig = serde_json::from_str(&text).unwrap();
    // The gateway's authentication is not a step of a procedure.
    config.require_gateway_auth = false;
    config
}

fn wire_to(config: EcuConfig) -> Wire {
    Wire(Arc::new(Mutex::new(Sim {
        ecu: SimEcu::new(config),
        requests: Vec::new(),
        cancel_on: None,
        die_on: None,
        tester_present_error_on: None,
        refuse_on: None,
        advance_on: None,
        probe: None,
        snapshot: None,
    })))
}

async fn worker(wire: &Wire) -> WorkerClient {
    let (client, _calls, _set) = fake_worker_with_ecu(wire.clone()).await;
    client
}

/// Opens the extended session, unlocks security level 1, and defines what the tests take and
/// start.
const HEADER: &str = r#"
def open():
    diag.request(0x10, {"sub": 0x03})
    seed = diag.request(0x27, {"sub": 0x01})
    diag.request(0x27, {"sub": 0x02, "key": seed["fields"]["seed"] ^ 0x5A5A5A5A})

def take_fan():
    diag.request(0x2F, {"did": 0x1100, "control": 0x03, "dutyCycle": 80, "relay": 1, "mask": 0xC0})

def give_fan(mask):
    diag.request(0x2F, {"did": 0x1100, "control": 0x00, "mask": mask})

def take_pump():
    diag.request(0x2F, {"did": 0x1102, "control": 0x03, "relay": 1})

def start_purge():
    diag.routine(0x0210, 0x01, {"durationSeconds": 5})

def stop_purge():
    diag.routine(0x0210, 0x02, {})
"#;

const TAKE_FAN: [u8; 4] = [0x2F, 0x11, 0x00, 0x03];
const RETURN_FAN: [u8; 4] = [0x2F, 0x11, 0x00, 0x00];
const STOP_PURGE: [u8; 4] = [0x31, 0x02, 0x02, 0x10];

/// The job whose procedure's `main` is `body`, converted with the engine controller's
/// definition.
fn job(body: &str) -> Job {
    job_holding_the_fan_for(body, 30_000)
}

/// [`job`] with a definition that lets the cooling fan be held for `limit_millis`.
fn job_holding_the_fan_for(body: &str, limit_millis: u32) -> Job {
    use diag_frontend::convert::{lower_procedures, to_ir};
    use diag_frontend::tables::{read_files, resolve};

    let procedure = format!("{HEADER}\n{body}");
    let mut files: Vec<(String, Vec<u8>)> = std::fs::read_dir(vehicle().join("ecm"))
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let text = std::fs::read_to_string(entry.path())
                .unwrap()
                .replace("\r\n", "\n");
            let name = entry.file_name().into_string().unwrap();
            let text = if name == "io_controls.csv" {
                let fan = "coolingFan,reset;freeze;adjust,0x03,0x01,30000,";
                assert!(text.contains(fan), "the fan's row changed: {text}");
                let limited = format!("coolingFan,reset;freeze;adjust,0x03,0x01,{limit_millis},");
                text.replace(fan, &limited)
            } else {
                text
            };
            (name, text.into_bytes())
        })
        .collect();
    files.push(("test.star".to_owned(), procedure.into_bytes()));
    files.sort();
    let definition = resolve(read_files(files).unwrap()).unwrap_or_else(|e| panic!("{e:?}"));
    let procedures = lower_procedures(&definition).unwrap_or_else(|e| panic!("{e:?}"));
    let converted = to_ir(&definition, &procedures);
    let document = converted
        .documents
        .into_iter()
        .find(|document| document.name == "ecmV1")
        .expect("the variant ecmV1");
    Job::from_document(JobDocument::new(document.bytes).unwrap()).unwrap()
}

/// How a run of a job ended, and what its journal holds open.
struct Ran {
    result: Result<VmState, JobError>,
    open: Vec<OpenControl>,
    stopped: Option<StoppedRun>,
}

async fn run(source: impl WorkerSource, job: Job, cancel: Option<Arc<AtomicBool>>) -> Ran {
    run_in(&journal_dir("controls"), source, job, cancel, None).await
}

/// [`run`] with the journal (and any communication log) in `dir`, for a job that targets `vin`.
async fn run_in(
    dir: &std::path::Path,
    source: impl WorkerSource,
    job: Job,
    cancel: Option<Arc<AtomicBool>>,
    vin: Option<&str>,
) -> Ran {
    let setup = JournalSetup {
        dir: dir.to_owned(),
        key: job_key(),
        sources: ServiceSources::default(),
        vin: vin.map(|vin| Vin::new(vin.to_owned())),
        intended_software_version: None,
    };
    let key = setup.key.clone();
    let config = job.declared_link().unwrap();
    let job = match cancel {
        Some(cancel) => job.with_cancel(cancel),
        None => job,
    };
    let run = run_program_journaled(
        source,
        &config,
        job,
        after_loss_limits(),
        setup,
        full_guards("controls"),
        None,
    )
    .await;
    let journal = Journal::open(dir, &key).expect("the journal");
    Ran {
        result: run.result,
        open: journal.state().open_controls().to_vec(),
        stopped: journal.state().facts.run_stopped.clone(),
    }
}

fn on_site(result: &Result<VmState, JobError>) -> bool {
    matches!(
        result,
        Err(JobError::OnSiteInterventionRequired(
            OnSiteReason::ControlsNotReturned
        ))
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_completed_job_that_holds_controls_has_them_returned_in_reverse_order() {
    let wire = wire_to(ecu_config());
    let body = "def main():\n    open()\n    take_fan()\n    start_purge()\n    take_pump()\n";
    let dir = journal_dir("controls-log");
    let job = job(body).with_comm_log(comm_log_setup_in(&dir));
    let ran = run_in(&dir, worker(&wire).await, job, None, None).await;
    ran.result.expect("completed");
    wire.assert_nothing_held();
    assert!(ran.open.is_empty(), "{:?}", ran.open);
    let lines = comm_log_lines(&dir);
    let origins = of_event(&lines, "exchange")
        .iter()
        .filter(|entry| entry["origin"] == "cleanup")
        .count();
    assert_eq!(origins, 3, "one entry of each request the cleanup sent");
    let given: Vec<Vec<u8>> = wire
        .requests()
        .into_iter()
        .filter(|r| matches!(r.as_slice(), [0x2F, _, _, 0x00, ..] | [0x31, 0x02, ..]))
        .collect();
    assert_eq!(
        given,
        [
            vec![0x2F, 0x11, 0x02, 0x00],
            STOP_PURGE.to_vec(),
            vec![0x2F, 0x11, 0x00, 0x00, 0xC0],
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_that_fails_leaves_nothing_held_and_keeps_its_verdict() {
    let wire = wire_to(ecu_config());
    let body = "def main():\n    open()\n    take_fan()\n    start_purge()\n    diag.fail(\"STOP\", \"here\")\n";
    let ran = run(worker(&wire).await, job(body), None).await;
    assert!(
        matches!(&ran.result, Err(JobError::ProcedureFailed { code, .. }) if code == "STOP"),
        "{:?}",
        ran.result
    );
    wire.assert_nothing_held();
    assert!(ran.open.is_empty(), "{:?}", ran.open);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_taken_while_a_control_is_held_returns_it() {
    let wire = wire_to(ecu_config());
    let cancel = Arc::new(AtomicBool::new(false));
    wire.0.lock().unwrap().cancel_on = Some((TAKE_FAN.to_vec(), Arc::clone(&cancel)));
    let body = "def main():\n    open()\n    take_fan()\n    diag.wait(10)\n    take_pump()\n";
    let ran = run(worker(&wire).await, job(body), Some(cancel)).await;
    assert!(
        matches!(ran.result, Err(JobError::Cancelled)),
        "{:?}",
        ran.result
    );
    wire.assert_nothing_held();
    assert_eq!(wire.sent(&RETURN_FAN).len(), 1);
    assert!(wire.sent(&[0x2F, 0x11, 0x02]).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_take_whose_answer_is_lost_is_returned() {
    let wire = wire_to(ecu_config());
    wire.inject(&TAKE_FAN, Fault::DropResponse);
    let body = "def main():\n    open()\n    take_fan()\n";
    let ran = run(worker(&wire).await, job(body), None).await;
    // The take is not safe to repeat, so the run ends without sending it again.
    assert!(
        matches!(
            ran.result,
            Err(JobError::OnSiteInterventionRequired(
                OnSiteReason::UnconfirmedRequest { .. }
            ))
        ),
        "{:?}",
        ran.result
    );
    assert_eq!(wire.sent(&TAKE_FAN).len(), 1);
    wire.assert_nothing_held();
    assert!(ran.open.is_empty(), "{:?}", ran.open);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_return_with_no_answer_is_repeated_and_then_ends_on_site() {
    let wire = wire_to(ecu_config());
    for n in 1..=3 {
        wire.0.lock().unwrap().ecu.inject_for_nth_request(
            &RETURN_FAN,
            std::num::NonZeroU32::new(n).unwrap(),
            Fault::DropResponse,
        );
    }
    let body = "def main():\n    open()\n    take_fan()\n";
    let ran = run(worker(&wire).await, job(body), None).await;
    assert!(on_site(&ran.result), "{:?}", ran.result);
    // The first attempt and `max_primitive_repeats` more.
    assert_eq!(wire.sent(&RETURN_FAN).len(), 3);
    assert_eq!(ran.open.len(), 1, "{:?}", ran.open);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_return_refused_after_a_relock_ends_on_site_with_no_unlock() {
    let wire = wire_to(ecu_config());
    // The second change to the extended session relocks security, which the cleanup leaves so.
    let body = "def main():\n    open()\n    take_fan()\n    diag.request(0x10, {\"sub\": 0x03})\n";
    let ran = run(worker(&wire).await, job(body), None).await;
    assert!(on_site(&ran.result), "{:?}", ran.result);
    assert_eq!(wire.sent(&RETURN_FAN).len(), 1);
    assert_eq!(
        wire.sent(&[0x27]).len(),
        2,
        "only the procedure's own unlock"
    );
    assert_eq!(
        ran.open[0].not_returned,
        Some(crate::journal::NotReturned::Nrc(0x33))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_return_refused_with_a_listed_code_settles_the_control() {
    let wire = wire_to(ecu_config());
    // Outside the extended session the engine controller answers 0x7F, which the definition
    // lists: it has no IO control there.
    let body = "def main():\n    open()\n    take_fan()\n    diag.request(0x10, {\"sub\": 0x02})\n";
    let ran = run(worker(&wire).await, job(body), None).await;
    ran.result.expect("completed");
    assert_eq!(wire.sent(&RETURN_FAN).len(), 1);
    assert!(ran.open.is_empty(), "{:?}", ran.open);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_to_the_default_session_settles_what_is_held() {
    let wire = wire_to(ecu_config());
    let body = "def main():\n    open()\n    take_fan()\n    start_purge()\n    diag.request(0x10, {\"sub\": 0x01})\n";
    let ran = run(worker(&wire).await, job(body), None).await;
    ran.result.expect("completed");
    assert!(wire.sent(&RETURN_FAN).is_empty());
    assert!(wire.sent(&STOP_PURGE).is_empty());
    assert!(ran.open.is_empty(), "{:?}", ran.open);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_partial_return_leaves_the_other_fields_for_the_cleanup() {
    let wire = wire_to(ecu_config());
    let body = "def main():\n    open()\n    take_fan()\n    give_fan(0x80)\n";
    let ran = run(worker(&wire).await, job(body), None).await;
    ran.result.expect("completed");
    assert_eq!(
        wire.sent(&RETURN_FAN),
        [
            vec![0x2F, 0x11, 0x00, 0x00, 0x80],
            vec![0x2F, 0x11, 0x00, 0x00, 0x40],
        ]
    );
    wire.assert_nothing_held();
    assert!(ran.open.is_empty(), "{:?}", ran.open);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_routine_the_procedure_stopped_is_not_stopped_again() {
    let wire = wire_to(ecu_config());
    let body = "def main():\n    open()\n    start_purge()\n    stop_purge()\n";
    let ran = run(worker(&wire).await, job(body), None).await;
    ran.result.expect("completed");
    assert_eq!(wire.sent(&STOP_PURGE).len(), 1);
    assert!(ran.open.is_empty(), "{:?}", ran.open);
}

/// A procedure's own stop that the ECU refuses, with a code the definition does not list,
/// leaves the routine for the cleanup, which tries once more.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_stop_leaves_the_routine_held() {
    let wire = wire_to(ecu_config());
    wire.inject(
        &STOP_PURGE,
        Fault::NegativeResponse {
            nrc: sim_ecu::Nrc::ConditionsNotCorrect,
        },
    );
    let body = "def main():\n    open()\n    start_purge()\n    stop_purge()\n";
    let ran = run(worker(&wire).await, job(body), None).await;
    ran.result.expect("completed");
    assert_eq!(wire.sent(&STOP_PURGE).len(), 2);
    wire.assert_nothing_held();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_take_leaves_nothing_to_return() {
    let wire = wire_to(ecu_config());
    // No unlock: the ECU refuses the take.
    let body = "def main():\n    diag.request(0x10, {\"sub\": 0x03})\n    take_fan()\n";
    let ran = run(worker(&wire).await, job(body), None).await;
    ran.result.expect("completed");
    assert!(wire.sent(&RETURN_FAN).is_empty());
    assert!(ran.open.is_empty(), "{:?}", ran.open);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_take_that_no_declared_service_is_is_not_sent_and_ends_the_run() {
    let wire = wire_to(ecu_config());
    let mut job = job("def main():\n    open()\n");
    // resetToDefault of 1101, which its definition does not offer, as a raw request.
    job.program.constants.push(vec![0x11, 0x01, 0x01]);
    let constant = u32::try_from(job.program.constants.len() - 1).unwrap();
    job.program.code = vec![
        Op::PushBytes(constant),
        Op::ServiceRequest { service: 0x2F },
    ];
    job.program.source_map = Vec::new();
    job.program.sections = Vec::new();
    let ran = run(worker(&wire).await, job, None).await;
    assert!(
        matches!(
            ran.result,
            Err(JobError::ControlRefused { did: 0x1101, .. })
        ),
        "{:?}",
        ran.result
    );
    assert!(wire.requests().is_empty(), "{:02X?}", wire.requests());
    assert!(ran.open.is_empty(), "{:?}", ran.open);
    // A resume reports the same refusal from the journal.
    let stopped = ran.stopped.expect("the run's stop is journaled");
    assert!(
        matches!(
            stopped_error(&stopped),
            JobError::ControlRefused { did: 0x1101, .. }
        ),
        "{stopped:?}"
    );
}

/// The tester-present's error latches a lost session, which refuses the procedure's next
/// request; the cleanup's requests still go out.
#[tokio::test(flavor = "multi_thread")]
async fn the_cleanup_sends_past_a_lost_session() {
    let wire = wire_to(ecu_config());
    wire.0.lock().unwrap().tester_present_error_on = Some(TAKE_FAN.to_vec());
    let body = "def main():\n    open()\n    take_fan()\n    diag.wait(10)\n    take_pump()\n";
    let ran = run(worker(&wire).await, job(body), None).await;
    assert!(
        matches!(
            &ran.result,
            Err(JobError::Host {
                source: HostError::SessionLost,
                ..
            })
        ),
        "{:?}",
        ran.result
    );
    wire.assert_nothing_held();
    assert!(wire.sent(&[0x2F, 0x11, 0x02]).is_empty());
}

/// A run that ends on a lost path gives back on a link opened again, once the vehicle's VIN
/// matches, not to another vehicle, and not at all for a job that names no VIN.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_path_is_opened_again_and_the_vehicle_checked_before_anything_is_returned() {
    let config = ecu_config();
    let vin = config.vin.clone();
    for (same_vehicle, named) in [(true, true), (false, true), (true, false)] {
        let first = wire_to(ecu_config());
        first.0.lock().unwrap().die_on = Some(TAKE_FAN.to_vec());
        let second = if same_vehicle {
            first.clone()
        } else {
            let mut other = ecu_config();
            other.vin = "NGRMKSA10VK999999".to_owned();
            wire_to(other)
        };
        let (source, _asked) = scripted(
            worker(&first).await,
            vec![Ok(worker(&second).await)],
            vec![exited(ExitHow::Signal(9))],
            Vec::new(),
        );
        let body = "def main():\n    open()\n    take_fan()\n";
        let dir = journal_dir("controls-lost");
        let vin = named.then_some(vin.as_str());
        let ran = run_in(&dir, source, job(body), None, vin).await;
        if same_vehicle && named {
            assert!(
                ran.result.is_err() && !on_site(&ran.result),
                "{:?}",
                ran.result
            );
            first.assert_nothing_held();
            assert!(ran.open.is_empty(), "{:?}", ran.open);
        } else {
            assert!(on_site(&ran.result), "{:?}", ran.result);
            assert!(second.sent(&RETURN_FAN).is_empty());
            assert_eq!(ran.open.len(), 1, "{:?}", ran.open);
        }
    }
}

/// A job without a journal follows what it holds in memory only.
#[tokio::test(flavor = "multi_thread")]
async fn a_job_without_a_journal_gives_back_what_it_holds() {
    let wire = wire_to(ecu_config());
    let job = job("def main():\n    open()\n    take_fan()\n    start_purge()\n");
    let config = job.declared_link().unwrap();
    let run = run_program(
        worker(&wire).await,
        &config,
        job,
        after_loss_limits(),
        full_guards("controls-plain"),
    )
    .await;
    run.result.expect("completed");
    wire.assert_nothing_held();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_return_the_worker_cannot_queue_is_sent_again() {
    let wire = wire_to(ecu_config());
    wire.0.lock().unwrap().refuse_on = Some(RETURN_FAN.to_vec());
    let body = "def main():\n    open()\n    take_fan()\n";
    let ran = run(worker(&wire).await, job(body), None).await;
    ran.result.expect("completed");
    assert_eq!(wire.sent(&RETURN_FAN).len(), 1);
    wire.assert_nothing_held();
    assert!(ran.open.is_empty(), "{:?}", ran.open);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_path_lost_during_the_cleanup_is_opened_again_and_the_return_sent_again() {
    let config = ecu_config();
    let vin = config.vin.clone();
    let wire = wire_to(config);
    wire.0.lock().unwrap().die_on = Some(RETURN_FAN.to_vec());
    let (source, _asked) = scripted(
        worker(&wire).await,
        vec![Ok(worker(&wire).await)],
        vec![exited(ExitHow::Signal(9))],
        Vec::new(),
    );
    let body = "def main():\n    open()\n    take_fan()\n";
    let dir = journal_dir("controls-lost-cleanup");
    let ran = run_in(&dir, source, job(body), None, Some(&vin)).await;
    ran.result.expect("completed");
    let requests = wire.requests();
    let returns: Vec<usize> = (0..requests.len())
        .filter(|&i| requests[i].starts_with(&RETURN_FAN))
        .collect();
    assert_eq!(returns.len(), 2, "{requests:02X?}");
    assert!(
        requests[returns[0]..returns[1]]
            .iter()
            .any(|request| request.starts_with(&[0x22, 0xF1, 0x90])),
        "the VIN is read on the new link: {requests:02X?}"
    );
    assert!(ran.open.is_empty(), "{:?}", ran.open);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reset_of_the_ecu_settles_what_is_held() {
    let wire = wire_to(ecu_config());
    let mut job = job("def main():\n    open()\n    take_fan()\n    start_purge()\n");
    // A hardReset after the procedure's last request, as a raw request.
    job.program.constants.push(vec![0x01]);
    let constant = u32::try_from(job.program.constants.len() - 1).unwrap();
    let end = job.program.code.len() - 1;
    job.program.code.splice(
        end..end,
        [
            Op::PushBytes(constant),
            Op::ServiceRequest { service: 0x11 },
            Op::Pop,
        ],
    );
    job.program.source_map = Vec::new();
    job.program.sections = Vec::new();
    let ran = run(worker(&wire).await, job, None).await;
    ran.result.expect("completed");
    assert_eq!(wire.sent(&[0x11]).len(), 1);
    assert!(wire.sent(&RETURN_FAN).is_empty());
    assert!(wire.sent(&STOP_PURGE).is_empty());
    assert!(ran.open.is_empty(), "{:?}", ran.open);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_take_that_does_not_fit_its_service_is_not_sent() {
    let wire = wire_to(ecu_config());
    let mut job = job("def main():\n    open()\n");
    // shortTermAdjustment of 1100 with no value for the fields it sets.
    job.program.constants.push(vec![0x11, 0x00, 0x03]);
    let constant = u32::try_from(job.program.constants.len() - 1).unwrap();
    job.program.code = vec![
        Op::PushBytes(constant),
        Op::ServiceRequest { service: 0x2F },
    ];
    job.program.source_map = Vec::new();
    job.program.sections = Vec::new();
    let ran = run(worker(&wire).await, job, None).await;
    assert!(
        matches!(
            ran.result,
            Err(JobError::ControlRefused { did: 0x1100, .. })
        ),
        "{:?}",
        ran.result
    );
    assert!(wire.requests().is_empty(), "{:02X?}", wire.requests());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_second_take_leaves_the_mask_of_the_first_to_return() {
    let wire = wire_to(ecu_config());
    wire.0.lock().unwrap().ecu.inject_for_nth_request(
        &TAKE_FAN,
        std::num::NonZeroU32::new(2).unwrap(),
        Fault::NegativeResponse {
            nrc: sim_ecu::Nrc::ConditionsNotCorrect,
        },
    );
    let body = r#"
def main():
    open()
    diag.request(0x2F, {"did": 0x1100, "control": 0x03, "dutyCycle": 80, "relay": 1, "mask": 0x80})
    diag.request(0x2F, {"did": 0x1100, "control": 0x03, "dutyCycle": 80, "relay": 1, "mask": 0x40})
"#;
    let ran = run(worker(&wire).await, job(body), None).await;
    ran.result.expect("completed");
    assert_eq!(wire.sent(&RETURN_FAN), [vec![0x2F, 0x11, 0x00, 0x00, 0x80]]);
    wire.assert_nothing_held();
}

fn timed_out(result: &Result<VmState, JobError>) -> bool {
    matches!(result, Err(JobError::ControlTimeLimit { did: 0x1100, .. }))
}

/// [`job_holding_the_fan_for`] `limit_millis`, timed by a test clock.
fn timed_job(body: &str, limit_millis: u32) -> (Job, Arc<TestClock>) {
    let clock = TestClock::new();
    let job =
        job_holding_the_fan_for(body, limit_millis).with_clock(Arc::<TestClock>::clone(&clock));
    (job, clock)
}

/// A wait far longer than the limit: the run can only end this early because of the limit.
const LONG_WAIT: &str = "    diag.wait(600000)\n";

#[tokio::test(flavor = "multi_thread")]
async fn a_control_held_past_its_limit_in_a_wait_is_returned_and_the_run_fails() {
    let wire = wire_to(ecu_config());
    let body = format!(
        "def main():\n    open()\n    take_fan()\n    start_purge()\n{LONG_WAIT}    take_pump()\n"
    );
    let (job, clock) = timed_job(&body, 200);
    let ran = run(worker(&wire).await, job, None).await;
    assert!(timed_out(&ran.result), "{:?}", ran.result);
    assert_eq!(clock.elapsed(), Duration::from_millis(200));
    wire.assert_nothing_held();
    assert!(ran.open.is_empty(), "{:?}", ran.open);
    assert_eq!(wire.sent(&RETURN_FAN).len(), 1);
    assert!(wire.sent(&[0x2F, 0x11, 0x02]).is_empty());
    let returned = wire
        .requests()
        .iter()
        .position(|r| r.starts_with(&RETURN_FAN));
    let stopped_purge = wire
        .requests()
        .iter()
        .position(|r| r.starts_with(&STOP_PURGE));
    assert!(returned.is_some() && stopped_purge.is_some());
    // The cleanup alone would stop the routine, started last, first.
    assert!(
        returned < stopped_purge,
        "the expired control is returned at its limit, before the cleanup"
    );
    // A resume reports the same stop from the journal.
    let stopped = ran.stopped.expect("the run's stop is journaled");
    assert!(timed_out(&Err(stopped_error(&stopped))), "{stopped:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_limit_passes_inside_an_uninterruptible_section_too() {
    let wire = wire_to(ecu_config());
    let body = format!(
        "# @section uninterruptible\ndef main():\n    open()\n    take_fan()\n{LONG_WAIT}    take_pump()\n"
    );
    let (job, clock) = timed_job(&body, 200);
    assert!(!job.program.sections.is_empty());
    let ran = run(worker(&wire).await, job, None).await;
    assert!(timed_out(&ran.result), "{:?}", ran.result);
    assert_eq!(clock.elapsed(), Duration::from_millis(200));
    wire.assert_nothing_held();
    assert!(wire.sent(&[0x2F, 0x11, 0x02]).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_take_does_not_extend_the_limit() {
    let wire = wire_to(ecu_config());
    // The second take is within the first one's limit, and the end of the second wait is past
    // it but well within a limit counted from the second take.
    let body = "def main():\n    open()\n    take_fan()\n    diag.wait(2500)\n    take_fan()\n    diag.wait(2500)\n    take_pump()\n";
    let (job, clock) = timed_job(body, 4000);
    let ran = run(worker(&wire).await, job, None).await;
    assert!(timed_out(&ran.result), "{:?}", ran.result);
    // Counted from the first take, not from the second at 2600.
    assert_eq!(clock.elapsed(), Duration::from_millis(4000));
    assert_eq!(wire.sent(&TAKE_FAN).len(), 2);
    assert!(wire.sent(&[0x2F, 0x11, 0x02]).is_empty());
    wire.assert_nothing_held();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_take_after_the_control_was_returned_starts_a_new_limit() {
    let wire = wire_to(ecu_config());
    // Both waits together pass the limit; each alone does not.
    let body = "def main():\n    open()\n    take_fan()\n    diag.wait(2500)\n    give_fan(0xC0)\n    take_fan()\n    diag.wait(2500)\n";
    let (job, clock) = timed_job(body, 4000);
    let ran = run(worker(&wire).await, job, None).await;
    ran.result.expect("completed");
    assert!(clock.elapsed() > Duration::from_millis(4000));
    wire.assert_nothing_held();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_control_returned_before_its_limit_stops_nothing() {
    let wire = wire_to(ecu_config());
    let body = "def main():\n    open()\n    take_fan()\n    give_fan(0xC0)\n    diag.wait(2500)\n";
    let (job, clock) = timed_job(body, 2000);
    let ran = run(worker(&wire).await, job, None).await;
    ran.result.expect("completed");
    assert!(clock.elapsed() > Duration::from_millis(2000));
    assert_eq!(wire.sent(&RETURN_FAN).len(), 1);
    assert!(ran.stopped.is_none(), "{:?}", ran.stopped);
}

/// The ECU refuses the return at the limit once: the cleanup does not ask again, so the job
/// ends on site.
#[tokio::test(flavor = "multi_thread")]
async fn a_return_refused_at_the_limit_is_not_repeated_and_ends_on_site() {
    let wire = wire_to(ecu_config());
    wire.0.lock().unwrap().ecu.inject_for_nth_request(
        &RETURN_FAN,
        std::num::NonZeroU32::MIN,
        Fault::NegativeResponse {
            nrc: sim_ecu::Nrc::ConditionsNotCorrect,
        },
    );
    let body = format!("def main():\n    open()\n    take_fan()\n{LONG_WAIT}");
    let (job, _) = timed_job(&body, 200);
    let ran = run(worker(&wire).await, job, None).await;
    assert!(on_site(&ran.result), "{:?}", ran.result);
    assert_eq!(wire.sent(&RETURN_FAN).len(), 1);
    assert_eq!(
        ran.open[0].not_returned,
        Some(crate::journal::NotReturned::Nrc(0x22))
    );
    assert!(ran.stopped.is_some(), "the run stopped for the limit");
}

/// A path lost by the return at the limit leaves the control to the cleanup, which checks the
/// vehicle on a new link before it sends it again.
#[tokio::test(flavor = "multi_thread")]
async fn a_path_lost_by_the_return_at_the_limit_leaves_it_to_the_cleanup() {
    let config = ecu_config();
    let vin = config.vin.clone();
    let wire = wire_to(config);
    wire.0.lock().unwrap().die_on = Some(RETURN_FAN.to_vec());
    let (source, _asked) = scripted(
        worker(&wire).await,
        vec![Ok(worker(&wire).await)],
        vec![exited(ExitHow::Signal(9))],
        Vec::new(),
    );
    let body = format!("def main():\n    open()\n    take_fan()\n{LONG_WAIT}");
    let dir = journal_dir("controls-limit-lost");
    let (job, _) = timed_job(&body, 200);
    let ran = run_in(&dir, source, job, None, Some(&vin)).await;
    assert!(timed_out(&ran.result), "{:?}", ran.result);
    let requests = wire.requests();
    let returns: Vec<usize> = (0..requests.len())
        .filter(|&i| requests[i].starts_with(&RETURN_FAN))
        .collect();
    assert_eq!(returns.len(), 2, "{requests:02X?}");
    assert!(
        requests[returns[0]..returns[1]]
            .iter()
            .any(|request| request.starts_with(&[0x22, 0xF1, 0x90])),
        "the VIN is read on the new link: {requests:02X?}"
    );
    assert!(ran.open.is_empty(), "{:?}", ran.open);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_partial_return_keeps_the_limit_of_what_is_left() {
    let wire = wire_to(ecu_config());
    let body = format!("def main():\n    open()\n    take_fan()\n    give_fan(0x40)\n{LONG_WAIT}");
    let (job, _) = timed_job(&body, 1500);
    let ran = run(worker(&wire).await, job, None).await;
    assert!(timed_out(&ran.result), "{:?}", ran.result);
    assert_eq!(
        wire.sent(&RETURN_FAN),
        [
            vec![0x2F, 0x11, 0x00, 0x00, 0x40],
            vec![0x2F, 0x11, 0x00, 0x00, 0x80],
        ]
    );
    wire.assert_nothing_held();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_second_take_keeps_the_limit_of_the_first() {
    let wire = wire_to(ecu_config());
    wire.0.lock().unwrap().ecu.inject_for_nth_request(
        &TAKE_FAN,
        std::num::NonZeroU32::new(2).unwrap(),
        Fault::NegativeResponse {
            nrc: sim_ecu::Nrc::ConditionsNotCorrect,
        },
    );
    let body = format!("def main():\n    open()\n    take_fan()\n    take_fan()\n{LONG_WAIT}");
    let (job, _) = timed_job(&body, 1500);
    let ran = run(worker(&wire).await, job, None).await;
    assert!(timed_out(&ran.result), "{:?}", ran.result);
    assert_eq!(wire.sent(&TAKE_FAN).len(), 2);
    wire.assert_nothing_held();
}

/// The last instruction of the program is the take, and the limit passes before its answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_limit_that_passes_during_the_last_instruction_fails_the_run() {
    let wire = wire_to(ecu_config());
    let (mut job, clock) = timed_job("def main():\n    open()\n    take_fan()\n", 1000);
    // The limit passes while the take's answer is on its way.
    wire.0.lock().unwrap().advance_on =
        Some((TAKE_FAN.to_vec(), clock, Duration::from_millis(1000)));
    // Cut after the request of `take_fan`, the last function of the program.
    let request = job
        .program
        .code
        .iter()
        .rposition(|op| matches!(op, Op::ServiceRequest { service: 0x2F }))
        .expect("the take");
    job.program.code.truncate(request + 1);
    job.program.source_map = Vec::new();
    let ran = run(worker(&wire).await, job, None).await;
    assert!(timed_out(&ran.result), "{:?}", ran.result);
    wire.assert_nothing_held();
    assert!(ran.stopped.is_some(), "the run's stop is journaled");
}

/// A stop of the agent during the returns at a limit waits for them, as for the cleanup.
#[tokio::test(flavor = "multi_thread")]
async fn the_cleanup_deadline_is_published_before_the_return_at_a_limit() {
    let wire = wire_to(ecu_config());
    let deadline = CleanupDeadline::default();
    wire.0.lock().unwrap().probe = Some((RETURN_FAN.to_vec(), deadline.clone(), None));
    let body = format!("def main():\n    open()\n    take_fan()\n{LONG_WAIT}");
    let (job, _) = timed_job(&body, 200);
    let ran = run(
        worker(&wire).await,
        job.with_cleanup_deadline(deadline),
        None,
    )
    .await;
    assert!(timed_out(&ran.result), "{:?}", ran.result);
    let seen = wire.0.lock().unwrap().probe.as_ref().and_then(|p| p.2);
    assert_eq!(seen, Some(true));
}

/// What a restart finds of a job whose agent died: the journal in `dir` and an ECU that holds
/// what the job had taken.
struct Killed {
    dir: PathBuf,
    wire: Wire,
    vin: String,
}

const MARKER: &str = "    diag.request(0x22, {\"did\": 0xF190})\n";
const READ_VIN: [u8; 3] = [0x22, 0xF1, 0x90];

/// Runs `body`'s job and takes what a kill at the first request starting with `at` would leave.
async fn killed_at(body: &str, at: &[u8]) -> Killed {
    let config = ecu_config();
    let vin = config.vin.clone();
    let wire = wire_to(config);
    let (first, dir) = (
        journal_dir("controls-first"),
        journal_dir("controls-killed"),
    );
    let name = format!(
        "{}.journal",
        crate::journal::job_file_stem(&job_key()).unwrap()
    );
    wire.0.lock().unwrap().snapshot = Some(Snapshot {
        prefix: at.to_vec(),
        journal: first.join(&name),
        to: dir.join(&name),
        sent: None,
    });
    run_in(&first, worker(&wire).await, job(body), None, Some(&vin)).await;
    let (before, sent) = {
        let sim = wire.0.lock().unwrap();
        let sent = sim.snapshot.as_ref().and_then(|snapshot| snapshot.sent);
        let sent = sent.expect("the run reached the request");
        (sim.requests[..sent].to_vec(), sent)
    };
    assert_eq!(before.len(), sent);
    let survived = wire_to(ecu_config());
    for request in &before {
        survived.0.lock().unwrap().ecu.request(request);
    }
    Killed {
        dir,
        wire: survived,
        vin,
    }
}

impl Killed {
    /// Resumes the job of `body` under `limits` for a job that targets `vin`.
    async fn restart_with(&self, body: &str, limits: JobLimits, vin: &str) -> Ran {
        let setup = JournalSetup {
            dir: self.dir.clone(),
            key: job_key(),
            sources: ServiceSources::default(),
            vin: Some(Vin::new(vin.to_owned())),
            intended_software_version: None,
        };
        let job = job(body);
        let config = job.declared_link().unwrap();
        let run = resume_program_journaled(
            worker(&self.wire).await,
            &config,
            job,
            limits,
            setup,
            full_guards("controls"),
            None,
        )
        .await;
        let journal = Journal::open(&self.dir, &job_key()).expect("the journal");
        Ran {
            result: run.result,
            open: journal.state().open_controls().to_vec(),
            stopped: journal.state().facts.run_stopped.clone(),
        }
    }

    async fn restart(&self, body: &str) -> Ran {
        self.restart_with(body, after_loss_limits(), &self.vin)
            .await
    }

    fn state(&self) -> JournalState {
        Journal::read(&self.dir, &job_key()).expect("the journal")
    }

    /// Nothing but the reads of the VIN and these reached the ECU after the kill.
    fn assert_sent_only(&self, expected: &[&[u8]]) {
        let mut sent = self.wire.requests();
        sent.retain(|request| !request.starts_with(&READ_VIN));
        assert_eq!(sent, expected);
    }
}

fn holding(mark: &str) -> String {
    format!("{mark}def main():\n    open()\n    take_fan()\n    start_purge()\n{MARKER}")
}

const ACTUATOR: &str = "# @actuatorTest\n";

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_gives_back_what_a_killed_job_held_and_runs_nothing_else_of_it() {
    for (mark, actuator) in [(ACTUATOR, true), ("", false)] {
        let body = holding(mark);
        let killed = killed_at(&body, &READ_VIN).await;
        assert!(!killed.wire.controlled().is_empty());
        assert!(!killed.wire.routines().is_empty());
        let ran = killed.restart(&body).await;
        if actuator {
            assert!(
                matches!(ran.result, Err(JobError::ActuatorTestInterrupted)),
                "{:?}",
                ran.result
            );
        } else {
            assert!(
                matches!(
                    ran.result,
                    Err(JobError::OnSiteInterventionRequired(
                        OnSiteReason::InterruptedHoldingControls
                    ))
                ),
                "{:?}",
                ran.result
            );
        }
        killed.wire.assert_nothing_held();
        assert!(ran.open.is_empty(), "{:?}", ran.open);
        killed.assert_sent_only(&[&STOP_PURGE, &[0x2F, 0x11, 0x00, 0x00, 0xC0]]);
        assert_eq!(killed.state().cleanup_passes(), 1);

        // The agent dies before it records the end: the next restart reports the same end and
        // runs nothing of the procedure.
        let sent = killed.wire.requests().len();
        let again = killed.restart(&body).await;
        assert_eq!(format!("{:?}", again.result), format!("{:?}", ran.result));
        assert_eq!(killed.wire.requests().len(), sent);
        assert_eq!(killed.state().cleanup_passes(), 1);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_return_refused_or_unanswered_at_a_restart_is_sent_once_and_ends_on_site() {
    for (fault, why) in [
        (
            Fault::NegativeResponse {
                nrc: sim_ecu::Nrc::ConditionsNotCorrect,
            },
            NotReturned::Nrc(0x22),
        ),
        (Fault::DropResponse, NotReturned::NoAnswer),
    ] {
        for refused in [&RETURN_FAN[..], &STOP_PURGE[..]] {
            let body = holding(ACTUATOR);
            let killed = killed_at(&body, &READ_VIN).await;
            // Every attempt is refused, so a repeat would be seen.
            for n in 1..=3 {
                killed.wire.0.lock().unwrap().ecu.inject_for_nth_request(
                    refused,
                    std::num::NonZeroU32::new(n).unwrap(),
                    fault,
                );
            }
            let ran = killed.restart(&body).await;
            assert!(on_site(&ran.result), "{:?}", ran.result);
            assert_eq!(killed.wire.sent(refused).len(), 1, "{why:?}");
            assert_eq!(ran.open.len(), 1, "{:?}", ran.open);
            assert_eq!(ran.open[0].not_returned, Some(why));

            // A further restart is a further pass, which sends what is still open once more.
            killed.restart(&body).await;
            assert_eq!(killed.wire.sent(refused).len(), 2, "{why:?}");
            assert_eq!(killed.state().cleanup_passes(), 2);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_does_not_stop_a_routine_the_procedure_had_stopped() {
    let body = format!(
        "def main():\n    open()\n    take_fan()\n    start_purge()\n    stop_purge()\n{MARKER}"
    );
    let killed = killed_at(&body, &READ_VIN).await;
    let ran = killed.restart(&body).await;
    assert!(ran.open.is_empty(), "{:?}", ran.open);
    killed.wire.assert_nothing_held();
    assert!(killed.wire.sent(&STOP_PURGE).is_empty());
}

/// The return the procedure had in flight, safe to repeat and inside an uninterruptible
/// section, is not sent again as the procedure's step: only the cleanup returns the control.
#[tokio::test(flavor = "multi_thread")]
async fn a_return_in_flight_in_an_uninterruptible_section_is_not_resent_by_the_procedure() {
    let body = "# @section uninterruptible expected=1000\ndef held():\n    take_fan()\n    \
                # @idempotency safe\n    diag.request(0x2F, {\"did\": 0x1100, \"control\": 0x00, \"mask\": 0x80})\n    \
                take_pump()\n\n\
                def main():\n    open()\n    held()\n";
    let killed = killed_at(body, &RETURN_FAN).await;
    let ran = killed.restart(body).await;
    assert!(killed.state().section_interrupted());
    killed.wire.assert_nothing_held();
    assert!(ran.open.is_empty(), "{:?}", ran.open);
    // The cleanup's own return, with the mask of the take and not the procedure's, and nothing
    // of the steps after it.
    killed.assert_sent_only(&[&[0x2F, 0x11, 0x00, 0x00, 0xC0]]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_at_another_vehicle_sends_nothing_and_ends_on_site() {
    let body = holding(ACTUATOR);
    let mut killed = killed_at(&body, &READ_VIN).await;
    let mut other = ecu_config();
    other.vin = "NGRMKSA10VK999999".to_owned();
    killed.wire = wire_to(other);
    let ran = killed.restart(&body).await;
    assert!(on_site(&ran.result), "{:?}", ran.result);
    killed.assert_sent_only(&[]);
    assert_eq!(ran.open.len(), 2, "{:?}", ran.open);
    assert_eq!(killed.state().facts.identity_mismatch, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_past_the_resume_limit_sends_nothing_and_ends_on_site() {
    let body = holding(ACTUATOR);
    let killed = killed_at(&body, &READ_VIN).await;
    let limits = JobLimits {
        max_procedure_resumes: 0,
        ..after_loss_limits()
    };
    let ran = killed.restart_with(&body, limits, &killed.vin).await;
    assert!(on_site(&ran.result), "{:?}", ran.result);
    assert!(killed.wire.requests().is_empty());
    assert_eq!(ran.open.len(), 2);
}

/// A resume that is refused for the job's own data cannot give back what is held, and says so.
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_refused_for_another_target_vin_ends_as_not_returned() {
    let body = holding(ACTUATOR);
    let killed = killed_at(&body, &READ_VIN).await;
    let ran = killed
        .restart_with(&body, after_loss_limits(), "NGRMKSA10VK999999")
        .await;
    assert!(
        matches!(
            ran.result,
            Err(JobError::OnSiteInterventionRequired(
                OnSiteReason::ControlsNotReturned
            ))
        ),
        "{:?}",
        ran.result
    );
    assert!(killed.wire.requests().is_empty());
    assert_eq!(ran.open.len(), 2);
}

/// A job that completed, or failed, before the agent died in its cleanup ends as it did once the
/// restart's cleanup has given everything back.
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_in_the_cleanup_ends_the_job_by_the_journals_verdict() {
    let completed = "def main():\n    open()\n    take_fan()\n";
    let failed = "def main():\n    open()\n    take_fan()\n    diag.fail(\"STOP\", \"here\")\n";
    for (body, ok) in [(completed, true), (failed, false)] {
        // The first return of the fan is the cleanup's.
        let killed = killed_at(body, &RETURN_FAN).await;
        let ran = killed.restart(body).await;
        if ok {
            ran.result.expect("completed");
        } else {
            assert!(
                matches!(&ran.result, Err(JobError::ProcedureFailed { code, .. }) if code == "STOP"),
                "{:?}",
                ran.result
            );
        }
        killed.wire.assert_nothing_held();
        killed.assert_sent_only(&[&[0x2F, 0x11, 0x00, 0x00, 0xC0]]);
        // With nothing held any more, a later resume reports the same without sending.
        let sent = killed.wire.requests().len();
        let again = killed.restart(body).await;
        assert_eq!(again.result.is_ok(), ok, "{:?}", again.result);
        assert_eq!(killed.wire.requests().len(), sent);
    }
}
