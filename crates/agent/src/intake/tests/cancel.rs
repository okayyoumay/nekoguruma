//! The operator's cancel (ADR-568): how a job ends from each place the agent holds it.

use super::on_site::{Token, actuator_test, assert_not_waiting, ran};
use super::*;

/// The intake's front over a worker the test drives itself.
fn intake_over(rig: &Rig, worker: &Worker<crate::vci_shell::LaunchedWorkers>) -> JobIntake {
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
    flash: bool,
    held: Duration,
) -> (Vec<(String, Option<String>)>, Duration) {
    let rig = Rig::new();
    let (worker, _stop) = rig.worker();
    let intake = intake_over(&rig, &worker);
    let key = held_job_one(&rig);
    let (mut watched, _lock, job_cancel, first_step) = watch_of(&rig, 600);
    watched.flash = flash;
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
    let (events, took) = cancelled_run(JournalStanding::Clean, false, held).await;
    assert_eq!(
        events,
        vec![state("running", None), state("cancelled", None)]
    );
    assert!(took >= held, "the run was not cut short: {took:?}");
}

/// A cancelled job is not resumed: with a journal a resume would go on from it ends
/// `cancelled`, or for a program with a flash plan it asks for someone at the vehicle.
#[tokio::test(start_paused = true)]
async fn a_cancelled_run_a_resume_could_go_on_from_ends() {
    let (events, _) = cancelled_run(JournalStanding::Resumable, false, Duration::ZERO).await;
    assert_eq!(events.last(), Some(&state("cancelled", None)));
    let (events, _) = cancelled_run(JournalStanding::Resumable, true, Duration::ZERO).await;
    assert_eq!(events.last(), Some(&state("needsOnSiteRecovery", None)));
}

/// A cancel that is in before the run is spawned is set for the run from its start.
#[tokio::test(start_paused = true)]
async fn a_cancel_taken_before_the_run_is_set_before_its_first_step() {
    let rig = Rig::new();
    let (worker, _stop) = rig.worker();
    let key = held_job_one(&rig);
    intake_over(&rig, &worker).cancel(&job_id(1));
    let (watched, lock_cancel, job_cancel, _first_step) = watch_of(&rig, 600);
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
        let (watched, _lock, job_cancel, first_step) = watch_of(&rig, 600);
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
    let late = rig.decide(1, &Token::of(1), Decision::Approve).await;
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

/// A job taken whose `received` event was never appended is not stranded by its cancel.
#[tokio::test(start_paused = true)]
async fn a_cancel_ends_a_job_whose_received_was_not_appended() {
    let rig = Rig::new();
    let spec = Spec::new(1, JobKind::Acquire, &[&reading_document()]);
    held_job_one(&rig);
    rig.intake.take(spec.sign()).await.unwrap();
    rig.intake.cancel(&job_id(1));
    assert_eq!(rig.ended(1).await, state("cancelled", None));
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
