//! The jobs a restarted agent holds (ADR-513): what the intake needs to run them again, and the
//! checks a held job passes at its dequeue before it is handled like any other.
//!
//! A held job is queued at the start with its recorded envelope. At its dequeue the intake
//! checks, in this order (ADR-513 item 3): the job is still held; the envelope verifies again
//! under the registration record's key and names the recorded job and generation; the issue-time
//! mark is raised and synced; an actuator test that had begun ends here unless its journal holds
//! an open control entry, which its run then gives back and does nothing else: by the journal's
//! verdict, else `failed` with `interruptedOutputsReturned`, or `needsOnSiteRecovery` when the
//! journal cannot be read (ADR-576, ADR-606); the operator is accepted ([`crate::operator_policy`]); the
//! journal's standing without the program ([`JournalStanding::without_program`]); the start
//! deadline, where the program starts from its first instruction; the bound on attempts without
//! progress ([`crate::resume_attempts`]); the `received` event, for a job that has not begun; the
//! attempt record. A job refused at the vehicle ends `cancelled` right after the first check, and a
//! dequeue that puts a job back to wait for its on-site approval has its attempt taken back
//! (ADR-564). Then the checks of the
//! intake's own order and the run follow, with the run's way
//! to start ([`RunMode`]). A refusal ends by the journal's standing ([`ended_by_standing`]).

use std::path::PathBuf;

use shared_crypto::PublicKey;

use super::*;
use crate::job_report::{JournalVerdict, ended_by_standing};
use crate::journal::{Journal, JournalError};
use crate::on_site_decisions::OnSiteDecisions;
use crate::operator_policy::OperatorPolicy;
use crate::outbox::Kind;
use crate::restart;
use crate::resume_attempts::{AttemptError, ResumeAttempts};

/// How many attempts in a row, with no progress, a held job gets before it ends (ADR-513 item 14).
const MAX_ATTEMPTS: u32 = 5;

/// What the agent trusts when it checks a recorded instruction again: the registration record's.
pub struct Trust {
    /// The instruction key the record names.
    pub instruction_key: PublicKey,
    pub agent_id: String,
    /// The registered owner.
    pub owner_id: String,
    /// The preset's name, which decides who may ask the agent for a job (design 6.6).
    pub preset: String,
}

/// Prints nothing of the record: the owner and the agent ID stay out of anything that formats it.
impl std::fmt::Debug for Trust {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Trust").finish_non_exhaustive()
    }
}

/// What the intake runs the jobs held at its start with.
pub struct Resume {
    /// The jobs the ledger holds, in its order; the intake takes them when it starts.
    pub held: Vec<HeldJob>,
    /// The ledger, which says whether a held job is still the highest generation.
    pub ledger: ReceivedJobs,
    pub attempts: ResumeAttempts,
    /// The decisions taken at the vehicle (ADR-564).
    pub decisions: OnSiteDecisions,
    pub trust: Arc<Trust>,
}

#[cfg(test)]
impl Resume {
    /// A resume with `held`, over `ledger` and a new attempts file in `dir`, trusting `key`.
    pub(crate) fn for_test(
        ledger: ReceivedJobs,
        dir: &std::path::Path,
        agent_id: &str,
        key: PublicKey,
        held: Vec<HeldJob>,
    ) -> Resume {
        Resume {
            held,
            ledger,
            attempts: ResumeAttempts::open_in(dir, agent_id).unwrap(),
            decisions: OnSiteDecisions::open_in(dir, agent_id).unwrap(),
            trust: Arc::new(Trust {
                instruction_key: key,
                agent_id: agent_id.to_owned(),
                owner_id: "operator".to_owned(),
                preset: "personal".to_owned(),
            }),
        }
    }
}

impl std::fmt::Debug for Resume {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Resume")
            .field("held", &self.held.len())
            .finish_non_exhaustive()
    }
}

/// What the journal of a held job says, read without the program (ADR-513 item 8).
pub(super) struct Probe {
    /// The journal exists: the run goes on from it, as a resume does.
    pub(super) exists: bool,
    pub(super) begun: bool,
    /// The resume total, `None` when there is no journal: what an attempt is counted against.
    pub(super) baseline: Option<u64>,
    /// `None` when only the program can tell.
    pub(super) standing: Option<JournalStanding>,
    /// Whether the run was interrupted in a section that may not be interrupted, `None` when
    /// only the program can tell.
    pub(super) in_section: Option<bool>,
}

/// What an operator's cancel does to a job that is not running.
#[derive(Debug, PartialEq)]
pub(super) enum ByCancel {
    /// It ends the job in this state, with nothing more sent.
    Ends(JobState),
    /// The journal holds a section pass open: the job is resumed, and the run takes the cancel
    /// once the pass is left.
    Held,
    /// Only the program, or the run's cleanup, can tell.
    Unknown,
}

/// How a run starts: from a new journal or from the one that exists, which of the job's checks the
/// start deadline judges, and how a failure before the run ends.
pub(super) struct RunMode {
    /// The run goes on from a journal that exists (`resume_program_journaled`).
    pub(super) resume: bool,
    pub(super) begun: bool,
    pub(super) standing: Option<JournalStanding>,
    /// Whether the run was interrupted in a section that may not be interrupted
    /// ([`restart::section_open`]), `None` when not known yet.
    pub(super) in_section: Option<bool>,
    /// The start deadline, `None` where the run continues from the journal (ADR-513 item 9).
    pub(super) deadline: Option<u64>,
    /// The attempt this dequeue of a held job counts, `None` for a job the channel took.
    pub(super) attempt: Option<Attempt>,
}

/// An attempt of a held job, by the baseline it was recorded with.
#[derive(Debug, Clone, Copy)]
pub(super) struct Attempt {
    pub(super) baseline: Option<u64>,
}

impl RunMode {
    /// A job the channel took: a new journal, judged by its deadline.
    pub(super) fn first(deadline: u64) -> RunMode {
        RunMode {
            resume: false,
            begun: false,
            standing: None,
            in_section: Some(false),
            deadline: Some(deadline),
            attempt: None,
        }
    }

    /// The journal holds something to give back: the run is only its cleanup, which an operator's
    /// cancel does not stop (ADR-605 item 8).
    pub(super) fn cleans_up(&self) -> bool {
        self.standing == Some(JournalStanding::CleanUp)
    }

    /// What an operator's cancel does to the job before its run (ADR-568, ADR-610).
    pub(super) fn by_cancel(&self) -> ByCancel {
        if !self.begun {
            return ByCancel::Ends(JobState::Cancelled);
        }
        let Some(standing) = self.standing.as_ref() else {
            return ByCancel::Unknown;
        };
        let state = match standing {
            JournalStanding::Clean => JobState::Cancelled,
            JournalStanding::Resumable { flash_unfinished } => {
                job_report::cancelled_over_resumable(*flash_unfinished)
            }
            // Only the run's cleanup pass ends it: a cancel does not stop it (ADR-605 item 8).
            JournalStanding::CleanUp => return ByCancel::Unknown,
            settled => {
                return settled
                    .settled_state()
                    .map_or(ByCancel::Unknown, ByCancel::Ends);
            }
        };
        match self.in_section {
            Some(true) => ByCancel::Held,
            Some(false) => ByCancel::Ends(state),
            None => ByCancel::Unknown,
        }
    }

    /// The end an operator's cancel gives the job with nothing more sent, if it gives one now.
    pub(super) fn ended_by_cancel(&self) -> Option<JobState> {
        match self.by_cancel() {
            ByCancel::Ends(state) => Some(state),
            ByCancel::Held | ByCancel::Unknown => None,
        }
    }

    /// Whether the run holds an operator's cancel until the section pass it was interrupted in
    /// is left (ADR-610).
    pub(super) fn holds_cancel(&self) -> bool {
        self.by_cancel() == ByCancel::Held
    }

    /// Whether the run is known to have been interrupted in a section that may not be
    /// interrupted.
    pub(super) fn in_open_section(&self) -> bool {
        self.in_section == Some(true)
    }

    /// How the start deadline ends the job: `expired`, or on site where that would report a
    /// half-done section as not begun (ADR-607).
    pub(super) fn ended_by_expiry(&self) -> Ending {
        if self.in_open_section() {
            Ending::state(job_report::expired_in_section())
        } else {
            Ending::expired()
        }
    }

    /// Whether the run is the job's first in the sense of ADR-475 item 2: nothing of it began.
    pub(super) fn first_run(&self) -> bool {
        !self.begun
    }

    /// The ending of a failure before the run (ADR-513 item 11). A job that has not begun keeps the
    /// ending of a first run. For one that has begun, a transient failure leaves the job open and
    /// a permanent one ends by the journal's standing, with the failure's own code.
    pub(super) fn pre_run(&self, ending: Ending) -> Ending {
        if !self.begun {
            return match ending {
                Ending::Transient(state) => Ending::state(state),
                other => other,
            };
        }
        match ending {
            Ending::Transient(_) => Ending::Open,
            Ending::Ended {
                state:
                    JobState::Failed { code, detail, .. }
                    | JobState::PreconditionFailed { code, detail, .. },
                result: None,
            } => {
                // The detail is the agent's own fixed word or log-safe text; the ending sent is
                // the standing's, so this is where the failure is told.
                tracing::warn!(
                    code = code.wire_name(),
                    detail,
                    "a held job that had begun failed before its run; it ends by its journal's standing"
                );
                Ending::state(ended_by_standing(
                    true,
                    self.standing.as_ref(),
                    self.in_open_section(),
                    code,
                ))
            }
            other => other,
        }
    }
}

impl<S: WorkerSupply> Worker<S> {
    /// A held job from its dequeue to its end (the checks above). Nothing here starts a run before
    /// every check has passed.
    pub(super) async fn resume(&self, held: &HeldJob, key: &JobKey) -> Ending {
        if self.stop.is_set() {
            return Ending::Open;
        }
        if !self.still_held(key) {
            tracing::debug!("the job is not held any more; it is dropped");
            return Ending::Dropped;
        }
        // A job refused at the vehicle never began, and ends before it is checked again.
        if self
            .approvals
            .decisions
            .get(&key.job_id.0, key.generation)
            .is_some_and(|decision| !decision.approved)
        {
            return Ending::state(JobState::Cancelled);
        }
        // The standing is read before the checks that can refuse the job, which end by it.
        let dir = match self.journal_dir().await {
            Ok(dir) => dir,
            // Nothing is known of the journal, which may hold an interrupted run: the job stays
            // open and the attempt is counted, as for a journal that does not read (item 8).
            Err(error) => return self.journal_unreadable(key, &error).await,
        };
        let probe = match self.probe_journal(dir, key).await {
            Ok(probe) => probe,
            Err(error) => return self.journal_unreadable(key, &error).await,
        };
        let trust = &self.parts.resume.trust;
        let instruction =
            match crate::instruction::open(&held.envelope, &trust.instruction_key, &trust.agent_id)
            {
                Ok(verified)
                    if verified.instruction().job_id.0 == key.job_id.0
                        && verified.instruction().ownership_generation == key.generation =>
                {
                    Arc::new(verified)
                }
                Ok(_) => {
                    tracing::warn!("the recorded instruction names another job than its record");
                    return refusal(&probe, FailureCode::InstructionNoLongerVerifies);
                }
                Err(reason) => {
                    tracing::warn!(?reason, "the recorded instruction no longer verifies");
                    return refusal(&probe, FailureCode::InstructionNoLongerVerifies);
                }
            };
        let named = instruction.instruction();
        crate::logging::record_vci(&tracing::Span::current(), &named.vci.0);
        self.parts.marks.raise(named.issued_at);
        if let Err(ending) = self.sync_marks().await {
            return ending;
        }
        // An actuator test that had begun is never run again (design 5.1, 5.5, ADR-576). One
        // whose journal holds something runs only the cleanup (ADR-605 item 8), and one that
        // holds nothing ends without touching the vehicle (ADR-606). The journal's own verdict,
        // which says the run had ended, stands in its place, and a journal that cannot be read
        // may hide what is held.
        if named.kind == JobKind::ActuatorTest && probe.begun {
            match &probe.standing {
                Some(JournalStanding::Decided(_) | JournalStanding::CleanUp) => {}
                Some(JournalStanding::GivenBack) => {
                    return Ending::state(job_report::interrupted_outputs_returned());
                }
                Some(JournalStanding::OnSite { reason, .. }) => {
                    tracing::warn!(
                        reason = job_report::on_site_text(reason),
                        "an interrupted actuator test is not run again"
                    );
                    return Ending::state(job_report::actuator_test_interrupted());
                }
                _ => {
                    tracing::warn!(
                        "an interrupted actuator test that held nothing is not run again"
                    );
                    return Ending::state(job_report::actuator_test_held_nothing());
                }
            }
        }
        if !OperatorPolicy::of_preset(&trust.preset).allows(&named.operator_id, &trust.owner_id) {
            tracing::warn!("a held job's operator is not allowed any more");
            return refusal(&probe, FailureCode::OperatorNotAllowed);
        }
        if let Some(ending) = probe.standing.as_ref().and_then(settled_ending) {
            return ending;
        }
        // Where the program is still to say something of a begun journal, the deadline is judged
        // once it has (`refine`).
        let judged = !probe.begun
            || (probe.standing == Some(JournalStanding::Clean) && probe.in_section.is_some());
        let mode = RunMode {
            resume: probe.exists,
            begun: probe.begun,
            standing: probe.standing,
            in_section: probe.in_section,
            deadline: judged.then_some(named.start_deadline),
            attempt: Some(Attempt {
                baseline: probe.baseline,
            }),
        };
        // A cancelled job ends `cancelled` rather than `expired`; `handle` ends it. A held
        // cancel ends nothing yet, so the deadline does.
        if self.expired(mode.deadline) && (!self.queue.is_cancelled(key) || mode.holds_cancel()) {
            return mode.ended_by_expiry();
        }
        let attempts = &self.parts.resume.attempts;
        // A dequeue that goes on with an attempt already recorded (a queue-again after one of the
        // waits of item 13) is that attempt, not a further one: the bound does not end it.
        let continues = self
            .reusable
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&(key.job_id.0.clone(), key.generation));
        // A cancel that can end the job as it stands wins over the bound: `handle` ends it.
        // So does one of a clean journal whose position only the program can tell, which `handle`
        // reads. A held cancel ends nothing, so the bound applies. With no standing at all, the
        // bound's ending asks for someone at the vehicle.
        let cancel_ends_it = self.queue.is_cancelled(key)
            && match mode.by_cancel() {
                ByCancel::Ends(_) => true,
                ByCancel::Held => false,
                ByCancel::Unknown => mode.standing == Some(JournalStanding::Clean),
            };
        if !continues
            && !cancel_ends_it
            && attempts.count(&key.job_id.0, key.generation, probe.baseline) >= MAX_ATTEMPTS
        {
            tracing::warn!("a held job made no progress in its attempts; it ends");
            return refusal_by(&mode, FailureCode::Internal);
        }
        // A job whose `received` this process appended has none appended again; a restart does.
        let id = (key.job_id.0.clone(), key.generation);
        let sent = self
            .received_sent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&id);
        if !mode.begun && !sent {
            if !self.append_received(key).await {
                return Ending::Open;
            }
            self.received_sent
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id);
        }
        // An attempt that ended before its locks were asked for is not counted again.
        let reused = self
            .reusable
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(key.job_id.0.clone(), key.generation));
        if !reused && !self.record_attempt(key, probe.baseline).await {
            return Ending::Open;
        }
        self.handle(&instruction, key, &mode).await
    }

    /// The attempt bound of a held cancel that the dequeue could not tell was held, and so left
    /// to the read with the program (ADR-610). The count holds this dequeue's attempt.
    pub(super) fn held_past_bound(&self, key: &JobKey, mode: &RunMode) -> Option<Ending> {
        let attempt = mode.attempt?;
        let attempts = &self.parts.resume.attempts;
        let past = self.queue.is_cancelled(key)
            && mode.holds_cancel()
            && attempts.count(&key.job_id.0, key.generation, attempt.baseline) > MAX_ATTEMPTS;
        past.then(|| {
            tracing::warn!("a held job made no progress in its attempts; it ends");
            refusal_by(mode, FailureCode::Internal)
        })
    }

    /// Whether the ledger still has `key` as the job's highest generation and the outcome record
    /// holds no end for it (ADR-513 item 1).
    fn still_held(&self, key: &JobKey) -> bool {
        self.parts.resume.ledger.highest(&key.job_id.0) == Some(key.generation)
            && self.parts.outcomes.standing(key).is_none()
    }

    /// A journal that could not be read for an I/O reason leaves the job open, and the attempt is
    /// counted against the last baseline recorded for it, so a journal that never reads does not
    /// hold the job for ever (ADR-513 items 8 and 14): the bound ends it by the standing, which a
    /// journal that cannot be read does not give.
    async fn journal_unreadable(&self, key: &JobKey, error: &std::io::Error) -> Ending {
        tracing::warn!(
            error = error as &dyn std::error::Error,
            "the job's journal cannot be read; the job stays open"
        );
        let attempts = &self.parts.resume.attempts;
        let baseline = attempts.last_baseline(&key.job_id.0, key.generation);
        if attempts.count(&key.job_id.0, key.generation, baseline) >= MAX_ATTEMPTS {
            tracing::warn!("a held job made no progress in its attempts; it ends");
            return Ending::state(ended_by_standing(true, None, false, FailureCode::Internal));
        }
        self.record_attempt(key, baseline).await;
        Ending::Open
    }

    /// With the program loaded: what only the program could read of a begun journal, its
    /// standing and whether the run was interrupted inside a section.
    /// A clean one restarts the program from its first instruction, so the start deadline judges
    /// it from here on (ADR-513 item 9). `None` when the mode stands as it is.
    pub(super) async fn refine(
        &self,
        instruction: &VerifiedInstruction,
        key: &JobKey,
        mode: &RunMode,
        prepared: &Prepared,
    ) -> Result<Option<RunMode>, Ending> {
        let Prepared::Program { program, .. } = prepared else {
            return Ok(None);
        };
        if !mode.begun || (mode.standing.is_some() && mode.in_section.is_some()) {
            return Ok(None);
        }
        let dir = match self.journal_dir().await {
            Ok(dir) => dir,
            Err(error) => {
                return Err(mode.pre_run(Ending::transient(
                    FailureCode::Internal,
                    "the journal directory is unusable",
                    &error,
                )));
            }
        };
        let (program, key) = (Arc::clone(program), key.clone());
        let span = tracing::Span::current();
        let read = tokio::task::spawn_blocking(move || {
            span.in_scope(|| match Journal::read(&dir, &key) {
                // An I/O fault says nothing of the journal: the job stays open (item 8), and
                // its attempt is already recorded.
                Err(JournalError::Io(error)) => Err(error),
                journal => {
                    let read = JournalReading::of(&program, journal.as_ref(), false);
                    Ok((read.standing, read.section_open == Some(true)))
                }
            })
        })
        .await;
        let (standing, in_section) = match read {
            Ok(Ok(read)) => read,
            Ok(Err(error)) => {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "the job's journal cannot be read; the job stays open"
                );
                return Err(Ending::Open);
            }
            Err(error) => {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "the journal's standing could not be read; the job stays open"
                );
                return Err(Ending::Open);
            }
        };
        let deadline = (standing == JournalStanding::Clean)
            .then_some(instruction.instruction().start_deadline);
        Ok(Some(RunMode {
            resume: mode.resume,
            begun: true,
            standing: Some(standing),
            in_section: Some(in_section),
            deadline,
            attempt: mode.attempt,
        }))
    }

    /// Reads the job's journal in `dir` on a blocking task. A read that fails for an I/O reason is
    /// an error; any other failure is the journal's standing.
    async fn probe_journal(&self, dir: PathBuf, key: &JobKey) -> Result<Probe, std::io::Error> {
        let key = key.clone();
        let span = tracing::Span::current();
        tokio::task::spawn_blocking(move || span.in_scope(|| read_probe(&dir, &key)))
            .await
            .map_err(std::io::Error::other)?
    }

    async fn journal_dir(&self) -> Result<PathBuf, std::io::Error> {
        let source = Arc::clone(&self.parts.journal_dir);
        tokio::task::spawn_blocking(move || source())
            .await
            .map_err(std::io::Error::other)?
    }

    /// Makes the issue-time mark durable when it is behind (ADR-486); a failure leaves the job open.
    async fn sync_marks(&self) -> Result<(), Ending> {
        if !self.parts.marks.owes_write() {
            return Ok(());
        }
        let marks = self.parts.marks.clone();
        match tokio::task::spawn_blocking(move || marks.sync()).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "the issue-time mark was not written; the held job stays open"
                );
                Err(Ending::Open)
            }
            Err(error) => {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "the issue-time mark's write task failed; the held job stays open"
                );
                Err(Ending::Open)
            }
        }
    }

    /// Appends `received` again for a job that has not begun, counted with the admission bound as
    /// the channel's is. False when it could not be appended.
    async fn append_received(&self, key: &JobKey) -> bool {
        match self
            .parts
            .outbox
            .append_job_state(Kind::Received, key.job_id.0.clone(), JobState::Received)
            .await
        {
            Ok(_) => true,
            Err(error) => {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "the received event of a held job was not appended; the job stays open"
                );
                false
            }
        }
    }

    /// Takes this dequeue's attempt back: it put the job to wait for its on-site approval, so
    /// that restarts do not end a job nobody has decided (ADR-564). One that could not be taken
    /// back stays counted.
    pub(super) async fn withdraw_attempt(&self, key: &JobKey, attempt: Attempt) {
        let key = key.clone();
        self.write_attempts("the waiting job's attempt stays counted", move |attempts| {
            attempts.withdraw(&key.job_id.0, key.generation, attempt.baseline)
        })
        .await;
    }

    /// Makes the attempt durable before the run starts (ADR-513 item 14). False when it could not.
    async fn record_attempt(&self, key: &JobKey, baseline: Option<u64>) -> bool {
        let key = key.clone();
        self.write_attempts(
            "the attempt was not recorded; the held job stays open",
            move |attempts| attempts.record(&key.job_id.0, key.generation, baseline),
        )
        .await
    }

    /// Writes to the attempts file on a blocking task, opening it again first where a write to it
    /// failed. False when it could not, which is logged as `failed`.
    async fn write_attempts(
        &self,
        failed: &'static str,
        write: impl FnOnce(&ResumeAttempts) -> Result<(), AttemptError> + Send + 'static,
    ) -> bool {
        let attempts = self.parts.resume.attempts.clone();
        let written = tokio::task::spawn_blocking(move || {
            attempts.reopen_if_poisoned()?;
            write(&attempts)
        })
        .await;
        match written {
            Ok(Ok(())) => true,
            Ok(Err(error)) => {
                tracing::warn!(error = &error as &dyn std::error::Error, "{failed}");
                false
            }
            Err(error) => {
                tracing::warn!(error = &error as &dyn std::error::Error, "{failed}");
                false
            }
        }
    }
}

/// The end of a job whose standing is its end on its own, with the result of a completed run
/// (ADR-606).
pub(super) fn settled_ending(standing: &JournalStanding) -> Option<Ending> {
    let state = standing.settled_state()?;
    let result = match standing {
        JournalStanding::Decided(JournalVerdict::Completed { vm_state }) => {
            postcard::from_bytes(vm_state)
                .map_err(|error| error.to_string())
                .and_then(|state| vm_state_json(&state).map_err(|error| error.to_string()))
                .inspect_err(|error| {
                    tracing::warn!(%error, "the job's result cannot be written; none is enqueued");
                })
                .ok()
                .map(String::into_bytes)
        }
        _ => None,
    };
    Some(Ending::Ended { state, result })
}

/// A refusal at the dequeue, ended by the journal's standing (ADR-513 item 7).
fn refusal(probe: &Probe, code: FailureCode) -> Ending {
    Ending::state(ended_by_standing(
        probe.begun,
        probe.standing.as_ref(),
        probe.in_section == Some(true),
        code,
    ))
}

fn refusal_by(mode: &RunMode, code: FailureCode) -> Ending {
    Ending::state(ended_by_standing(
        mode.begun,
        mode.standing.as_ref(),
        mode.in_open_section(),
        code,
    ))
}

/// Reads the journal of `key` in `dir` without the program (ADR-513 items 4 and 8).
pub(super) fn read_probe(dir: &std::path::Path, key: &JobKey) -> Result<Probe, std::io::Error> {
    let journal = Journal::read(dir, key);
    let state = match &journal {
        Err(JournalError::Io(error)) => {
            return Err(std::io::Error::new(
                error.kind(),
                format!("the journal's read failed: {error}"),
            ));
        }
        Ok(state) => Some(state),
        Err(_) => None,
    };
    let exists = !matches!(journal, Err(JournalError::NotFound));
    Ok(Probe {
        exists,
        // A journal that cannot be read may hide a run that began, so it counts as begun.
        begun: exists && state.is_none_or(|state| state.begun()),
        baseline: state.map(|state| state.resume_total()),
        standing: JournalStanding::without_program(journal.as_ref()),
        in_section: state.map_or(Some(false), restart::section_open_without_program),
    })
}
