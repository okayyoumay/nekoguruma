//! What a run's end says about the job's state (design 5.6, ADR-475).
//!
//! [`outcome`] maps the run's result to the state the agent reports for the job, or to "open"
//! (the job is resumed like after a crash, so no terminal state is reported) or to nothing
//! (another run owns the job). It matches on [`JobError`] variants only, never on a worker
//! kind, an API or a vendor's code, so the agent does not branch on the worker (design
//! principle 6). Which [`JobError`] a worker's failure becomes is decided below it.
//!
//! The mapping does not send anything. The reporter that does must also emit nothing terminal
//! while the agent shuts down: a run that finds the runtime gone before its thread starts
//! ends as [`JobError::Cancelled`], which the result alone cannot tell from a user's cancel.
//!
//! A detail is [`LogSafe::log_text`] cut to [`MAX_FAILURE_DETAIL_LEN`] bytes, never a `Display`
//! or `log_external` text (ADR-348 items 6 and 8, design 16.2).

use std::path::Path;

use diag_ir::{IdentityKind, Program};
use shared_proto::{FailureCode, JobState, MAX_PROCEDURE_CODE_LEN};

use crate::host::HostError;
use crate::journal::{
    JobKey, Journal, JournalError, JournalState, MAX_FAILURE_DETAIL_LEN, StoppedRun,
};
use crate::oplog::{LogSafe, external};
use crate::restart::{
    NotResumableCause, OnSiteReason, RestartDecision, classify, decided, flash_unfinished,
    section_open,
};
use crate::runner::{JobError, stopped_error, truncated};

// The procedure's code reaches the wire as the journal holds it.
const _: () = assert!(MAX_PROCEDURE_CODE_LEN == diag_ir::MAX_FAILURE_CODE_LEN);
const _: () = assert!(MAX_PROCEDURE_CODE_LEN == crate::journal::MAX_FAILURE_CODE_LEN);

/// What the next resume of the job would decide from its journal, as the run's end sees it
/// (ADR-475 item 1). It is [`restart::classify`]'s answer, not a second set of rules.
#[derive(Debug, Clone, PartialEq)]
pub enum JournalStanding {
    /// A resume would start the program afresh and lose nothing: no journal where nothing can
    /// have been sent, or one `classify` calls a plain start (it has not reached a flash plan
    /// and holds no request for a primitive that is not safe to repeat, ADR-335 item 2).
    Clean,
    /// A resume would go on from the journal: a restart or a checkpoint resume.
    Resumable {
        /// The journal had reached a flash plan and does not show the rewrite as completed
        /// ([`flash_unfinished`], ADR-609).
        flash_unfinished: bool,
    },
    /// The journal holds a terminal decision (a procedure failure, an identity abort or a run's
    /// stop, ADR-280, ADR-286, ADR-288): a resume would end as it says without sending anything.
    /// The job ends as the journal says, whatever the run's own error (a pre-run check can refuse
    /// before the journal is read).
    Decided(JournalVerdict),
    /// The journal holds IO controls or routines that are not settled: a resume would give them
    /// back and run nothing else (ADR-605 item 8).
    CleanUp,
    /// A cleanup pass gave everything back and the journal holds no verdict (ADR-606): the
    /// program never runs again. An actuator test ends [`interrupted_outputs_returned`], which the
    /// intake knows by the job's kind; any other job as [`Self::settled_state`] says.
    GivenBack,
    /// A resume would end in on-site intervention for this reason, which includes a journal
    /// that is missing where one is due and one that cannot be read back.
    OnSite {
        reason: OnSiteReason,
        /// [`flash_unfinished`]; false where the journal cannot
        /// be read back.
        flash_unfinished: bool,
    },
}

/// The terminal decision a journal holds, as `classify` reads it (ADR-475 item 1).
#[derive(Debug, Clone, PartialEq)]
pub enum JournalVerdict {
    /// The procedure ended itself as failed (ADR-280).
    Failed { code: String, detail: String },
    /// A resume ended on a failed identity check (ADR-286).
    Aborted { identity: IdentityKind },
    /// A run stopped on the step limit or on an instruction the VM refused (ADR-288).
    Stopped(StoppedRun),
    /// The program ran to its end (ADR-606); `vm_state` is its encoded final state.
    Completed { vm_state: Vec<u8> },
}

impl JournalStanding {
    /// The standing of the journal `journal` of a job of `program`, as read after the run.
    /// `first_run` says the run was the job's first: its journal is created before anything is
    /// sent, so a journal that is not there is clean, whereas on a resume it is
    /// [`OnSiteReason::MissingJournal`] unless the program is a plain start. A job ID that cannot
    /// name a journal is clean on any run: no journal could have been written.
    pub fn of(
        program: &Program,
        journal: Result<&JournalState, &JournalError>,
        first_run: bool,
    ) -> Self {
        match journal {
            Err(JournalError::NotFound) if first_run => return Self::Clean,
            Err(JournalError::InvalidJobId(_)) => return Self::Clean,
            _ => {}
        }
        let unfinished = journal.is_ok_and(|state| flash_unfinished(program, &state.facts));
        Self::of_decision(classify(program, journal), unfinished)
    }

    /// The standing `decision` gives, `unfinished` being [`flash_unfinished`].
    fn of_decision(decision: RestartDecision, unfinished: bool) -> Self {
        match decision {
            RestartDecision::PlainStart => Self::Clean,
            RestartDecision::OnSiteInterventionRequired(reason) => Self::OnSite {
                reason,
                flash_unfinished: unfinished,
            },
            RestartDecision::Restart(_) | RestartDecision::ResumeFromCheckpoint(_) => {
                Self::Resumable {
                    flash_unfinished: unfinished,
                }
            }
            RestartDecision::Failed { code, detail, .. } => {
                Self::Decided(JournalVerdict::Failed { code, detail })
            }
            RestartDecision::Aborted { identity } => {
                Self::Decided(JournalVerdict::Aborted { identity })
            }
            RestartDecision::Stopped(stopped) => Self::Decided(JournalVerdict::Stopped(stopped)),
            RestartDecision::Completed(vm_state) => {
                Self::Decided(JournalVerdict::Completed { vm_state })
            }
            RestartDecision::CleanUp => Self::CleanUp,
            RestartDecision::GivenBack => Self::GivenBack,
        }
    }

    /// The standing of `journal` read without the program (ADR-513 item 8), `None` when only the
    /// program can tell. A journal that holds a decision, or cannot be read back, has its standing
    /// at once; one with no progress (a missing one, one only created, one that holds a run start
    /// and nothing else) is clean; any other is unknown until the program loads. A caller that
    /// leaves a job open on an I/O error looks at the error before it asks.
    pub fn without_program(journal: Result<&JournalState, &JournalError>) -> Option<Self> {
        match journal {
            Ok(state) if !state.open_controls().is_empty() => Some(Self::CleanUp),
            Ok(state) => match decided(state) {
                // A terminal decision is never resumable, so no flash plan is asked about.
                Some(decision) => Some(Self::of_decision(decision, false)),
                None if state.cleanup_passes() > 0 => Some(Self::GivenBack),
                None => (!state.holds_progress()).then_some(Self::Clean),
            },
            Err(JournalError::NotFound | JournalError::InvalidJobId(_)) => Some(Self::Clean),
            Err(error) => Some(Self::OnSite {
                reason: OnSiteReason::UnreadableJournal(error.to_string()),
                flash_unfinished: false,
            }),
        }
    }

    /// The terminal state this standing is on its own, as a decided or unreadable journal is: the
    /// journal's verdict, or the on-site ending. `None` for a standing a run decides.
    pub fn settled_state(&self) -> Option<JobState> {
        match self {
            Self::Decided(verdict) => Some(verdict_state(verdict)),
            Self::OnSite { reason, .. } => Some(on_site(reason)),
            Self::GivenBack => Some(on_site(&OnSiteReason::InterruptedHoldingControls)),
            Self::Clean | Self::Resumable { .. } | Self::CleanUp => None,
        }
    }

    /// The end of a run that an operator's cancel stopped, where it differs from what
    /// [`outcome`] would give (ADR-568, ADR-569): a journal a resume would go on from, and one a
    /// resume would refuse only because it cannot go on from there
    /// ([`OnSiteReason::NotResumable`], [`OnSiteReason::UnconfirmedRequest`]), end by whether the
    /// run left a flash rewrite unfinished ([`cancelled_over_resumable`]). `None` for every other
    /// standing, whose own end stands. The second kind applies only to a run that began: the cancel
    /// was taken at one of its interruptible points.
    pub fn ended_by_run_cancel(&self, began: bool) -> Option<JobState> {
        match self {
            Self::Resumable { flash_unfinished } => {
                Some(cancelled_over_resumable(*flash_unfinished))
            }
            Self::OnSite {
                reason: OnSiteReason::NotResumable { .. } | OnSiteReason::UnconfirmedRequest { .. },
                flash_unfinished,
            } if began => Some(cancelled_over_resumable(*flash_unfinished)),
            _ => None,
        }
    }

    /// Whether the journal settles the job's end without what a run reports: it holds a
    /// decision, or something held that a later run gives back first.
    pub fn keeps_own_end(&self) -> bool {
        matches!(self, Self::Decided(_) | Self::CleanUp | Self::GivenBack)
    }

    /// The standing of the journal of `key` in `dir`, read without changing it (`Journal::read`
    /// takes no lock, so it works while another run holds the journal).
    pub fn read(dir: &Path, key: &JobKey, program: &Program, first_run: bool) -> Self {
        Self::of(program, Journal::read(dir, key).as_ref(), first_run)
    }
}

/// What a job's journal says at the end of its run.
#[derive(Debug, Clone, PartialEq)]
pub struct JournalReading {
    pub standing: JournalStanding,
    /// Whether the run was interrupted inside a section that may not be interrupted
    /// ([`section_open`], ADR-607), `None` when the journal was not read or cannot be.
    pub section_open: Option<bool>,
}

impl JournalReading {
    /// What `journal` says, as [`JournalStanding::of`] and [`section_open`] read it.
    pub fn of(
        program: &Program,
        journal: Result<&JournalState, &JournalError>,
        first_run: bool,
    ) -> Self {
        Self {
            section_open: journal.ok().map(|state| section_open(program, state)),
            standing: JournalStanding::of(program, journal, first_run),
        }
    }

    /// [`Self::of`] the journal of `key` in `dir`, read without changing it.
    pub fn read(dir: &Path, key: &JobKey, program: &Program, first_run: bool) -> Self {
        Self::of(program, Journal::read(dir, key).as_ref(), first_run)
    }
}

/// A standing with nothing read of the section passes.
impl From<JournalStanding> for JournalReading {
    fn from(standing: JournalStanding) -> Self {
        Self {
            standing,
            section_open: None,
        }
    }
}

/// What the agent reports for a run's end.
#[derive(Debug, Clone, PartialEq)]
pub enum JobOutcome {
    /// The job's terminal state.
    Terminal(JobState),
    /// The run ended with the job not finished and its journal possibly changed: report no
    /// terminal state, and resume the job as after a crash. The resume limits end it in
    /// `NeedsOnSiteRecovery`.
    Open,
    /// Another run owns the job (ADR-255): this run reports nothing.
    None,
}

/// The outcome of a run that ended with `result` (a program's final state or an identification's
/// report: the value is not read). `first_run` says the run was the job's first
/// (no earlier run of it on this agent); `standing` is the journal's after the run.
///
/// Another run's job (`Journal(InUse)`, `Journal(AlreadyExists)`) reports nothing. Otherwise a
/// decided standing is the job's end at once, whatever the error: the journal's own verdict is
/// reported, since a pre-run check may refuse before the journal is read.
///
/// A procedure's own verdict, an identity mismatch, an on-site ending and a stop the VM or the
/// step limit made are terminal whatever the other standings: the runner journals them, so a
/// resume would end the same way (a VM error only while the journal is clean). For every other
/// ending the standing decides (ADR-475 item 1):
/// - on-site, the next resume would end in on-site intervention, so the job does: terminal at
///   once, whatever the error;
/// - resumable, a refusal that every resume would repeat ends in on-site intervention, since
///   the job cannot go on by itself; any other error leaves the job open;
/// - clean, the error is terminal. A refusal or a failure before anything was sent on a first
///   run is a precondition failure; on a resume the same causes are failures.
pub fn outcome<T>(
    result: &Result<T, JobError>,
    first_run: bool,
    standing: &JournalStanding,
) -> JobOutcome {
    let error = match result {
        Ok(_) => return JobOutcome::Terminal(JobState::Completed),
        Err(error) => error,
    };
    let failed = |code: FailureCode| JobState::Failed {
        code,
        detail: detail(error),
        procedure_code: None,
    };
    // Outputs or routines that could not be given back end the job on site, whatever else the run
    // ended in, a verdict the journal holds included (ADR-605 item 6).
    if let JobError::OnSiteInterventionRequired(reason @ OnSiteReason::ControlsNotReturned) = error
    {
        return JobOutcome::Terminal(on_site(reason));
    }
    // A restart's cleanup pass of an actuator test gave everything back (ADR-605 item 6).
    if matches!(error, JobError::ActuatorTestInterrupted) {
        return JobOutcome::Terminal(interrupted_outputs_returned());
    }
    // Another run owns the journal: that run reports the job.
    if matches!(
        error,
        JobError::Journal(JournalError::InUse | JournalError::AlreadyExists)
    ) {
        return JobOutcome::None;
    }
    // The journal's decision is what a resume would report, and the pre-run checks refuse before
    // it is read, so it ends the job whatever the error; except a journal fault, after which the
    // decision read back may not be durable (a failed sync can drop it), so the job stays open
    // and the resume reports what the journal holds then.
    if let JournalStanding::Decided(verdict) = standing
        && !matches!(
            error,
            JobError::Journal(JournalError::Io(_) | JournalError::Poisoned)
        )
    {
        return JobOutcome::Terminal(verdict_state(verdict));
    }
    // Terminal whatever the other standings.
    match error {
        JobError::ProcedureFailed {
            code, detail: text, ..
        } => return JobOutcome::Terminal(procedure_failed(code, text)),
        JobError::IdentityMismatch { identity } => {
            return JobOutcome::Terminal(identity_mismatch(*identity));
        }
        JobError::StepLimit(_)
        | JobError::ControlRefused { .. }
        | JobError::ControlTimeLimit { .. } => {
            return JobOutcome::Terminal(failed(FailureCode::ProcedureError));
        }
        // The runner journals a stop its run made, so the standing is then `Decided`; a VM error
        // of a check before the run on a journal a resume would go on from is not a stop.
        JobError::Vm { .. } if matches!(standing, JournalStanding::Clean) => {
            return JobOutcome::Terminal(failed(FailureCode::ProcedureError));
        }
        JobError::OnSiteInterventionRequired(reason) => {
            return JobOutcome::Terminal(on_site(reason));
        }
        _ => {}
    }
    match standing {
        JournalStanding::OnSite { reason, .. } => {
            return JobOutcome::Terminal(on_site(reason));
        }
        // What is held is given back by a later resume, unless every resume would be refused.
        JournalStanding::CleanUp => {
            return if repeats_on_every_resume(error) {
                JobOutcome::Terminal(on_site(&OnSiteReason::ControlsNotReturned))
            } else {
                JobOutcome::Open
            };
        }
        JournalStanding::Resumable { .. } => {
            return if repeats_on_every_resume(error) {
                JobOutcome::Terminal(JobState::NeedsOnSiteRecovery {
                    detail: detail(error),
                })
            } else {
                JobOutcome::Open
            };
        }
        // Only a journal fault reaches here: the decision may not be durable, so the resume
        // reports what the journal then holds.
        // The next dequeue ends a job whose cleanup pass gave everything back.
        JournalStanding::Decided(_) | JournalStanding::GivenBack => return JobOutcome::Open,
        JournalStanding::Clean => {}
    }
    // A refusal or failure that precedes everything the run sends is a precondition failure on a
    // first run.
    let before_first_request = |code: FailureCode| {
        if first_run {
            JobState::PreconditionFailed {
                code,
                detail: detail(error),
            }
        } else {
            failed(code)
        }
    };
    JobOutcome::Terminal(match error {
        JobError::Cancelled => JobState::Cancelled,
        // No failure code and no detail: the job never began (ADR-511 item 5).
        JobError::StartDeadlinePassed => JobState::Expired,
        JobError::Program(_)
        | JobError::SeveralTargets { .. }
        | JobError::Undeclared { .. }
        | JobError::NoDeclarations
        | JobError::Sources(_)
        | JobError::Refused { .. }
        | JobError::NoArtifact
        | JobError::ArtifactMismatch { .. }
        | JobError::SegmentOutsideArtifact { .. }
        | JobError::ArtifactDiffersFromJournal => before_first_request(FailureCode::JobRefused),
        JobError::Link(_) if first_run => before_first_request(FailureCode::LinkNotOpened),
        JobError::LinkUnconfirmed => before_first_request(FailureCode::DeviceLocked),
        JobError::NoReprogrammingSlot
        | JobError::CurrentThreadRuntime
        | JobError::CommLogMismatch
        | JobError::NoCommLogDir
        | JobError::GuardsMissing => before_first_request(FailureCode::Internal),
        // These can happen mid-run, so they are failures on a first run too.
        JobError::Panicked | JobError::Journal(_) => failed(FailureCode::Internal),
        // Interruptions with nothing changed. The exchange failed; the log says whether the
        // vehicle, the bus or the system is to blame.
        JobError::Link(_)
        | JobError::Host { .. }
        | JobError::IdentityRead { .. }
        | JobError::IdentityUnreadable { .. }
        | JobError::VehicleLock(_) => failed(FailureCode::ExchangeFailed),
        JobError::Unanswerable(_) => failed(FailureCode::Other),
        // Returned above.
        JobError::ProcedureFailed { .. }
        | JobError::IdentityMismatch { .. }
        | JobError::StepLimit(_)
        | JobError::ControlRefused { .. }
        | JobError::ControlTimeLimit { .. }
        | JobError::Vm { .. }
        | JobError::ActuatorTestInterrupted
        | JobError::OnSiteInterventionRequired(_) => unreachable!("decided before the standing"),
    })
}

/// The end of a run whose journal holds a section pass left open, given the `outcome` that
/// [`outcome`] gave for `result` (ADR-608). `began` says the run got to its first step and
/// `cancelled` that an operator asked for the job's cancel.
///
/// A half-done section is not reported `cancelled`, `failed`, `preconditionFailed` or
/// `expired`: the job needs on-site recovery. These keep their end: a procedure's failure, a stop
/// its run made and an identity abort; a journal with something held, which a later run gives
/// back first; a transient failure of a resumed run, which stays open so that the attempt
/// bound judges it, also with an operator's cancel held (ADR-610); and an open end of a journal a resume goes on from. A first
/// run whose journal is clean is not left open, and a panic of the job's thread is the agent's
/// own failure, never a transient one.
pub fn ended_with_open_pass<T>(
    outcome: JobOutcome,
    result: &Result<T, JobError>,
    standing: &JournalStanding,
    first_run: bool,
    began: bool,
    cancelled: bool,
) -> JobOutcome {
    let Err(error) = result else {
        return outcome;
    };
    if standing.keeps_own_end() {
        return outcome;
    }
    match error {
        JobError::ProcedureFailed { .. }
        | JobError::IdentityMismatch { .. }
        | JobError::ActuatorTestInterrupted => return outcome,
        // Before the first step these are refusals of the agent's own, not stops of a run.
        JobError::StepLimit(_)
        | JobError::ControlRefused { .. }
        | JobError::ControlTimeLimit { .. }
        | JobError::Vm { .. }
            if began =>
        {
            return outcome;
        }
        _ => {}
    }
    let on_site = |state: JobState| {
        tracing::warn!(
            external = external(error),
            "a run ended with a section pass left open"
        );
        JobOutcome::Terminal(state)
    };
    match outcome {
        JobOutcome::Terminal(JobState::Failed { .. } | JobState::PreconditionFailed { .. }) => {
            let transient = !repeats_on_every_resume(error) && !matches!(error, JobError::Panicked);
            if !first_run && transient {
                JobOutcome::Open
            } else {
                on_site(failed_in_section())
            }
        }
        JobOutcome::Terminal(JobState::Expired) => on_site(expired_in_section()),
        JobOutcome::Terminal(JobState::Cancelled) if cancelled => on_site(cancelled_in_section()),
        JobOutcome::Open if matches!(error, JobError::Panicked) => on_site(failed_in_section()),
        other => other,
    }
}

/// `state`, the end an operator's cancel gives a job, or [`cancelled_in_section`] where it would
/// report a job with a section pass left open as `cancelled`.
pub fn cancel_end(state: JobState, open_pass: bool) -> JobState {
    if open_pass && state == JobState::Cancelled {
        cancelled_in_section()
    } else {
        state
    }
}

/// The failed state of a procedure's own verdict: its code apart from the agent's, and its
/// detail cut to the bound.
fn procedure_failed(code: &str, detail: &str) -> JobState {
    JobState::Failed {
        code: FailureCode::Procedure,
        detail: truncated(detail.to_owned(), MAX_FAILURE_DETAIL_LEN),
        procedure_code: Some(truncated(code.to_owned(), MAX_PROCEDURE_CODE_LEN))
            .filter(|code| !code.is_empty()),
    }
}

/// The failed state of an identity mismatch; the detail names the kind only.
fn identity_mismatch(identity: IdentityKind) -> JobState {
    JobState::Failed {
        code: match identity {
            IdentityKind::Vin => FailureCode::VinMismatch,
            IdentityKind::HardwarePartNumber => FailureCode::VariantMismatch,
            // The runner does not end a run on this one today; the code claims no more
            // than the job's own expectation failed.
            IdentityKind::SoftwareVersion => FailureCode::Other,
        },
        detail: detail(&JobError::IdentityMismatch { identity }),
        procedure_code: None,
    }
}

/// How a job ends that an operator cancelled while its journal is one a resume would go on from
/// (ADR-568): the job is not resumed. Where the journal had reached a flash plan whose rewrite
/// it does not show as completed ([`flash_unfinished`]), what is left may be an interrupted
/// transfer, so someone has to look at the vehicle.
pub fn cancelled_over_resumable(flash_unfinished: bool) -> JobState {
    if flash_unfinished {
        JobState::NeedsOnSiteRecovery {
            detail: "cancelled after the run reached a flash plan".to_owned(),
        }
    } else {
        JobState::Cancelled
    }
}

/// How a job ends that an operator cancelled while its run was interrupted inside a section that
/// may not be interrupted (ADR-568): the section is half done, so someone has to look at the
/// vehicle.
pub fn cancelled_in_section() -> JobState {
    JobState::NeedsOnSiteRecovery {
        detail: "cancelled while interrupted in a section that may not be interrupted".to_owned(),
    }
}

/// How a job ends whose start deadline passed while its run was interrupted inside a section that
/// may not be interrupted (ADR-607).
pub fn expired_in_section() -> JobState {
    JobState::NeedsOnSiteRecovery {
        detail:
            "the start deadline passed while interrupted in a section that may not be interrupted"
                .to_owned(),
    }
}

/// How a job ends that a failure of the agent's own ended while its run was interrupted inside a
/// section that may not be interrupted (ADR-607).
pub fn failed_in_section() -> JobState {
    JobState::NeedsOnSiteRecovery {
        detail: "failed while interrupted in a section that may not be interrupted".to_owned(),
    }
}

/// How an actuator test ends that was interrupted after it began (ADR-576): it is not run
/// again, and what it had taken control of may not have been returned to the ECU.
pub fn actuator_test_interrupted() -> JobState {
    JobState::NeedsOnSiteRecovery {
        detail: "an actuator test was interrupted; outputs may still be under tester control"
            .to_owned(),
    }
}

/// How an actuator test ends that was interrupted in a way of its own (a lost path, a host error
/// or a panic) after it gave everything it held back (ADR-605 item 6).
pub fn interrupted_outputs_returned() -> JobState {
    JobState::Failed {
        code: FailureCode::InterruptedOutputsReturned,
        detail: "an actuator test was interrupted; the outputs it held were returned".to_owned(),
        procedure_code: None,
    }
}

/// How an actuator test ends that was interrupted after it began and whose journal shows nothing
/// held: a take is journaled before it is sent, so there is nothing to give back (ADR-606).
pub fn actuator_test_held_nothing() -> JobState {
    JobState::Failed {
        code: FailureCode::InterruptedOutputsReturned,
        detail: "an actuator test was interrupted; it held no outputs".to_owned(),
        procedure_code: None,
    }
}

/// How a job ends when a check refuses it before its run, as the journal stands (ADR-513 item 7):
/// a job that has not begun is `preconditionFailed` with `code`; a begun one whose journal is
/// clean, `failed` with it; a decided or unreadable journal gives its own ending; a journal with
/// something held ends on site as not returned (ADR-605 item 6); a resumable
/// journal, or a standing not known without the program (`None`), needs on-site recovery. The
/// details are fixed words: the cause goes to the log.
pub fn ended_by_standing(
    begun: bool,
    standing: Option<&JournalStanding>,
    in_section: bool,
    code: FailureCode,
) -> JobState {
    if !begun {
        return JobState::PreconditionFailed {
            code,
            detail: String::new(),
        };
    }
    match standing {
        Some(JournalStanding::Clean) if in_section => {
            tracing::warn!(
                code = code.wire_name(),
                "a job interrupted in a section was refused"
            );
            failed_in_section()
        }
        Some(JournalStanding::Clean) => JobState::Failed {
            code,
            detail: String::new(),
            procedure_code: None,
        },
        Some(JournalStanding::CleanUp) => on_site(&OnSiteReason::ControlsNotReturned),
        Some(standing) => standing
            .settled_state()
            .unwrap_or_else(not_resumable_by_the_agent),
        None => not_resumable_by_the_agent(),
    }
}

fn not_resumable_by_the_agent() -> JobState {
    JobState::NeedsOnSiteRecovery {
        detail: "the job cannot be resumed by the agent".to_owned(),
    }
}

/// The state the journal's own verdict gives: what the run that wrote it reported.
fn verdict_state(verdict: &JournalVerdict) -> JobState {
    match verdict {
        JournalVerdict::Completed { .. } => JobState::Completed,
        JournalVerdict::Failed { code, detail } => procedure_failed(code, detail),
        JournalVerdict::Aborted { identity } => identity_mismatch(*identity),
        JournalVerdict::Stopped(stopped) => JobState::Failed {
            code: FailureCode::ProcedureError,
            detail: detail(&stopped_error(stopped)),
            procedure_code: None,
        },
    }
}

/// The state of a job that needs on-site intervention for `reason`.
fn on_site(reason: &OnSiteReason) -> JobState {
    JobState::NeedsOnSiteRecovery {
        detail: truncated(on_site_text(reason), MAX_FAILURE_DETAIL_LEN),
    }
}

/// Whether `error` is a refusal that the next resume of the same job would meet again: it comes
/// from the program, the job's data or the agent's configuration, not from the vehicle, the
/// link or the moment, so leaving the job open would only repeat it until the resume limit.
pub(crate) fn repeats_on_every_resume(error: &JobError) -> bool {
    match error {
        JobError::Program(_)
        | JobError::Vm { .. }
        | JobError::SeveralTargets { .. }
        | JobError::Undeclared { .. }
        | JobError::NoDeclarations
        | JobError::Sources(_)
        | JobError::Refused { .. }
        | JobError::NoArtifact
        | JobError::ArtifactMismatch { .. }
        | JobError::SegmentOutsideArtifact { .. }
        | JobError::ArtifactDiffersFromJournal
        | JobError::CommLogMismatch
        | JobError::NoCommLogDir
        | JobError::CurrentThreadRuntime
        | JobError::ControlRefused { .. }
        | JobError::ControlTimeLimit { .. }
        | JobError::GuardsMissing => true,
        // The link's configuration is not the document's, or names an unknown or clashing
        // parameter: the same on every resume. `Setup` is not here: it also carries what the
        // worker answered at the open (no module yet, no resource), which a later resume may not
        // meet.
        JobError::Link(HostError::DeclaredLink(_)) => true,
        // A failed exchange, a lock or link held for now, a fault that need not recur and an
        // interruption: the next resume may go through.
        JobError::Link(_)
        | JobError::Host { .. }
        | JobError::IdentityRead { .. }
        | JobError::IdentityUnreadable { .. }
        | JobError::NoReprogrammingSlot
        | JobError::VehicleLock(_)
        | JobError::LinkUnconfirmed
        | JobError::Journal(_)
        | JobError::Panicked
        | JobError::Cancelled
        | JobError::StartDeadlinePassed
        | JobError::Unanswerable(_) => false,
        // Terminal before the standing is read.
        JobError::ProcedureFailed { .. }
        | JobError::IdentityMismatch { .. }
        | JobError::StepLimit(_)
        | JobError::ActuatorTestInterrupted
        | JobError::OnSiteInterventionRequired(_) => false,
    }
}

/// The error's `log_text`, cut to the detail's bound.
fn detail(error: &JobError) -> String {
    truncated(error.log_text(), MAX_FAILURE_DETAIL_LEN)
}

/// The reason's name and its plain numeric fields, written by hand: a `Debug` rendering would
/// carry the journal's text and a voltage the VCI read, which the detail leaves out. The nested
/// teardown and confirmation outcomes are left to the operational log.
pub(crate) fn on_site_text(reason: &OnSiteReason) -> String {
    let at = |at: &crate::journal::StepRef| format!("pc {} step {}", at.pc, at.steps);
    match reason {
        OnSiteReason::UnreadableJournal(_) => "UnreadableJournal".to_owned(),
        OnSiteReason::MissingJournal => "MissingJournal".to_owned(),
        OnSiteReason::RecoveryRequiredPoint {
            flash_session,
            at: step,
        } => format!(
            "RecoveryRequiredPoint: flash session {flash_session}, {}",
            at(step)
        ),
        OnSiteReason::RecoveryRequiredSection { section, at: step } => {
            format!("RecoveryRequiredSection: section {section}, {}", at(step))
        }
        OnSiteReason::UnknownStage(stage) => format!("UnknownStage: stage {stage}"),
        OnSiteReason::MissingEntryState { flash_session } => {
            format!("MissingEntryState: flash session {flash_session}")
        }
        OnSiteReason::InvalidEntryState(_) => "InvalidEntryState".to_owned(),
        OnSiteReason::UnconfirmedRequest { at: step } => {
            format!("UnconfirmedRequest: {}", at(step))
        }
        OnSiteReason::NotResumable { cause } => match cause {
            NotResumableCause::UnsafePrimitiveAhead { pc } => {
                format!("NotResumable: UnsafePrimitiveAhead, pc {pc}")
            }
            NotResumableCause::RecoveryRequiredAhead { section, pc } => {
                format!("NotResumable: RecoveryRequiredAhead, section {section}, pc {pc}")
            }
            NotResumableCause::PlanAhead { flash_session } => {
                format!("NotResumable: PlanAhead, flash session {flash_session}")
            }
            NotResumableCause::UninterruptibleSection { pc } => {
                format!("NotResumable: UninterruptibleSection, pc {pc}")
            }
            NotResumableCause::NoIdentity => "NotResumable: NoIdentity".to_owned(),
        },
        OnSiteReason::ProcedureResumeLimitReached { resumes, max } => {
            format!("ProcedureResumeLimitReached: {resumes} of {max} resumes")
        }
        OnSiteReason::ProcedureIdentityNotEstablished => {
            "ProcedureIdentityNotEstablished".to_owned()
        }
        OnSiteReason::RestartNotAllowed { flash_session } => {
            format!("RestartNotAllowed: flash session {flash_session}")
        }
        OnSiteReason::ResumeLimitReached {
            flash_session,
            resumes,
            max,
        } => {
            format!("ResumeLimitReached: flash session {flash_session}, {resumes} of {max} resumes")
        }
        OnSiteReason::SupplyVoltage {
            flash_session,
            millivolts,
        } => format!(
            "SupplyVoltage: flash session {flash_session}, {}",
            if millivolts.is_some() {
                "outside the declared range"
            } else {
                "no reading"
            }
        ),
        OnSiteReason::TargetVinDiffers => "TargetVinDiffers".to_owned(),
        OnSiteReason::IntendedVersionDiffers => "IntendedVersionDiffers".to_owned(),
        OnSiteReason::ArtifactDiffers => "ArtifactDiffers".to_owned(),
        OnSiteReason::JobContentDiffers => "JobContentDiffers".to_owned(),
        OnSiteReason::ControlsNotReturned => "ControlsNotReturned".to_owned(),
        OnSiteReason::InterruptedHoldingControls => "InterruptedHoldingControls".to_owned(),
        #[cfg(test)]
        OnSiteReason::StoppedBeforeErase { flash_session, .. } => {
            format!("StoppedBeforeErase: flash session {flash_session}")
        }
        OnSiteReason::UnsafeContinuation {
            flash_session, pc, ..
        } => format!("UnsafeContinuation: flash session {flash_session}, pc {pc}"),
        OnSiteReason::MissingPlanEndState { flash_session, .. } => {
            format!("MissingPlanEndState: flash session {flash_session}")
        }
        OnSiteReason::SoftwareVersionNotEstablished { flash_session, .. } => {
            format!("SoftwareVersionNotEstablished: flash session {flash_session}")
        }
        OnSiteReason::UnexpectedSoftwareVersion { flash_session, .. } => {
            format!("UnexpectedSoftwareVersion: flash session {flash_session}")
        }
        OnSiteReason::PreconditionNotMet { flash_session, .. } => {
            format!("PreconditionNotMet: flash session {flash_session}")
        }
        OnSiteReason::PreconditionNotMetBeforeErase { flash_session, .. } => {
            format!("PreconditionNotMetBeforeErase: flash session {flash_session}")
        }
        OnSiteReason::IdentityNotEstablished {
            flash_session,
            identity,
            ..
        } => format!(
            "IdentityNotEstablished: flash session {flash_session}, {}",
            match identity {
                IdentityKind::Vin => "VIN",
                IdentityKind::HardwarePartNumber => "hardware part number",
                IdentityKind::SoftwareVersion => "software version",
            }
        ),
        OnSiteReason::DefaultSessionNotConfirmed { flash_session, .. } => {
            format!("DefaultSessionNotConfirmed: flash session {flash_session}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guards::GuardError;
    use crate::journal::StepRef;
    use crate::journal::{ControlItem, ControlOutcome, ControlStart, SettledBy};
    use diag_ir::VmState;
    use diag_ir::sources::TableError;
    use diag_ir::{Idempotency, Interruptible, Op, Section, Vm, VmError, WaitingOn};
    use std::path::PathBuf;

    const MARKER: &str = "MARKER-external-text";

    fn program() -> Program {
        crate::document::tests::empty_program()
    }

    fn run(error: JobError, first_run: bool, standing: &JournalStanding) -> JobOutcome {
        outcome::<VmState>(&Err(error), first_run, standing)
    }

    fn state(error: JobError, first_run: bool, standing: &JournalStanding) -> JobState {
        match run(error, first_run, standing) {
            JobOutcome::Terminal(state) => state,
            other => panic!("not terminal: {other:?}"),
        }
    }

    fn code_of(state: &JobState) -> &FailureCode {
        match state {
            JobState::Failed { code, .. } | JobState::PreconditionFailed { code, .. } => code,
            other => panic!("carries no code: {other:?}"),
        }
    }

    fn detail_of(state: &JobState) -> &str {
        match state {
            JobState::Failed { detail, .. }
            | JobState::PreconditionFailed { detail, .. }
            | JobState::NeedsOnSiteRecovery { detail } => detail,
            other => panic!("carries no detail: {other:?}"),
        }
    }

    fn rpc() -> HostError {
        HostError::Rpc {
            rpc: "StartComPrimitive",
            status: Box::new(tonic::Status::unavailable(MARKER)),
        }
    }

    /// The `index`th error of `list`, built afresh: `JobError` is not `Clone`.
    fn nth(list: fn() -> Vec<JobError>, index: usize) -> JobError {
        list().swap_remove(index)
    }

    /// A refusal before the run ends by what the journal holds (ADR-513 item 7).
    #[test]
    fn a_refusal_before_the_run_ends_by_the_journals_standing() {
        let code = || FailureCode::OperatorNotAllowed;
        let refused = |begun, standing: Option<JournalStanding>| {
            ended_by_standing(begun, standing.as_ref(), false, code())
        };
        // Not begun: a precondition failure whatever the standing says.
        assert_eq!(
            refused(false, None),
            JobState::PreconditionFailed {
                code: code(),
                detail: String::new()
            }
        );
        assert_eq!(
            refused(true, Some(JournalStanding::Clean)),
            JobState::Failed {
                code: code(),
                detail: String::new(),
                procedure_code: None
            }
        );
        assert_eq!(
            refused(true, Some(decided())),
            verdict_state(&JournalVerdict::Failed {
                code: "c".to_owned(),
                detail: "d".to_owned()
            })
        );
        assert_eq!(
            refused(true, Some(on_site_standing())),
            on_site(&OnSiteReason::ResumeLimitReached {
                flash_session: 1,
                resumes: 2,
                max: 2
            })
        );
        // A journal that goes on, or one only the program can read, is for on-site recovery.
        for standing in [Some(RESUMABLE), None] {
            assert!(matches!(
                refused(true, standing),
                JobState::NeedsOnSiteRecovery { .. }
            ));
        }
    }

    /// Without the program a journal that cannot be read back is on site at once, and a missing
    /// one is clean.
    #[test]
    fn a_journal_that_cannot_be_read_has_a_standing_without_the_program() {
        assert_eq!(
            JournalStanding::without_program(Err(&JournalError::NotFound)),
            Some(JournalStanding::Clean)
        );
        for error in [JournalError::WrongJob, JournalError::UnsupportedVersion(9)] {
            assert_eq!(
                JournalStanding::without_program(Err(&error)),
                Some(on_site_with(OnSiteReason::UnreadableJournal(
                    error.to_string()
                )))
            );
        }
    }

    /// An on-site standing for a reason that holds no text.
    fn on_site_standing() -> JournalStanding {
        on_site_with(OnSiteReason::ResumeLimitReached {
            flash_session: 1,
            resumes: 2,
            max: 2,
        })
    }

    fn on_site_with(reason: OnSiteReason) -> JournalStanding {
        JournalStanding::OnSite {
            reason,
            flash_unfinished: false,
        }
    }

    use JournalStanding::Clean;

    /// A journal a resume would go on from. Which flash plans it reached does not change the
    /// outcome of a run.
    const RESUMABLE: JournalStanding = JournalStanding::Resumable {
        flash_unfinished: false,
    };

    /// A decided standing, for a test that needs any decision.
    fn decided() -> JournalStanding {
        JournalStanding::Decided(JournalVerdict::Failed {
            code: "c".to_owned(),
            detail: "d".to_owned(),
        })
    }

    /// A refusal every resume would meet again: one of each variant that `repeats_on_every_resume`
    /// takes.
    fn deterministic_errors() -> Vec<JobError> {
        vec![
            JobError::SeveralTargets { count: 2 },
            JobError::NoDeclarations,
            JobError::NoArtifact,
            JobError::ArtifactMismatch {
                named: "a".to_owned(),
                actual: "b".to_owned(),
            },
            JobError::SegmentOutsideArtifact {
                pc: 1,
                session: 1,
                segment: 1,
                end: 9,
                artifact_len: 4,
            },
            JobError::Undeclared {
                pc: 0,
                source: VmError::StackUnderflow,
            },
            JobError::Refused {
                pc: 0,
                source: HostError::NoResponse,
            },
            JobError::Program(diag_ir::ProgramError::BoundaryOutOfOrder { flash_session: 1 }),
            JobError::Sources(TableError::Duplicate {
                service_id: 1,
                field_id: 2,
            }),
            JobError::Vm {
                pc: 2,
                source: VmError::StackUnderflow,
            },
            JobError::ArtifactDiffersFromJournal,
            JobError::CommLogMismatch,
            JobError::NoCommLogDir,
            JobError::CurrentThreadRuntime,
            JobError::GuardsMissing,
        ]
    }

    /// Interruptions the next resume may get past.
    fn transient_errors() -> Vec<JobError> {
        vec![
            JobError::Host {
                pc: 1,
                source: HostError::NoResponse,
            },
            JobError::Link(HostError::NoResponse),
            JobError::IdentityRead {
                pc: 1,
                identity: IdentityKind::Vin,
                source: HostError::NoResponse,
            },
            JobError::IdentityUnreadable {
                pc: 1,
                identity: IdentityKind::Vin,
            },
            JobError::NoReprogrammingSlot,
            JobError::LinkUnconfirmed,
            JobError::Panicked,
            JobError::Journal(JournalError::Poisoned),
            JobError::Journal(JournalError::Io(std::io::Error::other("x"))),
            JobError::VehicleLock(GuardError::OtherVehicleHeld),
            JobError::Unanswerable(WaitingOn::Timer),
            JobError::Cancelled,
        ]
    }

    #[test]
    fn a_finished_run_is_completed() {
        let program = program();
        let finished = Ok(Vm::new(&program).state);
        assert_eq!(
            outcome(&finished, true, &Clean),
            JobOutcome::Terminal(JobState::Completed)
        );
        assert_eq!(
            outcome(&finished, false, &RESUMABLE),
            JobOutcome::Terminal(JobState::Completed)
        );
    }

    #[test]
    fn a_procedure_failure_carries_its_own_code_and_detail_and_never_an_agent_code() {
        // A procedure may name its code after an agent's; it stays the procedure's.
        for code in ["internal", "VinMismatch", "linkNotOpened", "x"] {
            for standing in [Clean, RESUMABLE, on_site_standing()] {
                let error = JobError::ProcedureFailed {
                    pc: 3,
                    code: code.to_owned(),
                    detail: "the check failed".to_owned(),
                };
                assert_eq!(
                    state(error, false, &standing),
                    JobState::Failed {
                        code: FailureCode::Procedure,
                        detail: "the check failed".to_owned(),
                        procedure_code: Some(code.to_owned()),
                    }
                );
            }
        }
        // The procedure's detail is cut to the bound, on a character boundary.
        let long = "é".repeat(MAX_FAILURE_DETAIL_LEN);
        let JobState::Failed { detail, .. } = state(
            JobError::ProcedureFailed {
                pc: 0,
                code: "c".to_owned(),
                detail: long,
            },
            true,
            &Clean,
        ) else {
            panic!("not failed");
        };
        assert_eq!(detail.len(), MAX_FAILURE_DETAIL_LEN);
    }

    #[test]
    fn identity_mismatches_name_the_kind_and_never_a_value() {
        let vin = state(
            JobError::IdentityMismatch {
                identity: IdentityKind::Vin,
            },
            false,
            &RESUMABLE,
        );
        assert_eq!(code_of(&vin), &FailureCode::VinMismatch);
        assert!(detail_of(&vin).contains("Vin"));
        let hardware = state(
            JobError::IdentityMismatch {
                identity: IdentityKind::HardwarePartNumber,
            },
            false,
            &Clean,
        );
        assert_eq!(code_of(&hardware), &FailureCode::VariantMismatch);
        let software = state(
            JobError::IdentityMismatch {
                identity: IdentityKind::SoftwareVersion,
            },
            false,
            &Clean,
        );
        assert_eq!(code_of(&software), &FailureCode::Other);
    }

    #[test]
    fn a_stop_the_vm_made_is_a_procedure_error_whatever_the_journal() {
        for standing in [Clean, RESUMABLE, on_site_standing()] {
            let s = state(JobError::StepLimit(9), true, &standing);
            assert_eq!(code_of(&s), &FailureCode::ProcedureError);
        }
        // A VM error is the run's own stop while the journal holds nothing; once it holds the
        // stop, the journal's verdict is reported (see the decided-standing tests).
        let s = state(
            JobError::Vm {
                pc: 2,
                source: VmError::StackUnderflow,
            },
            true,
            &Clean,
        );
        assert_eq!(code_of(&s), &FailureCode::ProcedureError);
        assert!(matches!(s, JobState::Failed { .. }));
    }

    #[test]
    fn a_vm_error_on_a_journal_a_resume_goes_on_from_needs_on_site_recovery() {
        let error = || JobError::Vm {
            pc: 2,
            source: VmError::StackUnderflow,
        };
        let s = state(error(), false, &RESUMABLE);
        assert!(matches!(s, JobState::NeedsOnSiteRecovery { .. }), "{s:?}");
        assert!(!detail_of(&s).is_empty());
    }

    #[test]
    fn an_on_site_ending_names_the_reason_and_its_fields() {
        let s = state(
            JobError::OnSiteInterventionRequired(OnSiteReason::ResumeLimitReached {
                flash_session: 2,
                resumes: 3,
                max: 3,
            }),
            false,
            &RESUMABLE,
        );
        assert_eq!(
            s,
            JobState::NeedsOnSiteRecovery {
                detail: "ResumeLimitReached: flash session 2, 3 of 3 resumes".to_owned()
            }
        );
        // The strings and the voltage a reason holds stay out.
        for reason in [
            OnSiteReason::UnreadableJournal(MARKER.to_owned()),
            OnSiteReason::InvalidEntryState(MARKER.to_owned()),
            OnSiteReason::SupplyVoltage {
                flash_session: 1,
                millivolts: Some(12_345_678),
            },
        ] {
            let s = state(JobError::OnSiteInterventionRequired(reason), true, &Clean);
            assert!(!detail_of(&s).contains(MARKER));
            assert!(!detail_of(&s).contains("12345678"));
        }
        let at = StepRef { pc: 4, steps: 9 };
        let s = state(
            JobError::OnSiteInterventionRequired(OnSiteReason::UnconfirmedRequest { at }),
            false,
            &Clean,
        );
        assert_eq!(detail_of(&s), "UnconfirmedRequest: pc 4 step 9");
    }

    /// A resume given another job than the journal's names the reason and nothing else: no
    /// hash, and the state is the terminal on-site one whether or not the journal was resumable
    /// (ADR-485).
    #[test]
    fn a_differing_job_content_ends_the_job_on_site_naming_only_the_reason() {
        for resumable in [RESUMABLE, Clean] {
            let s = state(
                JobError::OnSiteInterventionRequired(OnSiteReason::JobContentDiffers),
                false,
                &resumable,
            );
            assert_eq!(
                s,
                JobState::NeedsOnSiteRecovery {
                    detail: "JobContentDiffers".to_owned()
                }
            );
        }
        assert_eq!(
            on_site_text(&OnSiteReason::JobContentDiffers),
            "JobContentDiffers"
        );
    }

    #[test]
    fn an_on_site_standing_ends_the_job_at_once_whatever_the_error() {
        let expected = JobState::NeedsOnSiteRecovery {
            detail: "ResumeLimitReached: flash session 1, 2 of 2 resumes".to_owned(),
        };
        let lists: [fn() -> Vec<JobError>; 2] = [deterministic_errors, transient_errors];
        for list in lists {
            for index in 0..list().len() {
                for first_run in [true, false] {
                    let error = nth(list, index);
                    let name = format!("{error:?}");
                    assert_eq!(
                        run(error, first_run, &on_site_standing()),
                        JobOutcome::Terminal(expected.clone()),
                        "{name}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_cancel_is_cancelled_while_the_journal_is_clean_and_open_after() {
        for first_run in [true, false] {
            assert_eq!(
                state(JobError::Cancelled, first_run, &Clean),
                JobState::Cancelled
            );
            assert_eq!(
                run(JobError::Cancelled, first_run, &RESUMABLE),
                JobOutcome::Open
            );
        }
    }

    #[test]
    fn a_refusal_before_the_first_request_is_a_precondition_failure() {
        let errors = || {
            deterministic_errors()
                .into_iter()
                // A VM error is a stop, not a refusal, on a clean journal.
                .filter(|error| !matches!(error, JobError::Vm { .. }))
                .filter(|error| {
                    // These four are the agent's own faults, not the job's.
                    !matches!(
                        error,
                        JobError::CommLogMismatch
                            | JobError::NoCommLogDir
                            | JobError::CurrentThreadRuntime
                            | JobError::GuardsMissing
                    )
                })
        };
        for error in errors() {
            let s = state(error, true, &Clean);
            assert!(matches!(s, JobState::PreconditionFailed { .. }), "{s:?}");
            assert_eq!(code_of(&s), &FailureCode::JobRefused);
            assert!(!detail_of(&s).is_empty());
        }
        // On a resume the same refusal is a failure.
        for error in errors() {
            let s = state(error, false, &Clean);
            assert!(matches!(s, JobState::Failed { .. }), "{s:?}");
            assert_eq!(code_of(&s), &FailureCode::JobRefused);
        }
    }

    #[test]
    fn a_refusal_on_a_journal_a_resume_goes_on_from_needs_on_site_recovery() {
        for index in 0..deterministic_errors().len() {
            for first_run in [true, false] {
                let error = nth(deterministic_errors, index);
                let name = format!("{error:?}");
                let JobOutcome::Terminal(s) = run(error, first_run, &RESUMABLE) else {
                    panic!("{name}: not terminal");
                };
                assert!(matches!(s, JobState::NeedsOnSiteRecovery { .. }), "{name}");
                assert!(!detail_of(&s).is_empty(), "{name}");
            }
        }
        let s = state(JobError::ArtifactDiffersFromJournal, false, &RESUMABLE);
        assert!(matches!(s, JobState::NeedsOnSiteRecovery { .. }));
        let s = state(JobError::ArtifactDiffersFromJournal, false, &Clean);
        assert_eq!(code_of(&s), &FailureCode::JobRefused);
    }

    #[test]
    fn a_link_that_did_not_open_is_not_an_exchange_failure() {
        let s = state(JobError::Link(HostError::NoResponse), true, &Clean);
        assert!(matches!(s, JobState::PreconditionFailed { .. }));
        assert_eq!(code_of(&s), &FailureCode::LinkNotOpened);
        // On a resume the link is one more exchange.
        let s = state(JobError::Link(HostError::NoResponse), false, &Clean);
        assert!(matches!(s, JobState::Failed { .. }));
        assert_eq!(code_of(&s), &FailureCode::ExchangeFailed);
        let s = state(JobError::LinkUnconfirmed, true, &Clean);
        assert!(matches!(s, JobState::PreconditionFailed { .. }));
        assert_eq!(code_of(&s), &FailureCode::DeviceLocked);
    }

    #[test]
    fn only_a_fault_of_the_agent_is_internal() {
        for error in [
            JobError::NoReprogrammingSlot,
            JobError::CurrentThreadRuntime,
            JobError::CommLogMismatch,
            JobError::NoCommLogDir,
            JobError::GuardsMissing,
        ] {
            let s = state(error, true, &Clean);
            assert!(matches!(s, JobState::PreconditionFailed { .. }), "{s:?}");
            assert_eq!(code_of(&s), &FailureCode::Internal);
        }
        let s = state(JobError::NoCommLogDir, false, &Clean);
        assert!(matches!(s, JobState::Failed { .. }));
        // A panic and a journal fault can happen mid-run, so they are failures on a first run too.
        for first_run in [true, false] {
            for error in [
                JobError::Panicked,
                JobError::Journal(JournalError::Poisoned),
                JobError::Journal(JournalError::Io(std::io::Error::other(MARKER))),
            ] {
                let s = state(error, first_run, &Clean);
                assert!(matches!(s, JobState::Failed { .. }), "{s:?}");
                assert_eq!(code_of(&s), &FailureCode::Internal);
            }
        }
        let s = state(
            JobError::Journal(JournalError::Io(std::io::Error::other(MARKER))),
            true,
            &Clean,
        );
        assert!(matches!(s, JobState::Failed { .. }), "{s:?}");
        assert_eq!(code_of(&s), &FailureCode::Internal);
        assert!(!detail_of(&s).contains(MARKER));
        // A failed exchange claims neither side.
        for error in [
            JobError::Host {
                pc: 1,
                source: HostError::NoResponse,
            },
            JobError::IdentityUnreadable {
                pc: 1,
                identity: IdentityKind::Vin,
            },
            JobError::IdentityRead {
                pc: 1,
                identity: IdentityKind::Vin,
                source: HostError::NoResponse,
            },
            JobError::VehicleLock(GuardError::OtherVehicleHeld),
        ] {
            let s = state(error, true, &Clean);
            assert!(matches!(s, JobState::Failed { .. }), "{s:?}");
            assert_eq!(code_of(&s), &FailureCode::ExchangeFailed);
        }
        let s = state(JobError::Unanswerable(WaitingOn::Hmi), false, &Clean);
        assert_eq!(code_of(&s), &FailureCode::Other);
    }

    #[test]
    fn a_transient_error_on_a_journal_a_resume_goes_on_from_is_open() {
        for first_run in [true, false] {
            for index in 0..transient_errors().len() {
                let error = nth(transient_errors, index);
                let name = format!("{error:?}");
                assert_eq!(
                    run(error, first_run, &RESUMABLE),
                    JobOutcome::Open,
                    "{name}"
                );
            }
        }
    }

    #[test]
    fn a_job_another_run_owns_reports_nothing() {
        for standing in [Clean, RESUMABLE, decided(), on_site_standing()] {
            for first_run in [true, false] {
                assert_eq!(
                    run(JobError::Journal(JournalError::InUse), first_run, &standing),
                    JobOutcome::None
                );
                assert_eq!(
                    run(
                        JobError::Journal(JournalError::AlreadyExists),
                        first_run,
                        &standing
                    ),
                    JobOutcome::None
                );
            }
        }
    }

    /// Errors that carry text NGR does not write: a worker's, the system's or the document's.
    fn marker_errors() -> Vec<JobError> {
        vec![
            JobError::Link(rpc()),
            JobError::Link(HostError::WorkerStart {
                spawn_failed: true,
                reason: MARKER.to_owned(),
            }),
            JobError::Link(HostError::DeclaredLink(MARKER.to_owned())),
            JobError::Host {
                pc: 1,
                source: rpc(),
            },
            JobError::Host {
                pc: 1,
                source: HostError::StreamFailedBeforeSend(Box::new(HostError::DeclaredLink(
                    MARKER.to_owned(),
                ))),
            },
            JobError::Refused {
                pc: 1,
                source: rpc(),
            },
            JobError::Refused {
                pc: 1,
                source: HostError::DeclaredLink(MARKER.to_owned()),
            },
            JobError::IdentityRead {
                pc: 1,
                identity: IdentityKind::Vin,
                source: rpc(),
            },
            JobError::VehicleLock(GuardError::UnsafeDir(PathBuf::from(MARKER))),
            JobError::VehicleLock(GuardError::UnlistableDir(PathBuf::from(MARKER))),
            JobError::VehicleLock(GuardError::NotAFile(PathBuf::from(MARKER))),
            JobError::VehicleLock(GuardError::InvalidVci(MARKER.to_owned())),
            JobError::VehicleLock(GuardError::Io(std::io::Error::other(MARKER))),
            JobError::Journal(JournalError::Io(std::io::Error::other(MARKER))),
            JobError::Journal(JournalError::InvalidJobId(MARKER.to_owned())),
            JobError::Sources(TableError::Document {
                service_id: 1,
                field_id: 2,
                reason: MARKER.to_owned(),
            }),
            JobError::OnSiteInterventionRequired(OnSiteReason::UnreadableJournal(
                MARKER.to_owned(),
            )),
            JobError::OnSiteInterventionRequired(OnSiteReason::InvalidEntryState(
                MARKER.to_owned(),
            )),
        ]
    }

    #[test]
    fn no_detail_carries_external_text() {
        let standings = || {
            [
                Clean,
                RESUMABLE,
                decided(),
                on_site_with(OnSiteReason::UnreadableJournal(MARKER.to_owned())),
                on_site_with(OnSiteReason::InvalidEntryState(MARKER.to_owned())),
            ]
        };
        let count = marker_errors().len();
        for index in 0..count {
            for first_run in [true, false] {
                for standing in standings() {
                    let error = marker_errors().swap_remove(index);
                    let text = error.log_text();
                    assert!(!text.contains(MARKER), "log_text: {text}");
                    if let JobOutcome::Terminal(s) = run(error, first_run, &standing) {
                        assert!(!detail_of(&s).contains(MARKER), "{text}: {s:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_detail_is_cut_to_the_bound() {
        let long = "x".repeat(4 * MAX_FAILURE_DETAIL_LEN);
        let s = state(
            JobError::ArtifactMismatch {
                named: long.clone(),
                actual: long,
            },
            true,
            &Clean,
        );
        assert!(detail_of(&s).len() <= MAX_FAILURE_DETAIL_LEN);
    }

    fn at(pc: u32) -> StepRef {
        StepRef { pc, steps: 1 }
    }

    fn content() -> crate::journal::JobContent {
        crate::journal::JobContent::Document([7; 32])
    }

    fn key() -> JobKey {
        JobKey {
            job_id: shared_proto::JobId("0190f5a8-7c2e-7d4b-9a6e-3f1c2b4d5e6f".to_owned()),
            generation: 1,
        }
    }

    fn request_program() -> Program {
        let mut program = program();
        program.code = vec![
            Op::PushBytes(0),
            Op::ServiceRequest { service: 0x22 },
            Op::Pop,
        ];
        program
    }

    fn recovery_required_section() -> Section {
        Section {
            start_pc: 0,
            end_pc: 3,
            interruptible: Interruptible::RecoveryRequired,
            idempotency: Idempotency::Safe,
            expected_millis: 0,
        }
    }

    #[test]
    fn a_missing_journal_is_clean_on_a_first_run_and_judged_by_restart_on_a_resume() {
        let dir = tempfile::tempdir().unwrap();
        // No primitive, section or plan: a plain start, so a missing journal loses nothing.
        let plain = program();
        let mut guarded = request_program();
        guarded.sections = vec![recovery_required_section()];
        for first_run in [true, false] {
            assert_eq!(
                JournalStanding::read(dir.path(), &key(), &plain, first_run),
                Clean
            );
        }
        assert_eq!(
            JournalStanding::read(dir.path(), &key(), &guarded, true),
            Clean
        );
        // The runner creates the journal before it sends anything, so a resume that finds none
        // of a program that is not a plain start cannot tell what was sent.
        assert_eq!(
            JournalStanding::read(dir.path(), &key(), &guarded, false),
            on_site_with(OnSiteReason::MissingJournal)
        );
        // A job ID that cannot name a journal never had one.
        for first_run in [true, false] {
            assert_eq!(
                JournalStanding::of(
                    &guarded,
                    Err(&JournalError::InvalidJobId("x".to_owned())),
                    first_run
                ),
                Clean
            );
        }
    }

    #[test]
    fn an_intent_in_a_recovery_required_section_without_a_marker_needs_on_site_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let mut program = request_program();
        program.sections = vec![recovery_required_section()];
        let mut journal =
            Journal::create(dir.path(), &key(), None, None, None, &content()).unwrap();
        assert_eq!(
            JournalStanding::read(dir.path(), &key(), &program, true),
            Clean
        );
        journal.commit_intent(at(1)).unwrap();
        let standing = JournalStanding::read(dir.path(), &key(), &program, true);
        assert!(
            matches!(
                standing,
                JournalStanding::OnSite {
                    reason: OnSiteReason::RecoveryRequiredSection { section: 0, .. },
                    ..
                }
            ),
            "{standing:?}"
        );
        // Whatever the run's error, the job ends in on-site recovery.
        let s = state(JobError::Cancelled, true, &standing);
        assert!(matches!(s, JobState::NeedsOnSiteRecovery { .. }), "{s:?}");
        assert!(detail_of(&s).starts_with("RecoveryRequiredSection: section 0"));
    }

    #[test]
    fn the_standing_is_what_the_next_resume_would_decide() {
        let dir = tempfile::tempdir().unwrap();
        let program = request_program();
        // One that holds no request marker.
        let mut journal =
            Journal::create(dir.path(), &key(), None, None, None, &content()).unwrap();
        assert_eq!(
            JournalStanding::read(dir.path(), &key(), &program, false),
            Clean
        );
        assert_eq!(
            JournalStanding::of(&program, Ok(journal.state()), true),
            Clean
        );
        // One that holds a marker no state confirms: a resume needs someone on site.
        journal.commit_request(at(1)).unwrap();
        assert!(matches!(
            JournalStanding::read(dir.path(), &key(), &program, true),
            JournalStanding::OnSite {
                reason: OnSiteReason::UnconfirmedRequest { .. },
                ..
            }
        ));
        // A journal that cannot be read back is on-site as well, on a resume and on a first run.
        for first_run in [true, false] {
            assert!(matches!(
                JournalStanding::of(&program, Err(&JournalError::Poisoned), first_run),
                JournalStanding::OnSite {
                    reason: OnSiteReason::UnreadableJournal(_),
                    ..
                }
            ));
        }
        // A journal that holds a decision.
        journal
            .commit_procedure_failed(at(1), "c", "detail")
            .unwrap();
        assert_eq!(
            JournalStanding::read(dir.path(), &key(), &program, false),
            JournalStanding::Decided(JournalVerdict::Failed {
                code: "c".to_owned(),
                detail: "detail".to_owned(),
            })
        );
    }

    /// The standing of a fresh journal that `fill` wrote to.
    fn standing_after(program: &Program, fill: impl FnOnce(&mut Journal)) -> JournalStanding {
        let dir = tempfile::tempdir().unwrap();
        let mut journal =
            Journal::create(dir.path(), &key(), None, None, None, &content()).unwrap();
        fill(&mut journal);
        JournalStanding::read(dir.path(), &key(), program, false)
    }

    /// A refusal every resume meets again and a transient error, each with its own constructor.
    fn errors_of_both_kinds() -> [fn() -> JobError; 2] {
        [
            || {
                JobError::Sources(TableError::Duplicate {
                    service_id: 1,
                    field_id: 2,
                })
            },
            || JobError::Link(HostError::NoResponse),
        ]
    }

    /// The journal's verdict ends the job at once, whatever the run's error, on a first run and
    /// on a resume (a pre-run check refuses before the journal is read).
    fn assert_verdict(standing: &JournalStanding, expected: &JobState) {
        let mut errors: Vec<fn() -> JobError> = errors_of_both_kinds().to_vec();
        errors.push(|| JobError::Cancelled);
        errors.push(|| JobError::Panicked);
        errors.push(|| JobError::Vm {
            pc: 2,
            source: VmError::StackUnderflow,
        });
        for error in errors {
            for first_run in [true, false] {
                let error = error();
                let name = format!("{error:?}");
                assert_eq!(
                    run(error, first_run, standing),
                    JobOutcome::Terminal(expected.clone()),
                    "{name}"
                );
            }
        }
    }

    #[test]
    fn a_journal_that_holds_a_procedure_failure_reports_it_whatever_the_error() {
        let standing = standing_after(&request_program(), |journal| {
            journal.commit_request(at(1)).unwrap();
            journal
                .commit_procedure_failed(at(1), "E42", "the check failed")
                .unwrap();
        });
        let expected = JobState::Failed {
            code: FailureCode::Procedure,
            detail: "the check failed".to_owned(),
            procedure_code: Some("E42".to_owned()),
        };
        assert_verdict(&standing, &expected);
        // An empty code (no journal holds one) is left out, as for the run's own error.
        let standing = JournalStanding::Decided(JournalVerdict::Failed {
            code: String::new(),
            detail: "x".to_owned(),
        });
        let s = state(JobError::Cancelled, false, &standing);
        assert!(
            matches!(
                &s,
                JobState::Failed {
                    procedure_code: None,
                    ..
                }
            ),
            "{s:?}"
        );
    }

    #[test]
    fn a_journal_that_holds_an_identity_abort_reports_the_kind() {
        for (identity, code) in [
            (IdentityKind::Vin, FailureCode::VinMismatch),
            (
                IdentityKind::HardwarePartNumber,
                FailureCode::VariantMismatch,
            ),
        ] {
            let standing = standing_after(&program(), |journal| {
                journal.commit_identity_mismatch(identity).unwrap();
            });
            assert!(
                matches!(standing, JournalStanding::Decided(_)),
                "{standing:?}"
            );
            let expected = state(JobError::IdentityMismatch { identity }, false, &Clean);
            assert_eq!(code_of(&expected), &code);
            assert_verdict(&standing, &expected);
            assert!(detail_of(&expected).contains(&format!("{identity:?}")));
        }
        // Any other kind claims no more than the job's expectation failed.
        let standing = JournalStanding::Decided(JournalVerdict::Aborted {
            identity: IdentityKind::SoftwareVersion,
        });
        let s = state(JobError::Cancelled, false, &standing);
        assert_eq!(code_of(&s), &FailureCode::Other);
    }

    #[test]
    fn a_journal_that_holds_a_stop_reports_what_the_run_that_stopped_reported() {
        use crate::journal::RunStop;
        let stop = StepRef { pc: 3, steps: 9 };
        let standing = standing_after(&program(), |journal| {
            journal
                .commit_run_stopped(stop, RunStop::StepLimit)
                .unwrap();
        });
        let expected = state(JobError::StepLimit(9), false, &Clean);
        assert_eq!(code_of(&expected), &FailureCode::ProcedureError);
        assert_verdict(&standing, &expected);
        let standing = standing_after(&program(), |journal| {
            journal
                .commit_run_stopped(stop, RunStop::Vm(VmError::StackUnderflow))
                .unwrap();
        });
        let expected = state(
            JobError::Vm {
                pc: 3,
                source: VmError::StackUnderflow,
            },
            false,
            &Clean,
        );
        assert_eq!(code_of(&expected), &FailureCode::ProcedureError);
        assert_verdict(&standing, &expected);
    }

    /// A verdict's text is cut as the run's own error's is.
    #[test]
    fn a_verdict_s_detail_is_cut_to_the_bound() {
        let standing = JournalStanding::Decided(JournalVerdict::Failed {
            code: "c".to_owned(),
            detail: "é".repeat(MAX_FAILURE_DETAIL_LEN),
        });
        let s = state(JobError::Cancelled, false, &standing);
        assert_eq!(detail_of(&s).len(), MAX_FAILURE_DETAIL_LEN);
    }

    /// Three requests, each under a section that is safe to repeat and may be interrupted, and a
    /// VIN source: a checkpoint after the first is a point to resume from.
    fn resumable_program() -> Program {
        let mut program = program();
        for service in [0x22, 0x10, 0x3E] {
            program
                .code
                .extend([Op::PushBytes(0), Op::ServiceRequest { service }, Op::Pop]);
        }
        program.constants = vec![vec![1]];
        program.sections = (0..3)
            .map(|index| Section {
                start_pc: index * 3,
                end_pc: index * 3 + 3,
                interruptible: Interruptible::Yes,
                idempotency: Idempotency::Safe,
                expected_millis: 0,
            })
            .collect();
        program.identity.vin = Some(diag_ir::Source::EcuService {
            target: 0,
            service_id: 1,
            field_id: 3,
        });
        program
    }

    #[test]
    fn a_journal_a_resume_goes_on_from_is_resumable() {
        let dir = tempfile::tempdir().unwrap();
        let program = resumable_program();
        let state_bytes = |pc: u32, steps: u64| {
            let mut state = Vm::new(&program).state;
            state.pc = pc;
            state.steps = steps;
            postcard::to_allocvec(&state).unwrap()
        };
        let vin = crate::journal::Vin::new("WDB12345678901234".to_owned());
        let mut journal =
            Journal::create(dir.path(), &key(), Some(&vin), None, None, &content()).unwrap();
        journal.commit_run_start(at(0), &state_bytes(0, 0)).unwrap();
        journal.commit_request(StepRef { pc: 1, steps: 1 }).unwrap();
        journal
            .commit_checkpoint(StepRef { pc: 1, steps: 1 }, &state_bytes(2, 2))
            .unwrap();
        let standing = JournalStanding::read(dir.path(), &key(), &program, false);
        assert_eq!(standing, RESUMABLE);
        // The same journal standing decides the run's end: a transient error leaves the job
        // open, a refusal every resume repeats ends it.
        assert_eq!(run(JobError::Cancelled, false, &standing), JobOutcome::Open);
        let s = state(JobError::NoDeclarations, false, &standing);
        assert!(matches!(s, JobState::NeedsOnSiteRecovery { .. }), "{s:?}");
    }

    #[test]
    fn a_link_the_document_refuses_repeats_on_every_resume() {
        let s = state(
            JobError::Link(HostError::DeclaredLink("x".to_owned())),
            false,
            &RESUMABLE,
        );
        assert!(matches!(s, JobState::NeedsOnSiteRecovery { .. }), "{s:?}");
        assert!(!detail_of(&s).is_empty());
        // A link that did not open for the moment, or a setup the worker refused (its module
        // not listed yet), is one more interruption.
        for source in [
            HostError::NoResponse,
            HostError::Setup("the worker reports no module"),
        ] {
            assert_eq!(
                run(JobError::Link(source), false, &RESUMABLE),
                JobOutcome::Open
            );
        }
    }

    /// A journal fault after the journal read back a decision leaves the job open: the
    /// decision may not be durable.
    #[test]
    fn a_journal_fault_on_a_decided_journal_leaves_the_job_open() {
        for error in [
            JobError::Journal(JournalError::Io(std::io::Error::other("x"))),
            JobError::Journal(JournalError::Poisoned),
        ] {
            assert_eq!(run(error, true, &decided()), JobOutcome::Open);
        }
    }

    /// A journal with something held: whatever refuses a run for good ends the job as not given
    /// back, and anything that may pass leaves it for the next cleanup.
    #[test]
    fn a_journal_with_something_held_ends_on_site_only_for_what_every_resume_would_refuse() {
        let not_returned = on_site(&OnSiteReason::ControlsNotReturned);
        let held = JournalStanding::CleanUp;
        assert_eq!(state(JobError::NoArtifact, false, &held), not_returned);
        assert_eq!(run(JobError::Panicked, false, &held), JobOutcome::Open);
        assert_eq!(
            ended_by_standing(true, Some(&held), false, FailureCode::Internal),
            not_returned
        );
        assert_eq!(held.ended_by_run_cancel(true), None);
        assert_eq!(
            state(JobError::ActuatorTestInterrupted, false, &held),
            interrupted_outputs_returned()
        );
    }

    /// A journal that shows something held is that whatever the program, and a resume of a
    /// completed one with nothing left reports completion.
    #[test]
    fn a_journals_held_controls_and_completion_give_its_standing() {
        let dir = tempfile::tempdir().unwrap();
        let program = program();
        let mut journal =
            Journal::create(dir.path(), &key(), None, None, None, &content()).unwrap();
        journal.commit_run_start(at(0), b"state").unwrap();
        journal
            .commit_control_started(ControlStart {
                target: 0,
                item: ControlItem::IoControl { did: 0x1100 },
                request: vec![0x2F, 0x11, 0x00, 0x00],
                mask: None,
            })
            .unwrap();
        journal.commit_run_completed(b"state").unwrap();
        assert_eq!(
            JournalStanding::without_program(Ok(journal.state())),
            Some(JournalStanding::CleanUp)
        );
        assert_eq!(
            JournalStanding::of(&program, Ok(journal.state()), false),
            JournalStanding::CleanUp
        );
        journal
            .commit_control_settled(
                0,
                ControlItem::IoControl { did: 0x1100 },
                ControlOutcome::Settled {
                    by: SettledBy::Answer,
                    mask: None,
                },
            )
            .unwrap();
        let standing = JournalStanding::without_program(Ok(journal.state()));
        assert_eq!(
            standing.and_then(|standing| standing.settled_state()),
            Some(JobState::Completed)
        );
    }
}
