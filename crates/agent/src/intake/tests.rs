//! The intake's cases (ADR-511): the order of the checks, the refusals and what each reports, the
//! wait for an unavailable server, the queue, the deadline, the stop and the outcome record's
//! recovery. A job that runs on a worker is the integration tests' of `j2534-0404-service`.
//!
//! Time is the paused tokio clock, which the test clock follows, so a minute's wait costs
//! nothing. The jobs end before a link opens (no worker is built for these tests), so each case
//! looks at the events the intake appended to the outbox, the files it left and what it asked of
//! its seams.

use std::path::PathBuf;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicUsize;

use diag_ir::Op;
use shared_crypto::{Signer, SigningKey, instruction as envelope};
use shared_proto::{INSTRUCTION_VERSION, JobInstruction, VciId};
use tokio::time::Instant;

use super::*;
use crate::document::tests::{empty_program, vin_document};
use crate::identification::tests as plans;
use crate::instruction;
use crate::journal::{
    ControlItem, ControlOutcome, ControlStart, JobContent, Journal, SettledBy, StageId, StepRef,
};
use crate::launch::Api;
use crate::on_site_decisions::{OnSiteDecisions, RecordedDecision};
use crate::outbox::Outbox;
use crate::resume_attempts::ResumeAttempts;
use crate::upload_ledger::UploadLedger;
use crate::vci_shell::VciRoute;

const AGENT_ID: &str = "0194f0a2-7c3e-7d11-8a52-3f6f9b1c2d4e";
/// The device clock at the start of a test.
const NOW: u64 = 1_000_000;

fn job_id(n: u32) -> String {
    format!("0194f0a2-7c3e-7d11-8a52-{n:012x}")
}

/// A clock that follows the paused tokio clock.
struct TokioClock {
    start: Instant,
}

impl Clock for TokioClock {
    fn now_unix(&self) -> u64 {
        NOW + self.start.elapsed().as_secs()
    }
}

/// A clock that moves with real time from `NOW`, for a test whose blocking lock wait runs in real
/// time.
struct RealClock {
    start: std::time::Instant,
}

impl Clock for RealClock {
    fn now_unix(&self) -> u64 {
        NOW + self.start.elapsed().as_secs()
    }
}

fn program(code: Vec<Op>) -> diag_ir::Program {
    let mut program = empty_program();
    program.code = code;
    program
}

/// A document whose program sends nothing.
fn reading_document() -> Vec<u8> {
    vin_document(Some(&program(vec![Op::PushI64(1)])))
}

/// A document whose program sends nothing and is marked an actuator test.
fn actuator_document() -> Vec<u8> {
    let mut marked = program(vec![Op::PushI64(1)]);
    marked.actuator_test = true;
    vin_document(Some(&marked))
}

/// A document whose program sends WriteDataByIdentifier.
fn writing_document() -> Vec<u8> {
    vin_document(Some(&program(vec![Op::ServiceRequest { service: 0x2E }])))
}

fn digest(bytes: &[u8]) -> [u8; 32] {
    JobDocument::new(bytes.to_vec())
        .expect("the test document loads")
        .sha256()
}

/// What an instruction of a test says.
struct Spec {
    job: u32,
    generation: u64,
    kind: JobKind,
    level: ConfirmationLevel,
    documents: Vec<[u8; 32]>,
    plan: Option<[u8; 32]>,
    artifact: Option<[u8; 32]>,
    vci: &'static str,
    /// Seconds after the start of the test.
    deadline_in: u64,
    operator: &'static str,
}

impl Spec {
    fn new(job: u32, kind: JobKind, documents: &[&[u8]]) -> Spec {
        let mut hashes: Vec<[u8; 32]> = documents.iter().map(|bytes| digest(bytes)).collect();
        hashes.sort_unstable();
        Spec {
            job,
            generation: 1,
            kind,
            level: ConfirmationLevel::NotifyOnly,
            documents: hashes,
            plan: None,
            artifact: None,
            vci: "vci-a",
            deadline_in: 600,
            operator: "operator",
        }
    }

    fn sign(&self) -> VerifiedInstruction {
        let key = SigningKey::generate().unwrap();
        instruction::open(&self.seal(&key), &key.public_key(), AGENT_ID).unwrap()
    }

    /// The signed envelope of the instruction under `key`.
    fn seal(&self, key: &SigningKey) -> Vec<u8> {
        let body = JobInstruction {
            version: INSTRUCTION_VERSION,
            job_id: JobId(job_id(self.job)),
            ownership_generation: self.generation,
            agent_id: AgentId(AGENT_ID.to_owned()),
            operator_id: self.operator.to_owned(),
            kind: self.kind,
            confirmation_level: self.level,
            vci: VciId(self.vci.to_owned()),
            vin: None,
            document_hashes: self.documents.clone(),
            artifact_hash: self.artifact,
            intended_software_version: self.artifact.map(|_| b"SW 1.0".to_vec()),
            plan_hash: self.plan,
            issued_at: 1,
            start_deadline: NOW + self.deadline_in,
        };
        envelope::seal(key, &body.encode().unwrap()).unwrap()
    }
}

/// How a scripted `fetch_all` answers.
#[derive(Clone, Copy)]
enum Answer {
    Ok,
    /// The server does not answer.
    Retry,
    /// A refusal the server proved.
    Refused,
    /// The agent's own fault.
    Local,
    /// Two downloads in a row did not match.
    MismatchTwice,
    /// Waits until the test calls [`Objects::release`], then answers.
    Held,
}

/// The object source of a test: scripted answers, the documents it can read, and what was asked.
struct FakeObjects {
    /// The answers of the next calls; an empty script answers `Ok`.
    script: StdMutex<VecDeque<Answer>>,
    /// The answer once the script is empty.
    fallback: StdMutex<Answer>,
    documents: StdMutex<HashMap<[u8; 32], Vec<u8>>>,
    /// Another document's bytes, given for every read, as a source that lies would.
    lie: StdMutex<Option<Vec<u8>>>,
    /// Cached documents the instruction does not name, which `fetch_all` lists among its objects.
    unrelated: StdMutex<Vec<PathBuf>>,
    /// The job ID of each `fetch_all`, in order.
    fetched: StdMutex<Vec<String>>,
    /// The digests asked of `read_document`.
    read: StdMutex<Vec<[u8; 32]>>,
    /// How `read_document` fails, when it does (`Retry` or `Local`).
    read_fails: StdMutex<Option<Answer>>,
    /// An artifact `fetch_all` lists among its objects, at this path.
    artifact: StdMutex<Option<PathBuf>>,
    /// What `read_plan` gives; a read with none here is refused.
    plan: StdMutex<Option<PlanObjects>>,
    gate: tokio::sync::Semaphore,
}

impl FakeObjects {
    fn new() -> FakeObjects {
        FakeObjects {
            script: StdMutex::default(),
            fallback: StdMutex::new(Answer::Ok),
            documents: StdMutex::default(),
            lie: StdMutex::default(),
            unrelated: StdMutex::default(),
            fetched: StdMutex::default(),
            read: StdMutex::default(),
            read_fails: StdMutex::default(),
            artifact: StdMutex::default(),
            plan: StdMutex::default(),
            gate: tokio::sync::Semaphore::new(0),
        }
    }

    fn has(&self, bytes: &[u8]) {
        self.documents
            .lock()
            .unwrap()
            .insert(digest(bytes), bytes.to_vec());
    }

    fn then(&self, answer: Answer) {
        self.script.lock().unwrap().push_back(answer);
    }

    fn always(&self, answer: Answer) {
        *self.fallback.lock().unwrap() = answer;
    }

    fn release(&self) {
        self.gate.add_permits(1);
    }

    fn fetches(&self) -> Vec<String> {
        self.fetched.lock().unwrap().clone()
    }
}

impl Objects for FakeObjects {
    fn fetch_all<'a>(
        &'a self,
        instruction: &'a VerifiedInstruction,
        _attempts: u32,
    ) -> ObjectFuture<'a, Vec<Fetched>> {
        self.fetched
            .lock()
            .unwrap()
            .push(instruction.instruction().job_id.0.clone());
        let answer = self
            .script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(*self.fallback.lock().unwrap());
        Box::pin(async move {
            if let Answer::Held = answer {
                self.gate.acquire().await.unwrap().forget();
            }
            match answer {
                Answer::Ok | Answer::Held => {
                    let mut objects: Vec<Fetched> = instruction
                        .instruction()
                        .document_hashes
                        .iter()
                        .map(|_| Fetched {
                            kind: ObjectKind::Document,
                            path: PathBuf::from("named"),
                            length: 1,
                        })
                        .collect();
                    objects.extend(self.artifact.lock().unwrap().iter().map(|path| Fetched {
                        kind: ObjectKind::Artifact,
                        path: path.clone(),
                        length: 1,
                    }));
                    objects.extend(self.unrelated.lock().unwrap().iter().map(|path| Fetched {
                        kind: ObjectKind::Document,
                        path: path.clone(),
                        length: 1,
                    }));
                    Ok(objects)
                }
                Answer::Retry => Err(FetchError::Retry {
                    why: "scripted",
                    status: None,
                    retry_after_secs: None,
                }),
                Answer::Refused => Err(FetchError::Refused {
                    why: "scripted",
                    status: Some(404),
                }),
                Answer::Local => Err(FetchError::Local { why: "scripted" }),
                Answer::MismatchTwice => Err(FetchError::MismatchTwice),
            }
        })
    }

    fn read_document<'a>(
        &'a self,
        _instruction: &'a VerifiedInstruction,
        digest: &'a [u8; 32],
        _attempts: u32,
    ) -> ObjectFuture<'a, Vec<u8>> {
        self.read.lock().unwrap().push(*digest);
        let failure = match *self.read_fails.lock().unwrap() {
            Some(Answer::Retry) => Some(FetchError::Retry {
                why: "scripted",
                status: None,
                retry_after_secs: None,
            }),
            Some(_) => Some(FetchError::Local { why: "scripted" }),
            None => None,
        };
        if let Some(failure) = failure {
            return Box::pin(std::future::ready(Err(failure)));
        }
        let bytes = self
            .lie
            .lock()
            .unwrap()
            .clone()
            .or_else(|| self.documents.lock().unwrap().get(digest).cloned());
        Box::pin(std::future::ready(
            bytes.ok_or(FetchError::Local { why: "not cached" }),
        ))
    }

    fn read_plan<'a>(
        &'a self,
        _instruction: &'a VerifiedInstruction,
        _attempts: u32,
    ) -> ObjectFuture<'a, PlanObjects> {
        let got = self
            .plan
            .lock()
            .unwrap()
            .clone()
            .ok_or(FetchError::Refused {
                why: "scripted",
                status: None,
            });
        Box::pin(std::future::ready(got))
    }
}

/// The VCIs of a test: one name is found, its workers directory holds no worker, so a job that
/// gets this far ends in a launch that fails.
struct FakeVcis {
    dir: PathBuf,
    found: AtomicUsize,
}

impl VciLookup for FakeVcis {
    fn find(&self, vci: &str) -> Result<VciRoute, VciShellError> {
        self.found.fetch_add(1, Ordering::SeqCst);
        if vci == "vci-unknown" {
            return Err(VciShellError::UnknownVci {
                vci: vci.to_owned(),
            });
        }
        Ok(VciRoute {
            api: Api::J2534,
            workers: self.dir.join("no-workers"),
            locks: self.dir.join("locks").into(),
        })
    }
}

/// What an intake is started over.
struct Stores {
    dir: tempfile::TempDir,
    objects: Arc<FakeObjects>,
    vcis: Arc<FakeVcis>,
    outbox: SharedOutbox,
    uploads: SharedLedger,
    marks: IssueMark,
    clock: Arc<dyn Clock>,
    outcomes: OutcomeRecord,
    /// What signs the instructions the intake trusts.
    signer: SigningKey,
    ledger: ReceivedJobs,
    attempts: ResumeAttempts,
    decisions: OnSiteDecisions,
    preset: &'static str,
    /// While set, the outbox's writes fail.
    outbox_fails: Arc<AtomicBool>,
    /// The step of a write of the on-site decisions that fails, when one does.
    decisions_fail: Arc<StdMutex<Option<crate::outbox::Step>>>,
    journal: PathBuf,
}

impl Stores {
    fn parts(&self, held: Vec<HeldJob>) -> Parts {
        let journal = self.journal.clone();
        Parts {
            resume: Resume {
                held,
                ledger: self.ledger.clone(),
                attempts: self.attempts.clone(),
                decisions: self.decisions.clone(),
                trust: Arc::new(Trust {
                    instruction_key: self.signer.public_key(),
                    agent_id: AGENT_ID.to_owned(),
                    owner_id: "operator".to_owned(),
                    preset: self.preset.to_owned(),
                }),
            },
            objects: Arc::<FakeObjects>::clone(&self.objects),
            vcis: Arc::<FakeVcis>::clone(&self.vcis),
            workers: Arc::new(crate::vci_shell::LaunchedWorkers),
            mode: OperatingMode::User,
            journal_dir: Arc::new(move || Ok(journal.clone())),
            outbox: self.outbox.clone(),
            uploads: self.uploads.clone(),
            marks: self.marks.clone(),
            clock: Arc::clone(&self.clock),
            outcomes: self.outcomes.clone(),
        }
    }
}

struct Rig {
    stores: Stores,
    intake: Arc<JobIntake>,
    handle: Handle,
    /// How many ends the outcome record held unreported at each write the outbox made.
    owed_at_append: Arc<StdMutex<Vec<usize>>>,
}

impl std::ops::Deref for Rig {
    type Target = Stores;

    fn deref(&self) -> &Stores {
        &self.stores
    }
}

impl Rig {
    fn new() -> Rig {
        Rig::with(Arc::new(TokioClock {
            start: Instant::now(),
        }))
    }

    /// A rig on the device's real clock, for a test whose blocking lock wait runs in real time.
    fn new_real_clock() -> Rig {
        Rig::with(Arc::new(RealClock {
            start: std::time::Instant::now(),
        }))
    }

    fn with(clock: Arc<dyn Clock>) -> Rig {
        Rig::holding(clock, |_| Vec::new())
    }

    /// A rig whose intake starts holding the jobs `prepare` makes (ADR-513): it can write the
    /// ledger, the outcome record, the attempts and the journals the restart finds.
    fn holding_jobs(prepare: impl FnOnce(&Held<'_>) -> Vec<HeldJob>) -> Rig {
        Rig::holding(
            Arc::new(TokioClock {
                start: Instant::now(),
            }),
            prepare,
        )
    }

    fn holding(clock: Arc<dyn Clock>, prepare: impl FnOnce(&Held<'_>) -> Vec<HeldJob>) -> Rig {
        Rig::build(clock, "personal", prepare)
    }

    fn build(
        clock: Arc<dyn Clock>,
        preset: &'static str,
        prepare: impl FnOnce(&Held<'_>) -> Vec<HeldJob>,
    ) -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let registration = dir.path().join("registration");
        std::fs::create_dir_all(&registration).unwrap();
        let outcomes = OutcomeRecord::open_in(&registration, AGENT_ID).unwrap();
        let outbox_dir = dir.path().join("outbox");
        std::fs::create_dir_all(&outbox_dir).unwrap();
        // The outbox looks at the record each time it is about to write an event.
        let owed_at_append = Arc::new(StdMutex::new(Vec::new()));
        let outbox_fails = Arc::new(AtomicBool::new(false));
        let probe: crate::outbox::Probe = {
            let (outcomes, seen) = (outcomes.clone(), Arc::clone(&owed_at_append));
            let fails = Arc::clone(&outbox_fails);
            Box::new(move |step| {
                if step == crate::outbox::Step::BeforeWrite {
                    seen.lock().unwrap().push(outcomes.owed().len());
                    if fails.load(Ordering::SeqCst) {
                        return Err(std::io::Error::other("scripted"));
                    }
                }
                Ok(())
            })
        };
        let outbox = SharedOutbox::new(Outbox::open_with(&outbox_dir, AGENT_ID, probe).unwrap());
        let uploads_dir = dir.path().join("uploads");
        std::fs::create_dir_all(&uploads_dir).unwrap();
        let uploads = SharedLedger::new(UploadLedger::open_in(&uploads_dir, AGENT_ID).unwrap());
        let marks = IssueMark::open_in(&registration, AGENT_ID).unwrap();
        let objects = Arc::new(FakeObjects::new());
        let vcis = Arc::new(FakeVcis {
            dir: dir.path().to_owned(),
            found: AtomicUsize::new(0),
        });
        let journal = dir.path().join("journal");
        std::fs::create_dir_all(&journal).unwrap();
        let ledger = ReceivedJobs::open_in(&registration, AGENT_ID).unwrap();
        let signer = SigningKey::generate().unwrap();
        let attempts = ResumeAttempts::open_in(&registration, AGENT_ID).unwrap();
        let decisions_fail = Arc::new(StdMutex::new(None));
        let probe: crate::outbox::Probe = {
            let fails = Arc::clone(&decisions_fail);
            Box::new(move |step| {
                if *fails.lock().unwrap() == Some(step) {
                    return Err(std::io::Error::other("scripted"));
                }
                Ok(())
            })
        };
        let decisions = OnSiteDecisions::open_with(&registration, AGENT_ID, probe).unwrap();
        let held = prepare(&Held {
            signer: &signer,
            ledger: &ledger,
            outcomes: &outcomes,
            attempts: &attempts,
            decisions: &decisions,
            journal: &journal,
        });
        let stores = Stores {
            dir,
            objects,
            vcis,
            outbox,
            uploads,
            marks,
            clock,
            outcomes,
            signer,
            ledger,
            attempts,
            decisions,
            preset,
            outbox_fails,
            decisions_fail,
            journal,
        };
        let (intake, handle) = start(stores.parts(held));
        Rig {
            stores,
            intake,
            handle,
            owed_at_append,
        }
    }

    /// Stops the intake and starts another over the same stores, as a restarted agent does.
    async fn restart(&mut self, held: Vec<HeldJob>) {
        self.handle.stop();
        self.handle.stopped().await;
        let (intake, handle) = start(self.stores.parts(held));
        self.intake = intake;
        self.handle = handle;
    }

    /// A worker over the rig's stores, which the test drives itself, and its stop.
    fn worker(
        &self,
    ) -> (
        Worker<crate::vci_shell::LaunchedWorkers>,
        watch::Sender<bool>,
    ) {
        let (stop_tx, stop_rx) = watch::channel(false);
        let parts = self.parts(Vec::new());
        let queue = Arc::new(Queue::default());
        let stop = Stop(stop_rx);
        let approvals = Approvals::new(&parts, Arc::clone(&queue), stop.clone());
        let worker = Worker {
            cleanup: Default::default(),
            parts,
            queue,
            approvals,
            stop,
            appended: StdMutex::default(),
            warned: StdMutex::default(),
            in_memory: StdMutex::default(),
            reusable: StdMutex::default(),
            received_sent: StdMutex::default(),
            lock_wait: LOCK_WAIT,
        };
        (worker, stop_tx)
    }

    /// What the channel does for a job: the intake takes it, then hears that `received` is in.
    async fn deliver(&self, spec: &Spec) {
        let verified = spec.sign();
        self.intake.take(verified).await.unwrap();
        self.intake.received(&job_id(spec.job), spec.generation);
    }

    /// The job's events so far as (state, failure code).
    async fn events(&self, job: u32) -> Vec<(String, Option<String>)> {
        let wanted = job_id(job);
        self.outbox
            .texts_for_test()
            .await
            .iter()
            .filter_map(|text| {
                let value: serde_json::Value = serde_json::from_str(text).unwrap();
                let event = &value;
                (event["jobId"] == wanted.as_str()).then(|| {
                    let state = event["state"].as_str().map_or_else(
                        || format!("onSiteDecision:{}", event["approved"]),
                        str::to_owned,
                    );
                    (state, event["failureCode"].as_str().map(str::to_owned))
                })
            })
            .collect()
    }

    /// Waits until the job has a terminal event and returns it.
    async fn ended(&self, job: u32) -> (String, Option<String>) {
        for _ in 0..20_000 {
            if let Some(event) = self.events(job).await.pop()
                && event.0 != "running"
                && !event.0.starts_with("onSiteDecision")
            {
                return event;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!(
            "job {job} did not end; events: {:?}",
            self.events(job).await
        );
    }

    fn locks_taken(&self) -> bool {
        std::fs::read_dir(self.dir.path().join("locks")).is_ok_and(|mut dir| dir.next().is_some())
    }
}

/// What a test writes before the restart: the stores the restarted agent finds.
struct Held<'a> {
    signer: &'a SigningKey,
    ledger: &'a ReceivedJobs,
    outcomes: &'a OutcomeRecord,
    attempts: &'a ResumeAttempts,
    decisions: &'a OnSiteDecisions,
    journal: &'a std::path::Path,
}

fn key_of(job: u32, generation: u64) -> JobKey {
    JobKey {
        job_id: JobId(job_id(job)),
        generation,
    }
}

fn at(pc: u32, steps: u64) -> StepRef {
    StepRef { pc, steps }
}

impl Held<'_> {
    /// The job as the ledger holds it: recorded with the envelope the trusted key signed.
    fn record(&self, spec: &Spec) -> HeldJob {
        self.record_signed_by(spec, self.signer)
    }

    fn record_signed_by(&self, spec: &Spec, signer: &SigningKey) -> HeldJob {
        let envelope = spec.seal(signer);
        self.ledger
            .record(&job_id(spec.job), spec.generation, &envelope)
            .unwrap();
        HeldJob {
            job_id: job_id(spec.job),
            generation: spec.generation,
            envelope,
        }
    }

    /// A journal of the job as an earlier run left it: only created, and then what `more` commits.
    fn journal(&self, job: u32, more: impl FnOnce(&mut Journal)) {
        let mut journal = Journal::create(
            self.journal,
            &key_of(job, 1),
            None,
            None,
            None,
            &JobContent::Document([7; 32]),
        )
        .unwrap();
        more(&mut journal);
    }

    /// A journal whose run started and made no other progress.
    fn run_started(&self, job: u32) {
        let state = diag_ir::Vm::new(&program(vec![Op::PushI64(1)])).state;
        let state = postcard::to_allocvec(&state).unwrap();
        self.journal(job, |journal| {
            journal.commit_run_start(at(0, 0), &state).unwrap();
        });
    }

    /// A journal with a request that may have reached the ECU and no checkpoint after it: the
    /// program reads it as needing on-site recovery, so no start deadline judges the job.
    fn unconfirmed(&self, job: u32) {
        self.journal(job, |journal| {
            journal.commit_run_start(at(0, 0), b"state").unwrap();
            journal.commit_request(at(0, 1)).unwrap();
        });
    }

    /// A journal whose run completed a step: it can only be read with the program.
    fn progressed(&self, job: u32) {
        self.journal(job, |journal| {
            journal.commit_run_start(at(0, 0), b"state").unwrap();
            journal.commit_step(at(1, 1), None).unwrap();
        });
    }

    fn attempts(&self, job: u32, baseline: Option<u64>, times: u32) {
        for _ in 0..times {
            self.attempts.record(&job_id(job), 1, baseline).unwrap();
        }
    }
}

fn state(name: &str, code: Option<&str>) -> (String, Option<String>) {
    (name.to_owned(), code.map(str::to_owned))
}

// ---------------------------------------------------------------- the shape, before any fetch

/// A kind that is not identification names exactly one document: none, or two, is refused before
/// anything is fetched.
#[tokio::test(start_paused = true)]
async fn a_program_instruction_naming_other_than_one_document_is_refused_before_any_fetch() {
    let rig = Rig::new();
    let read = reading_document();
    let other = vin_document(Some(&program(vec![Op::PushI64(2)])));
    let mut none = Spec::new(1, JobKind::Acquire, &[]);
    none.documents.clear();
    rig.deliver(&none).await;
    rig.deliver(&Spec::new(2, JobKind::Acquire, &[&read, &other]))
        .await;
    for job in [1, 2] {
        assert_eq!(
            rig.ended(job).await,
            state("failed", Some("instructionRejected"))
        );
    }
    assert!(rig.objects.fetches().is_empty());
    assert_eq!(rig.vcis.found.load(Ordering::SeqCst), 0);
}

/// Without a plan hash an identification instruction is refused before anything is fetched.
#[tokio::test(start_paused = true)]
async fn an_identification_instruction_without_a_plan_is_refused_before_any_fetch() {
    let rig = Rig::new();
    let read = reading_document();
    rig.deliver(&Spec::new(1, JobKind::Identify, &[&read]))
        .await;
    assert_eq!(
        rig.ended(1).await,
        state("failed", Some("instructionRejected"))
    );
    assert!(rig.objects.fetches().is_empty());
}

/// An identification instruction and the plan its hash names, with the plan's one document, as the
/// object source gives them.
fn planned_job(rig: &Rig) -> Spec {
    let (document, bytes) = plans::named(plans::document(0x90, 0x7E0, 0x7E8, |_| {}));
    let (plan_hash, plan) = plans::named(plans::plan(&[document]).encode().unwrap());
    *rig.objects.plan.lock().unwrap() = Some(PlanObjects {
        plan,
        documents: vec![(document, bytes)],
    });
    let mut spec = Spec::new(1, JobKind::Identify, &[]);
    spec.plan = Some(plan_hash);
    spec
}

/// The plan and its documents come from the object source, and a plan that loads reaches the VCI
/// lookup.
#[tokio::test(start_paused = true)]
async fn an_identification_jobs_plan_is_read_from_the_object_source() {
    let rig = Rig::new();
    let spec = planned_job(&rig);
    rig.deliver(&spec).await;
    rig.ended(1).await;
    assert_eq!(rig.vcis.found.load(Ordering::SeqCst), 1);
}

/// A plan whose SHA-256 is not the instruction's plan hash is refused before the VCI is looked
/// up, so no lock is taken and no worker launched.
#[tokio::test(start_paused = true)]
async fn a_plan_that_hashes_differently_from_its_plan_hash_is_refused_before_any_link() {
    let rig = Rig::new();
    let mut spec = planned_job(&rig);
    spec.plan = Some([9; 32]);
    rig.deliver(&spec).await;
    assert_eq!(
        rig.ended(1).await,
        state("failed", Some("instructionRejected"))
    );
    assert_eq!(rig.vcis.found.load(Ordering::SeqCst), 0);
    assert!(!rig.locks_taken());
}

/// A plan the server refused ends the job as a rejected instruction.
#[tokio::test(start_paused = true)]
async fn a_refused_plan_ends_the_job_without_a_run() {
    let rig = Rig::new();
    let mut spec = Spec::new(1, JobKind::Identify, &[]);
    spec.plan = Some([7; 32]);
    rig.deliver(&spec).await;
    assert_eq!(
        rig.ended(1).await,
        state("failed", Some("instructionRejected"))
    );
    assert_eq!(rig.vcis.found.load(Ordering::SeqCst), 0);
}

// ---------------------------------------------------------------- the fetch

/// An object the server refused with a proof ends the job at once, and nothing opens.
#[tokio::test(start_paused = true)]
async fn a_refused_object_ends_the_job_without_a_run() {
    let rig = Rig::new();
    let read = reading_document();
    rig.objects.has(&read);
    rig.objects.then(Answer::Refused);
    rig.deliver(&Spec::new(1, JobKind::Acquire, &[&read])).await;
    assert_eq!(
        rig.ended(1).await,
        state("failed", Some("instructionRejected"))
    );
    assert_eq!(rig.objects.fetches().len(), 1);
    assert_eq!(rig.vcis.found.load(Ordering::SeqCst), 0);
}

/// A fetch that runs out of attempts is the server unavailable: the intake waits at most a minute
/// at a time and fetches again, until the start deadline passes, and the job then ends `expired`
/// and never starts.
#[tokio::test(start_paused = true)]
async fn an_unavailable_server_is_waited_for_until_the_start_deadline() {
    for answer in [Answer::Retry, Answer::MismatchTwice] {
        let rig = Rig::new();
        let read = reading_document();
        rig.objects.has(&read);
        rig.objects.always(answer);
        let mut spec = Spec::new(1, JobKind::Acquire, &[&read]);
        spec.deadline_in = 200;
        let begun = Instant::now();
        rig.deliver(&spec).await;
        assert_eq!(rig.ended(1).await, state("expired", None));
        let waited = begun.elapsed();
        assert!(
            waited >= Duration::from_secs(190) && waited < Duration::from_secs(260),
            "{waited:?}"
        );
        // Rounds a minute apart at most: more than two, fewer than the polls of a busy loop.
        let rounds = rig.objects.fetches().len();
        assert!((3..=5).contains(&rounds), "{rounds} rounds");
        assert_eq!(rig.vcis.found.load(Ordering::SeqCst), 0);
        assert_eq!(rig.events(1).await, vec![state("expired", None)]);
    }
}

/// A server that answers on a later round gives the job its objects: it then goes on.
#[tokio::test(start_paused = true)]
async fn a_server_that_comes_back_before_the_deadline_lets_the_job_go_on() {
    let rig = Rig::new();
    let read = reading_document();
    rig.objects.has(&read);
    rig.objects.then(Answer::Retry);
    rig.objects.then(Answer::Retry);
    rig.deliver(&Spec::new(1, JobKind::Acquire, &[&read])).await;
    // The job reaches the VCI lookup, whose worker is not there.
    assert_eq!(
        rig.ended(1).await,
        state("preconditionFailed", Some("linkNotOpened"))
    );
    assert_eq!(rig.objects.fetches().len(), 3);
}

/// The agent's own fault in the cache is not the server's unavailability: it ends the job at once.
#[tokio::test(start_paused = true)]
async fn a_local_fetch_failure_is_an_internal_precondition_failure() {
    let rig = Rig::new();
    let read = reading_document();
    rig.objects.then(Answer::Local);
    rig.deliver(&Spec::new(1, JobKind::Acquire, &[&read])).await;
    assert_eq!(
        rig.ended(1).await,
        state("preconditionFailed", Some("internal"))
    );
    assert_eq!(rig.objects.fetches().len(), 1);
}

/// A document read the server does not answer is waited for as a fetch is, until the start
/// deadline passes: the job then ends `expired`.
#[tokio::test(start_paused = true)]
async fn an_unanswered_document_read_is_waited_for_until_the_start_deadline() {
    let rig = Rig::new();
    let read = reading_document();
    *rig.objects.read_fails.lock().unwrap() = Some(Answer::Retry);
    let mut spec = Spec::new(1, JobKind::Acquire, &[&read]);
    spec.deadline_in = 200;
    let begun = Instant::now();
    rig.deliver(&spec).await;
    assert_eq!(rig.ended(1).await, state("expired", None));
    let waited = begun.elapsed();
    assert!(
        waited >= Duration::from_secs(190) && waited < Duration::from_secs(260),
        "{waited:?}"
    );
    let reads = rig.objects.read.lock().unwrap().len();
    assert!((3..=5).contains(&reads), "{reads} reads");
    assert_eq!(rig.vcis.found.load(Ordering::SeqCst), 0);
}

/// A cached artifact the agent cannot read is its own fault, not the job's data.
#[tokio::test(start_paused = true)]
async fn an_unreadable_cached_artifact_is_an_internal_precondition_failure() {
    let rig = Rig::new();
    let read = reading_document();
    rig.objects.has(&read);
    *rig.objects.artifact.lock().unwrap() = Some(rig.dir.path().join("no-such-artifact"));
    let mut spec = Spec::new(1, JobKind::Acquire, &[&read]);
    spec.artifact = Some([7; 32]);
    rig.deliver(&spec).await;
    assert_eq!(
        rig.ended(1).await,
        state("preconditionFailed", Some("internal"))
    );
    assert_eq!(rig.vcis.found.load(Ordering::SeqCst), 0);
}

// ---------------------------------------------------------------- the documents held

/// A document the cache holds and the instruction does not name is not used, however it is
/// listed with the fetched objects: the job takes its program from the named document only.
#[tokio::test(start_paused = true)]
async fn an_unrelated_cached_document_is_not_used() {
    let rig = Rig::new();
    let named = reading_document();
    let unrelated = writing_document();
    rig.objects.has(&named);
    rig.objects.has(&unrelated);
    rig.objects
        .unrelated
        .lock()
        .unwrap()
        .push(PathBuf::from("other"));
    // Were the unrelated document taken for the job, it would be refused as a write.
    rig.deliver(&Spec::new(1, JobKind::Acquire, &[&named]))
        .await;
    assert_eq!(
        rig.ended(1).await,
        state("preconditionFailed", Some("linkNotOpened"))
    );
    assert_eq!(*rig.objects.read.lock().unwrap(), vec![digest(&named)]);
}

/// Bytes that are not the document the instruction names, though the source says they are, are
/// not run: the held set is not the named set.
#[tokio::test(start_paused = true)]
async fn documents_held_that_are_not_the_named_set_end_the_job_as_internal() {
    let rig = Rig::new();
    let named = reading_document();
    *rig.objects.lie.lock().unwrap() = Some(vin_document(Some(&program(vec![Op::PushI64(5)]))));
    rig.deliver(&Spec::new(1, JobKind::Acquire, &[&named]))
        .await;
    assert_eq!(
        rig.ended(1).await,
        state("preconditionFailed", Some("internal"))
    );
    assert_eq!(rig.vcis.found.load(Ordering::SeqCst), 0);
}

/// A document that does not load is a refusal of the job's data, before any link.
#[tokio::test(start_paused = true)]
async fn a_document_that_does_not_load_is_job_refused() {
    let rig = Rig::new();
    let named = reading_document();
    *rig.objects.lie.lock().unwrap() = Some(b"not a document".to_vec());
    rig.deliver(&Spec::new(1, JobKind::Acquire, &[&named]))
        .await;
    assert_eq!(
        rig.ended(1).await,
        state("preconditionFailed", Some("jobRefused"))
    );
    assert_eq!(rig.vcis.found.load(Ordering::SeqCst), 0);
}

// ---------------------------------------------------------------- the kind against the document

/// A job of a kind that only reads, whose document writes, is a rejected instruction before the
/// VCI is looked up; the same document in a read-only job's kind passes the check.
#[tokio::test(start_paused = true)]
async fn a_read_only_kind_naming_a_writing_document_is_refused() {
    let rig = Rig::new();
    let writing = writing_document();
    rig.objects.has(&writing);
    for (job, kind) in [
        (1, JobKind::Acquire),
        (2, JobKind::MonitorSession),
        (3, JobKind::MonitorCapture),
    ] {
        rig.deliver(&Spec::new(job, kind, &[&writing])).await;
        assert_eq!(
            rig.ended(job).await,
            state("failed", Some("instructionRejected")),
            "{kind:?}"
        );
    }
    assert_eq!(rig.vcis.found.load(Ordering::SeqCst), 0);
}

/// A read-only program in a read-only kind is not refused for writing: it reaches the VCI.
#[tokio::test(start_paused = true)]
async fn a_read_only_document_in_a_read_only_kind_reaches_the_vci() {
    let rig = Rig::new();
    let reading = reading_document();
    rig.objects.has(&reading);
    rig.deliver(&Spec::new(1, JobKind::Acquire, &[&reading]))
        .await;
    rig.ended(1).await;
    assert_eq!(rig.vcis.found.load(Ordering::SeqCst), 1);
}

// ---------------------------------------------------------------- the VCI

/// A VCI no definition names, and a worker that does not launch, are `linkNotOpened`; the locks
/// the shell took are released again.
#[tokio::test(start_paused = true)]
async fn a_vci_that_is_unknown_or_whose_worker_does_not_launch_is_link_not_opened() {
    let rig = Rig::new();
    let reading = reading_document();
    rig.objects.has(&reading);
    let mut unknown = Spec::new(1, JobKind::Acquire, &[&reading]);
    unknown.vci = "vci-unknown";
    rig.deliver(&unknown).await;
    rig.deliver(&Spec::new(2, JobKind::Acquire, &[&reading]))
        .await;
    for job in [1, 2] {
        assert_eq!(
            rig.ended(job).await,
            state("preconditionFailed", Some("linkNotOpened"))
        );
    }
    assert_eq!(rig.vcis.found.load(Ordering::SeqCst), 2);
}

// ---------------------------------------------------------------- the wait for the locks

/// Another job holds the VCI's lock (taken here, as a run of another process would hold it).
fn hold_vci(rig: &Rig) -> crate::guards::JobGuards {
    crate::guards::JobGuards::take_vci_only(
        &crate::guards::GuardSetup {
            dir: rig.dir.path().join("locks"),
            vci: "vci-a".to_owned(),
        },
        Duration::from_millis(10),
        &AtomicBool::new(false),
    )
    .expect("the test takes the VCI's lock")
}

/// A job that waits for the VCI's lock when its start deadline passes ends `expired`: the wait is
/// cancelled and no worker is launched (the workers directory does not exist, which a launch
/// would have reported as `linkNotOpened`).
#[tokio::test(flavor = "multi_thread")]
async fn the_start_deadline_ends_the_wait_for_the_locks_as_expired() {
    let rig = Rig::new_real_clock();
    let reading = reading_document();
    rig.objects.has(&reading);
    let held = hold_vci(&rig);
    let mut spec = Spec::new(1, JobKind::Acquire, &[&reading]);
    spec.deadline_in = 3;
    rig.deliver(&spec).await;
    assert_eq!(rig.ended(1).await, state("expired", None));
    assert_eq!(rig.events(1).await, vec![state("expired", None)]);
    drop(held);
}

/// A stop while a job waits for the VCI's lock cancels the wait: the task ends within a bound,
/// nothing terminal is reported, and the lock is free for the next job.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_ends_the_wait_for_the_locks_and_reports_nothing() {
    let rig = Rig::new_real_clock();
    let reading = reading_document();
    rig.objects.has(&reading);
    let held = hold_vci(&rig);
    rig.deliver(&Spec::new(1, JobKind::Acquire, &[&reading]))
        .await;
    // The job is at the lock when the fetch it made is over.
    while rig.objects.fetches().is_empty() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    rig.handle.stop();
    tokio::time::timeout(Duration::from_secs(10), rig.handle.stopped())
        .await
        .expect("the intake ends within the bound");
    assert!(rig.events(1).await.is_empty());
    assert!(rig.outcomes.owed().is_empty());
    drop(held);
    drop(hold_vci(&rig));
}

// ---------------------------------------------------------------- the queue

/// Jobs are served one at a time, in the order they were taken: the second is not fetched while
/// the first is in progress, and a job whose `received` is not yet appended is not served at all.
#[tokio::test(start_paused = true)]
async fn jobs_are_served_one_at_a_time_in_the_order_they_were_taken() {
    let rig = Rig::new();
    let reading = reading_document();
    rig.objects.has(&reading);
    rig.objects.then(Answer::Held);
    let (a, b, c) = (
        Spec::new(1, JobKind::Acquire, &[&reading]),
        Spec::new(2, JobKind::Acquire, &[&reading]),
        Spec::new(3, JobKind::Acquire, &[&reading]),
    );
    rig.deliver(&a).await;
    rig.deliver(&b).await;
    // The channel has not yet appended the `received` event of the third.
    rig.intake.take(c.sign()).await.unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(
        rig.objects.fetches(),
        vec![job_id(1)],
        "only the first is served"
    );
    rig.objects.release();
    rig.ended(1).await;
    rig.ended(2).await;
    assert_eq!(rig.objects.fetches(), vec![job_id(1), job_id(2)]);
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(
        rig.objects.fetches().len(),
        2,
        "the third waits for its `received`"
    );
    rig.intake.received(&job_id(3), 1);
    rig.ended(3).await;
    assert_eq!(rig.objects.fetches(), vec![job_id(1), job_id(2), job_id(3)]);
}

/// A job whose start deadline passes while it waits behind another ends `expired`, without a
/// fetch, and the one behind it is served.
#[tokio::test(start_paused = true)]
async fn a_job_whose_deadline_passes_while_queued_ends_expired() {
    let rig = Rig::new();
    let reading = reading_document();
    rig.objects.has(&reading);
    rig.objects.then(Answer::Held);
    let first = Spec::new(1, JobKind::Acquire, &[&reading]);
    let mut late = Spec::new(2, JobKind::Acquire, &[&reading]);
    late.deadline_in = 30;
    let last = Spec::new(3, JobKind::Acquire, &[&reading]);
    rig.deliver(&first).await;
    rig.deliver(&late).await;
    rig.deliver(&last).await;
    tokio::time::sleep(Duration::from_secs(60)).await;
    rig.objects.release();
    assert_eq!(rig.ended(2).await, state("expired", None));
    rig.ended(3).await;
    assert_eq!(rig.objects.fetches(), vec![job_id(1), job_id(3)]);
}

// ---------------------------------------------------------------- the stop

/// A stop while a fetch is in flight ends the task within a bound, reports nothing terminal and
/// records no end; what was taken afterwards is refused.
#[tokio::test(start_paused = true)]
async fn a_stop_leaves_the_job_open_and_closes_the_intake() {
    let rig = Rig::new();
    let reading = reading_document();
    rig.objects.has(&reading);
    rig.objects.always(Answer::Held);
    rig.deliver(&Spec::new(1, JobKind::Acquire, &[&reading]))
        .await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(rig.objects.fetches().len(), 1);
    rig.handle.stop();
    tokio::time::timeout(Duration::from_secs(10), rig.handle.stopped())
        .await
        .expect("the intake ends within the bound");
    assert!(
        rig.events(1).await.is_empty(),
        "nothing terminal while the agent stops"
    );
    assert!(rig.outcomes.owed().is_empty());
    assert!(
        rig.intake
            .take(Spec::new(2, JobKind::Acquire, &[&reading]).sign())
            .await
            .is_err(),
        "a take after the task ended is an error"
    );
}

// ---------------------------------------------------------------- the end, and its record

/// An end that is recorded and reported is recorded as both; its `reported` follows the append.
#[tokio::test(start_paused = true)]
async fn an_end_is_recorded_before_it_is_reported_and_marked_reported_after() {
    let rig = Rig::new();
    let reading = reading_document();
    rig.objects.then(Answer::Refused);
    let spec = Spec::new(1, JobKind::Acquire, &[&reading]);
    rig.deliver(&spec).await;
    rig.ended(1).await;
    // The `reported` record is written after the append the test just saw.
    let key = job_key(&spec.sign());
    for _ in 0..100 {
        if rig
            .outcomes
            .standing(&key)
            .is_some_and(|(_, reported)| reported)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (ended, reported) = rig.outcomes.standing(&key).unwrap();
    assert!(reported);
    assert!(matches!(
        ended,
        JobState::Failed {
            code: FailureCode::InstructionRejected,
            ..
        }
    ));
    assert!(rig.outcomes.owed().is_empty());
}

/// A crash between the `ended` record and the append leaves the end owed: the next intake appends
/// it once and marks it reported, and a later start appends nothing more.
#[tokio::test(start_paused = true)]
async fn an_end_that_was_recorded_and_not_reported_is_appended_at_the_next_start() {
    let dir = tempfile::tempdir().unwrap();
    let registration = dir.path().join("registration");
    std::fs::create_dir_all(&registration).unwrap();
    let key = JobKey {
        job_id: JobId(job_id(7)),
        generation: 2,
    };
    {
        let record = OutcomeRecord::open_in(&registration, AGENT_ID).unwrap();
        record.ended(&key, &JobState::Expired).unwrap();
    }
    for start_number in 0..2 {
        let outbox_dir = dir.path().join("outbox");
        std::fs::create_dir_all(&outbox_dir).unwrap();
        let outbox = SharedOutbox::new(Outbox::open_in(&outbox_dir, AGENT_ID).unwrap());
        let uploads_dir = dir.path().join("uploads");
        std::fs::create_dir_all(&uploads_dir).unwrap();
        let outcomes = OutcomeRecord::open_in(&registration, AGENT_ID).unwrap();
        let (_intake, handle) = start(Parts {
            objects: Arc::new(FakeObjects::new()),
            workers: Arc::new(crate::vci_shell::LaunchedWorkers),
            vcis: Arc::new(FakeVcis {
                dir: dir.path().to_owned(),
                found: AtomicUsize::new(0),
            }),
            mode: OperatingMode::User,
            journal_dir: Arc::new(|| Ok(PathBuf::from("journal"))),
            outbox: outbox.clone(),
            uploads: SharedLedger::new(UploadLedger::open_in(&uploads_dir, AGENT_ID).unwrap()),
            marks: IssueMark::open_in(&registration, AGENT_ID).unwrap(),
            clock: Arc::new(TokioClock {
                start: Instant::now(),
            }),
            outcomes: outcomes.clone(),
            resume: Resume::for_test(
                ReceivedJobs::open_in(&registration, AGENT_ID).unwrap(),
                &registration,
                AGENT_ID,
                SigningKey::generate().unwrap().public_key(),
                Vec::new(),
            ),
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        let texts = outbox.texts_for_test().await;
        let expired = texts.iter().filter(|text| text.contains("expired")).count();
        assert_eq!(expired, 1, "start {start_number}: {texts:?}");
        assert!(outcomes.owed().is_empty());
        handle.stop();
        handle.stopped().await;
        drop((outbox, outcomes));
        // Let the stores release their locks before the next start.
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

// ---------------------------------------------------------------- the run's end, watched

/// What a fake run ends with: an `Ok` result of a run that completed.
fn finished() -> Result<ShellRun<()>, VciShellError> {
    Ok(ShellRun {
        result: Ok(()),
        comm_log: CommLogStatus::None,
        worker_end: WorkerEnd::Exited,
    })
}

/// What a test hands `supervise` besides the run: its flags, its first-step channel and the
/// deadline `in_secs` from the start of the test.
fn watch_of(
    worker: &Worker<crate::vci_shell::LaunchedWorkers>,
    key: &JobKey,
    in_secs: u64,
) -> (Watched, Arc<AtomicBool>, Arc<AtomicBool>, FirstStep) {
    let deadline = worker.parts.clock.now_unix() + in_secs;
    let (watched, hook) = worker.watch(key, Some(deadline), &RunMode::first(0));
    let lock_cancel = Arc::clone(&watched.lock_cancel);
    let job_cancel = Arc::clone(&watched.job_cancel);
    (watched, lock_cancel, job_cancel, hook)
}

async fn supervise_unit(
    worker: &Worker<crate::vci_shell::LaunchedWorkers>,
    key: &JobKey,
    watched: Watched,
    run: impl Future<Output = Result<ShellRun<()>, VciShellError>> + Send + 'static,
) -> Ending {
    worker
        .supervise(
            key,
            run,
            watched,
            &RunMode::first(0),
            || JournalStanding::Clean,
            |(): &()| Ok("{\"final\":true}".to_owned()),
        )
        .await
}

/// `running` is appended when the run's first step begins and the terminal event after it, in that
/// order; the result is enqueued before the end.
#[tokio::test(start_paused = true)]
async fn running_is_reported_before_the_terminal_event() {
    let rig = Rig::new();
    let (worker, _stop) = rig.worker();
    let key = JobKey {
        job_id: JobId(job_id(1)),
        generation: 1,
    };
    let (watched, _lock, _job, first_step) = watch_of(&worker, &key, 600);
    let run = async move {
        assert_eq!(first_step(), Begin::Go);
        tokio::time::sleep(Duration::from_secs(2)).await;
        finished()
    };
    let ending = supervise_unit(&worker, &key, watched, run).await;
    assert_eq!(rig.events(1).await, vec![state("running", None)]);
    worker.finish(&key, ending).await;
    assert_eq!(
        rig.events(1).await,
        vec![state("running", None), state("completed", None)]
    );
    let entries = rig.uploads.entries_for_test().await;
    assert_eq!(
        entries
            .iter()
            .map(|entry| (entry.key.clone(), entry.kind))
            .collect::<Vec<_>>(),
        vec![(key, crate::upload_ledger::Kind::Result)]
    );
}

/// A stop does not drop the run: it cancels the job and the run is awaited, so a run that ends
/// `Ok` after the stop was requested (while its worker stops) is reported `completed`, recorded,
/// and its result enqueued; a run that ends any other way is reported as nothing terminal.
#[tokio::test(start_paused = true)]
async fn a_run_that_ends_ok_after_a_stop_is_completed_recorded_and_its_result_enqueued() {
    let rig = Rig::new();
    let (worker, stop) = rig.worker();
    let key = JobKey {
        job_id: JobId(job_id(1)),
        generation: 1,
    };
    let (watched, _lock, job_cancel, first_step) = watch_of(&worker, &key, 600);
    let seen = Arc::clone(&job_cancel);
    let run = async move {
        assert_eq!(first_step(), Begin::Go);
        while !seen.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // The worker stops, which takes a moment, and the run ends `Ok` all the same.
        tokio::time::sleep(Duration::from_secs(3)).await;
        finished()
    };
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        stop.send_replace(true);
    });
    let ending = supervise_unit(&worker, &key, watched, run).await;
    assert!(
        job_cancel.load(Ordering::SeqCst),
        "the stop cancelled the job"
    );
    assert!(matches!(
        ending,
        Ending::Ended {
            state: JobState::Completed,
            result: Some(_)
        }
    ));
    worker.finish(&key, ending).await;
    assert_eq!(
        rig.events(1).await,
        vec![state("running", None), state("completed", None)]
    );
    assert_eq!(
        rig.outcomes.standing(&key),
        Some((JobState::Completed, true))
    );
    assert_eq!(rig.uploads.entries_for_test().await.len(), 1);
}

/// A run that ends in an error after the stop reports nothing terminal, and one that does not
/// end within the bound is dropped and left open.
#[tokio::test(start_paused = true)]
async fn a_stop_leaves_a_run_that_fails_or_does_not_end_open() {
    let rig = Rig::new();
    let (worker, stop) = rig.worker();
    let key = JobKey {
        job_id: JobId(job_id(1)),
        generation: 1,
    };
    stop.send_replace(true);
    let (watched, ..) = watch_of(&worker, &key, 600);
    let run = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        Ok(ShellRun {
            result: Err(JobError::Cancelled),
            comm_log: CommLogStatus::None,
            worker_end: WorkerEnd::Exited,
        })
    };
    let ending = supervise_unit(&worker, &key, watched, run).await;
    worker.finish(&key, ending).await;
    assert!(rig.events(1).await.is_empty());

    let begun = Instant::now();
    let (watched, ..) = watch_of(&worker, &key, 600);
    let ending = supervise_unit(&worker, &key, watched, std::future::pending()).await;
    assert!(matches!(ending, Ending::Open));
    assert!(begun.elapsed() <= RUN_STOP_BOUND + Duration::from_secs(1));
    worker.finish(&key, ending).await;
    assert!(rig.events(1).await.is_empty());
    assert!(rig.outcomes.owed().is_empty());
}

/// The start deadline ends a job that still waits for its locks, by cancelling the shell, and
/// only that: a job whose first step has begun runs on past the deadline, and neither flag the
/// run sees is set by it (an identification run takes the job's cancel as its own).
#[tokio::test(start_paused = true)]
async fn the_deadline_ends_only_a_job_that_has_not_begun() {
    let rig = Rig::new();
    let (worker, _stop) = rig.worker();
    let key = JobKey {
        job_id: JobId(job_id(1)),
        generation: 1,
    };
    // Not begun: the lock wait is cancelled at the deadline and the job is expired.
    let (watched, lock_cancel, job_cancel, _first_step) = watch_of(&worker, &key, 5);
    let seen = Arc::clone(&lock_cancel);
    let run = async move {
        while !seen.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Err(VciShellError::Cancelled)
    };
    let ending = supervise_unit(&worker, &key, watched, run).await;
    assert!(matches!(
        ending,
        Ending::Ended {
            state: JobState::Expired,
            ..
        }
    ));
    assert!(
        !job_cancel.load(Ordering::SeqCst),
        "the job's own cancel is not the deadline's"
    );

    // Begun: the job goes on past the deadline and ends as the run ends.
    let (watched, lock_cancel, job_cancel, first_step) = watch_of(&worker, &key, 3);
    let (lock_seen, job_seen) = (Arc::clone(&lock_cancel), Arc::clone(&job_cancel));
    let run = async move {
        assert_eq!(first_step(), Begin::Go);
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert!(!lock_seen.load(Ordering::SeqCst) && !job_seen.load(Ordering::SeqCst));
        finished()
    };
    let ending = supervise_unit(&worker, &key, watched, run).await;
    assert!(matches!(
        ending,
        Ending::Ended {
            state: JobState::Completed,
            ..
        }
    ));
}

/// The gate gives the job to whichever of its first step and the deadline comes first: a cut
/// before the first step expires the job, and a beginning before the cut leaves the deadline with
/// nothing to cut.
#[test]
fn the_gate_lets_the_first_step_or_the_deadline_win_never_both() {
    let cut_first = StartGate::new();
    assert!(cut_first.cut());
    assert_eq!(cut_first.begin(), Begin::Expired);
    assert!(!cut_first.cut(), "a cut job is cut once");

    let begun_first = StartGate::new();
    assert_eq!(begun_first.begin(), Begin::Go);
    assert!(!begun_first.cut(), "the deadline ignores a job that began");
    assert_eq!(begun_first.begin(), Begin::Expired);
}

/// The first step judges the deadline itself: a deadline that passed after the supervisor's last
/// poll and before the first step expires the job, with no first step reported, and the
/// supervisor's later cut finds nothing left to cut. A first step before the deadline begins.
#[tokio::test(start_paused = true)]
async fn the_first_step_after_the_deadline_expires_the_job_before_the_supervisor_polls() {
    let rig = Rig::new();
    let deadline = rig.clock.now_unix() + 3;
    let hook_at = |deadline| {
        let gate = Arc::new(StartGate::new());
        let (first_step, started) = mpsc::unbounded_channel();
        let hook = first_step_hook(
            Arc::clone(&gate),
            first_step,
            rig.marks.clone(),
            Arc::clone(&rig.clock),
            Some(deadline),
            || false,
        );
        (gate, started, hook)
    };

    let (early_gate, mut early_started, early) = hook_at(deadline);
    let (late_gate, mut late_started, late) = hook_at(deadline);
    // Under a second before the deadline: the supervisor's poll has nothing to see yet.
    tokio::time::sleep(Duration::from_millis(2900)).await;
    assert_eq!(early(), Begin::Go);
    assert_eq!(early_started.try_recv(), Ok(()));
    assert!(!early_gate.cut());

    // The deadline passes and the first step comes before the next poll.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(late(), Begin::Expired);
    assert!(
        late_started.try_recv().is_err(),
        "no first step is reported"
    );
    assert!(!late_gate.cut(), "the first step already cut the job");
}

/// A deadline that passes after the shell launched the worker and before the job's first step
/// stops the job at that step: it is `expired`, `running` is never reported, and the run is not
/// given a stop.
#[tokio::test(start_paused = true)]
async fn a_deadline_passing_before_the_first_step_expires_the_job_without_running() {
    let rig = Rig::new();
    let (worker, _stop) = rig.worker();
    let key = JobKey {
        job_id: JobId(job_id(1)),
        generation: 1,
    };
    let (watched, lock_cancel, job_cancel, first_step) = watch_of(&worker, &key, 3);
    let run = async move {
        // The locks are taken and the worker is launched: the first step is what remains.
        tokio::time::sleep(Duration::from_secs(10)).await;
        match first_step().refusal() {
            None => finished(),
            Some(error) => Ok(ShellRun {
                result: Err(error),
                comm_log: CommLogStatus::None,
                worker_end: WorkerEnd::Exited,
            }),
        }
    };
    let ending = supervise_unit(&worker, &key, watched, run).await;
    assert!(matches!(
        ending,
        Ending::Ended {
            state: JobState::Expired,
            result: None
        }
    ));
    assert!(lock_cancel.load(Ordering::SeqCst));
    assert!(!job_cancel.load(Ordering::SeqCst));
    worker.finish(&key, ending).await;
    assert_eq!(rig.events(1).await, vec![state("expired", None)]);
}

/// The end is synced in the outcome record before its event is appended to the outbox: the
/// outbox's write hook finds it recorded and not yet reported.
#[tokio::test(start_paused = true)]
async fn an_end_is_recorded_before_the_outbox_takes_it() {
    let rig = Rig::new();
    let reading = reading_document();
    rig.objects.then(Answer::Refused);
    rig.deliver(&Spec::new(1, JobKind::Acquire, &[&reading]))
        .await;
    rig.ended(1).await;
    assert_eq!(*rig.owed_at_append.lock().unwrap(), vec![1]);
}

/// An end the intake appended in this start is not appended again when its `reported` record
/// failed: the record is only tried once more.
#[tokio::test(start_paused = true)]
async fn an_owed_end_is_appended_once_per_start() {
    let rig = Rig::new();
    rig.handle.stop();
    rig.handle.stopped().await;
    let (worker, _stop) = rig.worker();
    let key = JobKey {
        job_id: JobId(job_id(1)),
        generation: 1,
    };
    rig.outcomes.ended(&key, &JobState::Expired).unwrap();
    // This start appended it already (its `reported` write is what failed).
    worker
        .appended
        .lock()
        .unwrap()
        .insert((key.job_id.0.clone(), 1));
    worker.recover().await;
    assert!(rig.events(1).await.is_empty(), "not appended again");
    assert!(rig.outcomes.owed().is_empty(), "the record is made good");
    // Another job's owed end, not appended in this start, is appended once however often it is
    // looked at.
    let other = JobKey {
        job_id: JobId(job_id(2)),
        generation: 1,
    };
    rig.outcomes.ended(&other, &JobState::Expired).unwrap();
    worker.recover().await;
    worker.recover().await;
    assert_eq!(rig.events(2).await.len(), 1);
}

/// An end that neither the record nor the outbox took is kept in memory, and is appended while the
/// intake is idle, within the retry period, once the writes work again.
#[tokio::test(start_paused = true)]
async fn an_end_kept_in_memory_is_appended_while_the_intake_is_idle() {
    let dir = tempfile::tempdir().unwrap();
    let registration = dir.path().join("registration");
    std::fs::create_dir_all(&registration).unwrap();
    let outbox_dir = dir.path().join("outbox");
    std::fs::create_dir_all(&outbox_dir).unwrap();
    let uploads_dir = dir.path().join("uploads");
    std::fs::create_dir_all(&uploads_dir).unwrap();
    let failing = Arc::new(AtomicBool::new(true));
    let probe = |failing: &Arc<AtomicBool>| -> crate::outbox::Probe {
        let failing = Arc::clone(failing);
        Box::new(move |step| {
            if step == crate::outbox::Step::BeforeWrite && failing.load(Ordering::SeqCst) {
                return Err(std::io::Error::other("scripted"));
            }
            Ok(())
        })
    };
    let outcomes = OutcomeRecord::open_with(&registration, AGENT_ID, probe(&failing)).unwrap();
    let outbox =
        SharedOutbox::new(Outbox::open_with(&outbox_dir, AGENT_ID, probe(&failing)).unwrap());
    let objects = Arc::new(FakeObjects::new());
    objects.then(Answer::Refused);
    let (intake, handle) = start(Parts {
        objects: Arc::<FakeObjects>::clone(&objects),
        workers: Arc::new(crate::vci_shell::LaunchedWorkers),
        vcis: Arc::new(FakeVcis {
            dir: dir.path().to_owned(),
            found: AtomicUsize::new(0),
        }),
        mode: OperatingMode::User,
        journal_dir: Arc::new(|| Ok(PathBuf::from("journal"))),
        outbox: outbox.clone(),
        uploads: SharedLedger::new(UploadLedger::open_in(&uploads_dir, AGENT_ID).unwrap()),
        marks: IssueMark::open_in(&registration, AGENT_ID).unwrap(),
        clock: Arc::new(TokioClock {
            start: Instant::now(),
        }),
        outcomes: outcomes.clone(),
        resume: Resume::for_test(
            ReceivedJobs::open_in(&registration, AGENT_ID).unwrap(),
            &registration,
            AGENT_ID,
            SigningKey::generate().unwrap().public_key(),
            Vec::new(),
        ),
    });
    let spec = Spec::new(1, JobKind::Acquire, &[&reading_document()]);
    intake.take(spec.sign()).await.unwrap();
    intake.received(&job_id(1), 1);
    // The job ends; neither write works, so the queue is empty and the end is owed only in memory.
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(objects.fetches().len(), 1);
    assert!(outbox.texts_for_test().await.is_empty());
    assert!(outcomes.owed().is_empty());
    failing.store(false, Ordering::SeqCst);
    // A failed append poisons the outbox until the session opens it again, as it does before a
    // connection.
    outbox.reopen_if_poisoned().await.unwrap();
    tokio::time::sleep(OWED_RETRY + Duration::from_secs(5)).await;
    let texts = outbox.texts_for_test().await;
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(texts[0].contains("instructionRejected"), "{texts:?}");
    handle.stop();
    handle.stopped().await;
}

// ---------------------------------------------------------------- the jobs a restart holds

/// A job the ledger recorded and the intake never took, with no journal, runs after a restart: its
/// `received` event comes first, an attempt is recorded, and the checks and the run follow as for
/// any job.
#[tokio::test(start_paused = true)]
async fn a_recorded_job_never_handed_over_runs_after_a_restart_with_received_first() {
    let read = reading_document();
    let rig =
        Rig::holding_jobs(|held| vec![held.record(&Spec::new(1, JobKind::Acquire, &[&read]))]);
    rig.objects.has(&read);
    assert_eq!(
        rig.ended(1).await,
        state("preconditionFailed", Some("linkNotOpened"))
    );
    assert_eq!(
        rig.events(1).await,
        vec![
            state("received", None),
            state("preconditionFailed", Some("linkNotOpened"))
        ]
    );
    assert_eq!(rig.objects.fetches(), vec![job_id(1)]);
    assert_eq!(rig.attempts.count(&job_id(1), 1, None), 1);
}

/// The jobs held are served in the ledger's order and before a job the channel delivers after the
/// start.
#[tokio::test(start_paused = true)]
async fn held_jobs_are_served_before_jobs_taken_later() {
    let read = reading_document();
    let rig = Rig::holding_jobs(|held| {
        vec![
            held.record(&Spec::new(1, JobKind::Acquire, &[&read])),
            held.record(&Spec::new(2, JobKind::Acquire, &[&read])),
        ]
    });
    rig.objects.has(&read);
    rig.deliver(&Spec::new(3, JobKind::Acquire, &[&read])).await;
    for job in [1, 2, 3] {
        rig.ended(job).await;
    }
    assert_eq!(rig.objects.fetches(), vec![job_id(1), job_id(2), job_id(3)]);
}

/// An envelope the registration's key did not sign ends the job with the new code, by the journal's
/// standing, and nothing is fetched.
#[tokio::test(start_paused = true)]
async fn a_record_signed_under_another_key_ends_with_the_new_code_and_fetches_nothing() {
    let read = reading_document();
    let rig = Rig::holding_jobs(|held| {
        let other = SigningKey::generate().unwrap();
        vec![held.record_signed_by(&Spec::new(1, JobKind::Acquire, &[&read]), &other)]
    });
    assert_eq!(
        rig.ended(1).await,
        state("preconditionFailed", Some("instructionNoLongerVerifies"))
    );
    assert_eq!(rig.events(1).await.len(), 1, "no received event");
    assert!(rig.objects.fetches().is_empty());
    assert_eq!(rig.attempts.count(&job_id(1), 1, None), 0);
}

/// An envelope that verifies but names another job than its record is refused like one that does
/// not verify.
#[tokio::test(start_paused = true)]
async fn a_record_whose_envelope_names_another_job_ends_with_the_new_code() {
    let read = reading_document();
    let rig = Rig::holding_jobs(|held| {
        let mut job = held.record(&Spec::new(1, JobKind::Acquire, &[&read]));
        // The ledger's record says job 1; the envelope is the one of job 2.
        job.envelope = Spec::new(2, JobKind::Acquire, &[&read]).seal(held.signer);
        vec![job]
    });
    assert_eq!(
        rig.ended(1).await,
        state("preconditionFailed", Some("instructionNoLongerVerifies"))
    );
    assert!(rig.objects.fetches().is_empty());
}

/// An operator the registered owner does not match is refused, and the job ends by what its journal
/// holds: not begun is `preconditionFailed`; begun and clean is `failed`; a decided journal gives its
/// verdict; a journal only the program can read needs on-site recovery.
#[tokio::test(start_paused = true)]
async fn an_operator_that_is_not_the_owner_ends_the_job_by_the_journals_standing() {
    let read = reading_document();
    let rig = Rig::holding_jobs(|held| {
        let spec = |job| {
            let mut spec = Spec::new(job, JobKind::Acquire, &[&read]);
            spec.operator = "someone else";
            spec
        };
        held.run_started(2);
        held.progressed(3);
        held.journal(4, |journal| {
            journal.commit_run_start(at(0, 0), b"state").unwrap();
            journal
                .commit_procedure_failed(at(1, 1), "E01", "the procedure said so")
                .unwrap();
        });
        (1..=4).map(|job| held.record(&spec(job))).collect()
    });
    assert_eq!(
        rig.ended(1).await,
        state("preconditionFailed", Some("operatorNotAllowed"))
    );
    assert_eq!(
        rig.ended(2).await,
        state("failed", Some("operatorNotAllowed"))
    );
    assert_eq!(rig.ended(3).await, state("needsOnSiteRecovery", None));
    assert_eq!(rig.ended(4).await, state("failed", Some("procedure")));
    assert!(rig.objects.fetches().is_empty());
}

/// A journal that does not read back ends the job on site at once, before anything else is checked.
#[tokio::test(start_paused = true)]
async fn an_unreadable_journal_ends_the_job_on_site_without_fetching() {
    let read = reading_document();
    let rig = Rig::holding_jobs(|held| {
        held.run_started(1);
        for entry in std::fs::read_dir(held.journal).unwrap() {
            let path = entry.unwrap().path();
            if path
                .extension()
                .is_some_and(|extension| extension == "journal")
            {
                std::fs::write(path, b"not a journal").unwrap();
            }
        }
        vec![held.record(&Spec::new(1, JobKind::Acquire, &[&read]))]
    });
    assert_eq!(rig.ended(1).await, state("needsOnSiteRecovery", None));
    assert!(rig.objects.fetches().is_empty());
}

/// The start deadline judges a job whose program starts from its first instruction: with no
/// journal, with one only created, or begun and clean. It is expired, with no `received` event and
/// no attempt.
#[tokio::test(start_paused = true)]
async fn a_job_that_would_start_from_its_first_instruction_past_its_deadline_is_expired() {
    let read = reading_document();
    let rig = Rig::holding_jobs(|held| {
        held.journal(2, |_| {});
        held.run_started(3);
        (1..=3)
            .map(|job| {
                let mut spec = Spec::new(job, JobKind::Acquire, &[&read]);
                spec.deadline_in = 0;
                held.record(&spec)
            })
            .collect()
    });
    for job in [1, 2, 3] {
        assert_eq!(rig.ended(job).await, state("expired", None), "job {job}");
        assert_eq!(rig.events(job).await.len(), 1, "job {job}");
        assert_eq!(rig.attempts.count(&job_id(job), 1, None), 0);
    }
    assert!(rig.objects.fetches().is_empty());
}

/// A begun journal that only the program can read, and that it reads as a plain start, restarts
/// the program from its first instruction: the start deadline judges it once the program has
/// loaded, and a job past it is `expired` with nothing sent.
#[tokio::test(start_paused = true)]
async fn a_begun_journal_the_program_reads_as_a_plain_start_is_judged_by_the_deadline() {
    let read = reading_document();
    let rig = Rig::holding_jobs(|held| {
        held.progressed(1);
        let mut spec = Spec::new(1, JobKind::Acquire, &[&read]);
        spec.deadline_in = 0;
        vec![held.record(&spec)]
    });
    rig.objects.has(&read);
    assert_eq!(rig.ended(1).await, state("expired", None));
    // It was fetched and prepared (the program had to load), and no worker was looked for.
    assert_eq!(rig.objects.fetches(), vec![job_id(1)]);
    assert_eq!(rig.vcis.found.load(Ordering::SeqCst), 0);
}

/// The same journal within its deadline goes on to the run, and a failure before the run leaves
/// the job open.
#[tokio::test(start_paused = true)]
async fn a_begun_plain_start_within_its_deadline_is_run_and_stays_open_on_a_transient_failure() {
    let read = reading_document();
    let rig = Rig::holding_jobs(|held| {
        held.progressed(1);
        vec![held.record(&Spec::new(1, JobKind::Acquire, &[&read]))]
    });
    rig.objects.has(&read);
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(rig.vcis.found.load(Ordering::SeqCst), 1);
    // The worker does not launch, which a later attempt may not meet: the job stays open, and a
    // job that had begun has no `received` event to repeat.
    assert!(rig.events(1).await.is_empty());
    assert_eq!(rig.attempts.count(&job_id(1), 1, Some(0)), 1);
}

/// A begun journal that the program does not read as clean (here a request that may have reached
/// the ECU, with no checkpoint after it) is not judged by a deadline that has passed: it is run.
#[tokio::test(start_paused = true)]
async fn a_begun_journal_the_program_does_not_read_as_clean_is_not_judged_by_the_deadline() {
    let read = reading_document();
    let rig = Rig::holding_jobs(|held| {
        held.journal(1, |journal| {
            journal.commit_run_start(at(0, 0), b"state").unwrap();
            journal.commit_request(at(0, 1)).unwrap();
        });
        let mut spec = Spec::new(1, JobKind::Acquire, &[&read]);
        spec.deadline_in = 0;
        vec![held.record(&spec)]
    });
    rig.objects.has(&read);
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(rig.vcis.found.load(Ordering::SeqCst), 1);
    assert!(rig.events(1).await.is_empty());
}

/// A job that is not held any more is dropped without an event: its end is recorded, or the ledger
/// holds a later generation.
#[tokio::test(start_paused = true)]
async fn ended_jobs_and_lower_generations_are_not_resumed() {
    let read = reading_document();
    let rig = Rig::holding_jobs(|held| {
        let ended = held.record(&Spec::new(1, JobKind::Acquire, &[&read]));
        held.outcomes
            .ended(&key_of(1, 1), &JobState::Expired)
            .unwrap();
        held.outcomes.reported(&key_of(1, 1)).unwrap();
        let lower = held.record(&Spec::new(2, JobKind::Acquire, &[&read]));
        let mut higher = Spec::new(2, JobKind::Acquire, &[&read]);
        higher.generation = 2;
        held.record(&higher);
        vec![ended, lower]
    });
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(rig.objects.fetches().is_empty());
    assert!(rig.events(1).await.is_empty());
    assert!(rig.events(2).await.is_empty());
}

/// The held check is made again at the dequeue: a generation that the ledger has superseded since
/// the start is dropped, with no event and no record of an end.
#[tokio::test(start_paused = true)]
async fn a_generation_superseded_after_the_start_is_dropped_at_its_dequeue() {
    let rig = Rig::new();
    let read = reading_document();
    let first = Spec::new(1, JobKind::Acquire, &[&read]);
    let envelope = first.seal(&rig.signer);
    rig.ledger.record(&job_id(1), 1, &envelope).unwrap();
    let mut second = Spec::new(1, JobKind::Acquire, &[&read]);
    second.generation = 2;
    rig.ledger
        .record(&job_id(1), 2, &second.seal(&rig.signer))
        .unwrap();
    let (worker, _stop) = rig.worker();
    let held = HeldJob {
        job_id: job_id(1),
        generation: 1,
        envelope,
    };
    let ending = worker.resume(&held, &key_of(1, 1)).await;
    assert!(matches!(ending, Ending::Dropped), "{ending:?}");
    assert!(rig.outcomes.standing(&key_of(1, 1)).is_none());
    assert!(rig.events(1).await.is_empty());
}

/// Five attempts with no progress end the job with nothing sent: by the journal's standing, with
/// `internal`; a deadline that has passed for a job that has not begun wins; progress of the
/// journal's resume count starts the count again.
#[tokio::test(start_paused = true)]
async fn five_attempts_without_progress_end_the_job_and_progress_starts_the_count_again() {
    let read = reading_document();
    let rig = Rig::holding_jobs(|held| {
        held.attempts(1, None, 5);
        held.progressed(2);
        held.attempts(2, Some(0), 5);
        held.attempts(3, None, 5);
        held.attempts(4, Some(0), 5);
        held.journal(4, |journal| {
            journal.commit_run_start(at(0, 0), b"state").unwrap();
            journal.commit_resume(StageId(1), None).unwrap();
        });
        let mut expired = Spec::new(3, JobKind::Acquire, &[&read]);
        expired.deadline_in = 0;
        vec![
            held.record(&Spec::new(1, JobKind::Acquire, &[&read])),
            held.record(&Spec::new(2, JobKind::Acquire, &[&read])),
            held.record(&expired),
            held.record(&Spec::new(4, JobKind::Acquire, &[&read])),
        ]
    });
    rig.objects.has(&read);
    assert_eq!(
        rig.ended(1).await,
        state("preconditionFailed", Some("internal"))
    );
    assert_eq!(rig.ended(2).await, state("needsOnSiteRecovery", None));
    assert_eq!(rig.ended(3).await, state("expired", None));
    // The first three sent nothing and counted nothing more; the fourth made progress and runs.
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(rig.objects.fetches(), vec![job_id(4)]);
    assert_eq!(rig.attempts.count(&job_id(1), 1, None), 5);
    assert_eq!(rig.attempts.count(&job_id(4), 1, Some(1)), 1);
    assert_eq!(rig.events(1).await.len(), 1);
}

/// A failure before the run of a job that had begun: a permanent one ends by the journal's
/// standing with its own code, and a transient one leaves the job open.
#[tokio::test(start_paused = true)]
async fn a_failure_before_the_run_of_a_begun_job_ends_by_standing_or_leaves_it_open() {
    let read = reading_document();
    let rig = Rig::holding_jobs(|held| {
        held.run_started(1);
        held.progressed(2);
        held.progressed(3);
        (1..=3)
            .map(|job| held.record(&Spec::new(job, JobKind::Acquire, &[&read])))
            .collect()
    });
    // Jobs 1 and 2 are refused by the server, job 3 is not answered by a cache that fails locally.
    rig.objects.then(Answer::Refused);
    rig.objects.then(Answer::Refused);
    rig.objects.then(Answer::Local);
    assert_eq!(
        rig.ended(1).await,
        state("failed", Some("instructionRejected"))
    );
    assert_eq!(rig.ended(2).await, state("needsOnSiteRecovery", None));
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(rig.objects.fetches().len(), 3);
    assert!(rig.events(3).await.is_empty());
}

/// A transient failure before the run of a job that has not begun ends it as a first run does.
#[tokio::test(start_paused = true)]
async fn a_transient_failure_before_the_run_of_a_job_not_begun_ends_as_a_first_run() {
    let read = reading_document();
    let rig =
        Rig::holding_jobs(|held| vec![held.record(&Spec::new(1, JobKind::Acquire, &[&read]))]);
    rig.objects.then(Answer::Local);
    assert_eq!(
        rig.ended(1).await,
        state("preconditionFailed", Some("internal"))
    );
}

/// What a journal says without the program (ADR-513 items 4 and 8): whether it exists, whether it
/// began, what an attempt counts against, and the standing where it is known.
#[test]
fn the_probe_reads_a_journal_without_the_program() {
    let dir = tempfile::tempdir().unwrap();
    let make = |job: u32, more: &dyn Fn(&mut Journal)| {
        let mut journal = Journal::create(
            dir.path(),
            &key_of(job, 1),
            None,
            None,
            None,
            &JobContent::Document([7; 32]),
        )
        .unwrap();
        more(&mut journal);
    };
    make(2, &|_| {});
    make(3, &|journal| {
        journal.commit_resume(StageId(1), None).unwrap();
    });
    make(4, &|journal| {
        journal.commit_run_start(at(0, 0), b"state").unwrap();
        journal.commit_resume(StageId(1), None).unwrap();
        journal.commit_resume(StageId(1), None).unwrap();
    });
    make(5, &|journal| {
        journal.commit_run_start(at(0, 0), b"state").unwrap();
        journal.commit_step(at(1, 1), None).unwrap();
    });
    // Two controls, one of them given back.
    make(6, &|journal| {
        for did in [0x1100, 0x1101] {
            journal
                .commit_control_started(ControlStart {
                    target: 0,
                    item: ControlItem::IoControl { did },
                    request: [&[0x2F][..], &did.to_be_bytes(), &[0x00]].concat(),
                    mask: None,
                })
                .unwrap();
        }
        let returned = ControlOutcome::Settled {
            by: SettledBy::Answer,
            mask: None,
        };
        journal
            .commit_control_settled(0, ControlItem::IoControl { did: 0x1100 }, returned)
            .unwrap();
    });
    let probe = |job| resume::read_probe(dir.path(), &key_of(job, 1)).unwrap();
    assert_eq!(probe(6).standing, Some(JournalStanding::CleanUp));
    assert!(probe(6).begun);
    // A journal that cannot be read may hold controls.
    let stem = crate::journal::job_file_stem(&key_of(7, 1)).unwrap();
    std::fs::write(dir.path().join(format!("{stem}.journal")), b"damaged").unwrap();
    assert!(matches!(
        probe(7).standing,
        Some(JournalStanding::OnSite { .. })
    ));
    // No journal: nothing to resume from, and nothing an attempt was counted against.
    let missing = probe(1);
    assert!(!missing.exists && !missing.begun);
    assert_eq!(missing.baseline, None);
    assert_eq!(missing.standing, Some(JournalStanding::Clean));
    // Only created, or holding only a resume: it exists, has not begun, and is clean.
    for job in [2, 3] {
        let probed = probe(job);
        assert!(probed.exists && !probed.begun, "job {job}");
        assert_eq!(probed.standing, Some(JournalStanding::Clean), "job {job}");
    }
    assert_eq!(probe(2).baseline, Some(0));
    assert_eq!(probe(3).baseline, Some(1));
    // A run start alone has begun and is clean; its resumes are what an attempt counts against.
    let started = probe(4);
    assert!(started.exists && started.begun);
    assert_eq!(started.baseline, Some(2));
    assert_eq!(started.standing, Some(JournalStanding::Clean));
    // Progress is known only with the program.
    let progressed = probe(5);
    assert!(progressed.exists && progressed.begun);
    assert_eq!(progressed.standing, None);
}

/// A journal directory that cannot be resolved says nothing of the journal, which may hold an
/// interrupted run: the job stays open, nothing is recorded as its end, and the attempt counts.
#[tokio::test(start_paused = true)]
async fn an_unusable_journal_directory_leaves_a_held_job_open_and_counts_the_attempt() {
    let rig = Rig::new();
    let read = reading_document();
    let spec = Spec::new(1, JobKind::Acquire, &[&read]);
    let envelope = spec.seal(&rig.signer);
    rig.ledger.record(&job_id(1), 1, &envelope).unwrap();
    let (mut worker, _stop) = rig.worker();
    worker.parts.journal_dir = Arc::new(|| Err(std::io::Error::other("scripted")));
    let held = HeldJob {
        job_id: job_id(1),
        generation: 1,
        envelope,
    };
    let ending = worker.resume(&held, &key_of(1, 1)).await;
    assert!(matches!(ending, Ending::Open), "{ending:?}");
    assert_eq!(rig.attempts.count(&job_id(1), 1, None), 1);
}

/// A journal that cannot be read for an I/O reason leaves the job open and counts the attempt, so
/// that a journal that never reads ends the job after five.
#[tokio::test(start_paused = true)]
async fn a_journal_that_never_reads_is_counted_and_ends_the_job_after_five_attempts() {
    let rig = Rig::new();
    let read = reading_document();
    let spec = Spec::new(1, JobKind::Acquire, &[&read]);
    let envelope = spec.seal(&rig.signer);
    rig.ledger.record(&job_id(1), 1, &envelope).unwrap();
    // A directory where the journal file belongs: opening it works and reading it fails.
    let journal = Held {
        signer: &rig.signer,
        ledger: &rig.ledger,
        outcomes: &rig.outcomes,
        attempts: &rig.attempts,
        decisions: &rig.decisions,
        journal: &rig.journal,
    };
    journal.run_started(1);
    for entry in std::fs::read_dir(&rig.journal).unwrap() {
        let path = entry.unwrap().path();
        if path
            .extension()
            .is_some_and(|extension| extension == "journal")
        {
            std::fs::remove_file(&path).unwrap();
            std::fs::create_dir(&path).unwrap();
        }
    }
    let (worker, _stop) = rig.worker();
    let held = HeldJob {
        job_id: job_id(1),
        generation: 1,
        envelope,
    };
    for _ in 0..5 {
        let ending = worker.resume(&held, &key_of(1, 1)).await;
        assert!(matches!(ending, Ending::Open), "{ending:?}");
    }
    assert_eq!(rig.attempts.count(&job_id(1), 1, None), 5);
    let ending = worker.resume(&held, &key_of(1, 1)).await;
    assert!(
        matches!(
            &ending,
            Ending::Ended {
                state: JobState::NeedsOnSiteRecovery { .. },
                ..
            }
        ),
        "{ending:?}"
    );
    assert!(rig.objects.fetches().is_empty());
}

// ---------------------------------------------------------------- the open endings

/// A job whose end is open is run again 60 seconds later, in the same process, and not before. A
/// transient failure before the run is counted at each dequeue.
#[tokio::test(start_paused = true)]
async fn an_open_ending_is_run_again_after_sixty_seconds_and_not_before() {
    let read = reading_document();
    let rig = Rig::holding_jobs(|held| {
        held.unconfirmed(1);
        vec![held.record(&Spec::new(1, JobKind::Acquire, &[&read]))]
    });
    rig.objects.always(Answer::Local);
    tokio::time::sleep(Duration::from_secs(55)).await;
    assert_eq!(rig.objects.fetches().len(), 1);
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(rig.objects.fetches().len(), 2);
    assert!(rig.events(1).await.is_empty());
    assert_eq!(rig.attempts.count(&job_id(1), 1, Some(0)), 2);
}

/// A queue-again that follows the one fetch round of an unavailable server reuses the attempt
/// record of its dequeue and appends no second `received`.
#[tokio::test(start_paused = true)]
async fn a_queue_again_after_an_unavailable_round_is_not_counted_again() {
    let read = reading_document();
    let rig = Rig::holding_jobs(|held| {
        held.unconfirmed(1);
        vec![held.record(&Spec::new(1, JobKind::Acquire, &[&read]))]
    });
    rig.objects.always(Answer::Retry);
    tokio::time::sleep(Duration::from_secs(130)).await;
    assert_eq!(rig.objects.fetches().len(), 3);
    assert_eq!(rig.attempts.count(&job_id(1), 1, Some(0)), 1);
}

/// A job that waits on an unavailable server goes on waiting at the attempt bound: the attempt
/// its fifth dequeue recorded is the one each queue-again continues, so the bound does not end it.
#[tokio::test(start_paused = true)]
async fn a_queue_again_at_the_attempt_bound_goes_on_waiting() {
    let read = reading_document();
    let rig = Rig::holding_jobs(|held| {
        held.unconfirmed(1);
        vec![held.record(&Spec::new(1, JobKind::Acquire, &[&read]))]
    });
    for _ in 0..4 {
        rig.attempts.record(&job_id(1), 1, Some(0)).unwrap();
    }
    rig.objects.always(Answer::Retry);
    tokio::time::sleep(Duration::from_secs(130)).await;
    assert_eq!(rig.objects.fetches().len(), 3);
    assert_eq!(rig.attempts.count(&job_id(1), 1, Some(0)), 5);
    assert!(rig.events(1).await.is_empty());
}

/// A job that has not begun gets `received` once in a process, however often it is dequeued; a
/// restart appends it again.
#[tokio::test(start_paused = true)]
async fn a_queue_again_appends_no_second_received_event() {
    let read = reading_document();
    let rig = Rig::new();
    rig.objects.has(&read);
    let envelope = Spec::new(1, JobKind::Acquire, &[&read]).seal(&rig.signer);
    rig.ledger.record(&job_id(1), 1, &envelope).unwrap();
    let held = HeldJob {
        job_id: job_id(1),
        generation: 1,
        envelope,
    };
    let (worker, _stop) = rig.worker();
    // `resume` alone: the endings are not reported, so only `received` reaches the outbox.
    for _ in 0..2 {
        worker.resume(&held, &key_of(1, 1)).await;
    }
    assert_eq!(rig.events(1).await, vec![state("received", None)]);
    assert_eq!(rig.attempts.count(&job_id(1), 1, None), 2);
}

/// A stop cancels the re-queue that is waiting: the timer ends, nothing is queued, and the job
/// stays open for the next start. Without the stop the same entry is queued after 60 seconds.
#[tokio::test(start_paused = true)]
async fn a_stop_cancels_a_pending_requeue() {
    let rig = Rig::new();
    let held = |job| HeldJob {
        job_id: job_id(job),
        generation: 1,
        envelope: vec![1],
    };
    let (worker, stop) = rig.worker();
    worker.requeue_later(held(1));
    tokio::time::sleep(Duration::from_secs(59)).await;
    assert!(worker.queue.lock().ready.is_empty());
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(worker.queue.lock().ready.len(), 1);
    worker.queue.lock().ready.clear();
    worker.requeue_later(held(2));
    stop.send_replace(true);
    tokio::time::sleep(Duration::from_secs(180)).await;
    assert!(worker.queue.lock().ready.is_empty());
}

/// A job the channel took, ended open, is queued again 60 seconds later as a held entry that its
/// next dequeue serves through the resume pass: it is fetched again and its attempt is recorded.
/// (The rig has no worker, so the open ending is handed to `settle`, which `serve` calls for it.)
#[tokio::test(start_paused = true)]
async fn a_channel_job_that_ends_open_is_run_again_as_a_held_entry() {
    let read = reading_document();
    let rig = Rig::new();
    rig.objects.has(&read);
    let spec = Spec::new(1, JobKind::Acquire, &[&read]);
    let verified =
        instruction::open(&spec.seal(&rig.signer), &rig.signer.public_key(), AGENT_ID).unwrap();
    rig.ledger
        .record(&job_id(1), 1, verified.envelope())
        .unwrap();
    let (worker, _stop) = rig.worker();
    worker
        .settle(&key_of(1, 1), Ending::Open, || held_of(&verified))
        .await;
    tokio::time::sleep(Duration::from_secs(61)).await;
    let entry = worker.queue.lock().ready.pop_front().expect("queued again");
    assert!(matches!(entry, Entry::Held(_)));
    worker.serve(entry, &key_of(1, 1)).await;
    assert_eq!(rig.objects.fetches(), vec![job_id(1)]);
    assert_eq!(rig.attempts.count(&job_id(1), 1, None), 1);
}

/// A job that no deadline judges gets one fetch round when the server does not answer: it ends
/// open and does not hold the queue, so a job taken after it is served at once, and the first is
/// run again after 60 seconds.
#[tokio::test(start_paused = true)]
async fn an_unavailable_server_ends_a_job_no_deadline_judges_open_after_one_round() {
    let read = reading_document();
    let rig = Rig::holding_jobs(|held| {
        held.unconfirmed(1);
        vec![held.record(&Spec::new(1, JobKind::Acquire, &[&read]))]
    });
    rig.objects.has(&read);
    rig.objects.then(Answer::Retry);
    rig.deliver(&Spec::new(2, JobKind::Acquire, &[&read])).await;
    assert_eq!(
        rig.ended(2).await,
        state("preconditionFailed", Some("linkNotOpened"))
    );
    assert_eq!(rig.objects.fetches(), vec![job_id(1), job_id(2)]);
    assert!(rig.events(1).await.is_empty());
    tokio::time::sleep(Duration::from_secs(61)).await;
    assert_eq!(rig.objects.fetches().len(), 3);
}

/// A generation the ledger superseded while the job waited is dropped at its re-queued dequeue:
/// nothing is fetched, and the attempt record kept for it is let go.
#[tokio::test(start_paused = true)]
async fn a_generation_superseded_while_waiting_is_dropped_at_its_requeued_dequeue() {
    let read = reading_document();
    let rig = Rig::new();
    rig.objects.always(Answer::Retry);
    let envelope = Spec::new(1, JobKind::Acquire, &[&read]).seal(&rig.signer);
    rig.ledger.record(&job_id(1), 1, &envelope).unwrap();
    Held {
        signer: &rig.signer,
        ledger: &rig.ledger,
        outcomes: &rig.outcomes,
        attempts: &rig.attempts,
        decisions: &rig.decisions,
        journal: &rig.journal,
    }
    .unconfirmed(1);
    let held = HeldJob {
        job_id: job_id(1),
        generation: 1,
        envelope,
    };
    let (worker, _stop) = rig.worker();
    worker.serve(Entry::Held(held.clone()), &key_of(1, 1)).await;
    // One round of an unavailable server: the attempt record is kept for the next dequeue.
    assert_eq!(rig.objects.fetches().len(), 1);
    assert_eq!(worker.reusable.lock().unwrap().len(), 1);
    let mut next = Spec::new(1, JobKind::Acquire, &[&read]);
    next.generation = 2;
    rig.ledger
        .record(&job_id(1), 2, &next.seal(&rig.signer))
        .unwrap();
    worker.serve(Entry::Held(held), &key_of(1, 1)).await;
    assert_eq!(rig.objects.fetches().len(), 1);
    assert!(worker.reusable.lock().unwrap().is_empty());
    assert_eq!(rig.attempts.count(&job_id(1), 1, Some(0)), 1);
    assert_eq!(rig.events(1).await, vec![]);
}

/// A job the channel took is recorded in the ledger with its envelope, which the re-queued entry
/// carries, so its next dequeue goes through the resume pass like a held job's.
#[tokio::test(start_paused = true)]
async fn a_job_the_channel_took_comes_back_as_a_held_job_that_passes_the_resume_pass() {
    let read = reading_document();
    let rig = Rig::new();
    rig.objects.has(&read);
    let spec = Spec::new(1, JobKind::Acquire, &[&read]);
    let verified =
        instruction::open(&spec.seal(&rig.signer), &rig.signer.public_key(), AGENT_ID).unwrap();
    rig.ledger
        .record(&job_id(1), 1, verified.envelope())
        .unwrap();
    let held = held_of(&verified);
    let (worker, _stop) = rig.worker();
    let ending = worker.resume(&held, &key_of(1, 1)).await;
    // It verified again and reached the checks of the intake: the worker does not launch.
    assert!(
        matches!(
            &ending,
            Ending::Ended {
                state: JobState::PreconditionFailed {
                    code: FailureCode::LinkNotOpened,
                    ..
                },
                ..
            }
        ),
        "{ending:?}"
    );
    assert_eq!(rig.attempts.count(&job_id(1), 1, None), 1);
}

/// The wait for the locks of a job no deadline judges is bounded: it ends open before the locks,
/// so the queue-again in the same process reuses the attempt record and writes no new one.
#[tokio::test(flavor = "multi_thread")]
async fn the_wait_for_the_locks_of_a_job_no_deadline_judges_is_bounded_and_not_counted_again() {
    let read = reading_document();
    let mut held_job = None;
    let rig = Rig::holding(
        Arc::new(RealClock {
            start: std::time::Instant::now(),
        }),
        |held| {
            held.unconfirmed(1);
            held_job = Some(held.record(&Spec::new(1, JobKind::Acquire, &[&read])));
            Vec::new()
        },
    );
    rig.objects.has(&read);
    let held_job = held_job.unwrap();
    let locks = hold_vci(&rig);
    let (mut worker, _stop) = rig.worker();
    worker.lock_wait = Duration::from_secs(1);
    let started = std::time::Instant::now();
    for _ in 0..2 {
        worker
            .serve(Entry::Held(held_job.clone()), &key_of(1, 1))
            .await;
        // The first dequeue wrote the record; the second reused it.
        assert_eq!(rig.attempts.count(&job_id(1), 1, Some(0)), 1);
    }
    assert!(started.elapsed() < Duration::from_secs(30));
    assert_eq!(rig.vcis.found.load(Ordering::SeqCst), 2);
    assert!(rig.events(1).await.is_empty());
    drop(locks);
}

mod actuator_test;
mod cancel;
mod listener;
mod on_site;

/// A run that is giving back what it holds is not dropped at the stop's bound, only once its
/// cleanup's own deadline and the bound after it have passed.
#[tokio::test(start_paused = true)]
async fn a_stop_waits_for_a_cleanup_to_its_deadline() {
    let rig = Rig::new();
    let (worker, stop) = rig.worker();
    let key = JobKey {
        job_id: JobId(job_id(1)),
        generation: 1,
    };
    stop.send_replace(true);
    worker.cleanup.begin(RUN_STOP_BOUND * 3);
    let (watched, ..) = watch_of(&worker, &key, 600);
    let run = async {
        tokio::time::sleep(RUN_STOP_BOUND * 2).await;
        Ok(ShellRun {
            result: Ok(()),
            comm_log: CommLogStatus::None,
            worker_end: WorkerEnd::Exited,
        })
    };
    let ending = supervise_unit(&worker, &key, watched, run).await;
    assert!(matches!(ending, Ending::Ended { .. }), "{ending:?}");

    let begun = Instant::now();
    let (watched, ..) = watch_of(&worker, &key, 600);
    let ending = supervise_unit(&worker, &key, watched, std::future::pending()).await;
    assert!(matches!(ending, Ending::Open));
    // The first cleanup's deadline is one bound past the first run's end.
    assert!(begun.elapsed() <= RUN_STOP_BOUND * 3 + Duration::from_secs(1));
    assert!(begun.elapsed() >= RUN_STOP_BOUND * 2);
}
