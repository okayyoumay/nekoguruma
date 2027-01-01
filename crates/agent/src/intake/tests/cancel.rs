//! The operator's cancel (ADR-568): how a job ends from each place the agent holds it.

use diag_ir::{
    FlashRecovery, Idempotency, Interruptible, RecoveryBoundaries, RecoveryRequired,
    RecoveryTiming, Section, Vm,
};

use super::on_site::{Token, actuator_test, assert_not_waiting, ran};
use super::*;
use crate::intake::resume::read_probe;
use crate::outbox::Step;

/// The intake's front over a worker the test drives itself.
pub(super) fn intake_over(
    rig: &Rig,
    worker: &Worker<crate::vci_shell::LaunchedWorkers>,
) -> JobIntake {
    JobIntake {
        queue: Arc::clone(&worker.queue),
        approvals: Arc::clone(&worker.approvals),
        ledger: rig.ledger.clone(),
        outcomes: rig.outcomes.clone(),
    }
}

/// Records job 1 in the ledger, so that the agent holds it, and returns its key.
fn held_job_one(rig: &Rig) -> JobKey {
    rig.ledger.record(&job_id(1), 1, b"envelope").unwrap();
    key_of(1, 1)
}

/// A run that has begun, goes on for `held` after its cancel is set (as through a section that
/// holds it) and then ends cancelled.
async fn cancellable_run(
    first_step: FirstStep,
    job_cancel: Arc<AtomicBool>,
    held: Duration,
) -> Result<ShellRun<()>, VciShellError> {
    assert_eq!(first_step(), Begin::Go);
    while !job_cancel.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(held).await;
    Ok(ShellRun {
        result: Err(JobError::Cancelled),
        comm_log: CommLogStatus::None,
        worker_end: WorkerEnd::Exited,
    })
}

/// How a run of job 1 ends that is cancelled a second after it began, with the journal standing
/// `standing` afterwards, and what was reported.
async fn cancelled_run(
    standing: JournalStanding,
    held: Duration,
) -> (Vec<(String, Option<String>)>, Duration) {
    let rig = Rig::new();
    let (worker, _stop) = rig.worker();
    let intake = intake_over(&rig, &worker);
    let key = held_job_one(&rig);
    let (watched, _lock, job_cancel, first_step) = watch_of(&worker, &key, 600);
    let begun = Instant::now();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        intake.cancel(&job_id(1));
    });
    let mode = RunMode::first(0);
    let supervised = worker.supervise(
        &key,
        cancellable_run(first_step, job_cancel, held),
        watched,
        &mode,
        move || standing,
        |(): &()| Ok(String::new()),
    );
    // A cancel that never reaches the run fails the test rather than hanging it.
    let ending = tokio::time::timeout(held + Duration::from_secs(60), supervised)
        .await
        .expect("the cancel reaches the run");
    let took = begun.elapsed();
    worker.finish(&key, ending).await;
    (rig.events(1).await, took)
}

/// A running job's cancel reaches its run, and the job is reported `cancelled` when the run ends,
/// however long the run holds it: the bound of a stop does not apply.
#[tokio::test(start_paused = true)]
async fn a_cancelled_run_is_waited_for_and_reported_cancelled() {
    let held = RUN_STOP_BOUND * 10;
    let (events, took) = cancelled_run(JournalStanding::Clean, held).await;
    assert_eq!(
        events,
        vec![state("running", None), state("cancelled", None)]
    );
    assert!(took >= held, "the run was not cut short: {took:?}");
}

/// A run that the cancel stopped at an interruptible point ends `cancelled`, or asks for someone
/// at the vehicle when its journal had reached a flash plan, also where a resume could only have
/// refused to go on from that journal (ADR-569). Any other refusal of the journal keeps its own
/// ending, and so does a run that had not begun.
#[tokio::test(start_paused = true)]
async fn a_cancelled_live_run_does_not_end_on_site_only_for_what_a_resume_could_not_do() {
    use crate::journal::StepRef;
    use crate::restart::NotResumableCause;

    let unconfirmed = || OnSiteReason::UnconfirmedRequest {
        at: StepRef { pc: 1, steps: 1 },
    };
    let not_resumable = || OnSiteReason::NotResumable {
        cause: NotResumableCause::NoIdentity,
    };
    let cases = [
        (unconfirmed(), false, "cancelled"),
        (not_resumable(), false, "cancelled"),
        (unconfirmed(), true, "needsOnSiteRecovery"),
        (not_resumable(), true, "needsOnSiteRecovery"),
        (OnSiteReason::MissingJournal, false, "needsOnSiteRecovery"),
    ];
    for (reason, flash_unfinished, expected) in cases {
        let standing = JournalStanding::OnSite {
            reason: reason.clone(),
            flash_unfinished,
        };
        let (events, _) = cancelled_run(standing, Duration::ZERO).await;
        assert_eq!(
            events,
            vec![state("running", None), state(expected, None)],
            "{reason:?}, reached {flash_unfinished}"
        );
    }

    // A resume that the cancel ends before its first step ran nothing, so the journal's ending
    // stands.
    let rig = Rig::new();
    let (worker, _stop) = rig.worker();
    let key = held_job_one(&rig);
    intake_over(&rig, &worker).cancel(&job_id(1));
    let (watched, ..) = watch_of(&worker, &key, 600);
    let standing = JournalStanding::OnSite {
        reason: unconfirmed(),
        flash_unfinished: false,
    };
    let after = standing.clone();
    let ending = worker
        .supervise(
            &key,
            async {
                Ok(ShellRun::<()> {
                    result: Err(JobError::Cancelled),
                    comm_log: CommLogStatus::None,
                    worker_end: WorkerEnd::Exited,
                })
            },
            watched,
            &begun(standing),
            move || after,
            |(): &()| Ok(String::new()),
        )
        .await;
    worker.finish(&key, ending).await;
    assert_eq!(
        rig.events(1).await,
        vec![state("needsOnSiteRecovery", None)]
    );
}

/// Which journal a run of a program with a flash plan left behind.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Left {
    /// A transfer had started: a restart would redo it.
    InThePlan,
    /// A checkpoint past the plan, which the run never entered.
    PastThePlan,
    /// The transfer and its post-transfer steps journaled complete.
    Rewritten,
}

/// A program with one flash plan over instructions 2 to 8, and two instructions after it.
fn flashing_program() -> diag_ir::Program {
    let mut code = vec![Op::Pop; 10];
    code[3] = Op::RoutineControl { routine: 1, sub: 1 };
    code[4] = Op::ServiceRequest { service: 0x34 };
    code[5] = Op::FlashTransfer { block: 1 };
    code[6] = Op::ServiceRequest { service: 0x37 };
    code[7] = Op::RoutineControl { routine: 2, sub: 1 };
    let mut program = program(code);
    let source = diag_ir::Source::EcuService {
        target: 0,
        service_id: 1,
        field_id: 1,
    };
    program.identity.hardware_part_number = Some(source);
    program.identity.software_version = Some(source);
    program.identity.vin = Some(source);
    program.flash = vec![FlashRecovery {
        target: 0,
        flash_session: 1,
        stage: 7,
        max_resumes: 3,
        recovery_required: RecoveryRequired::Never,
        boundaries: RecoveryBoundaries {
            entry_pc: 2,
            erase_pc: 3,
            transfer_exit_pc: 6,
            post_transfer_end_pc: 8,
        },
        timing: RecoveryTiming {
            session_timeout_millis: 5000,
            teardown_margin_millis: 0,
            ecu_startup_millis: 0,
            confirmation_window_millis: 0,
        },
        version_read_retries: 0,
        no_application: None,
    }];
    program
}

/// The journal of job 1 that leaves a run of [`flashing_program`] resumable.
fn flashing_journal(dir: &std::path::Path, left: Left) {
    let program = flashing_program();
    let state_at = |pc: u32, steps: u64| {
        let mut state = Vm::new(&program).state;
        state.pc = pc;
        state.steps = steps;
        postcard::to_allocvec(&state).unwrap()
    };
    let vin = Vin::new("WDB12345678901234".to_owned());
    let mut journal = Journal::create(
        dir,
        &key_of(1, 1),
        Some(&vin),
        None,
        None,
        &JobContent::Document([7; 32]),
    )
    .unwrap();
    match left {
        Left::InThePlan => {
            journal
                .commit_step(at(1, 1), Some(&state_at(2, 2)))
                .unwrap();
            journal.commit_step(at(2, 2), None).unwrap();
            journal.commit_transfer_start(StageId(7), at(3, 3)).unwrap();
        }
        Left::Rewritten => {
            journal
                .commit_step(at(1, 1), Some(&state_at(2, 2)))
                .unwrap();
            journal.commit_step(at(2, 2), None).unwrap();
            journal.commit_transfer_start(StageId(7), at(3, 3)).unwrap();
            journal.commit_transfer_exit_intent(at(6, 6)).unwrap();
            journal.commit_step(at(6, 6), None).unwrap();
            journal
                .commit_step(at(7, 7), Some(&state_at(8, 8)))
                .unwrap();
            journal.commit_post_transfer_complete().unwrap();
        }
        Left::PastThePlan => {
            journal.commit_run_start(at(0, 0), &state_at(0, 0)).unwrap();
            journal.commit_request(at(0, 0)).unwrap();
            journal
                .commit_checkpoint(at(1, 1), &state_at(8, 5))
                .unwrap();
        }
    }
}

/// The standing of that journal as a run's end reads it.
fn flashing_standing(dir: &std::path::Path) -> JournalStanding {
    JournalStanding::read(dir, &key_of(1, 1), &flashing_program(), false)
}

/// Checks that job 1, cancelled with its journal `left`, ended as that calls for, and for the
/// reason that does: an ending by the journal's own standing would read the same but for its
/// detail.
async fn assert_ends_by(rig: &Rig, left: Left) {
    let (name, detail) = match left {
        Left::InThePlan => (
            "needsOnSiteRecovery",
            Some("cancelled after the run reached a flash plan"),
        ),
        Left::PastThePlan | Left::Rewritten => ("cancelled", None),
    };
    assert_eq!(rig.events(1).await, vec![state(name, None)], "{left:?}");
    let texts = rig.outbox.texts_for_test().await;
    let event: serde_json::Value = serde_json::from_str(texts.last().unwrap()).unwrap();
    assert_eq!(event["detail"].as_str(), detail, "{left:?}");
}

/// The way to run a begun job whose journal stands as `standing`.
fn begun(standing: JournalStanding) -> RunMode {
    RunMode {
        resume: true,
        begun: true,
        standing: Some(standing),
        in_section: Some(false),
        deadline: None,
        attempt: None,
    }
}

/// A cancelled job is not resumed. A run that a resume could go on from ends `cancelled`, or asks
/// for someone at the vehicle when its journal had reached a flash plan. That the program has a
/// plan is not enough.
#[tokio::test(start_paused = true)]
async fn a_cancelled_run_a_resume_could_go_on_from_ends_by_whether_it_reached_a_plan() {
    for left in [Left::InThePlan, Left::PastThePlan, Left::Rewritten] {
        let rig = Rig::new();
        let (worker, _stop) = rig.worker();
        let key = held_job_one(&rig);
        flashing_journal(&rig.journal, left);
        intake_over(&rig, &worker).cancel(&job_id(1));
        let (watched, ..) = watch_of(&worker, &key, 600);
        let run = async {
            Ok(ShellRun {
                result: Err(JobError::Cancelled),
                comm_log: CommLogStatus::None,
                worker_end: WorkerEnd::Exited,
            })
        };
        let dir = rig.journal.clone();
        // The run ends before its first step, which a cancel does not leave open.
        let ending = worker
            .supervise(
                &key,
                run,
                watched,
                &begun(flashing_standing(&rig.journal)),
                move || flashing_standing(&dir),
                |(): &()| Ok(String::new()),
            )
            .await;
        worker.finish(&key, ending).await;
        assert_ends_by(&rig, left).await;
    }
}

/// The same when the wait for the locks is what the cancel ends.
#[tokio::test(start_paused = true)]
async fn a_cancelled_wait_for_the_locks_of_a_resumable_job_ends_by_whether_it_reached_a_plan() {
    for left in [Left::InThePlan, Left::PastThePlan, Left::Rewritten] {
        let rig = Rig::new();
        let (worker, _stop) = rig.worker();
        let key = held_job_one(&rig);
        flashing_journal(&rig.journal, left);
        intake_over(&rig, &worker).cancel(&job_id(1));
        let (watched, ..) = watch_of(&worker, &key, 600);
        let ending = worker
            .supervise(
                &key,
                async { Err::<ShellRun<()>, _>(VciShellError::Cancelled) },
                watched,
                &begun(flashing_standing(&rig.journal)),
                || JournalStanding::Clean,
                |(): &()| Ok(String::new()),
            )
            .await;
        worker.finish(&key, ending).await;
        assert_ends_by(&rig, left).await;
    }
}

/// A held job that only its program can read is prepared, then ends the same way before its VCI
/// is looked for. The program writes, which only a debug build takes.
#[cfg(debug_assertions)]
#[tokio::test(start_paused = true)]
async fn a_held_flashing_job_that_is_cancelled_ends_by_whether_it_reached_a_plan() {
    use crate::document::tests::{document_with_session, read_service};
    use diag_ir::declaration::DataKind;

    // The service every identity source of the program names.
    let identity = read_service(1, "readVin", [0xF1, 0x90], DataKind::Ascii, 17);
    let document = document_with_session(
        vec![identity],
        Some(postcard::to_allocvec(&flashing_program()).unwrap()),
        true,
    );
    for left in [Left::InThePlan, Left::PastThePlan, Left::Rewritten] {
        let rig = Rig::holding_jobs(|held| {
            flashing_journal(held.journal, left);
            vec![held.record(&Spec::new(1, JobKind::Reprogram, &[&document]))]
        });
        rig.objects.has(&document);
        rig.intake.cancel(&job_id(1));
        rig.ended(1).await;
        assert_ends_by(&rig, left).await;
        assert_eq!(rig.objects.fetches(), vec![job_id(1)]);
        assert_eq!(rig.vci_lookups(), 0);
    }
}

/// A journal that holds its own end keeps it beside a cancel: one the agent reads without the
/// program, and one only the program reads.
#[tokio::test(start_paused = true)]
async fn a_cancel_leaves_a_journals_own_end() {
    let read = reading_document();
    let rig = Rig::holding_jobs(|held| {
        held.journal(1, |journal| {
            journal
                .commit_procedure_failed(at(1, 1), "no", "it failed")
                .unwrap();
        });
        held.unconfirmed(2);
        (1..=2)
            .map(|job| held.record(&Spec::new(job, JobKind::Acquire, &[&read])))
            .collect()
    });
    rig.objects.has(&read);
    rig.intake.cancel(&job_id(1));
    rig.intake.cancel(&job_id(2));
    assert_eq!(rig.ended(1).await, state("failed", Some("procedure")));
    assert_eq!(rig.ended(2).await, state("needsOnSiteRecovery", None));
    assert_eq!(rig.vci_lookups(), 0);

    // The same where the cancel ends the wait for the locks.
    let rig = Rig::new();
    let (worker, _stop) = rig.worker();
    let key = held_job_one(&rig);
    intake_over(&rig, &worker).cancel(&job_id(1));
    let (watched, ..) = watch_of(&worker, &key, 600);
    let standing = JournalStanding::OnSite {
        reason: OnSiteReason::MissingJournal,
        flash_unfinished: false,
    };
    let ending = worker
        .supervise(
            &key,
            async { Err::<ShellRun<()>, _>(VciShellError::Cancelled) },
            watched,
            &begun(standing),
            || JournalStanding::Clean,
            |(): &()| Ok(String::new()),
        )
        .await;
    worker.finish(&key, ending).await;
    assert_eq!(
        rig.events(1).await,
        vec![state("needsOnSiteRecovery", None)]
    );
}

/// A cancel that comes after the locks and before the first step: the job does not begin and ends
/// `cancelled`, also past its start deadline, with no `running`.
#[tokio::test(start_paused = true)]
async fn a_cancel_before_the_first_step_ends_the_job_without_running() {
    for deadline_in in [600, 0] {
        let rig = Rig::new();
        let (worker, _stop) = rig.worker();
        let intake = intake_over(&rig, &worker);
        let key = held_job_one(&rig);
        let (watched, _lock, _job, first_step) = watch_of(&worker, &key, deadline_in);
        let run = async move {
            intake.cancel(&job_id(1));
            let begin = first_step();
            assert_eq!(begin, Begin::Cancelled);
            Ok(ShellRun {
                result: begin.refusal().map_or(Ok(()), Err),
                comm_log: CommLogStatus::None,
                worker_end: WorkerEnd::Exited,
            })
        };
        let ending = supervise_unit(&worker, &key, watched, run).await;
        worker.finish(&key, ending).await;
        assert_eq!(
            rig.events(1).await,
            vec![state("cancelled", None)],
            "deadline in {deadline_in}"
        );
    }
}

/// A resumed run that the cancel ends before its first step is not left open as one that failed
/// there is.
#[tokio::test(start_paused = true)]
async fn a_resumed_run_cancelled_before_its_first_step_ends() {
    let rig = Rig::new();
    let (worker, _stop) = rig.worker();
    let key = held_job_one(&rig);
    intake_over(&rig, &worker).cancel(&job_id(1));
    let (watched, ..) = watch_of(&worker, &key, 600);
    let resumable = JournalStanding::Resumable {
        flash_unfinished: false,
    };
    let after = resumable.clone();
    let ending = worker
        .supervise(
            &key,
            async {
                Ok(ShellRun::<()> {
                    result: Err(JobError::Cancelled),
                    comm_log: CommLogStatus::None,
                    worker_end: WorkerEnd::Exited,
                })
            },
            watched,
            &begun(resumable),
            move || after,
            |(): &()| Ok(String::new()),
        )
        .await;
    worker.finish(&key, ending).await;
    assert_eq!(rig.events(1).await, vec![state("cancelled", None)]);
}

/// A job put in the waiting set after its cancel was taken is served and ended all the same.
#[tokio::test(start_paused = true)]
async fn a_job_parked_after_its_cancel_is_woken() {
    let rig = Rig::new();
    let (worker, _stop) = rig.worker();
    let key = held_job_one(&rig);
    intake_over(&rig, &worker).cancel(&job_id(1));
    let held = HeldJob {
        job_id: job_id(1),
        generation: 1,
        envelope: vec![1],
    };
    let deadline = rig.clock.now_unix() + 600;
    assert!(worker.approvals.park(held, deadline));
    let next = tokio::time::timeout(Duration::from_secs(5), worker.next_job())
        .await
        .expect("the parked job is queued");
    assert_eq!(next.key(), key);
}

/// A cancel that comes while a decision is being written leaves no decision to give, also when the
/// write fails and the job is given back to the waiting set.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_during_a_decisions_failing_write_refuses_the_next_decision() {
    let rig = Rig::new_real_clock();
    let (worker, _stop) = rig.worker();
    let intake = intake_over(&rig, &worker);
    held_job_one(&rig);
    let held = HeldJob {
        job_id: job_id(1),
        generation: 1,
        envelope: vec![1],
    };
    assert!(worker.approvals.park(held, rig.clock.now_unix() + 600));
    let token = Token::of(1).seal(&rig.signer);
    let id = JobId(job_id(1));

    // A thread of its own holds what the write looks at, so the write waits until it lets go.
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let fails = Arc::clone(&rig.decisions_fail);
    let holder = std::thread::spawn(move || {
        let mut fails = fails.lock().unwrap();
        *fails = Some(Step::BeforeWrite);
        held_tx.send(()).unwrap();
        release_rx.recv().unwrap();
    });
    held_rx.recv().unwrap();
    let cancel_meanwhile = async {
        while !worker.approvals.being_decided(&job_id(1)) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        intake.cancel(&job_id(1));
        release_tx.send(()).unwrap();
    };
    let (first, ()) = tokio::join!(intake.decide(&id, &token), cancel_meanwhile);
    holder.join().unwrap();
    assert!(
        matches!(first, Err(DecideError::Unavailable(_))),
        "{first:?}"
    );

    *rig.decisions_fail.lock().unwrap() = None;
    // No serving task runs here: the job is still in the waiting set for the decision to find.
    assert_eq!(worker.approvals.waiting_generation(&job_id(1)), Some(1));
    assert_not_waiting(&intake.decide(&id, &token).await);
    assert!(rig.decisions.owed().is_empty());
}

/// The cancel of a job that ended is let go, and does not touch a later generation of the job.
#[tokio::test(start_paused = true)]
async fn a_cancel_is_let_go_when_its_job_ends() {
    let rig = Rig::new();
    rig.objects.then(Answer::Held);
    let mut spec = Spec::new(1, JobKind::Acquire, &[&reading_document()]);
    rig.deliver_recorded(&spec).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    rig.intake.cancel(&job_id(1));
    assert_eq!(rig.intake.queue.noted_cancels(), 1);
    assert_eq!(rig.ended(1).await, state("cancelled", None));
    assert_eq!(rig.intake.queue.noted_cancels(), 0);
    spec.generation = 2;
    rig.deliver_recorded(&spec).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(rig.events(1).await.last(), Some(&ran()));
}

/// A later generation of a job lets the earlier one's cancel go.
#[tokio::test(start_paused = true)]
async fn a_later_generation_lets_an_earlier_cancel_go() {
    let rig = Rig::new();
    let (worker, _stop) = rig.worker();
    let intake = intake_over(&rig, &worker);
    held_job_one(&rig);
    intake.cancel(&job_id(1));
    let mut spec = Spec::new(1, JobKind::Acquire, &[&reading_document()]);
    spec.generation = 2;
    intake.take(spec.sign()).await.unwrap();
    assert_eq!(worker.queue.noted_cancels(), 0);
}

/// A cancelled job at the bound on attempts ends `cancelled`, not by the bound.
#[tokio::test(start_paused = true)]
async fn a_cancel_outranks_the_attempt_bound() {
    let rig = Rig::holding_jobs(|held| {
        held.attempts(1, None, 5);
        vec![held.record(&Spec::new(1, JobKind::Acquire, &[&reading_document()]))]
    });
    rig.intake.cancel(&job_id(1));
    assert_eq!(rig.ended(1).await, state("cancelled", None));
    assert!(rig.objects.fetches().is_empty());
}

/// A cancel that is in before the run is spawned is set for the run from its start.
#[tokio::test(start_paused = true)]
async fn a_cancel_taken_before_the_run_is_set_before_its_first_step() {
    let rig = Rig::new();
    let (worker, _stop) = rig.worker();
    let key = held_job_one(&rig);
    intake_over(&rig, &worker).cancel(&job_id(1));
    let (watched, lock_cancel, job_cancel, _first_step) = watch_of(&worker, &key, 600);
    let run = async move {
        assert!(lock_cancel.load(Ordering::SeqCst) && job_cancel.load(Ordering::SeqCst));
        Err(VciShellError::Cancelled)
    };
    let ending = supervise_unit(&worker, &key, watched, run).await;
    worker.finish(&key, ending).await;
    assert_eq!(rig.events(1).await, vec![state("cancelled", None)]);
}

/// A stop keeps its meaning beside a cancel, whichever came first: nothing terminal is reported
/// or recorded and the job stays open.
#[tokio::test(start_paused = true)]
async fn a_stop_leaves_a_cancelled_job_open_in_either_order() {
    for cancel_first in [true, false] {
        let rig = Rig::new();
        let (worker, stop) = rig.worker();
        let intake = intake_over(&rig, &worker);
        let key = held_job_one(&rig);
        let (watched, _lock, job_cancel, first_step) = watch_of(&worker, &key, 600);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if cancel_first {
                intake.cancel(&job_id(1));
                tokio::time::sleep(Duration::from_secs(1)).await;
                stop.send_replace(true);
            } else {
                stop.send_replace(true);
                tokio::time::sleep(Duration::from_secs(1)).await;
                intake.cancel(&job_id(1));
            }
            // The sender stays alive: a dropped one is a stop of its own.
            std::future::pending::<()>().await;
        });
        let run = cancellable_run(first_step, job_cancel, Duration::from_secs(3));
        let ending = tokio::time::timeout(
            Duration::from_secs(120),
            supervise_unit(&worker, &key, watched, run),
        )
        .await
        .expect("the run ends");
        worker.finish(&key, ending).await;
        assert_eq!(
            rig.events(1).await,
            vec![state("running", None)],
            "cancel first: {cancel_first}"
        );
        assert!(rig.outcomes.standing(&key).is_none());
    }
}

/// A job that waits for its locks ends `cancelled` with nothing sent.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_ends_the_wait_for_the_locks() {
    let rig = Rig::new_real_clock();
    let _held = hold_vci(&rig);
    rig.deliver_recorded(&Spec::new(1, JobKind::Acquire, &[&reading_document()]))
        .await;
    while rig.vcis.found.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(rig.events(1).await.is_empty(), "it waits");
    rig.intake.cancel(&job_id(1));
    tokio::time::timeout(Duration::from_secs(30), async {
        while rig.events(1).await.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the cancel ends the wait");
    assert_eq!(rig.events(1).await, vec![state("cancelled", None)]);
}

/// A job that waits for on-site approval leaves the waiting set and ends `cancelled` with nothing
/// sent; a decision that comes later finds nothing. A repeated cancel adds nothing.
#[tokio::test(start_paused = true)]
async fn a_cancel_ends_a_job_that_waits_for_approval() {
    let rig = Rig::new();
    rig.deliver_recorded(&actuator_test(1)).await;
    rig.waits(1, 1).await;
    rig.intake.cancel(&job_id(1));
    rig.intake.cancel(&job_id(1));
    let late = rig.decide(1, &Token::of(1)).await;
    assert_not_waiting(&late);
    // Well before the start deadline, which would end the waiting too.
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(rig.events(1).await, vec![state("cancelled", None)]);
    rig.intake.cancel(&job_id(1));
    // Past the start deadline, which finds nothing left to end.
    tokio::time::sleep(Duration::from_secs(700)).await;
    assert_eq!(rig.events(1).await, vec![state("cancelled", None)]);
    assert_eq!(rig.vci_lookups(), 0);
    assert!(!rig.locks_taken());
    assert!(rig.decisions.owed().is_empty());
}

/// A wait for the server's objects ends with the cancel, whether a fetch is in flight or the
/// intake waits to try again.
#[tokio::test(start_paused = true)]
async fn a_cancel_ends_the_wait_for_the_server() {
    for answer in [Answer::Held, Answer::Retry] {
        let rig = Rig::new();
        rig.objects.always(answer);
        rig.deliver_recorded(&Spec::new(1, JobKind::Acquire, &[&reading_document()]))
            .await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(rig.events(1).await.is_empty());
        rig.intake.cancel(&job_id(1));
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(rig.events(1).await, vec![state("cancelled", None)]);
        assert_eq!(rig.vci_lookups(), 0);
    }
}

/// A queued job that is cancelled is not fetched and ends before the queued jobs ahead of it.
#[tokio::test(start_paused = true)]
async fn a_cancelled_queued_job_ends_next_and_is_never_prepared() {
    let rig = Rig::new();
    rig.objects.then(Answer::Held);
    for job in 1..=3 {
        rig.deliver_recorded(&Spec::new(job, JobKind::Acquire, &[&reading_document()]))
            .await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    rig.intake.cancel(&job_id(3));
    rig.objects.release();
    assert_eq!(rig.ended(2).await, ran());
    assert_eq!(rig.events(3).await, vec![state("cancelled", None)]);
    assert_eq!(rig.objects.fetches(), vec![job_id(1), job_id(2)]);
    let order: Vec<String> = rig
        .outbox
        .texts_for_test()
        .await
        .iter()
        .map(|text| {
            let event: serde_json::Value = serde_json::from_str(text).unwrap();
            event["jobId"].as_str().unwrap().to_owned()
        })
        .collect();
    assert_eq!(order, vec![job_id(1), job_id(3), job_id(2)]);
}

/// A job taken whose `received` event was never appended is not stranded by its cancel, and the
/// event comes before its end.
#[tokio::test(start_paused = true)]
async fn a_cancel_ends_a_job_whose_received_was_not_appended() {
    let rig = Rig::new();
    let spec = Spec::new(1, JobKind::Acquire, &[&reading_document()]);
    let envelope = spec.seal(&rig.signer);
    rig.ledger.record(&job_id(1), 1, &envelope).unwrap();
    let verified = instruction::open(&envelope, &rig.signer.public_key(), AGENT_ID).unwrap();
    rig.intake.take(verified).await.unwrap();
    rig.intake.cancel(&job_id(1));
    assert_eq!(rig.ended(1).await, state("cancelled", None));
    assert_eq!(
        rig.events(1).await,
        vec![state("received", None), state("cancelled", None)]
    );
    assert!(rig.objects.fetches().is_empty());
}

/// A cancel of a job the agent does not hold does nothing and is not remembered: the same job,
/// delivered afterwards, runs.
#[tokio::test(start_paused = true)]
async fn a_cancel_of_a_job_not_held_is_ignored() {
    let rig = Rig::new();
    rig.intake.cancel("not a job");
    rig.intake.cancel(&job_id(1));
    rig.deliver_recorded(&Spec::new(1, JobKind::Acquire, &[&reading_document()]))
        .await;
    assert_eq!(rig.ended(1).await, ran());
}

/// A job a restarted agent holds and has not begun ends `cancelled` without a fetch, also past its
/// start deadline.
#[tokio::test(start_paused = true)]
async fn a_cancel_ends_a_held_job_that_has_not_begun() {
    for deadline_in in [600, 0] {
        let mut spec = Spec::new(1, JobKind::Acquire, &[&reading_document()]);
        spec.deadline_in = deadline_in;
        let rig = Rig::holding_jobs(|held| vec![held.record(&spec)]);
        // The runtime has one thread: the intake's task has not run yet.
        rig.intake.cancel(&job_id(1));
        assert_eq!(rig.ended(1).await, state("cancelled", None));
        assert!(rig.objects.fetches().is_empty());
    }
}

/// A begun job whose journal only the program can read is prepared first, and then ends with
/// nothing more sent.
#[tokio::test(start_paused = true)]
async fn a_cancel_of_a_begun_job_waits_for_the_program_to_read_its_journal() {
    let read = reading_document();
    let rig = Rig::holding_jobs(|held| {
        held.progressed(1);
        vec![held.record(&Spec::new(1, JobKind::Acquire, &[&read]))]
    });
    rig.objects.has(&read);
    rig.intake.cancel(&job_id(1));
    assert_eq!(rig.ended(1).await, state("cancelled", None));
    assert_eq!(rig.objects.fetches(), vec![job_id(1)]);
    assert_eq!(rig.vci_lookups(), 0);
}

/// A cancel ends the wait before a job that ended open is served again. One that had already
/// come does not shorten a later wait.
#[tokio::test(start_paused = true)]
async fn a_cancel_brings_a_job_that_waits_to_be_served_again_forward() {
    let rig = Rig::new();
    let (worker, _stop) = rig.worker();
    let held = || HeldJob {
        job_id: job_id(1),
        generation: 1,
        envelope: vec![1],
    };
    held_job_one(&rig);
    worker.requeue_later(held());
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(worker.queue.lock().ready.is_empty());
    intake_over(&rig, &worker).cancel(&job_id(1));
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(worker.queue.lock().ready.len(), 1);
    worker.queue.lock().ready.clear();
    worker.requeue_later(held());
    tokio::time::sleep(Duration::from_secs(59)).await;
    assert!(worker.queue.lock().ready.is_empty());
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(worker.queue.lock().ready.len(), 1);
}

/// A plain program whose instructions 1 to 3 lie in an uninterruptible section.
fn sectioned_program() -> diag_ir::Program {
    let mut program = program(vec![Op::Pop; 6]);
    program.sections = vec![Section {
        start_pc: 1,
        end_pc: 4,
        interruptible: Interruptible::No,
        idempotency: Idempotency::Safe,
        expected_millis: 0,
    }];
    program
}

/// The newest record of a run of [`sectioned_program`] when the agent stopped.
#[derive(Debug, Clone, Copy)]
enum Last {
    /// The run start, at the program's first instruction.
    Start,
    /// A checkpoint, with the instruction the run stood at.
    Checkpoint(u32),
    /// A completed step at this instruction, with no state.
    Step(u32),
    /// A checkpoint standing at this instruction, then the run starts of this many later runs
    /// from the program's first instruction, none of which completed anything.
    Restarted(u32, u64),
    /// A checkpoint inside the section, then a later run that completed a step past it.
    ResumedPast,
    /// The section entered and nothing recorded inside it: only safe-to-repeat requests were in
    /// flight.
    Entered,
    /// The section entered and left, then a checkpoint past it.
    Left,
    /// The section entered, then a later run that recorded a checkpoint before it.
    EnteredThenRerun,
    /// The section entered, then entered again and left by a later run.
    PassedLater,
    /// The section entered, and the procedure failed inside it.
    FailedInside,
}

/// The events of job 1, held after a run of [`sectioned_program`] that stopped at `last`, and
/// cancelled, with the ending's detail and how often its run asked for the VCI.
async fn cancel_after_interruption(
    last: Last,
    deadline_in: u64,
) -> ((String, Option<String>), Option<String>, usize) {
    end_after_interruption(last, deadline_in, true, "operator").await
}

/// [`cancel_after_interruption`], cancelled only when `cancel` says, for a job of `operator`.
async fn end_after_interruption(
    last: Last,
    deadline_in: u64,
    cancel: bool,
    operator: &'static str,
) -> ((String, Option<String>), Option<String>, usize) {
    let document = vin_document(Some(&sectioned_program()));
    let mut spec = Spec::new(1, JobKind::Acquire, &[&document]);
    spec.deadline_in = deadline_in;
    spec.operator = operator;
    let rig = Rig::holding_jobs(|held| {
        held.journal(1, |journal| {
            let program = sectioned_program();
            let state_at = |pc: u32, steps: u64| {
                let mut state = Vm::new(&program).state;
                state.pc = pc;
                state.steps = steps;
                postcard::to_allocvec(&state).unwrap()
            };
            journal.commit_run_start(at(0, 0), &state_at(0, 0)).unwrap();
            match last {
                Last::Start => {}
                Last::Checkpoint(pc) => journal
                    .commit_checkpoint(at(1, 1), &state_at(pc, 2))
                    .unwrap(),
                Last::Step(pc) => journal.commit_step(at(pc, 1), None).unwrap(),
                Last::Restarted(pc, runs) => {
                    journal
                        .commit_checkpoint(at(1, 1), &state_at(pc, 2))
                        .unwrap();
                    for steps in 2..2 + runs {
                        journal
                            .commit_run_start(at(0, steps), &state_at(0, steps))
                            .unwrap();
                    }
                }
                Last::Entered => journal.commit_section_entered(1).unwrap(),
                Last::Left => {
                    journal.commit_section_entered(1).unwrap();
                    journal.commit_section_left(1).unwrap();
                    journal
                        .commit_checkpoint(at(3, 3), &state_at(4, 4))
                        .unwrap();
                }
                Last::EnteredThenRerun => {
                    journal.commit_section_entered(1).unwrap();
                    journal.commit_run_start(at(0, 2), &state_at(0, 2)).unwrap();
                    journal
                        .commit_checkpoint(at(0, 2), &state_at(0, 3))
                        .unwrap();
                }
                Last::PassedLater => {
                    journal.commit_section_entered(1).unwrap();
                    journal.commit_run_start(at(0, 2), &state_at(0, 2)).unwrap();
                    journal.commit_section_entered(1).unwrap();
                    journal.commit_section_left(1).unwrap();
                }
                Last::FailedInside => {
                    journal.commit_section_entered(1).unwrap();
                    journal
                        .commit_procedure_failed(at(2, 2), "CODE", "detail")
                        .unwrap();
                }
                Last::ResumedPast => {
                    journal
                        .commit_checkpoint(at(1, 1), &state_at(2, 2))
                        .unwrap();
                    journal.commit_run_start(at(0, 2), &state_at(0, 2)).unwrap();
                    journal
                        .commit_checkpoint(at(3, 5), &state_at(4, 6))
                        .unwrap();
                }
            }
        });
        vec![held.record(&spec)]
    });
    rig.objects.has(&document);
    if cancel {
        rig.intake.cancel(&job_id(1));
    }
    let ended = rig.ended(1).await;
    let lookups = rig.vci_lookups();
    let texts = rig.outbox.texts_for_test().await;
    let event: serde_json::Value = serde_json::from_str(texts.last().unwrap()).unwrap();
    (ended, event["detail"].as_str().map(str::to_owned), lookups)
}

/// A held job interrupted inside an uninterruptible section, with no flash plan, holds its
/// cancel: it is resumed to get through the section (ADR-610). Where the resume makes no
/// progress (no VCI here) it ends on site at the attempt bound or the start deadline.
#[tokio::test(start_paused = true)]
async fn a_cancel_of_a_job_interrupted_in_a_section_is_held_while_it_is_resumed() {
    for last in [
        Last::Checkpoint(2),
        Last::Step(2),
        // Interrupted again before the later run completed anything.
        Last::Restarted(2, 1),
        Last::Restarted(2, 2),
        // The section records place it whatever was recorded since (ADR-607).
        Last::Entered,
        Last::EnteredThenRerun,
    ] {
        for deadline_in in [600, 0] {
            let (ended, detail, lookups) = cancel_after_interruption(last, deadline_in).await;
            assert_eq!(ended, state("needsOnSiteRecovery", None), "{last:?}");
            let detail = detail.expect("an on-site end says why");
            // A journal a resume cannot go on from gives its own reason.
            assert!(
                !detail.starts_with("cancelled"),
                "{last:?}: the cancel ended it: {detail}"
            );
            if deadline_in > 0 {
                assert_eq!(lookups, 5, "{last:?}: resumed up to the attempt bound");
            }
        }
    }
}

/// One interrupted at an interruptible point ends `cancelled`: past the section, at the run's
/// start, also a later run's after a step outside the section, or past the section in a later
/// run.
#[tokio::test(start_paused = true)]
async fn a_cancel_of_a_job_interrupted_at_an_interruptible_point_ends_cancelled() {
    for last in [
        Last::Checkpoint(4),
        Last::Step(4),
        Last::Start,
        Last::Restarted(4, 1),
        Last::ResumedPast,
        Last::Left,
        Last::PassedLater,
    ] {
        let (ended, ..) = cancel_after_interruption(last, 600).await;
        assert_eq!(ended, state("cancelled", None), "{last:?}");
    }
}

/// A procedure's own failure inside a section stays the job's end, cancelled or not.
#[tokio::test(start_paused = true)]
async fn a_procedure_failure_inside_a_section_stays_failed() {
    let (ended, ..) = cancel_after_interruption(Last::FailedInside, 600).await;
    assert_eq!(ended.0, "failed");
}

/// A refusal at the dequeue ends a job whose passes are all left as it ends one with no section
/// record, and one with a pass open on site (ADR-607).
#[tokio::test(start_paused = true)]
async fn a_refusal_ends_on_site_only_while_a_pass_is_open() {
    for (last, expected) in [
        (Last::Left, state("failed", Some("operatorNotAllowed"))),
        (
            Last::PassedLater,
            state("failed", Some("operatorNotAllowed")),
        ),
        (Last::Entered, state("needsOnSiteRecovery", None)),
    ] {
        let (ended, ..) = end_after_interruption(last, 600, false, "someone else").await;
        assert_eq!(ended, expected, "{last:?}");
    }
}

/// A held job past its start deadline that no one cancelled, interrupted with a section's pass
/// open, is not reported expired (ADR-607).
#[tokio::test(start_paused = true)]
async fn an_expired_job_with_an_open_pass_asks_for_someone_at_the_vehicle() {
    for (last, expected) in [
        (Last::Entered, state("needsOnSiteRecovery", None)),
        (Last::PassedLater, state("expired", None)),
    ] {
        let (ended, detail, _) = end_after_interruption(last, 0, false, "operator").await;
        assert_eq!(ended, expected, "{last:?}");
        assert_eq!(
            detail.is_some(),
            expected.0 == "needsOnSiteRecovery",
            "{last:?}: {detail:?}"
        );
    }
}

/// A resume that a refusal of the agent's own ends before its first step does not report a job
/// with an open pass `failed`.
#[tokio::test(start_paused = true)]
async fn a_resume_refused_before_its_first_step_keeps_an_open_pass_on_site() {
    for (in_section, expected) in [
        (true, state("needsOnSiteRecovery", None)),
        (false, state("failed", Some("jobRefused"))),
    ] {
        let rig = Rig::new();
        let (worker, _stop) = rig.worker();
        let key = held_job_one(&rig);
        let (watched, ..) = watch_of(&worker, &key, 600);
        let mode = RunMode {
            in_section: Some(in_section),
            ..begun(JournalStanding::Clean)
        };
        let ending = worker
            .supervise(
                &key,
                async {
                    Ok(ShellRun::<()> {
                        result: Err(JobError::NoArtifact),
                        comm_log: CommLogStatus::None,
                        worker_end: WorkerEnd::Exited,
                    })
                },
                watched,
                &mode,
                || JournalStanding::Clean,
                |(): &()| Ok(String::new()),
            )
            .await;
        worker.finish(&key, ending).await;
        assert_eq!(rig.events(1).await, vec![expected], "{in_section}");
    }
}

/// A resume that the cancel ends before its first step leaves the interrupted section half done.
#[tokio::test(start_paused = true)]
async fn a_resume_cancelled_before_its_first_step_keeps_the_section_it_was_interrupted_in() {
    let rig = Rig::new();
    let (worker, _stop) = rig.worker();
    let key = held_job_one(&rig);
    intake_over(&rig, &worker).cancel(&job_id(1));
    let (watched, ..) = watch_of(&worker, &key, 600);
    let mode = RunMode {
        in_section: Some(true),
        ..begun(JournalStanding::Clean)
    };
    let ending = worker
        .supervise(
            &key,
            async {
                Ok(ShellRun::<()> {
                    result: Err(JobError::Cancelled),
                    comm_log: CommLogStatus::None,
                    worker_end: WorkerEnd::Exited,
                })
            },
            watched,
            &mode,
            || JournalStanding::Clean,
            |(): &()| Ok(String::new()),
        )
        .await;
    worker.finish(&key, ending).await;
    assert_eq!(
        rig.events(1).await,
        vec![state("needsOnSiteRecovery", None)]
    );
}

/// A held job whose program only restarts plainly, interrupted inside a section and again right
/// after the next run start: the resume that the cancel ends before its first step still counts
/// the section, as the journal's own reading gives it.
#[tokio::test(start_paused = true)]
async fn a_resume_cancelled_before_its_first_step_reads_the_section_behind_a_run_start() {
    let document = vin_document(Some(&sectioned_program()));
    let spec = Spec::new(1, JobKind::Acquire, &[&document]);
    let rig = Rig::new();
    rig.objects.has(&document);
    let (worker, _stop) = rig.worker();
    let key = held_job_one(&rig);
    let program = sectioned_program();
    let state_at = |pc: u32, steps: u64| {
        let mut state = Vm::new(&program).state;
        state.pc = pc;
        state.steps = steps;
        postcard::to_allocvec(&state).unwrap()
    };
    let mut journal = Journal::create(
        &rig.journal,
        &key,
        None,
        None,
        None,
        &JobContent::Document([7; 32]),
    )
    .unwrap();
    journal.commit_run_start(at(0, 0), &state_at(0, 0)).unwrap();
    journal
        .commit_checkpoint(at(1, 1), &state_at(2, 2))
        .unwrap();
    journal.commit_run_start(at(0, 2), &state_at(0, 2)).unwrap();
    drop(journal);

    // The mode the dequeue makes of that journal, completed with the program.
    let probe = read_probe(&rig.journal, &key).unwrap();
    let probed = RunMode {
        resume: probe.exists,
        begun: probe.begun,
        standing: probe.standing,
        in_section: probe.in_section,
        deadline: None,
        attempt: None,
    };
    let instruction = Arc::new(spec.sign());
    let prepared = worker
        .prepare_job(&instruction, &key, &probed)
        .await
        .unwrap_or_else(|_| panic!("the job is prepared"));
    let refined = worker
        .refine(&instruction, &key, &probed, &prepared)
        .await
        .unwrap_or_else(|_| panic!("the journal is read"));
    let mode = refined.unwrap_or(probed);

    intake_over(&rig, &worker).cancel(&job_id(1));
    let (watched, ..) = watch_of(&worker, &key, 600);
    let ending = worker
        .supervise(
            &key,
            async {
                Ok(ShellRun::<()> {
                    result: Err(JobError::Cancelled),
                    comm_log: CommLogStatus::None,
                    worker_end: WorkerEnd::Exited,
                })
            },
            watched,
            &mode,
            || JournalStanding::Clean,
            |(): &()| Ok(String::new()),
        )
        .await;
    worker.finish(&key, ending).await;
    assert_eq!(
        rig.events(1).await,
        vec![state("needsOnSiteRecovery", None)]
    );
}

/// A step into a flash plan's entry, where a section starts, then the run start of a later run at
/// that entry, with no transfer and no intent: the section still counts, so the cancel is held
/// and the job, whose journal no resume can go on from, ends on site at the attempt bound. The
/// program writes,
/// which only a debug build takes.
#[cfg(debug_assertions)]
#[tokio::test(start_paused = true)]
async fn a_cancel_after_a_run_start_at_a_plans_entry_keeps_the_section_stepped_into() {
    use crate::document::tests::{document_with_session, read_service};
    use diag_ir::declaration::DataKind;

    let mut program = flashing_program();
    program.sections = vec![Section {
        start_pc: 2,
        end_pc: 8,
        interruptible: Interruptible::No,
        idempotency: Idempotency::Safe,
        expected_millis: 0,
    }];
    let identity = read_service(1, "readVin", [0xF1, 0x90], DataKind::Ascii, 17);
    let document = document_with_session(
        vec![identity],
        Some(postcard::to_allocvec(&program).unwrap()),
        true,
    );
    let rig = Rig::holding_jobs(|held| {
        held.journal(1, |journal| {
            let mut entry = Vm::new(&program).state;
            entry.pc = 2;
            entry.steps = 2;
            let entry = postcard::to_allocvec(&entry).unwrap();
            journal.commit_step(at(1, 1), Some(&entry)).unwrap();
            journal.commit_run_start(at(2, 2), &entry).unwrap();
        });
        vec![held.record(&Spec::new(1, JobKind::Reprogram, &[&document]))]
    });
    rig.objects.has(&document);
    rig.intake.cancel(&job_id(1));
    assert_eq!(rig.ended(1).await, state("needsOnSiteRecovery", None));
    let texts = rig.outbox.texts_for_test().await;
    let event: serde_json::Value = serde_json::from_str(texts.last().unwrap()).unwrap();
    assert_eq!(
        event["detail"].as_str(),
        Some("the job cannot be resumed by the agent")
    );
    assert_eq!(rig.vci_lookups(), 5);
}

// ---------------------------------------------------------------- a live run with an open pass

/// What the journal of a live run of [`sectioned_program`] holds of its section at the end.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Passes {
    /// An earlier run left a pass open and this one has not entered the section.
    Open,
    /// A later pass of the same section got through.
    Left,
    /// A pass left open, and a procedure failure journaled after it.
    Failed,
    /// A pass left open, and a control still held.
    Holding,
}

/// How the run of a live job ends.
#[derive(Debug, Clone, Copy)]
enum RunEnd {
    Cancelled,
    Link,
    LinkUnconfirmed,
    Refused,
    DeadlinePassed,
    DiagFail,
    StepLimit,
    Panic,
    JobThreadPanic,
}

impl RunEnd {
    /// The error the run reports, `None` for a run task that panics.
    fn error(self) -> Option<JobError> {
        Some(match self {
            Self::Cancelled => JobError::Cancelled,
            Self::Link => JobError::Link(crate::host::HostError::Rpc {
                rpc: "StartComPrimitive",
                status: Box::new(tonic::Status::unavailable("lost")),
            }),
            Self::LinkUnconfirmed => JobError::LinkUnconfirmed,
            Self::Refused => JobError::NoArtifact,
            Self::DeadlinePassed => JobError::StartDeadlinePassed,
            Self::DiagFail => JobError::ProcedureFailed {
                pc: 2,
                code: "CODE".to_owned(),
                detail: "detail".to_owned(),
            },
            Self::StepLimit => JobError::StepLimit(7),
            Self::JobThreadPanic => JobError::Panicked,
            Self::Panic => return None,
        })
    }
}

/// The events of job 1 after a live run that ends as `end`, with `passes` in the journal read at
/// its end. `first` runs it as the job's first run rather than a resume, `began` lets it reach
/// its first step, and `cancel` is an operator's cancel that comes after that step.
/// `actuator` runs it as an actuator test.
async fn live_run_ends(
    passes: Passes,
    end: RunEnd,
    first: bool,
    began: bool,
    cancel: bool,
    actuator: bool,
) -> Vec<(String, Option<String>)> {
    let rig = Rig::new();
    let (worker, _stop) = rig.worker();
    let key = held_job_one(&rig);
    let program = sectioned_program();
    let mut journal = Journal::create(
        &rig.journal,
        &key,
        None,
        None,
        None,
        &JobContent::Document([7; 32]),
    )
    .unwrap();
    let state = postcard::to_allocvec(&Vm::new(&program).state).unwrap();
    journal.commit_run_start(at(0, 0), &state).unwrap();
    journal.commit_section_entered(1).unwrap();
    if passes == Passes::Failed {
        journal
            .commit_procedure_failed(at(2, 2), "CODE", "detail")
            .unwrap();
    }
    if passes == Passes::Holding {
        journal
            .commit_control_started(ControlStart {
                target: 0,
                item: ControlItem::IoControl { did: 0x1100 },
                request: vec![0x2F, 0x11, 0x00, 0x00],
                mask: None,
            })
            .unwrap();
    }
    if passes == Passes::Left {
        journal.commit_run_start(at(0, 2), &state).unwrap();
        journal.commit_section_entered(1).unwrap();
        journal.commit_section_left(1).unwrap();
    }
    drop(journal);
    let intake = intake_over(&rig, &worker);
    let (mut watched, _lock, _job, first_step) = watch_of(&worker, &key, 600);
    watched.actuator_test = actuator;
    let run = async move {
        if began {
            assert_eq!(first_step(), Begin::Go);
        }
        if cancel {
            intake.cancel(&job_id(1));
        }
        match end.error() {
            Some(error) => Ok(ShellRun::<()> {
                result: Err(error),
                comm_log: CommLogStatus::None,
                worker_end: WorkerEnd::Exited,
            }),
            None => panic!("scripted"),
        }
    };
    let mode = if first {
        RunMode::first(0)
    } else {
        RunMode {
            in_section: Some(passes != Passes::Left),
            ..begun(JournalStanding::Clean)
        }
    };
    let dir = rig.journal.clone();
    let read_key = key.clone();
    let ending = worker
        .supervise(
            &key,
            run,
            watched,
            &mode,
            move || JournalReading::read(&dir, &read_key, &sectioned_program(), first),
            |(): &()| Ok(String::new()),
        )
        .await;
    worker.finish(&key, ending).await;
    rig.events(1)
        .await
        .into_iter()
        .filter(|event| event.0 != "running")
        .collect()
}

/// A run that began and is cancelled before it gets through the section an earlier run left
/// open needs someone at the vehicle; once a later pass got through, it ends `cancelled`.
#[tokio::test(start_paused = true)]
async fn a_live_run_cancelled_with_a_pass_left_open_ends_on_site() {
    for first in [false, true] {
        assert_eq!(
            live_run_ends(Passes::Open, RunEnd::Cancelled, first, true, true, false).await,
            vec![state("needsOnSiteRecovery", None)],
            "first run: {first}"
        );
        assert_eq!(
            live_run_ends(Passes::Left, RunEnd::Cancelled, first, true, true, false).await,
            vec![state("cancelled", None)],
            "first run: {first}"
        );
    }
}

/// A failure of the agent's own, a panic of the run task among them, does not end a job with a
/// pass open `failed` or `preconditionFailed`, nor a passed start deadline `expired`.
#[tokio::test(start_paused = true)]
async fn the_agents_own_failure_with_a_pass_left_open_ends_on_site() {
    for (end, began) in [
        (RunEnd::Refused, true),
        (RunEnd::Panic, true),
        (RunEnd::Panic, false),
        (RunEnd::DeadlinePassed, false),
    ] {
        assert_eq!(
            live_run_ends(Passes::Open, end, false, began, false, false).await,
            vec![state("needsOnSiteRecovery", None)],
            "{end:?}, began: {began}"
        );
        let left = live_run_ends(Passes::Left, end, false, began, false, false).await;
        assert!(
            matches!(left[..], [(ref name, _)] if name == "failed" || name == "expired"),
            "{end:?}: {left:?}"
        );
    }
}

/// The procedure's own failure and a stop the run made keep their end with a pass open.
#[tokio::test(start_paused = true)]
async fn a_verdict_of_the_run_stays_failed_with_a_pass_left_open() {
    for (end, code) in [
        (RunEnd::DiagFail, "procedure"),
        (RunEnd::StepLimit, "procedureError"),
    ] {
        assert_eq!(
            live_run_ends(Passes::Open, end, false, true, false, false).await,
            vec![state("failed", Some(code))],
            "{end:?}"
        );
    }
}

/// A transient failure with a pass open leaves a resumed job open for another attempt, also
/// with a cancel held (ADR-610), and ends a first run on site at once.
#[tokio::test(start_paused = true)]
async fn a_transient_failure_with_a_pass_left_open_is_tried_again_only_on_a_resume() {
    for end in [RunEnd::Link, RunEnd::LinkUnconfirmed] {
        for cancel in [false, true] {
            assert_eq!(
                live_run_ends(Passes::Open, end, false, true, cancel, false).await,
                Vec::new(),
                "{end:?}, cancelled: {cancel}"
            );
            assert_eq!(
                live_run_ends(Passes::Open, end, true, true, cancel, false).await,
                vec![state("needsOnSiteRecovery", None)],
                "{end:?}, first run, cancelled: {cancel}"
            );
        }
    }
}

/// A job with a pass left open whose runs keep ending open (here its worker never launches) is
/// queued again until the attempt bound, and then ends on site.
#[tokio::test(start_paused = true)]
async fn the_attempt_bound_ends_a_job_with_a_pass_left_open_on_site() {
    let document = vin_document(Some(&sectioned_program()));
    let spec = Spec::new(1, JobKind::Acquire, &[&document]);
    let rig = Rig::holding_jobs(|held| {
        held.journal(1, |journal| {
            let state = Vm::new(&sectioned_program()).state;
            let state = postcard::to_allocvec(&state).unwrap();
            journal.commit_run_start(at(0, 0), &state).unwrap();
            journal.commit_section_entered(1).unwrap();
        });
        vec![held.record(&spec)]
    });
    rig.objects.has(&document);
    assert_eq!(rig.ended(1).await, state("needsOnSiteRecovery", None));
    assert_eq!(rig.vci_lookups(), 5);
}

/// An actuator test that gave back what it held ends `interruptedOutputsReturned` with a pass
/// open, cancelled or failed (ADR-576).
#[tokio::test(start_paused = true)]
async fn a_live_actuator_test_with_a_pass_left_open_ends_with_its_outputs_returned() {
    for (end, cancel) in [(RunEnd::Cancelled, true), (RunEnd::Refused, false)] {
        assert_eq!(
            live_run_ends(Passes::Open, end, false, true, cancel, true).await,
            vec![state("failed", Some("interruptedOutputsReturned"))],
            "{end:?}"
        );
    }
}

/// A panic of the job's thread is not tried again with a pass open, also on a resume, and
/// also when it comes before the resume's first step.
#[tokio::test(start_paused = true)]
async fn a_job_thread_panic_with_a_pass_left_open_ends_on_site_on_a_resume() {
    for began in [true, false] {
        assert_eq!(
            live_run_ends(
                Passes::Open,
                RunEnd::JobThreadPanic,
                false,
                began,
                false,
                false
            )
            .await,
            vec![state("needsOnSiteRecovery", None)],
            "began: {began}"
        );
    }
}

/// A run task that panics after its journal decided the job keeps that decision, and one that
/// panics with something held leaves the job open for its cleanup.
#[tokio::test(start_paused = true)]
async fn a_panic_of_the_run_task_keeps_what_the_journal_settles() {
    assert_eq!(
        live_run_ends(Passes::Failed, RunEnd::Panic, false, true, false, false).await,
        vec![state("failed", Some("procedure"))]
    );
    assert_eq!(
        live_run_ends(Passes::Holding, RunEnd::Panic, false, true, false, false).await,
        Vec::new()
    );
}

/// Where the read at a run's end says nothing of the passes, what was known before the run
/// stands.
#[tokio::test(start_paused = true)]
async fn a_read_that_says_nothing_of_the_passes_keeps_what_was_known_before_the_run() {
    for (in_section, expected) in [
        (true, state("needsOnSiteRecovery", None)),
        (false, state("failed", Some("jobRefused"))),
    ] {
        let rig = Rig::new();
        let (worker, _stop) = rig.worker();
        let key = held_job_one(&rig);
        let (watched, _lock, _job, first_step) = watch_of(&worker, &key, 600);
        let mode = RunMode {
            in_section: Some(in_section),
            ..begun(JournalStanding::Clean)
        };
        let ending = worker
            .supervise(
                &key,
                async move {
                    assert_eq!(first_step(), Begin::Go);
                    Ok(ShellRun::<()> {
                        result: Err(JobError::NoArtifact),
                        comm_log: CommLogStatus::None,
                        worker_end: WorkerEnd::Exited,
                    })
                },
                watched,
                &mode,
                || JournalStanding::Clean,
                |(): &()| Ok(String::new()),
            )
            .await;
        worker.finish(&key, ending).await;
        let events = rig.events(1).await;
        assert_eq!(events.last(), Some(&expected), "{in_section}");
    }
}

/// The journal of a flash job a resume goes on from, with a section pass left open in its plan
/// or, past it, outside.
fn flashing_journal_with_open_pass(dir: &std::path::Path, left: Left) {
    flashing_journal(dir, left);
    let mut journal = Journal::open(dir, &key_of(1, 1)).unwrap();
    journal.commit_section_entered(2).unwrap();
}

/// How the live run of job 1 ends that loses its link with the journal
/// [`flashing_journal_with_open_pass`] makes, as a first run or a resume.
async fn live_flashing_link_loss(first: bool, cancel: bool) -> Vec<(String, Option<String>)> {
    let rig = Rig::new();
    let (worker, _stop) = rig.worker();
    let key = held_job_one(&rig);
    flashing_journal_with_open_pass(&rig.journal, Left::InThePlan);
    let intake = intake_over(&rig, &worker);
    let (watched, _lock, _job, first_step) = watch_of(&worker, &key, 600);
    let run = async move {
        assert_eq!(first_step(), Begin::Go);
        if cancel {
            intake.cancel(&job_id(1));
        }
        Ok(ShellRun::<()> {
            result: Err(RunEnd::Link.error().expect("an error")),
            comm_log: CommLogStatus::None,
            worker_end: WorkerEnd::Exited,
        })
    };
    let mode = if first {
        RunMode::first(0)
    } else {
        begun(flashing_standing(&rig.journal))
    };
    let (dir, read_key) = (rig.journal.clone(), key.clone());
    let ending = worker
        .supervise(
            &key,
            run,
            watched,
            &mode,
            move || JournalReading::read(&dir, &read_key, &flashing_program(), first),
            |(): &()| Ok(String::new()),
        )
        .await;
    assert!(matches!(ending, Ending::Open), "first run: {first}");
    worker.finish(&key, ending).await;
    rig.events(1)
        .await
        .into_iter()
        .filter(|event| event.0 != "running")
        .collect()
}

/// A run whose journal a resume goes on from stays open on a transient failure with a pass open,
/// a first run too, and with a cancel in.
#[tokio::test(start_paused = true)]
async fn a_resumable_journal_with_a_pass_left_open_stays_open_on_a_transient_failure() {
    for (first, cancel) in [(true, false), (false, false), (false, true)] {
        assert_eq!(live_flashing_link_loss(first, cancel).await, Vec::new());
    }
}

/// A live actuator test cancelled with a pass open, whose journal a checkpoint resume would go
/// on from, ends `interruptedOutputsReturned`: it gave back what it held.
#[tokio::test(start_paused = true)]
async fn a_cancelled_actuator_test_with_a_resumable_journal_ends_with_its_outputs_returned() {
    let rig = Rig::new();
    let (worker, _stop) = rig.worker();
    let key = held_job_one(&rig);
    flashing_journal_with_open_pass(&rig.journal, Left::PastThePlan);
    let standing = flashing_standing(&rig.journal);
    assert!(
        matches!(standing, JournalStanding::Resumable { .. }),
        "{standing:?}"
    );
    let intake = intake_over(&rig, &worker);
    let (mut watched, _lock, _job, first_step) = watch_of(&worker, &key, 600);
    watched.actuator_test = true;
    let run = async move {
        assert_eq!(first_step(), Begin::Go);
        intake.cancel(&job_id(1));
        Ok(ShellRun::<()> {
            result: Err(JobError::Cancelled),
            comm_log: CommLogStatus::None,
            worker_end: WorkerEnd::Exited,
        })
    };
    let (dir, read_key) = (rig.journal.clone(), key.clone());
    let ending = worker
        .supervise(
            &key,
            run,
            watched,
            &begun(standing),
            move || JournalReading::read(&dir, &read_key, &flashing_program(), false),
            |(): &()| Ok(String::new()),
        )
        .await;
    worker.finish(&key, ending).await;
    assert_eq!(
        rig.events(1).await.last(),
        Some(&state("failed", Some("interruptedOutputsReturned")))
    );
}

/// The next dequeue of such a job, cancelled, does not end it: the resume goes to the vehicle,
/// and ends on site at the attempt bound where it makes no progress (ADR-610).
#[cfg(debug_assertions)]
#[tokio::test(start_paused = true)]
async fn a_cancelled_resumable_job_with_a_pass_left_open_is_resumed_up_to_the_attempt_bound() {
    use crate::document::tests::{document_with_session, read_service};
    use diag_ir::declaration::DataKind;

    let identity = read_service(1, "readVin", [0xF1, 0x90], DataKind::Ascii, 17);
    let document = document_with_session(
        vec![identity],
        Some(postcard::to_allocvec(&flashing_program()).unwrap()),
        true,
    );
    let rig = Rig::holding_jobs(|held| {
        flashing_journal_with_open_pass(held.journal, Left::PastThePlan);
        vec![held.record(&Spec::new(1, JobKind::Reprogram, &[&document]))]
    });
    rig.objects.has(&document);
    rig.intake.cancel(&job_id(1));
    assert_eq!(rig.ended(1).await, state("needsOnSiteRecovery", None));
    assert_eq!(rig.vci_lookups(), 5);
}

/// A resume that holds the cancel takes its first step, and the cancel sets only the job's flag,
/// so that the wait for the locks is not cut; a stop sets every flag and leaves the job open
/// (ADR-610).
#[tokio::test(start_paused = true)]
async fn a_held_cancel_cuts_neither_the_first_step_nor_the_lock_wait_and_a_stop_ends_the_run() {
    for held in [true, false] {
        let rig = Rig::new();
        let (worker, stop) = rig.worker();
        let key = held_job_one(&rig);
        intake_over(&rig, &worker).cancel(&job_id(1));
        let mode = RunMode {
            in_section: Some(held),
            ..begun(JournalStanding::Clean)
        };
        let (watched, first_step) = worker.watch(&key, None, &mode);
        let lock_cancel = Arc::clone(&watched.lock_cancel);
        let job_cancel = Arc::clone(&watched.job_cancel);
        let job_stop = Arc::clone(&watched.job_stop);
        let seen = (
            Arc::clone(&lock_cancel),
            Arc::clone(&job_cancel),
            Arc::clone(&job_stop),
        );
        let flags = move || {
            let (lock, job, stopped) = &seen;
            [lock, job, stopped].map(|flag| flag.load(Ordering::SeqCst))
        };
        // A sender of its own for the run: one that is gone is a stop.
        let stopper = stop.clone();
        let run = async move {
            let begin = first_step();
            if !held {
                assert_eq!(begin, Begin::Cancelled);
                assert_eq!(flags(), [true, true, false]);
            } else {
                assert_eq!(begin, Begin::Go);
                assert_eq!(flags(), [false, true, false]);
                stopper.send_replace(true);
                while !job_stop.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                assert_eq!(flags(), [true, true, true]);
            }
            if !held {
                return Err(VciShellError::Cancelled);
            }
            Ok(ShellRun::<()> {
                result: Err(JobError::Cancelled),
                comm_log: CommLogStatus::None,
                worker_end: WorkerEnd::Exited,
            })
        };
        let ending = tokio::time::timeout(
            Duration::from_secs(60),
            worker.supervise(
                &key,
                run,
                watched,
                &mode,
                || JournalStanding::Clean,
                |(): &()| Ok(String::new()),
            ),
        )
        .await
        .expect("the run ends");
        worker.finish(&key, ending).await;
        let events: Vec<_> = rig
            .events(1)
            .await
            .into_iter()
            .filter(|event| event.0 != "running")
            .collect();
        if held {
            assert!(events.is_empty(), "a stop leaves the job open: {events:?}");
        } else {
            assert_eq!(events, vec![state("cancelled", None)]);
        }
    }
}

/// A refusal every attempt would meet again, here of an identification with no plan hash, ends
/// a job with a held cancel on site for the refusal, not for the cancel.
#[tokio::test(start_paused = true)]
async fn a_permanent_refusal_with_a_held_cancel_ends_on_site() {
    let document = vin_document(Some(&sectioned_program()));
    let rig = Rig::holding_jobs(|held| {
        held.journal(1, |journal| {
            let state = Vm::new(&sectioned_program()).state;
            let state = postcard::to_allocvec(&state).unwrap();
            journal.commit_run_start(at(0, 0), &state).unwrap();
            journal.commit_section_entered(1).unwrap();
        });
        vec![held.record(&Spec::new(1, JobKind::Identify, &[&document]))]
    });
    rig.objects.has(&document);
    rig.intake.cancel(&job_id(1));
    assert_eq!(rig.ended(1).await, state("needsOnSiteRecovery", None));
    let texts = rig.outbox.texts_for_test().await;
    let event: serde_json::Value = serde_json::from_str(texts.last().unwrap()).unwrap();
    assert_eq!(
        event["detail"].as_str(),
        Some("failed while interrupted in a section that may not be interrupted")
    );
    assert_eq!(rig.vci_lookups(), 0);
}

/// A held job whose cancel is held keeps the place of a cancelled job, ahead of the ones that
/// are not, and its dequeue does not end it.
#[tokio::test(start_paused = true)]
async fn a_job_with_a_held_cancel_is_served_ahead_of_the_queued_ones() {
    let queued = reading_document();
    let interrupted = vin_document(Some(&sectioned_program()));
    let rig = Rig::holding_jobs(|held| {
        held.journal(2, |journal| {
            let state = Vm::new(&sectioned_program()).state;
            let state = postcard::to_allocvec(&state).unwrap();
            journal.commit_run_start(at(0, 0), &state).unwrap();
            journal.commit_section_entered(1).unwrap();
        });
        vec![
            held.record(&Spec::new(1, JobKind::Acquire, &[&queued])),
            held.record(&Spec::new(2, JobKind::Acquire, &[&interrupted])),
        ]
    });
    rig.objects.has(&queued);
    rig.objects.has(&interrupted);
    rig.intake.cancel(&job_id(2));
    rig.ended(1).await;
    // Job 2 was resumed to the VCI before job 1, and is still open.
    assert_eq!(rig.objects.fetches().first(), Some(&job_id(2)));
    assert!(rig.events(2).await.is_empty());
}

/// A run that held the cancel through its pass and then took it ends `cancelled`.
#[tokio::test(start_paused = true)]
async fn a_held_cancel_taken_after_the_pass_closed_ends_cancelled() {
    let rig = Rig::new();
    let (worker, _stop) = rig.worker();
    let key = held_job_one(&rig);
    let mut journal = Journal::create(
        &rig.journal,
        &key,
        None,
        None,
        None,
        &JobContent::Document([7; 32]),
    )
    .unwrap();
    let start = postcard::to_allocvec(&Vm::new(&sectioned_program()).state).unwrap();
    journal.commit_run_start(at(0, 0), &start).unwrap();
    journal.commit_section_entered(1).unwrap();
    journal.commit_section_left(1).unwrap();
    drop(journal);
    intake_over(&rig, &worker).cancel(&job_id(1));
    let mode = RunMode {
        in_section: Some(true),
        ..begun(JournalStanding::Clean)
    };
    assert!(mode.holds_cancel());
    let (watched, first_step) = worker.watch(&key, None, &mode);
    let (dir, read_key) = (rig.journal.clone(), key.clone());
    let ending = worker
        .supervise(
            &key,
            async move {
                assert_eq!(first_step(), Begin::Go);
                Ok(ShellRun::<()> {
                    result: Err(JobError::Cancelled),
                    comm_log: CommLogStatus::None,
                    worker_end: WorkerEnd::Exited,
                })
            },
            watched,
            &mode,
            move || JournalReading::read(&dir, &read_key, &sectioned_program(), false),
            |(): &()| Ok(String::new()),
        )
        .await;
    worker.finish(&key, ending).await;
    assert_eq!(rig.events(1).await.last(), Some(&state("cancelled", None)));
}
