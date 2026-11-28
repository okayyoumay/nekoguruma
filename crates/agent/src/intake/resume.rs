//! The jobs a restarted agent holds (ADR-513): what the intake needs to run them again, and the
//! checks a held job passes at its dequeue before it is handled like any other.
//!
//! A held job is queued at the start with its recorded envelope. At its dequeue the intake
//! checks, in this order (ADR-513 item 3): the job is still held; the envelope verifies again
//! under the registration record's key and names the recorded job and generation; the issue-time
//! mark is raised and synced; the operator is accepted ([`crate::operator_policy`]); the
//! journal's standing without the program ([`JournalStanding::without_program`]); the start
//! deadline, where the program starts from its first instruction; the bound on attempts without
//! progress ([`crate::resume_attempts`]); the `received` event, for a job that has not begun; the
//! attempt record. Then the checks of the intake's own order and the run follow, with the run's way
//! to start ([`RunMode`]). A refusal ends by the journal's standing ([`ended_by_standing`]).

use std::path::PathBuf;

use shared_crypto::PublicKey;

use super::*;
use crate::job_report::ended_by_standing;
use crate::journal::{Journal, JournalError};
use crate::operator_policy::OperatorPolicy;
use crate::outbox::Kind;
use crate::received_jobs::ReceivedJobs;
use crate::resume_attempts::ResumeAttempts;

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
    pub trust: Trust,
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
            trust: Trust {
                instruction_key: key,
                agent_id: agent_id.to_owned(),
                owner_id: "operator".to_owned(),
                preset: "personal".to_owned(),
            },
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
}

/// How a run starts: from a new journal or from the one that exists, which of the job's checks the
/// start deadline judges, and how a failure before the run ends.
pub(super) struct RunMode {
    /// The run goes on from a journal that exists (`resume_program_journaled`).
    pub(super) resume: bool,
    begun: bool,
    standing: Option<JournalStanding>,
    /// The start deadline, `None` where the run continues from the journal (ADR-513 item 9).
    pub(super) deadline: Option<u64>,
}

impl RunMode {
    /// A job the channel took: a new journal, judged by its deadline.
    pub(super) fn first(deadline: u64) -> RunMode {
        RunMode {
            resume: false,
            begun: false,
            standing: None,
            deadline: Some(deadline),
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
                state: JobState::Failed { code, .. } | JobState::PreconditionFailed { code, .. },
                result: None,
            } => Ending::state(ended_by_standing(true, self.standing.as_ref(), code)),
            other => other,
        }
    }
}

impl Worker {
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
        // The standing is read before the checks that can refuse the job, which end by it.
        let probe = match self.probe_journal(key).await {
            Ok(probe) => probe,
            Err(error) => {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "the job's journal cannot be read; the job stays open"
                );
                return Ending::Open;
            }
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
        self.parts.marks.raise(named.issued_at);
        if let Err(ending) = self.sync_marks().await {
            return ending;
        }
        if !OperatorPolicy::of_preset(&trust.preset).allows(&named.operator_id, &trust.owner_id) {
            tracing::warn!("a held job's operator is not allowed any more");
            return refusal(&probe, FailureCode::OperatorNotAllowed);
        }
        if let Some(state) = probe
            .standing
            .as_ref()
            .and_then(JournalStanding::settled_state)
        {
            return Ending::state(state);
        }
        let judged = !probe.begun || probe.standing == Some(JournalStanding::Clean);
        let mode = RunMode {
            resume: probe.exists,
            begun: probe.begun,
            standing: probe.standing,
            deadline: judged.then_some(named.start_deadline),
        };
        if self.expired(mode.deadline) {
            return Ending::expired();
        }
        let attempts = &self.parts.resume.attempts;
        if attempts.count(&key.job_id.0, key.generation, probe.baseline) >= MAX_ATTEMPTS {
            tracing::warn!("a held job made no progress in its attempts; it ends");
            return refusal_by(&mode, FailureCode::Internal);
        }
        if !mode.begun && !self.append_received(key).await {
            return Ending::Open;
        }
        if !self.record_attempt(key, probe.baseline).await {
            return Ending::Open;
        }
        self.handle(&instruction, key, &mode).await
    }

    /// Whether the ledger still has `key` as the job's highest generation and the outcome record
    /// holds no end for it (ADR-513 item 1).
    fn still_held(&self, key: &JobKey) -> bool {
        self.parts.resume.ledger.highest(&key.job_id.0) == Some(key.generation)
            && self.parts.outcomes.standing(key).is_none()
    }

    /// Reads the job's journal on a blocking task. A read that fails for an I/O reason is an
    /// error; any other failure is the journal's standing.
    async fn probe_journal(&self, key: &JobKey) -> Result<Probe, std::io::Error> {
        let dir = self.journal_dir().await?;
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
            Err(_) => Err(Ending::Open),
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

    /// Makes the attempt durable before the run starts (ADR-513 item 14). False when it could not.
    async fn record_attempt(&self, key: &JobKey, baseline: Option<u64>) -> bool {
        let attempts = self.parts.resume.attempts.clone();
        let key = key.clone();
        let written = tokio::task::spawn_blocking(move || {
            attempts.reopen_if_poisoned()?;
            attempts.record(&key.job_id.0, key.generation, baseline)
        })
        .await;
        match written {
            Ok(Ok(())) => true,
            Ok(Err(error)) => {
                tracing::warn!(
                    error = &error as &dyn std::error::Error,
                    "the attempt was not recorded; the held job stays open"
                );
                false
            }
            Err(_) => false,
        }
    }
}

/// A refusal at the dequeue, ended by the journal's standing (ADR-513 item 7).
fn refusal(probe: &Probe, code: FailureCode) -> Ending {
    Ending::state(ended_by_standing(
        probe.begun,
        probe.standing.as_ref(),
        code,
    ))
}

fn refusal_by(mode: &RunMode, code: FailureCode) -> Ending {
    Ending::state(ended_by_standing(mode.begun, mode.standing.as_ref(), code))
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
    })
}
