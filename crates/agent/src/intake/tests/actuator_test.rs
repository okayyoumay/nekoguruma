//! The job's kind against its program's actuator-test mark, and an actuator test interrupted
//! after it began (ADR-576).

use super::cancel::intake_over;
use super::on_site::{actuator_test, recorded};
use super::*;
use crate::host::HostError;
use crate::job_report::JournalVerdict;

impl Rig {
    /// The `detail` of the job's last event.
    async fn last_detail(&self, job: u32) -> String {
        let wanted = job_id(job);
        self.outbox
            .texts_for_test()
            .await
            .iter()
            .map(|text| serde_json::from_str::<serde_json::Value>(text).unwrap())
            .rfind(|event| event["jobId"] == wanted.as_str())
            .and_then(|event| event["detail"].as_str().map(str::to_owned))
            .unwrap_or_default()
    }

    /// Nothing was fetched, and no VCI was looked up or locked: nothing can have been sent.
    fn assert_nothing_started(&self) {
        assert!(self.objects.fetches().is_empty());
        assert_eq!(self.vci_lookups(), 0);
        assert!(!self.locks_taken());
    }
}

/// A mismatch of kind and mark is refused before the VCI is looked up, and an actuator test
/// whose program has no mark does not even wait for its approval.
#[tokio::test(start_paused = true)]
async fn a_job_whose_kind_and_mark_disagree_is_refused_before_any_link() {
    let marked = actuator_document();
    let unmarked = reading_document();
    for (kind, document) in [
        (JobKind::ActuatorTest, &unmarked),
        (JobKind::Acquire, &marked),
        (JobKind::MonitorSession, &marked),
        (JobKind::RunSequence, &marked),
        (JobKind::WriteSettings, &marked),
        (JobKind::Reprogram, &marked),
    ] {
        let rig = Rig::new();
        rig.objects.has(document);
        let mut spec = Spec::new(1, kind, &[document]);
        // Also a job that would be held for approval is refused first.
        spec.level = ConfirmationLevel::OnSiteApproval;
        rig.deliver(&spec).await;
        assert_eq!(
            rig.ended(1).await,
            state("failed", Some("instructionRejected")),
            "{kind:?}"
        );
        assert_eq!(rig.intake.approvals.waiting_generation(&job_id(1)), None);
        assert_eq!(rig.vci_lookups(), 0, "{kind:?}");
        assert!(!rig.locks_taken(), "{kind:?}");
    }
}

/// What an interrupted run can leave in its journal.
#[derive(Debug, Clone, Copy)]
enum Left {
    /// A run that started and did nothing more.
    Started,
    /// A completed step.
    Step,
    /// A request that may have reached the ECU.
    Request,
}

impl Left {
    fn write(self, held: &Held<'_>, job: u32) {
        match self {
            Left::Started => held.run_started(job),
            Left::Step => held.progressed(job),
            Left::Request => held.unconfirmed(job),
        }
    }
}

#[tokio::test(start_paused = true)]
async fn an_interrupted_actuator_test_ends_on_site_and_nothing_is_started() {
    for left in [Left::Started, Left::Step, Left::Request] {
        let rig = Rig::holding_jobs(|held| {
            left.write(held, 1);
            held.decisions.decided(recorded(1, true)).unwrap();
            held.decisions.reported(&job_id(1), 1).unwrap();
            vec![held.record(&actuator_test(1))]
        });
        rig.objects.has(&actuator_document());
        assert_eq!(rig.ended(1).await, state("needsOnSiteRecovery", None));
        assert!(
            rig.last_detail(1)
                .await
                .contains("outputs may still be under tester control")
        );
        assert_eq!(rig.events(1).await.len(), 1, "{left:?}");
        rig.assert_nothing_started();
    }
}

/// The interrupted job of another kind goes on to its run, so the rule above is the kind's.
#[tokio::test(start_paused = true)]
async fn an_interrupted_acquisition_is_still_resumed() {
    for left in [Left::Started, Left::Step] {
        let rig = Rig::holding_jobs(|held| {
            left.write(held, 1);
            vec![held.record(&Spec::new(1, JobKind::Acquire, &[&reading_document()]))]
        });
        rig.objects.has(&reading_document());
        for _ in 0..200 {
            if rig.vci_lookups() > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(rig.vci_lookups(), 1, "{left:?}");
    }
}

/// A journal that holds the procedure's own verdict says the run ended: that verdict is
/// reported.
#[tokio::test(start_paused = true)]
async fn an_actuator_test_whose_journal_holds_a_verdict_reports_it() {
    let rig = Rig::holding_jobs(|held| {
        held.journal(1, |journal| {
            journal.commit_run_start(at(0, 0), b"state").unwrap();
            journal
                .commit_procedure_failed(at(1, 1), "E01", "the procedure said so")
                .unwrap();
        });
        held.decisions.decided(recorded(1, true)).unwrap();
        held.decisions.reported(&job_id(1), 1).unwrap();
        vec![held.record(&actuator_test(1))]
    });
    assert_eq!(rig.ended(1).await, state("failed", Some("procedure")));
    rig.assert_nothing_started();
}

/// An operator's cancel does not make an interrupted actuator test `cancelled`, which would say
/// nothing of the outputs.
#[tokio::test(start_paused = true)]
async fn a_cancel_does_not_hide_an_interrupted_actuator_test() {
    let rig = Rig::holding_jobs(|held| {
        held.run_started(2);
        vec![
            held.record(&Spec::new(1, JobKind::Acquire, &[&reading_document()])),
            held.record(&actuator_test(2)),
        ]
    });
    rig.objects.has(&reading_document());
    rig.objects.then(Answer::Held);
    while rig.objects.fetches().is_empty() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    rig.intake.cancel(&job_id(2));
    rig.objects.release();
    assert_eq!(rig.ended(2).await, state("needsOnSiteRecovery", None));
}

/// How the job of the kind `actuator` ends whose run began and then ended as `result`, with the
/// journal standing `standing` afterwards; `cancel` has the operator cancel it first.
async fn live_end(
    actuator: bool,
    result: Option<JobError>,
    standing: JournalStanding,
    cancel: bool,
) -> (String, Option<String>, String) {
    let rig = Rig::new();
    let (worker, _stop) = rig.worker();
    let key = key_of(1, 1);
    let (mut watched, _lock, job_cancel, first_step) = watch_of(&worker, &key, 600);
    watched.actuator_test = actuator;
    let intake = intake_over(&rig, &worker);
    // The cancel is taken only of a job the agent holds.
    rig.ledger.record(&job_id(1), 1, b"envelope").unwrap();
    let run = async move {
        assert_eq!(first_step(), Begin::Go);
        if cancel {
            intake.cancel(&job_id(1));
            while !job_cancel.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        // No result is a run task that panics.
        let error = result.expect("the run task panics");
        Ok(ShellRun::<()> {
            result: Err(error),
            comm_log: CommLogStatus::None,
            worker_end: WorkerEnd::Exited,
        })
    };
    let ending = worker
        .supervise(
            &key,
            run,
            watched,
            &RunMode::first(0),
            move || standing,
            |(): &()| Ok(String::new()),
        )
        .await;
    worker.finish(&key, ending).await;
    let (state, code) = rig.events(1).await.pop().expect("the job ended");
    (state, code, rig.last_detail(1).await)
}

fn host_error() -> JobError {
    JobError::Host {
        pc: 0,
        source: HostError::EventStreamEnded,
    }
}

/// A begun actuator test whose run fails for another reason than its own verdict ends as a
/// restart would end it; a job of another kind keeps the failure.
#[tokio::test(start_paused = true)]
async fn a_live_actuator_test_that_is_interrupted_ends_on_site() {
    let link_error = JobError::Link(HostError::EventStreamEnded);
    for error in [Some(host_error()), Some(link_error), None] {
        let (state, code, detail) = live_end(true, error, JournalStanding::Clean, false).await;
        assert_eq!((state.as_str(), code), ("needsOnSiteRecovery", None));
        assert!(
            detail.contains("outputs may still be under tester control"),
            "{detail}"
        );
    }
    let (state, code, _) = live_end(false, Some(host_error()), JournalStanding::Clean, false).await;
    assert_eq!(
        (state.as_str(), code.as_deref()),
        ("failed", Some("exchangeFailed"))
    );
}

/// The procedure's own failure, and an operator's cancel taken at an interruptible point, keep
/// their ends.
#[tokio::test(start_paused = true)]
async fn a_live_actuator_test_keeps_its_own_verdict_and_a_cancel() {
    let failure = JobError::ProcedureFailed {
        pc: 0,
        code: "E01".to_owned(),
        detail: "the procedure said so".to_owned(),
    };
    let journaled = JournalStanding::Decided(JournalVerdict::Failed {
        code: "E01".to_owned(),
        detail: "the procedure said so".to_owned(),
    });
    let (state, code, _) = live_end(true, Some(failure), journaled, false).await;
    assert_eq!(
        (state.as_str(), code.as_deref()),
        ("failed", Some("procedure"))
    );
    let (state, ..) = live_end(
        true,
        Some(JobError::Cancelled),
        JournalStanding::Clean,
        true,
    )
    .await;
    assert_eq!(state, "cancelled");
}

/// A run the channel started that ends open is queued again, and that dequeue ends it on site
/// with nothing sent. (The rig has no worker, so the run is a fake one under `supervise`.)
#[tokio::test(start_paused = true)]
async fn an_actuator_test_left_open_ends_on_site_when_it_is_queued_again() {
    let rig = Rig::new();
    rig.objects.has(&actuator_document());
    let spec = actuator_test(1);
    let verified =
        instruction::open(&spec.seal(&rig.signer), &rig.signer.public_key(), AGENT_ID).unwrap();
    rig.ledger
        .record(&job_id(1), 1, verified.envelope())
        .unwrap();
    let (worker, _stop) = rig.worker();
    let key = key_of(1, 1);
    let (mut watched, _lock, _job, first_step) = watch_of(&worker, &key, 600);
    watched.actuator_test = true;
    // What the run had journaled when its failure left the job open.
    let state = diag_ir::Vm::new(&program(vec![Op::PushI64(1)])).state;
    let state = postcard::to_allocvec(&state).unwrap();
    let mut journal = Journal::create(
        &rig.journal,
        &key,
        None,
        None,
        None,
        &JobContent::Document([7; 32]),
    )
    .unwrap();
    journal.commit_run_start(at(0, 0), &state).unwrap();
    drop(journal);
    let ending = worker
        .supervise(
            &key,
            async move {
                assert_eq!(first_step(), Begin::Go);
                Ok(ShellRun::<()> {
                    result: Err(host_error()),
                    comm_log: CommLogStatus::None,
                    worker_end: WorkerEnd::Exited,
                })
            },
            watched,
            &RunMode::first(0),
            || JournalStanding::Resumable {
                reached_flash_plan: false,
            },
            |(): &()| Ok(String::new()),
        )
        .await;
    assert!(matches!(ending, Ending::Open), "{ending:?}");
    worker.settle(&key, ending, || held_of(&verified)).await;
    tokio::time::sleep(Duration::from_secs(61)).await;
    let entry = worker.queue.lock().ready.pop_front().expect("queued again");
    worker.serve(entry, &key).await;
    assert_eq!(
        rig.events(1).await,
        vec![
            super::state("running", None),
            super::state("needsOnSiteRecovery", None)
        ]
    );
    assert!(rig.last_detail(1).await.contains("tester control"));
    rig.assert_nothing_started();
}
