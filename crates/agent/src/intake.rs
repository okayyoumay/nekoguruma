//! The agent's intake: what a verified job instruction becomes (design 5.3, 5.6, 8.2.6, ADR-511).
//!
//! [`JobIntake`] is the [`crate::control::Intake`] the control channel hands a verified
//! instruction to. [`JobIntake::take`](crate::control::Intake::take) only queues the job and
//! returns; the channel then appends the job's `received` event and tells the intake so
//! ([`crate::control::Intake::received`]), which is when the job may be served. One task
//! ([`start`]) serves the queue one job at a time, in the order the jobs were taken (a cancelled
//! job first), across the control channel's connections (a connection that ends does not end a
//! job, and `take` is not called again for a job it was called for).
//!
//! A job a restarted agent holds (its record in the received-jobs ledger has no end in the outcome
//! record) is queued at the start, ahead of every job the channel takes, and is checked again
//! before the checks below ([`resume`], ADR-513). An actuator test that had begun is not run
//! again (ADR-576), and a job whose journal holds an open control entry runs only its cleanup,
//! which an operator's cancel does not stop (ADR-606).
//!
//! A job that needs on-site approval waits, with nothing sent to the vehicle, until a person at the
//! vehicle decides ([`JobIntake::decide`]) or its start deadline passes (ADR-564). The decision
//! comes over the loopback listener ([`listener`], ADR-579).
//!
//! An operator's cancel ([`crate::control::Intake::cancel`]) ends a job the agent holds as
//! `cancelled`, at the run's next interruptible point once it runs ([`cancel`], ADR-568). A job a
//! restart interrupted with a section pass open is resumed first, and its run takes the cancel
//! once the pass is left (ADR-610).
//!
//! A job is served in this order (ADR-511 item 2), and the first step that fails decides:
//!
//! 1. the start deadline, judged as the channel judges it ([`IssueMark::judge`]): a job past it
//!    ends `expired`;
//! 2. the instruction's shape: a job that needs two-person approval is a rejected instruction,
//!    since the agent has no such step; a kind other than identification names exactly one
//!    document, an identification instruction names a plan by its hash;
//! 3. the fetch of what the instruction names ([`Objects`], the [`Fetcher`] in production): a
//!    refusal the server proved ends the job as a rejected instruction, a fault of the agent's own
//!    as `preconditionFailed` with `internal`, and a server that cannot be reached, with the
//!    attempts used up, is waited for at most [`UNAVAILABLE_WAIT`] at a time until the start
//!    deadline, which then ends the job `expired`;
//! 4. the documents read back through the object source, which are exactly the set the
//!    instruction names (by [`JobDocument::sha256`]);
//! 5. the kind against the document (a job of the kind `actuatorTest` whose program is not
//!    marked an actuator test, a job of another kind whose program is, and an `acquire`,
//!    `monitorSession` or `monitorCapture` job whose program writes are rejected instructions), the plan against the instruction's plan hash
//!    ([`load_plan`]), and the build's policy ([`check_job`]);
//! 6. the wait for on-site approval, for a job that needs it and has no decision on record
//!    ([`approval`]);
//! 7. the VCI ([`VciLookup`]), its locks, its worker and the run ([`run_on_vci`]), whose cancel
//!    flag the start deadline and the agent's stop set while the job has not begun.
//!
//! A refusal by the intake is `failed` with `instructionRejected` and a detail that is empty:
//! which check refused goes to the agent's log only (ADR-511 item 3). A document or plan that
//! does not load is `preconditionFailed` with `jobRefused`, a VCI that is not found or whose
//! worker does not launch `linkNotOpened`.
//!
//! `running` is reported when the run's first-step hook fires, for every run that begins (ADR-513
//! item 10). A run's end is mapped by
//! [`crate::job_report::outcome`]; nothing terminal is reported while the agent stops, except a
//! run that ended `Ok`, whose `completed` is reported and recorded (ADR-511 item 6). Only that run
//! enqueues its result in the upload ledger, before the end is recorded: the order of an end is
//! the result, the outcome record's `ended`, the outbox append, the record's `reported`
//! ([`crate::outcome_record`], ADR-511 items 7 and 8). The communication log is the run's own, at
//! the path [`crate::comm_log::comm_log_path`] gives under the journal directory; the intake does
//! not enqueue it. At its start the intake appends the ends the record holds unreported.

use std::collections::{HashMap, HashSet, VecDeque};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use diag_ir::{Program, VmState};
use shared_proto::{AgentId, ConfirmationLevel, FailureCode, JobId, JobKind, JobState};
use tokio::sync::{Notify, mpsc, watch};
use tracing::Instrument;
use worker_host::service::OperatingMode;

use crate::artifact::Artifact;
use crate::comm_log::CommLogSetup;
use crate::comm_log::CommLogStatus;
use crate::control::{Intake, IntakeError, SharedOutbox, Taken};
use crate::controls::CleanupDeadline;
use crate::deadline::{Clock, IssueMark, Verdict};
use crate::document::JobDocument;
use crate::fetch::{FetchError, Fetched, Fetcher, Kind as ObjectKind, PlanObjects};
use crate::identification::{
    CheckedPlan, IdentificationReport, PlanRefused, check_plan, load_plan, run_identification,
};
use crate::instruction::VerifiedInstruction;
use crate::job_report::{self, JobOutcome, JournalReading, JournalStanding};
use crate::journal::{DirSource, JobKey, Vin};
use crate::journaling::JournalSetup;
use crate::link::LinkConfig;
use crate::oplog::external;
use crate::outbox::Kind as EventKind;
use crate::outcome_record::{OutcomeRecord, RecordError};
use crate::policy;
use crate::received_jobs::{HeldJob, ReceivedJobs};
use crate::restart::OnSiteReason;
use crate::result_json::{ResultJsonError, vm_state_json};
use crate::runner::{
    Begin, FirstStep, Job, JobError, JobLimits, JobRun, check_job, resume_program_journaled,
    run_program_journaled,
};
use crate::uploader::SharedLedger;
use crate::vci_shell::{
    LaunchedWorkers, ShellRun, VciLookup, VciShell, VciShellError, WorkerEnd, WorkerSupply,
    run_on_vci_with,
};
use diag_ir::sources::ServiceSources;

/// How many attempts one fetch makes (with the back-off between them) before the server counts
/// as unavailable for this round.
const FETCH_ATTEMPTS: u32 = 3;
/// The longest the intake waits between two rounds of a fetch the server did not answer
/// (ADR-504 item 7).
pub const UNAVAILABLE_WAIT: Duration = Duration::from_secs(60);
/// How often a waiting job looks at its start deadline.
const DEADLINE_POLL: Duration = Duration::from_secs(1);
/// How long a stop waits for a cancelled run to end, as its worker stops and its locks are
/// released, before the run is dropped: the wait for a job's end on the link, the worker's stop
/// and 5 seconds of margin. A run that is giving back what it holds (ADR-605) is waited for
/// until its cleanup's own deadline and then this long: that deadline covers each reopen waiting
/// `vci_return_wait` and each request sent `1 + max_primitive_repeats` times for the link's
/// send-receive ceiling ([`crate::controls::allowance`]).
pub(crate) const RUN_STOP_BOUND: Duration = Duration::from_secs(
    crate::link::JOB_END_WAIT_MAX.as_secs() + crate::vci_shell::STOP_GRACE.as_secs() + 5,
);

const _: () = assert!(
    RUN_STOP_BOUND.as_secs()
        > crate::link::JOB_END_WAIT_MAX.as_secs() + crate::vci_shell::STOP_GRACE.as_secs(),
    "a cancelled run's wind-down must fit in the bound with a margin"
);
/// How long a job whose end is open waits before it is queued again (ADR-513 item 13).
const REQUEUE_DELAY: Duration = Duration::from_secs(60);
/// The longest a job that no start deadline judges waits for its locks (ADR-513 item 13).
const LOCK_WAIT: Duration = Duration::from_secs(60);
/// How often an end that could not be appended is tried again while the intake is idle.
const OWED_RETRY: Duration = Duration::from_secs(60);

/// What a fetch call returns.
pub type ObjectFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, FetchError>> + Send + 'a>>;

/// Where a job's documents and artifact come from: the object cache, filled from the server. The
/// [`Fetcher`] is the production one; tests replace it.
pub trait Objects: Send + Sync {
    /// Has everything the instruction names in the cache ([`Fetcher::fetch_all`]).
    fn fetch_all<'a>(
        &'a self,
        instruction: &'a VerifiedInstruction,
        attempts: u32,
    ) -> ObjectFuture<'a, Vec<Fetched>>;

    /// The bytes of a document the instruction names ([`Fetcher::read_document`]).
    fn read_document<'a>(
        &'a self,
        instruction: &'a VerifiedInstruction,
        digest: &'a [u8; 32],
        attempts: u32,
    ) -> ObjectFuture<'a, Vec<u8>>;

    /// An identification instruction's plan and the documents it lists
    /// ([`Fetcher::read_plan`]).
    fn read_plan<'a>(
        &'a self,
        instruction: &'a VerifiedInstruction,
        attempts: u32,
    ) -> ObjectFuture<'a, PlanObjects>;
}

impl Objects for Fetcher {
    fn fetch_all<'a>(
        &'a self,
        instruction: &'a VerifiedInstruction,
        attempts: u32,
    ) -> ObjectFuture<'a, Vec<Fetched>> {
        Box::pin(Fetcher::fetch_all(self, instruction, attempts))
    }

    fn read_document<'a>(
        &'a self,
        instruction: &'a VerifiedInstruction,
        digest: &'a [u8; 32],
        attempts: u32,
    ) -> ObjectFuture<'a, Vec<u8>> {
        Box::pin(Fetcher::read_document(self, instruction, digest, attempts))
    }

    fn read_plan<'a>(
        &'a self,
        instruction: &'a VerifiedInstruction,
        attempts: u32,
    ) -> ObjectFuture<'a, PlanObjects> {
        Box::pin(Fetcher::read_plan(self, instruction, attempts))
    }
}

/// What the intake works with.
pub struct Parts<S = LaunchedWorkers> {
    pub objects: Arc<dyn Objects>,
    pub vcis: Arc<dyn VciLookup + Send + Sync>,
    /// Where a job's worker comes from once its locks are held: [`LaunchedWorkers`] in the agent,
    /// a hardware check's own supply under it (ADR-514 item 4).
    pub workers: Arc<S>,
    pub mode: OperatingMode,
    /// Where journals and communication logs go: the journal directory of the mode.
    pub journal_dir: DirSource,
    /// The outbox the job's events are appended to, shared with the control channel.
    pub outbox: SharedOutbox,
    pub uploads: SharedLedger,
    /// The store a job's start deadline is judged with.
    pub marks: IssueMark,
    pub clock: Arc<dyn Clock>,
    pub outcomes: OutcomeRecord,
    /// What the agent needs to run the jobs it held at its start again.
    pub resume: Resume,
}

impl<S> std::fmt::Debug for Parts<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Parts").finish_non_exhaustive()
    }
}

/// The jobs taken and not yet served.
#[derive(Default)]
struct Queue {
    state: Mutex<QueueState>,
    /// A job became ready, or the queue closed.
    ready: Notify,
    /// The operator's cancels of jobs that have not ended: each job's generation, by job ID.
    cancels: watch::Sender<HashMap<String, u64>>,
}

#[derive(Default)]
struct QueueState {
    /// Taken, and the channel has not yet said its `received` event is appended.
    awaiting: Vec<VerifiedInstruction>,
    /// Served in this order.
    ready: VecDeque<Entry>,
    /// The serving task has ended: nothing is taken any more.
    closed: bool,
}

/// What the queue holds: a job the channel took, or one the ledger held at the start.
enum Entry {
    Taken(Box<VerifiedInstruction>),
    Held(HeldJob),
}

impl Entry {
    fn key(&self) -> JobKey {
        match self {
            Entry::Taken(instruction) => job_key(instruction),
            Entry::Held(held) => Entry::held_key(held),
        }
    }

    fn held_key(held: &HeldJob) -> JobKey {
        JobKey {
            job_id: JobId(held.job_id.clone()),
            generation: held.generation,
        }
    }
}

impl Queue {
    fn lock(&self) -> std::sync::MutexGuard<'_, QueueState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Makes a taken job that waits for its `received` event ready to be served.
    fn release(&self, job_id: &str, generation: u64) {
        let mut state = self.lock();
        let held = state.awaiting.iter().position(|instruction| {
            let named = instruction.instruction();
            named.job_id.0 == job_id && named.ownership_generation == generation
        });
        if let Some(position) = held {
            let instruction = state.awaiting.remove(position);
            state.ready.push_back(Entry::Taken(Box::new(instruction)));
            drop(state);
            self.ready.notify_one();
        }
    }
}

/// The intake the control channel hands instructions to.
pub struct JobIntake {
    queue: Arc<Queue>,
    approvals: Arc<Approvals>,
    /// With `outcomes`, what says whether the agent holds a job.
    ledger: ReceivedJobs,
    outcomes: OutcomeRecord,
}

impl std::fmt::Debug for JobIntake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobIntake").finish_non_exhaustive()
    }
}

impl Intake for JobIntake {
    fn take(&self, instruction: VerifiedInstruction) -> Taken<'_> {
        let key = job_key(&instruction);
        let mut state = self.queue.lock();
        let result = if state.closed {
            Err(IntakeError)
        } else {
            state.awaiting.push(instruction);
            Ok(())
        };
        drop(state);
        if result.is_ok() {
            self.queue
                .forget_cancels_before(&key.job_id.0, key.generation);
            self.approvals
                .drop_superseded(&key.job_id.0, key.generation);
        }
        Box::pin(std::future::ready(result))
    }

    fn received(&self, job_id: &str, generation: u64) {
        self.queue.release(job_id, generation);
    }

    fn cancel(&self, job_id: &str) {
        self.cancel_job(job_id);
    }
}

impl JobIntake {
    /// Takes the decision of a person at the vehicle on `job`, which waits for one, with the
    /// approval token the server signed for them, which names the decision (design 6.3, ADR-564,
    /// ADR-580). Needs a tokio runtime.
    pub async fn decide(&self, job: &JobId, token: &[u8]) -> Result<(), DecideError> {
        Arc::clone(&self.approvals)
            .decide(job.clone(), token.to_vec())
            .await
    }
}

/// The running intake task, as the uploader's and the session's handles are: it stops when this
/// is dropped.
pub struct Handle {
    stop: watch::Sender<bool>,
    done: watch::Receiver<bool>,
    cleanup: CleanupDeadline,
}

impl Handle {
    /// Asks the task to stop: a job in flight is cancelled and left open, a record that is being
    /// written is awaited. A second call does nothing more.
    pub fn stop(&self) {
        self.stop.send_replace(true);
    }

    /// The end of a wait of `after` past a cleanup the run is in (ADR-605), when that is still
    /// to come: a stop that has waited its own bound waits until then.
    pub(crate) fn cleanup_until(&self, after: Duration) -> Option<tokio::time::Instant> {
        self.cleanup.wait_until(after)
    }

    /// Resolves once the task has ended.
    pub async fn stopped(&self) {
        let mut done = self.done.clone();
        let _ = done.wait_for(|done| *done).await;
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.stop();
    }
}

impl std::fmt::Debug for Handle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Handle").finish_non_exhaustive()
    }
}

#[cfg(test)]
impl Handle {
    /// A handle of a task that has ended, for a test of what the caller does about that.
    pub(crate) fn ended_for_test() -> Handle {
        Handle {
            stop: watch::channel(false).0,
            done: watch::channel(true).1,
            cleanup: CleanupDeadline::default(),
        }
    }
}

/// The stop signal as the task sees it. A handle that is gone is a stop too.
#[derive(Clone)]
struct Stop(watch::Receiver<bool>);

impl Stop {
    async fn requested(&self) {
        let mut stop = self.0.clone();
        let _ = stop.wait_for(|stop| *stop).await;
    }

    fn is_set(&self) -> bool {
        *self.0.borrow() || self.0.has_changed().is_err()
    }
}

/// Says the task has ended, however it ends, and closes the queue first.
struct Ended {
    queue: Arc<Queue>,
    done: watch::Sender<bool>,
}

impl Drop for Ended {
    fn drop(&mut self) {
        self.queue.lock().closed = true;
        self.done.send_replace(true);
    }
}

/// Starts the intake task. Needs a running tokio runtime with several threads (a run needs one).
pub fn start<S: WorkerSupply>(mut parts: Parts<S>) -> (Arc<JobIntake>, Handle) {
    let queue = Arc::new(Queue::default());
    // The held jobs are served first, in the ledger's order (ADR-513 item 1).
    queue.lock().ready.extend(
        std::mem::take(&mut parts.resume.held)
            .into_iter()
            .map(Entry::Held),
    );
    let (stop_tx, stop_rx) = watch::channel(false);
    let (done_tx, done_rx) = watch::channel(false);
    let stop = Stop(stop_rx);
    let cleanup = CleanupDeadline::default();
    let approvals = Approvals::new(&parts, Arc::clone(&queue), stop.clone());
    let (ledger, outcomes) = (parts.resume.ledger.clone(), parts.outcomes.clone());
    let worker = Worker {
        parts,
        queue: Arc::clone(&queue),
        approvals: Arc::clone(&approvals),
        stop,
        cleanup: cleanup.clone(),
        appended: Mutex::default(),
        warned: Mutex::default(),
        in_memory: Mutex::default(),
        reusable: Mutex::default(),
        received_sent: Mutex::default(),
        lock_wait: LOCK_WAIT,
    };
    let ended = Ended {
        queue: Arc::clone(&queue),
        done: done_tx,
    };
    tokio::spawn(async move {
        let _ended = ended;
        worker.run().await;
    });
    (
        Arc::new(JobIntake {
            queue,
            approvals,
            ledger,
            outcomes,
        }),
        Handle {
            stop: stop_tx,
            done: done_rx,
            cleanup,
        },
    )
}

/// How a job's handling ended.
#[derive(Debug)]
enum Ending {
    /// The job ends in this terminal state; `result` is what an `Ok` run enqueues.
    Ended {
        state: JobState,
        result: Option<Vec<u8>>,
    },
    /// A failure before the run that a later attempt may not meet. A job that has not begun ends
    /// in `state`; one that has begun is left open ([`RunMode::pre_run`], ADR-513 item 11).
    Transient(JobState),
    /// Nothing terminal is reported: the agent stops, or the outcome says the job is open or
    /// another run's. The job is queued again after [`REQUEUE_DELAY`].
    Open,
    /// [`Ending::Open`] from a check before the job's locks were asked for: a held job's attempt
    /// record of this dequeue is kept for its next dequeue in this process (ADR-513 item 14).
    OpenBeforeLock,
    /// The job waits for on-site approval in the waiting set: nothing is reported or recorded.
    AwaitingApproval,
    /// The job is not held any more (it ended, or a later generation took its place): nothing is
    /// reported or recorded, and nothing stays open.
    Dropped,
}

impl Ending {
    fn state(state: JobState) -> Self {
        Ending::Ended {
            state,
            result: None,
        }
    }

    fn expired() -> Self {
        Ending::state(JobState::Expired)
    }

    /// A refusal by the intake: the check that refused goes to the log only (ADR-511 item 3).
    fn rejected(why: &'static str) -> Self {
        tracing::warn!(why, "the intake refused the instruction");
        Ending::state(JobState::Failed {
            code: FailureCode::InstructionRejected,
            detail: String::new(),
            procedure_code: None,
        })
    }

    /// A failure before the run that a later attempt may not meet again.
    fn transient(
        code: FailureCode,
        why: &'static str,
        cause: &(dyn std::error::Error + 'static),
    ) -> Self {
        Ending::Transient(Self::precondition_state(code, why, cause))
    }

    /// A failure before the run: `why` is the detail and the log's word, the cause goes to the log.
    fn precondition(
        code: FailureCode,
        why: &'static str,
        cause: &(dyn std::error::Error + 'static),
    ) -> Self {
        Ending::state(Self::precondition_state(code, why, cause))
    }

    fn precondition_state(
        code: FailureCode,
        why: &'static str,
        cause: &(dyn std::error::Error + 'static),
    ) -> JobState {
        tracing::warn!(why, external = external(cause), "the job cannot start");
        JobState::PreconditionFailed {
            code,
            detail: why.to_owned(),
        }
    }
}

/// What a failed fetch round means for the job.
#[derive(Debug, PartialEq, Eq)]
enum FetchClass {
    /// The server proved its refusal of an object.
    Refused,
    /// The agent's own fault.
    Local,
    /// The server did not answer for this round; wait and fetch again.
    Unavailable,
}

fn fetch_class(error: &FetchError) -> FetchClass {
    match error {
        FetchError::Refused { .. } => FetchClass::Refused,
        FetchError::Local { .. } | FetchError::Task(_) | FetchError::NotNamed => FetchClass::Local,
        FetchError::Retry { .. }
        | FetchError::ExchangeCapped
        | FetchError::Unproven { .. }
        | FetchError::Mismatch
        | FetchError::MismatchTwice => FetchClass::Unavailable,
    }
}

/// Where a job stands against its start deadline. The job's first-step hook and the deadline each
/// move it out of `WAITING` by a compare-and-swap, so exactly one of "began" and "cut" happens
/// (ADR-511 item 5).
struct StartGate(AtomicU8);

impl StartGate {
    const WAITING: u8 = 0;
    const BEGUN: u8 = 1;
    const CUT: u8 = 2;

    fn new() -> Self {
        Self(AtomicU8::new(Self::WAITING))
    }

    /// The job's first step: the job begins unless the deadline cut it first.
    fn begin(&self) -> Begin {
        match self.0.compare_exchange(
            Self::WAITING,
            Self::BEGUN,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => Begin::Go,
            Err(_) => Begin::Expired,
        }
    }

    /// The start deadline: true when the job had not begun, so that it never will.
    fn cut(&self) -> bool {
        self.0
            .compare_exchange(
                Self::WAITING,
                Self::CUT,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }
}

/// The hook a run calls at its first step: a job `cancelled` by then does not begin, whatever its
/// deadline says. Otherwise it judges the start `deadline` itself (none for a job
/// whose run continues from its journal, ADR-513 item 9), as the channel does (the mark and the clock, both in memory, so the job thread does no I/O), and cuts the job
/// at `gate` when it has passed; otherwise it asks `gate` whether the job may begin. It reports the
/// beginning on `first_step`. The supervisor's poll of the deadline is only what cancels a wait
/// that has no first step to judge it.
fn first_step_hook(
    gate: Arc<StartGate>,
    first_step: mpsc::UnboundedSender<()>,
    marks: IssueMark,
    clock: Arc<dyn Clock>,
    deadline: Option<u64>,
    cancelled: impl Fn() -> bool + Send + 'static,
) -> FirstStep {
    Box::new(move || {
        let begin = if cancelled() {
            Begin::Cancelled
        } else if deadline.is_some_and(|deadline| {
            matches!(marks.judge(&*clock, deadline), Verdict::Expired { .. })
        }) {
            // The result does not matter: a job that was already cut stays cut, and one that
            // began cannot reach here, since the hook runs once.
            gate.cut();
            Begin::Expired
        } else {
            gate.begin()
        };
        if begin == Begin::Go {
            // The job thread does not wait: a send on an unbounded channel does not block.
            let _ = first_step.send(());
        }
        begin
    })
}

/// What watches a run that has not yet begun: the flag that cancels the wait for its locks, the
/// flag that cancels the job, the channel its first step reports on, the gate that decides
/// between its first step and the start deadline, and the start deadline.
struct Watched {
    gate: Arc<StartGate>,
    /// Ends the shell's wait for the locks and its launch: the start deadline and the stop set it.
    lock_cancel: Arc<AtomicBool>,
    /// Cancels the job itself: a stop and the operator's cancel set it.
    job_cancel: Arc<AtomicBool>,
    /// Says the agent stops: the run takes it where it holds the operator's cancel (ADR-610).
    job_stop: Arc<AtomicBool>,
    started: mpsc::UnboundedReceiver<()>,
    /// Set once the locks are held and the worker has launched.
    locked: Arc<AtomicBool>,
    /// The start deadline, `None` for a job that is not judged by it.
    deadline: Option<u64>,
    /// The job is of the kind `actuatorTest`: once it has begun, it ends on site unless its own
    /// verdict or an operator's cancel ends it (ADR-576).
    actuator_test: bool,
}

/// What a job is run as, after the checks.
enum Prepared {
    Program {
        job: Box<Job>,
        link: LinkConfig,
        writes: bool,
        /// The program, for the journal's standing after the run.
        program: Arc<Program>,
    },
    Identification {
        plan: Box<CheckedPlan>,
    },
}

/// What failed about a job's end, for logging each kind once per job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum FailureKind {
    /// The `reported` record was not written.
    RecordReported,
    /// The append to the outbox failed.
    Append,
    /// Neither write worked and the end is kept in memory.
    KeptInMemory,
    /// The decision taken at the vehicle was not reported.
    DecisionReport,
}

/// The task's state.
struct Worker<S> {
    parts: Parts<S>,
    queue: Arc<Queue>,
    stop: Stop,
    /// Set by a run's cleanup; a stop waits for it.
    cleanup: CleanupDeadline,
    /// The jobs that wait for on-site approval.
    approvals: Arc<Approvals>,
    /// Ends the record holds unreported that were appended in this start: appended once per start,
    /// whatever becomes of their `reported` record.
    appended: Mutex<HashSet<(String, u64)>>,
    /// The failures logged at their first level, by job and kind: the repeats are `debug`.
    warned: Mutex<HashSet<(String, u64, FailureKind)>>,
    /// Ends neither recorded nor appended (both writes failed): kept here, tried again, and lost
    /// only if the agent ends first.
    in_memory: Mutex<Vec<(JobKey, JobState)>>,
    /// The held jobs whose last dequeue wrote an attempt record and ended open before their locks
    /// were asked for: their next dequeue in this process writes none (ADR-513 item 14).
    reusable: Mutex<HashSet<(String, u64)>>,
    /// The jobs whose `received` event this process appended: a queue-again appends none.
    received_sent: Mutex<HashSet<(String, u64)>>,
    /// How long a job no deadline judges waits for its locks.
    lock_wait: Duration,
}

impl<S: WorkerSupply> Worker<S> {
    async fn run(self) {
        loop {
            if self.stop.is_set() {
                break;
            }
            // The ends that could not be appended before are tried again whenever the task comes
            // here: at its start, and between two jobs.
            self.recover().await;
            let next = tokio::select! {
                biased;
                () = self.stop.requested() => break,
                next = self.next_job() => next,
            };
            let key = next.key();
            let span = match &next {
                Entry::Taken(instruction) => {
                    crate::logging::job_span(&key, &instruction.instruction().vci.0)
                }
                Entry::Held(_) => crate::logging::job_span_without_vci(&key),
            };
            self.serve(next, &key).instrument(span).await;
        }
    }

    /// The next job the queue holds, waiting for one. While it waits, what could not be appended
    /// before is tried again, and the jobs that wait for approval are queued when their deadline
    /// passes.
    async fn next_job(&self) -> Entry {
        let retry = tokio::time::sleep(OWED_RETRY);
        tokio::pin!(retry);
        loop {
            self.approvals.wake_due();
            let ready = self.queue.ready.notified();
            if let Some(next) = self.queue.next_ready() {
                return next;
            }
            let owed = !self.parts.outcomes.owed().is_empty()
                || !self.approvals.decisions.owed().is_empty()
                || self.approvals.decisions.is_poisoned()
                || !self
                    .in_memory
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_empty();
            let waiting = self.approvals.any_waiting();
            tokio::select! {
                () = ready => {}
                () = &mut retry, if owed => {
                    self.recover().await;
                    retry.as_mut().reset(tokio::time::Instant::now() + OWED_RETRY);
                }
                () = tokio::time::sleep(DEADLINE_POLL), if waiting => {}
            }
        }
    }

    /// Appends the events of the decisions whose report is owed (ADR-564), after opening their
    /// file again where a write to it failed: a decision that reached the file is then known, its
    /// event is owed and its job is woken.
    async fn report_decisions(&self) {
        let decisions = self.approvals.decisions.clone();
        if decisions.is_poisoned() {
            match tokio::task::spawn_blocking(move || decisions.reopen_if_poisoned()).await {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "the on-site decisions file cannot be opened again; it is tried again"
                ),
                Err(error) => tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "the on-site decisions file cannot be opened again; it is tried again"
                ),
            }
        }
        for decision in self.approvals.decisions.owed() {
            let key = JobKey {
                job_id: JobId(decision.job_id.clone()),
                generation: decision.generation,
            };
            let span = crate::logging::job_span_without_vci(&key);
            if let Err(error) = self.approvals.report(&decision).instrument(span).await {
                self.log_failure(
                    &key,
                    FailureKind::DecisionReport,
                    &error,
                    "the decision taken at the vehicle was not reported; it is tried again",
                );
            }
        }
    }

    /// Appends the ends the outcome record holds unreported (ADR-511 item 7), each once per start,
    /// and the ends kept in memory because neither write of them worked, after the decisions whose
    /// report is owed.
    async fn recover(&self) {
        self.report_decisions().await;
        let in_memory =
            std::mem::take(&mut *self.in_memory.lock().unwrap_or_else(|e| e.into_inner()));
        for (key, state) in in_memory {
            let span = crate::logging::job_span(&key, "");
            let recorded = self.record_end(&key, &state).instrument(span.clone()).await;
            if !self.announce(&key, &state).instrument(span).await && !recorded {
                self.keep_in_memory(key, state);
            }
        }
        for (key, state) in self.parts.outcomes.owed() {
            let span = crate::logging::job_span(&key, "");
            let id = (key.job_id.0.clone(), key.generation);
            let appended = self
                .appended
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&id);
            if appended {
                // In the outbox already: only the record of it is missing.
                self.record_reported(&key).instrument(span).await;
            } else {
                self.announce(&key, &state).instrument(span).await;
            }
        }
    }

    fn keep_in_memory(&self, key: JobKey, state: JobState) {
        let first = self.first_failure(&key, FailureKind::KeptInMemory);
        let text = "the job's end is neither recorded nor appended; it is kept in memory and tried again, and is lost if the agent ends first";
        if first {
            tracing::error!("{text}");
        } else {
            tracing::debug!("{text}");
        }
        self.in_memory
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((key, state));
    }

    /// Serves one entry and ends it. An open ending is queued again after [`REQUEUE_DELAY`], as a
    /// held job, so that it goes through the resume pass at its next dequeue (ADR-513 item 13): a
    /// job the channel took is recorded in the ledger with its envelope, which the entry keeps.
    async fn serve(&self, entry: Entry, key: &JobKey) {
        match entry {
            Entry::Taken(instruction) => {
                // The channel appended its `received` event.
                self.received_sent
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert((key.job_id.0.clone(), key.generation));
                let mode = RunMode::first(instruction.instruction().start_deadline);
                let instruction = Arc::new(*instruction);
                let ending = self.handle(&instruction, key, &mode).await;
                // The first run of a job the channel took has no attempt record to reuse.
                self.settle(key, ending, || held_of(&instruction)).await;
            }
            Entry::Held(held) => {
                let ending = self.resume(&held, key).await;
                // The attempt record of this dequeue is kept for the next one only when this one
                // ended open from a wait of ADR-513 item 13 (`resume` took the old mark out).
                {
                    let mut reusable = self.reusable.lock().unwrap_or_else(|e| e.into_inner());
                    let id = (key.job_id.0.clone(), key.generation);
                    if matches!(ending, Ending::OpenBeforeLock) {
                        reusable.insert(id);
                    } else {
                        reusable.remove(&id);
                    }
                }
                self.settle(key, ending, || held).await;
            }
        }
    }

    /// Reports the end and, when it is open, queues the job again; `held` builds the entry.
    async fn settle(&self, key: &JobKey, ending: Ending, held: impl FnOnce() -> HeldJob) {
        let requeue = matches!(ending, Ending::Open | Ending::OpenBeforeLock);
        self.finish(key, ending).await;
        if requeue {
            self.requeue_later(held());
        }
    }

    /// Queues the job again at the end of the queue after [`REQUEUE_DELAY`], on a task of its own so
    /// that the queue is not blocked; a stop cancels it, and an agent that stops holds the job
    /// open for the next start (ADR-513 item 15).
    fn requeue_later(&self, held: HeldJob) {
        if self.stop.is_set() {
            return;
        }
        let (queue, stop) = (Arc::clone(&self.queue), self.stop.clone());
        let key = Entry::held_key(&held);
        // A cancel that comes during the wait ends it. One that came before the job ended open
        // does not: the job would be served again at once, over and over, while what kept it
        // open lasts.
        let cancelled = queue.is_cancelled(&key);
        tokio::spawn(async move {
            tokio::select! {
                biased;
                () = stop.requested() => return,
                () = queue.until_cancelled(&key), if !cancelled => {}
                () = tokio::time::sleep(REQUEUE_DELAY) => {}
            }
            let mut state = queue.lock();
            if state.closed {
                return;
            }
            state.ready.push_back(Entry::Held(held));
            drop(state);
            queue.ready.notify_one();
        });
    }

    /// The checks of ADR-511 item 2 and the run, for a job whose way to start is `mode`. A failure
    /// before the run ends as `mode` says ([`RunMode::pre_run`]).
    async fn handle(
        &self,
        instruction: &Arc<VerifiedInstruction>,
        key: &JobKey,
        mode: &RunMode,
    ) -> Ending {
        let prepared = match self.prepare_job(instruction, key, mode).await {
            Ok(prepared) => prepared,
            Err(ending) => return mode.pre_run(ending),
        };
        // With the program loaded, a begun journal that only the program could read has its
        // standing (ADR-513 item 9).
        let refined = match self.refine(instruction, key, mode, &prepared).await {
            Ok(refined) => refined,
            Err(ending) => return ending,
        };
        let mode = refined.as_ref().unwrap_or(mode);
        if let Some(ending) = self.ending_by_cancel(key, mode) {
            return ending;
        }
        if refined.is_some() && self.expired(mode.deadline) {
            return mode.ended_by_expiry();
        }
        if refined.is_some()
            && let Some(ending) = self.held_past_bound(key, mode)
        {
            return ending;
        }
        if let Err(ending) = self.hold(instruction, key, mode).await {
            return ending;
        }
        self.run_job(instruction, key, prepared, mode).await
    }

    async fn prepare_job(
        &self,
        instruction: &Arc<VerifiedInstruction>,
        key: &JobKey,
        mode: &RunMode,
    ) -> Result<Prepared, Ending> {
        if self.stop.is_set() {
            return Err(Ending::Open);
        }
        // Before the program is loaded, so only where its journal does not need it to say.
        if let Some(ending) = self.ending_by_cancel(key, mode) {
            return Err(ending);
        }
        if self.expired(mode.deadline) {
            return Err(mode.ended_by_expiry());
        }
        shape(instruction)?;
        let fetched = self.fetch(instruction, key, mode).await?;
        let documents = self.read_documents(instruction, key, mode).await?;
        let plan = if instruction.instruction().kind == JobKind::Identify {
            let objects = &self.parts.objects;
            let read = || objects.read_plan(instruction, FETCH_ATTEMPTS);
            Some(self.read_object(key, mode, "the plan", read).await?)
        } else {
            None
        };
        let artifact = self.read_artifact(instruction, &fetched).await?;
        // The checks load the documents and the plan, which is work for a blocking thread.
        let first_run = mode.first_run();
        let checked = {
            let instruction = Arc::clone(instruction);
            let span = tracing::Span::current();
            tokio::task::spawn_blocking(move || {
                span.in_scope(|| prepare(&instruction, documents, plan, artifact, first_run))
            })
            .await
        };
        match checked {
            Ok(prepared) => prepared,
            Err(_) => Err(Ending::panicked()),
        }
    }

    /// Whether the start deadline has passed, judged as the channel judges it.
    /// A job that no deadline judges (`None`) is never past it.
    fn expired(&self, deadline: Option<u64>) -> bool {
        deadline.is_some_and(|deadline| {
            matches!(
                self.parts.marks.judge(&*self.parts.clock, deadline),
                Verdict::Expired { .. }
            )
        })
    }

    /// Resolves once the start deadline has passed; never for a job that no deadline judges.
    async fn deadline_passed(&self, deadline: Option<u64>) {
        if deadline.is_none() {
            std::future::pending::<()>().await;
        }
        while !self.expired(deadline) {
            tokio::time::sleep(DEADLINE_POLL).await;
        }
    }

    /// Fetches what the instruction names, again after each round the server did not answer,
    /// until the start deadline (ADR-511 items 2 and 5).
    async fn fetch(
        &self,
        instruction: &VerifiedInstruction,
        key: &JobKey,
        mode: &RunMode,
    ) -> Result<Vec<Fetched>, Ending> {
        let deadline = mode.deadline;
        loop {
            let round = self.parts.objects.fetch_all(instruction, FETCH_ATTEMPTS);
            let error = tokio::select! {
                biased;
                ending = self.interrupted(key, mode) => return Err(ending),
                done = round => match done {
                    Ok(fetched) => return Ok(fetched),
                    Err(error) => error,
                },
            };
            match fetch_class(&error) {
                FetchClass::Refused => {
                    tracing::warn!(external = external(&error), "an object was refused");
                    return Err(Ending::rejected("the server refused an object"));
                }
                FetchClass::Local => {
                    return Err(Ending::transient(
                        FailureCode::Internal,
                        "an object cannot be fetched",
                        &error,
                    ));
                }
                FetchClass::Unavailable if deadline.is_some() => {
                    tracing::warn!(
                        class = error.class(),
                        "the server did not give the job's objects; trying again"
                    );
                }
                // A job no deadline judges ends open at the wait below, with its own entry.
                FetchClass::Unavailable => {}
            }
            self.wait_unavailable(key, mode).await?;
        }
    }

    /// The wait between two rounds with a server that did not answer (ADR-504 item 7); what
    /// [`Worker::interrupted`] names ends it.
    async fn wait_unavailable(&self, key: &JobKey, mode: &RunMode) -> Result<(), Ending> {
        // A job no deadline judges gets one round: it ends open and is queued again (ADR-513
        // item 13).
        if mode.deadline.is_none() {
            tracing::warn!("the job's objects were not served in this round; the job stays open");
            return Err(Ending::OpenBeforeLock);
        }
        tokio::select! {
            biased;
            ending = self.interrupted(key, mode) => Err(ending),
            () = tokio::time::sleep(UNAVAILABLE_WAIT) => Ok(()),
        }
    }

    /// What `read` gives, read through the object source: a read the server did not answer is
    /// waited for as a fetch is, and a refusal or a local failure ends the job.
    async fn read_object<'o, T>(
        &self,
        key: &JobKey,
        mode: &RunMode,
        what: &'static str,
        read: impl Fn() -> ObjectFuture<'o, T>,
    ) -> Result<T, Ending> {
        loop {
            let error = tokio::select! {
                biased;
                ending = self.interrupted(key, mode) => return Err(ending),
                got = read() => match got {
                    Ok(got) => return Ok(got),
                    Err(error) => error,
                },
            };
            match fetch_class(&error) {
                FetchClass::Refused => {
                    tracing::warn!(what, external = external(&error), "an object was refused");
                    return Err(Ending::rejected("the server refused an object"));
                }
                FetchClass::Local => {
                    return Err(Ending::transient(
                        FailureCode::Internal,
                        "an object cannot be read",
                        &error,
                    ));
                }
                FetchClass::Unavailable => {
                    if mode.deadline.is_some() {
                        tracing::warn!(
                            what,
                            class = error.class(),
                            "the server did not give an object; trying again"
                        );
                    }
                    self.wait_unavailable(key, mode).await?;
                }
            }
        }
    }

    /// The documents the instruction names, read through the object source and nowhere else, and
    /// checked to be exactly the named set.
    async fn read_documents(
        &self,
        instruction: &VerifiedInstruction,
        key: &JobKey,
        mode: &RunMode,
    ) -> Result<Vec<JobDocument>, Ending> {
        let named = &instruction.instruction().document_hashes;
        let mut documents = Vec::with_capacity(named.len());
        for digest in named {
            let objects = &self.parts.objects;
            let read = || objects.read_document(instruction, digest, FETCH_ATTEMPTS);
            let bytes = self.read_object(key, mode, "a document", read).await?;
            // The load checks the whole document, so it runs on a blocking thread.
            let document = match tokio::task::spawn_blocking(move || JobDocument::new(bytes)).await
            {
                Ok(Ok(document)) => document,
                Ok(Err(error)) => {
                    return Err(Ending::precondition(
                        FailureCode::JobRefused,
                        "a document does not load",
                        &error,
                    ));
                }
                Err(_) => return Err(Ending::panicked()),
            };
            documents.push(document);
        }
        if !held_equals_named(named, &documents) {
            return Err(Ending::precondition(
                FailureCode::Internal,
                "the documents held are not the documents named",
                &HeldSetDiffers,
            ));
        }
        Ok(documents)
    }

    /// The artifact the instruction names, from the cache, when it names one.
    async fn read_artifact(
        &self,
        instruction: &VerifiedInstruction,
        fetched: &[Fetched],
    ) -> Result<Option<([u8; 32], Artifact)>, Ending> {
        let Some(hash) = instruction.instruction().artifact_hash else {
            return Ok(None);
        };
        let Some(path) = fetched
            .iter()
            .find(|object| object.kind == ObjectKind::Artifact)
            .map(|object| object.path.clone())
        else {
            return Err(Ending::transient(
                FailureCode::Internal,
                "the artifact is not in the cache",
                &ArtifactMissing,
            ));
        };
        let read = tokio::task::spawn_blocking(move || Artifact::read(&path));
        let artifact = tokio::select! {
            biased;
            () = self.stop.requested() => return Err(Ending::Open),
            read = read => read,
        };
        match artifact {
            Ok(Ok(artifact)) => Ok(Some((hash, artifact))),
            // The agent's own cache: a read that fails is its fault, not the job's data.
            Ok(Err(error)) => Err(Ending::transient(
                FailureCode::Internal,
                "the artifact cannot be read",
                &error,
            )),
            Err(error) => Err(Ending::transient(
                FailureCode::Internal,
                "the artifact's read failed",
                &error,
            )),
        }
    }

    /// Finds the VCI, runs the job on it and maps the end.
    async fn run_job(
        &self,
        instruction: &VerifiedInstruction,
        key: &JobKey,
        prepared: Prepared,
        mode: &RunMode,
    ) -> Ending {
        let named = instruction.instruction();
        let deadline = mode.deadline;
        // The lookup reads the registration definitions, the directory is probed and the log's
        // directory is made: one blocking section.
        let identifies = matches!(prepared, Prepared::Identification { .. });
        let (vcis, journal_dir) = (
            Arc::clone(&self.parts.vcis),
            Arc::clone(&self.parts.journal_dir),
        );
        let (vci, log_key, span) = (named.vci.0.clone(), key.clone(), tracing::Span::current());
        let found = tokio::task::spawn_blocking(move || {
            span.in_scope(|| {
                let route = vcis.find(&vci).map_err(|error| shell_ending(&error))?;
                let dir = journal_dir().map_err(|error| {
                    Ending::transient(
                        FailureCode::Internal,
                        "the journal directory is unusable",
                        &error,
                    )
                })?;
                let comm_log = identifies
                    .then(|| CommLogSetup::for_run_key(dir.clone(), log_key))
                    .transpose()
                    .map_err(|error| {
                        Ending::transient(
                            FailureCode::Internal,
                            "the communication log's directory is unusable",
                            &error,
                        )
                    })?;
                Ok((route, dir, comm_log))
            })
        })
        .await;
        let (route, dir, comm_log) = match found {
            Ok(Ok(found)) => found,
            Ok(Err(ending)) => return mode.pre_run(ending),
            Err(_) => return Ending::panicked(),
        };
        let shell = VciShell {
            vci: named.vci.0.clone(),
            mode: self.parts.mode,
            route,
        };
        let (mut watched, first) = self.watch(key, deadline, mode);
        watched.actuator_test = named.kind == JobKind::ActuatorTest;
        let lock_cancel = Arc::clone(&watched.lock_cancel);
        let job_cancel = Arc::clone(&watched.job_cancel);
        let job_stop = Arc::clone(&watched.job_stop);
        let locked = Arc::clone(&watched.locked);
        match prepared {
            Prepared::Program {
                job,
                link,
                writes,
                program,
            } => {
                let setup = JournalSetup {
                    dir: dir.clone(),
                    key: key.clone(),
                    sources: ServiceSources::default(),
                    vin: named.vin.as_ref().map(|vin| Vin::new(vin.0.clone())),
                    // The version the artifact's image installs (ADR-268, ADR-534): the first
                    // run records it and a resume compares it with the journal's.
                    intended_software_version: named.intended_software_version.clone(),
                };
                let job = job.with_cancel(job_cancel).with_stop(job_stop);
                let cleanup = self.cleanup.clone();
                let resume = mode.resume;
                let supply = Arc::clone(&self.parts.workers);
                let run = async move {
                    run_on_vci_with(
                        &*supply,
                        shell,
                        writes,
                        lock_cancel,
                        move |source, vci, margins, guards| async move {
                            locked.store(true, Ordering::Relaxed);
                            let job = job
                                .with_vci(vci)
                                .with_vci_margins(margins)
                                .with_cleanup_deadline(cleanup);
                            let JobRun {
                                result,
                                guards,
                                comm_log,
                            } = if resume {
                                resume_program_journaled(
                                    source,
                                    &link,
                                    job,
                                    JobLimits::default(),
                                    setup,
                                    guards,
                                    Some(first),
                                )
                                .await
                            } else {
                                run_program_journaled(
                                    source,
                                    &link,
                                    job,
                                    JobLimits::default(),
                                    setup,
                                    guards,
                                    Some(first),
                                )
                                .await
                            };
                            (result, guards, comm_log)
                        },
                    )
                    .await
                };
                let standing_key = key.clone();
                let first_run = mode.first_run();
                self.supervise(
                    key,
                    run,
                    watched,
                    mode,
                    move || JournalReading::read(&dir, &standing_key, &program, first_run),
                    |state: &VmState| vm_state_json(state),
                )
                .await
            }
            Prepared::Identification { plan } => {
                let comm_log =
                    comm_log.expect("the section above made the log of an identification");
                let supply = Arc::clone(&self.parts.workers);
                let run = async move {
                    run_on_vci_with(
                        &*supply,
                        shell,
                        false,
                        lock_cancel,
                        move |source, vci, margins, guards| async move {
                            locked.store(true, Ordering::Relaxed);
                            let run = run_identification(
                                source,
                                *plan,
                                JobLimits::default(),
                                guards,
                                Some(comm_log),
                                Some(vci),
                                // A hardware profile's, when the supply gives them.
                                margins,
                                job_cancel,
                                Some(first),
                            )
                            .await;
                            (run.result, run.guards, run.comm_log)
                        },
                    )
                    .await
                };
                // An identification run keeps no journal.
                self.supervise(
                    key,
                    run,
                    watched,
                    mode,
                    || JournalStanding::Clean,
                    |report: &IdentificationReport| {
                        serde_json::to_string(report).map_err(ResultJsonError::Encode)
                    },
                )
                .await
            }
        }
    }

    /// What [`Worker::supervise`] watches a run of `key` by, and the hook the run calls at its
    /// first step.
    fn watch(&self, key: &JobKey, deadline: Option<u64>, mode: &RunMode) -> (Watched, FirstStep) {
        // Neither a cleanup after a restart nor a run that holds the cancel is kept from its
        // first step by it (ADR-605, ADR-610).
        let outlives_cancel = mode.cleans_up() || mode.holds_cancel();
        let (first_step, started) = mpsc::unbounded_channel::<()>();
        let gate = Arc::new(StartGate::new());
        let (queue, hook_key) = (Arc::clone(&self.queue), key.clone());
        let first = first_step_hook(
            Arc::clone(&gate),
            first_step,
            self.parts.marks.clone(),
            Arc::clone(&self.parts.clock),
            deadline,
            move || !outlives_cancel && queue.is_cancelled(&hook_key),
        );
        let watched = Watched {
            gate,
            lock_cancel: Arc::new(AtomicBool::new(false)),
            job_cancel: Arc::new(AtomicBool::new(false)),
            job_stop: Arc::new(AtomicBool::new(false)),
            started,
            locked: Arc::new(AtomicBool::new(false)),
            deadline,
            actuator_test: false,
        };
        (watched, first)
    }

    /// Runs `run` as a task of its own and watches it: `running` once its first step begins, the
    /// start deadline while it has not (it cancels the wait for the locks and the launch, and
    /// the first step then refuses to begin; a job that has begun is not ended by it), the stop at
    /// any time. A stop cancels the job and the
    /// shell, and the run is awaited for [`RUN_STOP_BOUND`] so that its worker stops, its locks are
    /// released and a run that ended `Ok` is reported; only a run that does not end in time is
    /// dropped, and its job stays open. An operator's cancel sets the same two flags and has no
    /// such bound: a run that holds it through a section runs on until the section ends
    /// (ADR-568). For a run that resumes with a section pass open, the cancel sets only the
    /// job's flag, so that the wait for the locks is not cut (ADR-610). An actuator test that began ends on site unless its own verdict or an
    /// operator's cancel ends it (ADR-576). A run whose journal, read with `journal` at its end,
    /// holds a section pass left open ends as [`job_report::ended_with_open_pass`] says
    /// (ADR-608).
    async fn supervise<T: Send + 'static, J: Into<JournalReading> + Send + 'static>(
        &self,
        key: &JobKey,
        run: impl Future<Output = Result<ShellRun<T>, VciShellError>> + Send + 'static,
        watched: Watched,
        mode: &RunMode,
        journal: impl FnOnce() -> J + Send + 'static,
        to_json: impl FnOnce(&T) -> Result<String, ResultJsonError>,
    ) -> Ending {
        let Watched {
            gate,
            lock_cancel,
            job_cancel,
            job_stop,
            mut started,
            locked,
            deadline,
            actuator_test,
        } = watched;
        let holds = mode.holds_cancel();
        let cancel_run = || {
            if !holds {
                lock_cancel.store(true, Ordering::Relaxed);
            }
            job_cancel.store(true, Ordering::Relaxed);
        };
        let end_run = || {
            job_stop.store(true, Ordering::Relaxed);
            lock_cancel.store(true, Ordering::Relaxed);
            job_cancel.store(true, Ordering::Relaxed);
        };
        // A cancel that is already in is set before the run can take a step; a cleanup after a
        // restart is not cancelled.
        let outlives_cancel = mode.cleans_up();
        let mut cancel_seen = !outlives_cancel && self.queue.is_cancelled(key);
        if cancel_seen {
            cancel_run();
        }
        let mut run = tokio::spawn(run);
        let mut announced = false;
        let mut watching = true;
        let mut cut = false;
        let mut deadline_seen = false;
        let mut stopping = false;
        let mut dropped = false;
        // A job no deadline judges waits for its locks for a bound, and then ends open.
        let mut lock_bound_seen = deadline.is_some();
        let mut lock_timed_out = false;
        let lock_bound = tokio::time::sleep(self.lock_wait);
        tokio::pin!(lock_bound);
        let deadline_watch = self.deadline_passed(deadline);
        tokio::pin!(deadline_watch);
        let stop_bound = tokio::time::sleep(RUN_STOP_BOUND);
        tokio::pin!(stop_bound);
        let joined = loop {
            tokio::select! {
                biased;
                joined = &mut run => break joined,
                message = started.recv(), if watching => {
                    watching = false;
                    if message.is_some() {
                        announced = true;
                        self.report_running(key).await;
                    }
                }
                () = self.queue.until_cancelled(key), if !cancel_seen && !outlives_cancel => {
                    cancel_seen = true;
                    cancel_run();
                }
                () = &mut deadline_watch, if !deadline_seen => {
                    deadline_seen = true;
                    // A job that has begun is past its deadline's reach.
                    cut = gate.cut();
                    if cut {
                        lock_cancel.store(true, Ordering::Relaxed);
                    }
                }
                () = &mut lock_bound, if !lock_bound_seen => {
                    lock_bound_seen = true;
                    // Cut the gate only while the job waits for its locks or its worker: a job
                    // past them goes on, and one that has begun is not touched.
                    if !locked.load(Ordering::Relaxed) && gate.cut() {
                        lock_timed_out = true;
                        lock_cancel.store(true, Ordering::Relaxed);
                    }
                }
                () = self.stop.requested(), if !stopping => {
                    stopping = true;
                    end_run();
                    stop_bound.as_mut().reset(tokio::time::Instant::now() + RUN_STOP_BOUND);
                }
                () = &mut stop_bound, if stopping && !dropped => {
                    if let Some(until) = self.cleanup.wait_until(RUN_STOP_BOUND) {
                        stop_bound.as_mut().reset(until);
                        continue;
                    }
                    dropped = true;
                    tracing::warn!("the run did not end within the bound of a stop; it is dropped and the job stays open");
                    run.abort();
                }
            }
        };
        // A run that ended before the loop saw its first step still began: `running` comes
        // before its end.
        let began_now = announced || started.try_recv().is_ok();
        if !announced && began_now {
            self.report_running(key).await;
        }
        // Whatever end a cancel gives here, `finish` reports nothing but `completed` while the
        // agent stops, so a stop leaves a cancelled job open and the server sends the cancel
        // again.
        let cancelled = self.queue.is_cancelled(key);
        // Once an actuator test has begun, an end that is not its own says nothing of the
        // outputs: it ends as a restart would end it (design 5.5, ADR-576).
        // A cleanup after a restart gives its own end; a failure before it says nothing of what
        // is held.
        let interrupts = actuator_test && began_now && !outlives_cancel;
        let panicked = |standing: Option<&JournalStanding>, open_pass: bool| {
            if outlives_cancel {
                tracing::warn!("a cleanup after a restart panicked; the job stays open");
                Ending::Open
            } else if let Some(standing) = standing.filter(|standing| standing.keeps_own_end()) {
                // A decision journaled before the panic stands; what is held is given back by a
                // later run.
                tracing::error!("the job's run task panicked; its journal settles the end");
                match standing {
                    JournalStanding::Decided(_) => {
                        resume::settled_ending(standing).unwrap_or(Ending::Open)
                    }
                    _ => Ending::Open,
                }
            } else if interrupts {
                tracing::warn!("an actuator test was interrupted; its run task panicked");
                Ending::state(job_report::actuator_test_interrupted())
            } else if open_pass {
                tracing::error!("the job's run task panicked with a section pass left open");
                Ending::state(job_report::failed_in_section())
            } else {
                Ending::panicked()
            }
        };
        // The journal is read on a blocking thread.
        let read_journal = move || {
            let span = tracing::Span::current();
            tokio::task::spawn_blocking(move || span.in_scope(|| journal().into()))
        };
        match joined {
            Err(error) if error.is_cancelled() => Ending::Open,
            Err(_) => {
                let read: Option<JournalReading> = read_journal().await.ok();
                let open_pass = read.as_ref().and_then(|read| read.section_open);
                panicked(
                    read.as_ref().map(|read| &read.standing),
                    open_pass.unwrap_or(mode.in_open_section()),
                )
            }
            Ok(Err(VciShellError::Cancelled)) => {
                if cancelled && let Some(state) = mode.ended_by_cancel() {
                    Ending::state(state)
                } else if cut && !stopping {
                    mode.ended_by_expiry()
                } else {
                    // A wait for the locks that reached its bound never held them: it is before
                    // the locks, and its attempt record is reused (ADR-513 item 14).
                    if lock_timed_out {
                        tracing::warn!(
                            "the locks were not free within the bound; the job stays open"
                        );
                        Ending::OpenBeforeLock
                    } else {
                        Ending::Open
                    }
                }
            }
            Ok(Err(error)) => mode.pre_run(shell_ending(&error)),
            Ok(Ok(run)) => {
                let ShellRun {
                    result,
                    comm_log,
                    worker_end,
                } = run;
                log_run_end(&comm_log, &worker_end);
                if lock_timed_out && matches!(result, Err(JobError::StartDeadlinePassed)) {
                    tracing::warn!("the locks were not free within the bound; the job stays open");
                    return Ending::OpenBeforeLock;
                }
                // A begun job whose run failed before its first step (a link that did not open,
                // a journal in use) is a transient failure before the run (ADR-513 item 11). A
                // refusal every resume would meet again ends by the standing, below, and so does
                // a panic of the job's thread with a pass open, which is not tried again
                // (ADR-608).
                if let Err(error) = &result
                    && !began_now
                    && !mode.first_run()
                    && !matches!(error, JobError::StartDeadlinePassed)
                    && !(mode.in_open_section() && matches!(error, JobError::Panicked))
                    && !(cancelled && matches!(error, JobError::Cancelled))
                    && !job_report::repeats_on_every_resume(error)
                {
                    tracing::warn!(
                        external = external(error),
                        "the resumed run failed before its first step; the job stays open"
                    );
                    return Ending::Open;
                }
                // The standing does not decide an `Ok` run's outcome, so a read that fails
                // leaves a finished run `completed`.
                let read: JournalReading = match read_journal().await {
                    Ok(read) => read,
                    Err(error) if result.is_ok() => {
                        tracing::warn!(
                            error = &error as &dyn std::error::Error,
                            "the journal's standing could not be read; the finished run is reported all the same"
                        );
                        JournalStanding::Clean.into()
                    }
                    Err(_) => return panicked(None, mode.in_open_section()),
                };
                // A journal that was not read says no more of its sections than it did before
                // the run.
                let open_pass = read.section_open.unwrap_or(mode.in_open_section());
                let standing = read.standing;
                // An operator's cancel is not resumed, and one taken at a run's interruptible
                // point does not end it on site only because a resume could not go on from there.
                if cancelled
                    && matches!(result, Err(JobError::Cancelled))
                    && let Some(state) = standing.ended_by_run_cancel(began_now)
                {
                    // An actuator test that gave back all it held is not a section left half
                    // done (ADR-608).
                    return Ending::state(
                        if interrupts && open_pass && state == JobState::Cancelled {
                            job_report::interrupted_outputs_returned()
                        } else {
                            job_report::cancel_end(state, open_pass)
                        },
                    );
                }
                let mut outcome = job_report::outcome(&result, mode.first_run(), &standing);
                if open_pass {
                    outcome = job_report::ended_with_open_pass(
                        outcome,
                        &result,
                        &standing,
                        mode.first_run(),
                        began_now,
                        cancelled,
                    );
                }
                match outcome {
                    JobOutcome::Terminal(JobState::Completed) => {
                        let value = result.as_ref().ok();
                        let bytes = value.map(to_json).and_then(|json| match json {
                            Ok(json) => Some(json.into_bytes()),
                            Err(error) => {
                                tracing::warn!(
                                    error = &error as &dyn std::error::Error,
                                    "the job's result cannot be written; none is enqueued"
                                );
                                None
                            }
                        });
                        Ending::Ended {
                            state: JobState::Completed,
                            result: bytes,
                        }
                    }
                    // The verdicts that stand are the ones a restart lets stand (the journal's
                    // decision), and an operator's cancel at an interruptible point.
                    // A run that could not give back what it held ends on site, and the job's
                    // end already says so.
                    JobOutcome::Terminal(state)
                        if matches!(
                            result,
                            Err(JobError::OnSiteInterventionRequired(
                                OnSiteReason::ControlsNotReturned
                            ))
                        ) =>
                    {
                        Ending::state(state)
                    }
                    JobOutcome::Terminal(state)
                        if interrupts
                            && !(cancelled && state == JobState::Cancelled)
                            && !matches!(standing, JournalStanding::Decided(_))
                            && !matches!(
                                result,
                                Err(JobError::ProcedureFailed { .. }
                                    | JobError::IdentityMismatch { .. })
                            ) =>
                    {
                        tracing::warn!(
                            ?state,
                            external = result.as_ref().err().map(external),
                            "an actuator test was interrupted"
                        );
                        Ending::state(job_report::interrupted_outputs_returned())
                    }
                    // A run that left the job to be resumed is not resumed: an actuator test
                    // is never run again (ADR-576). A journal fault stays open, since the
                    // journal's decision may not be durable.
                    JobOutcome::Open
                        if interrupts && !matches!(result, Err(JobError::Journal(_))) =>
                    {
                        tracing::warn!("an actuator test was interrupted");
                        Ending::state(job_report::interrupted_outputs_returned())
                    }
                    JobOutcome::Terminal(state) => Ending::state(state),
                    JobOutcome::Open | JobOutcome::None => Ending::Open,
                }
            }
        }
    }

    /// Reports `running` once; a failure is the log's.
    async fn report_running(&self, key: &JobKey) {
        if let Err(error) = self
            .parts
            .outbox
            .append_job_state(EventKind::Other, key.job_id.0.clone(), JobState::Running)
            .await
        {
            tracing::warn!(
                error = &error as &dyn std::error::Error,
                "the running event was not appended"
            );
        }
    }

    /// The end of a job: the result (for `Ok`), the record's `ended`, the outbox append, the
    /// record's `reported`. While the agent stops nothing terminal is reported, except `completed`.
    /// An end that is neither recorded nor appended is kept in memory and tried again.
    async fn finish(&self, key: &JobKey, ending: Ending) {
        let (state, result) = match ending {
            Ending::Ended { state, result } => (state, result),
            Ending::Transient(state) => (state, None),
            Ending::Dropped => {
                self.queue.forget_cancel(key);
                return;
            }
            Ending::Open | Ending::OpenBeforeLock | Ending::AwaitingApproval => return,
        };
        if self.stop.is_set() && state != JobState::Completed {
            return;
        }
        if let Some(bytes) = result
            && let Err(error) = self.parts.uploads.enqueue_result(key.clone(), bytes).await
        {
            tracing::warn!(
                error = &error as &dyn std::error::Error,
                "the job's result was not enqueued; its state is reported all the same"
            );
        }
        let recorded = self.record_end(key, &state).await;
        if !self.announce(key, &state).await && !recorded {
            self.keep_in_memory(key.clone(), state);
        }
        // The job has ended: its cancel has nothing left to do.
        self.queue.forget_cancel(key);
    }

    /// Makes the end durable in the outcome record; false when that failed.
    async fn record_end(&self, key: &JobKey, state: &JobState) -> bool {
        let (ended_key, ended_state) = (key.clone(), state.clone());
        match self
            .record(move |record| record.ended(&ended_key, &ended_state))
            .await
        {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "the job's end was not recorded; it is reported all the same"
                );
                false
            }
        }
    }

    /// Records that the end of `key` is in the outbox. A failure is logged once and the end is not
    /// appended again in this start.
    async fn record_reported(&self, key: &JobKey) {
        let reported = key.clone();
        if let Err(error) = self.record(move |record| record.reported(&reported)).await {
            self.log_failure(
                key,
                FailureKind::RecordReported,
                &error,
                "the job's report was not recorded; it is appended again at the next start",
            );
        }
    }

    /// Whether this is the first failure of `kind` for the job in this start.
    fn first_failure(&self, key: &JobKey, kind: FailureKind) -> bool {
        self.warned
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((key.job_id.0.clone(), key.generation, kind))
    }

    /// Logs a failure at `warn` the first time for a job and kind in this start and at `debug`
    /// after.
    fn log_failure(
        &self,
        key: &JobKey,
        kind: FailureKind,
        error: &(dyn std::error::Error + 'static),
        text: &str,
    ) {
        if self.first_failure(key, kind) {
            tracing::warn!(error, "{text}");
        } else {
            tracing::debug!(error, "{text}");
        }
    }

    /// Appends the terminal `state` to the outbox and records that it is there; true when the
    /// append worked. An append that fails leaves the end owed (in the record, or in memory).
    async fn announce(&self, key: &JobKey, state: &JobState) -> bool {
        match self
            .parts
            .outbox
            .append_job_state(EventKind::Other, key.job_id.0.clone(), state.clone())
            .await
        {
            Ok(_) => {
                self.appended
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert((key.job_id.0.clone(), key.generation));
                self.record_reported(key).await;
                true
            }
            Err(error) => {
                self.log_failure(
                    key,
                    FailureKind::Append,
                    &error,
                    "the job's end was not appended; it is tried again",
                );
                false
            }
        }
    }

    /// A call on the outcome record on a blocking task; a poisoned record is opened again first.
    async fn record<R: Send + 'static>(
        &self,
        call: impl FnOnce(&OutcomeRecord) -> Result<R, RecordError> + Send + 'static,
    ) -> Result<R, RecordError> {
        let record = self.parts.outcomes.clone();
        tokio::task::spawn_blocking(move || {
            record.reopen_if_poisoned()?;
            call(&record)
        })
        .await
        .unwrap_or(Err(RecordError::Io(std::io::ErrorKind::Other)))
    }
}

/// The held job a job the channel took becomes when its end is open: the ledger recorded it with
/// this envelope before the channel handed it over, so the resume pass finds it as it would after
/// a restart.
fn held_of(instruction: &VerifiedInstruction) -> HeldJob {
    let named = instruction.instruction();
    HeldJob {
        job_id: named.job_id.0.clone(),
        generation: named.ownership_generation,
        envelope: instruction.envelope().to_vec(),
    }
}

fn job_key(instruction: &VerifiedInstruction) -> JobKey {
    let named = instruction.instruction();
    JobKey {
        job_id: JobId(named.job_id.0.clone()),
        generation: named.ownership_generation,
    }
}

/// The checks of the instruction's own shape, before any fetch (ADR-511 item 2.1).
fn shape(instruction: &VerifiedInstruction) -> Result<(), Ending> {
    let named = instruction.instruction();
    // No step of the agent takes a second person's approval (ADR-564).
    if named.confirmation_level == ConfirmationLevel::TwoPerson {
        return Err(Ending::rejected(
            "the agent cannot take a two-person approval",
        ));
    }
    if named.kind != JobKind::Identify {
        return match named.document_hashes.len() {
            1 => Ok(()),
            _ => Err(Ending::rejected(
                "an instruction other than identification must name exactly one document",
            )),
        };
    }
    if named.plan_hash.is_none() {
        return Err(Ending::rejected(
            "an identification instruction names no plan hash",
        ));
    }
    Ok(())
}

/// Whether the documents held are exactly the documents named: every held document's hash is
/// named and every named hash is held.
fn held_equals_named(named: &[[u8; 32]], held: &[JobDocument]) -> bool {
    let mut held: Vec<[u8; 32]> = held.iter().map(JobDocument::sha256).collect();
    held.sort_unstable();
    let mut named = named.to_vec();
    named.sort_unstable();
    held == named
}

#[derive(Debug, thiserror::Error)]
#[error("the documents read are not the set the instruction names")]
struct HeldSetDiffers;

#[derive(Debug, thiserror::Error)]
#[error("the fetch gave no artifact the instruction names")]
struct ArtifactMissing;

/// The checks that follow the fetch (ADR-511 item 2.4 and 2.5): the kind against the document,
/// the plan against the plan hash, the build's policy.
fn prepare(
    instruction: &VerifiedInstruction,
    mut documents: Vec<JobDocument>,
    plan: Option<PlanObjects>,
    artifact: Option<([u8; 32], Artifact)>,
    first_run: bool,
) -> Result<Prepared, Ending> {
    let named = instruction.instruction();
    if let Some(objects) = plan {
        let loaded =
            load_plan(&objects.plan, &objects.documents, Some(instruction)).map_err(|error| {
                match error {
                    // The instruction vouches for another plan than the one the source gave.
                    PlanRefused::PlanHashMismatch
                    | PlanRefused::InstructionNamesNoPlan
                    | PlanRefused::InstructionNotIdentify => {
                        tracing::warn!(
                            external = external(&error),
                            "the plan is not the named one"
                        );
                        Ending::rejected("the plan's hash differs from the instruction's")
                    }
                    other => Ending::precondition(
                        FailureCode::JobRefused,
                        "the plan does not load",
                        &other,
                    ),
                }
            })?;
        let plan = check_plan(&loaded).map_err(|error| {
            Ending::precondition(FailureCode::JobRefused, "the plan is refused", &error)
        })?;
        return Ok(Prepared::Identification {
            plan: Box::new(plan),
        });
    }
    let document = documents
        .pop()
        .expect("the shape check left exactly one document for a program job");
    let mut job = Job::from_document(document).map_err(|error| {
        Ending::precondition(
            FailureCode::JobRefused,
            "the document does not load",
            &error,
        )
    })?;
    // The kind the caller named and the author's declaration agree, or nothing is sent
    // (design 5.1, 6.8 axis 3, ADR-576).
    if job.program().actuator_test != (named.kind == JobKind::ActuatorTest) {
        return Err(Ending::rejected(
            "the job's kind and the program's actuator-test mark disagree",
        ));
    }
    // The program writes, or is not provably read-only: a kind that is read-only refuses it,
    // before the policy and before any link (ADR-511 item 3).
    let writes = job.writes();
    if writes
        && matches!(
            named.kind,
            JobKind::Acquire | JobKind::MonitorSession | JobKind::MonitorCapture
        )
    {
        return Err(Ending::rejected(
            "a read-only job names a document that writes",
        ));
    }
    if let Some((hash, artifact)) = artifact {
        job = job.with_artifact(hash, artifact);
    }
    if let Err(error) = check_job(&job, policy::build_ceiling()) {
        tracing::warn!(external = external(&error), "the job is refused");
        // A run that fails before anything is sent: the mapping of the ending is the run's
        // (ADR-475).
        return Err(
            match job_report::outcome::<VmState>(&Err(error), first_run, &JournalStanding::Clean) {
                JobOutcome::Terminal(state) => Ending::state(state),
                JobOutcome::Open | JobOutcome::None => Ending::Open,
            },
        );
    }
    let link = job.declared_link().map_err(|error| {
        Ending::precondition(
            FailureCode::JobRefused,
            "the document declares no usable link",
            &error,
        )
    })?;
    // One program per job, copied for the journal's standing after the run.
    let program = Arc::new(job.program().clone());
    Ok(Prepared::Program {
        job: Box::new(job),
        link,
        writes,
        program,
    })
}

/// How a failure of the VCI shell ends the job.
fn shell_ending(error: &VciShellError) -> Ending {
    match error {
        VciShellError::UnknownVci { .. } | VciShellError::AmbiguousVci { .. } => {
            Ending::precondition(
                FailureCode::LinkNotOpened,
                "the VCI cannot be reached",
                error,
            )
        }
        // The definitions may be readable, and the worker may launch, at a later attempt.
        VciShellError::Lookup { .. } | VciShellError::Launch(_) => Ending::transient(
            FailureCode::LinkNotOpened,
            "the VCI cannot be reached",
            error,
        ),
        VciShellError::Guards(_) | VciShellError::GuardsTask(_) => Ending::transient(
            FailureCode::Internal,
            "the job's locks cannot be taken",
            error,
        ),
        // The callers that can see a cancel decide what it means.
        VciShellError::Cancelled => Ending::Open,
    }
}

/// What the log says of how a run's worker and communication log ended.
fn log_run_end(comm_log: &CommLogStatus, worker_end: &WorkerEnd) {
    if let CommLogStatus::Incomplete(incomplete) = comm_log {
        tracing::warn!(?incomplete, "the communication log is incomplete");
    }
    match worker_end {
        WorkerEnd::Exited => {}
        WorkerEnd::Killed => tracing::warn!("the worker did not stop in time and was killed"),
        WorkerEnd::NotClean(error) => tracing::warn!(
            external = external(error),
            "the worker did not stop cleanly"
        ),
        WorkerEnd::MayStillHold(error) => tracing::error!(
            external = external(error),
            "the worker may still hold the VCI; its locks stay held"
        ),
        WorkerEnd::NotOwned {
            link_unconfirmed: false,
        } => {}
        WorkerEnd::NotOwned {
            link_unconfirmed: true,
        } => tracing::error!(
            "the job did not confirm its link closed on a worker it does not own; its locks stay \
             held"
        ),
    }
}

impl Ending {
    /// A run task that panicked.
    fn panicked() -> Self {
        // The panic's own message is not logged: it may carry text of the job's data.
        tracing::error!("the job's run task panicked");
        Ending::state(JobState::Failed {
            code: FailureCode::Internal,
            detail: "the run task failed".to_owned(),
            procedure_code: None,
        })
    }
}

mod approval;
use approval::Approvals;
pub use approval::{DecideError, TokenFault, Unavailability};

mod cancel;
pub mod listener;

mod resume;
use resume::RunMode;
pub use resume::{Resume, Trust};

#[cfg(test)]
mod tests;
