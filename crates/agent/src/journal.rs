//! Write-job journal (design 5.5, 8.2.5; ADR-229, ADR-244).
//!
//! One append-only file per job and ownership generation records what a write job has done:
//! the completed steps, the last confirmed block, the ECU identity, the per-stage resume counts
//! the write-ahead intent markers, and the IO controls and routines the job has to give back
//! (ADR-605), with the completion of a run that ended holding some (ADR-606). Each commit appends one checksummed frame and syncs the
//! file before it returns, so a crash or a power loss leaves every commit that returned `Ok`
//! readable. Reading the file back folds the records into [`RecoveryFacts`], which a handover's
//! checkpoint summary carries unchanged.
//!
//! Layout: the magic, the format version (`u32` LE), then frames of `len: u32 LE`,
//! `crc32: u32 LE` and a postcard payload of `len` bytes. The first frame is the [`JobKey`]
//! header; every later frame is one record.
//!
//! The journal only records. Committing a marker before the request it guards, and ending the
//! job when a commit fails, are the runner's duties (ADR-244).

use std::collections::BTreeSet;
#[cfg(test)]
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use diag_ir::{IdentityKind, VmError};
use serde::{Deserialize, Serialize};
use shared_proto::JobId;
use worker_host::service::OperatingMode;

use crate::state::StateDirError;

/// The journal format this build writes and reads.
pub const FORMAT_VERSION: u32 = 2;
/// The longest procedure failure code a journal record holds, in bytes: the longest code
/// `Program::validate` accepts (ADR-280).
pub const MAX_FAILURE_CODE_LEN: usize = diag_ir::MAX_FAILURE_CODE_LEN;
/// The longest procedure failure detail a journal record holds, in bytes (ADR-280).
pub const MAX_FAILURE_DETAIL_LEN: usize = diag_ir::MAX_FAILURE_DETAIL_LEN;
/// The largest frame payload, in bytes. A record that would exceed it is refused.
pub const MAX_FRAME: u32 = 1 << 20;

const MAGIC: [u8; 8] = *b"NGRJRNL\0";
/// Magic and format version.
const PREAMBLE: usize = MAGIC.len() + 4;
/// Length and CRC in front of each payload.
pub(crate) const FRAME_HEADER: usize = 8;

/// The journal of one job under one ownership generation (ADR-229: a device that gets a job
/// back starts a new journal for the new generation).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobKey {
    pub job_id: JobId,
    pub generation: u64,
}

/// A diagnostic primitive: `pc` is its instruction and `steps` is `VmState::steps` before it
/// runs, which keeps counting across resumes, so it orders steps even when a loop repeats `pc`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepRef {
    pub pc: u32,
    pub steps: u64,
}

/// A stage that has its own resume count. The IR gives it a meaning; the journal only keeps
/// stages apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct StageId(pub u32);

/// The VIN a job targets. It is personal data (design 16.2): `Debug` hides it, there is no
/// `Display`, and callers use [`Vin::as_str`] only to compare and to write the communication
/// log's header, which has the journal's protection (design 8.11). The journal keeps it as given;
/// [`Vin::is_well_formed`] is the rule for whether it is well-formed, used by the
/// restart's gates and the job guards (ADR-261, ADR-262).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Vin(String);

impl Vin {
    pub fn new(vin: String) -> Self {
        Self(vin)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether this VIN is well-formed: 17 characters, each an ASCII digit or upper-case letter
    /// other than I, O and Q.
    pub fn is_well_formed(&self) -> bool {
        Self::is_well_formed_text(&self.0)
    }

    /// Whether `text` is a well-formed VIN (see [`Vin::is_well_formed`]).
    pub fn is_well_formed_text(text: &str) -> bool {
        shared_proto::is_well_formed_vin(text)
    }
}

impl std::fmt::Debug for Vin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Vin(<redacted>)")
    }
}

/// What a restart, or a device that takes the job over, needs to know from the journal
/// (ADR-229). It is the state the journal folds its records into, and the journal's part of the
/// checkpoint summary sent for handover, carried unchanged; the summary adds what the job itself
/// names and the journal does not record (the target ECU and the stage reached; design 8.2.5).
/// The target VIN and the version being written are journal facts (ADR-261, ADR-268).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryFacts {
    pub key: JobKey,
    /// The last completed step.
    pub last_step: Option<StepRef>,
    /// The hardware part number as the ECU answered it (the field's bytes, undecoded).
    pub ecu_hardware_part_number: Option<Vec<u8>>,
    /// The software version read before the first erase (the field's bytes, undecoded).
    pub pre_erase_software_version: Option<Vec<u8>>,
    /// Resumes made per stage, sorted by stage.
    pub resume_counts: Vec<(StageId, u16)>,
    /// The key of the current resume attempt; `None` for the original run.
    pub attempt_key: Option<Vec<u8>>,
    /// The latest transfer attempt.
    pub transfer: Option<TransferAttempt>,
    /// The newest request intent, journaled before its request is sent: a request at or past a
    /// plan's recovery-required point that is neither the erase nor RequestTransferExit
    /// (ADR-253), or the first of a pass through a `RecoveryRequired` section outside every plan
    /// (ADR-291).
    pub last_intent: Option<StepRef>,
    /// The VIN the job targeted at its first run, recorded before any other record, so a resume
    /// can tell that the job's own data changed (ADR-261). `None` when the job named none.
    pub target_vin: Option<Vin>,
    /// The software version the job intends to write (the procedure's software-version field,
    /// raw bytes like `pre_erase_software_version`), recorded at the first run right after the
    /// target VIN, so a resume can tell that the job's own data changed (ADR-268). `None` when
    /// the job named none.
    pub intended_software_version: Option<Vec<u8>>,
    /// The SHA-256 of the flash artifact the job was created with, recorded at the first run
    /// right after the target VIN and the intended software version, so a resume can tell that
    /// it was handed another artifact (ADR-344). `None` when the job carried none, and in a
    /// journal written before that decision.
    pub artifact_sha256: Option<[u8; 32]>,
    /// The procedure ended itself as failed (`Op::Fail`, ADR-280). Terminal: no record follows
    /// it except the control records and a cleanup pass's records, and a restart does not resume
    /// the job.
    pub procedure_failed: Option<ProcedureFailure>,
    /// The restart ended itself on an identity check that failed (ADR-286). Terminal like
    /// `procedure_failed`: only control and cleanup-pass records follow it, and a restart does not
    /// resume the job.
    pub identity_mismatch: Option<IdentityKind>,
    /// A run stopped on the step limit or on an instruction the VM refused (ADR-288). Terminal
    /// like `procedure_failed`: only control and cleanup-pass records follow it, and a restart
    /// does not resume the job.
    pub run_stopped: Option<StoppedRun>,
    /// The first request journaled before a primitive outside the plans that is not safe to
    /// repeat (ADR-335 item 2). `None` when the job sent none.
    pub first_request: Option<StepRef>,
    /// The newest such request.
    pub last_request: Option<StepRef>,
    /// The request named by the newest `RequestNotSent` record: the run that committed it
    /// ended with the request provably unsent (ADR-392). It names `last_request` or is `None`;
    /// a newer request is not withdrawn by it.
    pub last_request_unsent: Option<StepRef>,
    /// The newest request marker that is not withdrawn (ADR-392): the one a restart judges.
    /// `None` when there is no marker or every marker was withdrawn.
    pub standing_request: Option<StepRef>,
    /// `standing_request` as it was when `last_request` was committed, which a withdrawal of
    /// `last_request` brings back.
    pub standing_before_last_request: Option<StepRef>,
}

/// Why a run stopped without reaching the program's end or a `Fail` (ADR-288).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunStop {
    /// The run reached the job's step limit (`JobLimits::max_steps`, ADR-287).
    StepLimit,
    /// The VM refused the instruction at the stop.
    Vm(VmError),
    /// The request at the stop would take control of `did` and is none of the variant's
    /// services, or does not fit the parameters of the service it looks like, so it was not sent
    /// (ADR-605 item 2). Appended last: the variant index is part of the encoding.
    ControlRefused { did: u16 },
    /// The run held control of `did` past its time limit (ADR-605 item 9). Appended last.
    ControlTimeLimit { did: u16 },
}

/// A run's stop, as journaled (ADR-288).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoppedRun {
    /// The instruction the run stopped at and the step count it had reached.
    pub at: StepRef,
    pub reason: RunStop,
}

/// A declared failure of the procedure, as journaled (ADR-280).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcedureFailure {
    /// The `Fail` instruction's position and step count.
    pub at: StepRef,
    /// The procedure's code, cut to the runner's limit.
    pub code: String,
    /// The procedure's detail text (lossily decoded, cut to the runner's limit).
    pub detail: String,
}

impl RecoveryFacts {
    fn new(key: JobKey) -> Self {
        Self {
            key,
            last_step: None,
            ecu_hardware_part_number: None,
            pre_erase_software_version: None,
            resume_counts: Vec::new(),
            attempt_key: None,
            transfer: None,
            last_intent: None,
            target_vin: None,
            intended_software_version: None,
            artifact_sha256: None,
            procedure_failed: None,
            identity_mismatch: None,
            run_stopped: None,
            first_request: None,
            last_request: None,
            last_request_unsent: None,
            standing_request: None,
            standing_before_last_request: None,
        }
    }

    /// Whether the newest request is withdrawn: its run ended with it provably unsent
    /// (ADR-392), so it counts as no request at all.
    pub fn last_request_withdrawn(&self) -> bool {
        self.last_request.is_some() && self.last_request_unsent == self.last_request
    }

    /// The resumes made in `stage`.
    pub fn resume_count(&self, stage: StageId) -> u16 {
        self.resume_counts
            .iter()
            .find(|(id, _)| *id == stage)
            .map_or(0, |(_, count)| *count)
    }

    /// Applies `record`, or leaves the facts unchanged and says why it does not fit.
    fn apply(&mut self, record: &Record) -> Result<(), &'static str> {
        let after_last_step =
            |at: &StepRef, facts: &Self| facts.last_step.is_none_or(|last| at.steps > last.steps);
        // What the job holds changes no fact, and is given back also after the job's verdict
        // (ADR-605 item 3). `JournalState::check_control` judges these records.
        if matches!(
            record,
            Record::ControlStarted(_) | Record::ControlSettled { .. }
        ) {
            return Ok(());
        }
        // The cleanup pass after a restart counts itself also after a verdict (ADR-606). It is
        // no resume of the program, so no transfer is marked interrupted by it.
        if matches!(
            record,
            Record::CleanupPass { .. } | Record::SectionInterrupted
        ) {
            return Ok(());
        }
        // A declared failure ends the job (ADR-280), and so does an identity abort (ADR-286).
        if self.procedure_failed.is_some() {
            return Err("no record follows a procedure failure");
        }
        if self.identity_mismatch.is_some() {
            return Err("no record follows an identity mismatch");
        }
        if self.run_stopped.is_some() {
            return Err("no record follows a stopped run");
        }
        match record {
            Record::TargetVin(vin) => {
                // Where it may appear is `creation_prefix_allowed`'s rule; a second one is refused
                // here as well.
                if self.target_vin.is_some() {
                    return Err("the target VIN is already set");
                }
                self.target_vin = Some(vin.clone());
            }
            Record::IntendedSoftwareVersion(version) => {
                // Where it may appear is `creation_prefix_allowed`'s rule; a second one is
                // refused here as well.
                if self.intended_software_version.is_some() {
                    return Err("the intended software version is already set");
                }
                // An empty field would match an ECU that answers with an empty one (ADR-268).
                if version.is_empty() {
                    return Err("the intended software version is empty");
                }
                self.intended_software_version = Some(version.clone());
            }
            Record::ArtifactSha256(hash) => {
                // Where it may appear is `creation_prefix_allowed`'s rule; a second one is
                // refused here as well.
                if self.artifact_sha256.is_some() {
                    return Err("the artifact hash is already set");
                }
                self.artifact_sha256 = Some(*hash);
            }
            // The control records and these are judged above or by `JournalState`.
            Record::ControlStarted(_)
            | Record::ControlSettled { .. }
            | Record::RunCompleted { .. }
            | Record::SectionInterrupted
            | Record::CleanupPass { .. }
            | Record::SectionEntered { .. }
            | Record::SectionLeft { .. } => {}
            Record::JobContent(_) => {
                // It changes no fact. Where it may appear, which also refuses a second one, is
                // `creation_prefix_allowed`'s rule; `JournalState` holds the value.
            }
            Record::RunStart { at, .. } => {
                // It names no request and changes no fact; only its place is checked.
                if !after_last_step(at, self) {
                    return Err("a run start must come after the last step");
                }
            }
            Record::Step { at, .. } => {
                if !after_last_step(at, self) {
                    return Err("a step must come after the last step");
                }
                self.last_step = Some(*at);
                if let Some(transfer) = self.transfer.as_mut()
                    && !transfer.interrupted
                    && let Some(exit) = transfer.exit.as_mut()
                    && !exit.complete
                {
                    exit.last_post_step = Some(*at);
                }
            }
            Record::Block { block } => {
                let transfer = self
                    .open_transfer()
                    .ok_or("a block needs an open transfer")?;
                if transfer.exit.is_some() {
                    return Err("a block cannot follow RequestTransferExit");
                }
                if transfer.last_block.is_some_and(|last| *block <= last) {
                    return Err("blocks must increase");
                }
                transfer.last_block = Some(*block);
            }
            Record::EcuHardwarePartNumber(value) => {
                // A restart compares the ECU against this value, so it cannot change once the
                // ECU may hold a partial image.
                if self.transfer.is_some() && self.ecu_hardware_part_number.as_ref() != Some(value)
                {
                    return Err(
                        "the hardware part number cannot change after the transfer started",
                    );
                }
                self.ecu_hardware_part_number = Some(value.clone());
            }
            Record::PreEraseSoftwareVersion(value) => {
                if self.transfer.is_some() {
                    return Err("the pre-erase version must come before the transfer");
                }
                self.pre_erase_software_version = Some(value.clone());
            }
            Record::Resume {
                stage,
                count,
                attempt_key,
            } => {
                let next = self
                    .resume_count(*stage)
                    .checked_add(1)
                    .ok_or("the resume count is at its maximum")?;
                if *count != next {
                    return Err("a resume must count one more");
                }
                match self
                    .resume_counts
                    .binary_search_by_key(stage, |(id, _)| *id)
                {
                    Ok(index) => self.resume_counts[index].1 = next,
                    Err(index) => self.resume_counts.insert(index, (*stage, next)),
                }
                self.attempt_key = attempt_key.clone();
                // The attempt in progress ended with the interruption: steps from here on
                // belong to the recovery, not to its transfer or post-transfer steps.
                if let Some(transfer) = self.transfer.as_mut() {
                    transfer.interrupted = true;
                }
            }
            Record::TransferStart { stage, at } => {
                if !after_last_step(at, self) {
                    return Err("a marker must come after the last step");
                }
                // A new attempt starts clean: the previous exit marker and post-transfer
                // progress go with the previous attempt (ADR-229).
                self.transfer = Some(TransferAttempt {
                    stage: *stage,
                    started_at: *at,
                    last_block: None,
                    exit: None,
                    interrupted: false,
                });
            }
            Record::TransferExitIntent { at } => {
                if !after_last_step(at, self) {
                    return Err("a marker must come after the last step");
                }
                let transfer = self
                    .open_transfer()
                    .ok_or("RequestTransferExit needs an open transfer")?;
                if transfer.exit.is_some() {
                    return Err("RequestTransferExit is already marked");
                }
                transfer.exit = Some(TransferExit {
                    intent_at: *at,
                    last_post_step: None,
                    complete: false,
                });
            }
            Record::Intent { at } => {
                if !after_last_step(at, self) {
                    return Err("a marker must come after the last step");
                }
                if self.last_intent.is_some_and(|last| at.steps <= last.steps) {
                    return Err("intents must come in step order");
                }
                self.last_intent = Some(*at);
            }
            Record::Checkpoint { at, .. } => {
                // It names no request and changes no fact; only its place is checked.
                if !after_last_step(at, self) {
                    return Err("a checkpoint must come after the last step");
                }
                // The request marker and the checkpoint of one primitive share a step count, so
                // the relation is not strict. (The order against the latest checkpoint, which the
                // facts do not hold, is `JournalState::checkpoint_in_order`.)
                if self.last_request.is_some_and(|last| at.steps < last.steps) {
                    return Err("a checkpoint must not precede the last request");
                }
            }
            Record::Request { at } => {
                if !after_last_step(at, self) {
                    return Err("a request must come after the last step");
                }
                if self.last_request.is_some_and(|last| at.steps <= last.steps) {
                    return Err("requests must come in step order");
                }
                self.first_request.get_or_insert(*at);
                self.last_request = Some(*at);
                self.standing_before_last_request = self.standing_request;
                self.standing_request = Some(*at);
            }
            Record::RequestNotSent { at } => {
                if self.last_request != Some(*at) {
                    return Err("a withdrawn request must be the last request");
                }
                if self.last_request_unsent == Some(*at) {
                    return Err("the request is withdrawn already");
                }
                if !after_last_step(at, self) {
                    return Err("a withdrawn request must come after the last step");
                }
                self.last_request_unsent = Some(*at);
                self.standing_request = self.standing_before_last_request;
            }
            Record::PostTransferComplete => {
                let exit = self.open_transfer().and_then(|t| t.exit.as_mut()).ok_or(
                    "post-transfer completion needs RequestTransferExit in an open transfer",
                )?;
                if exit.complete {
                    return Err("the post-transfer steps are already complete");
                }
                exit.complete = true;
            }
            Record::ProcedureFailed { at, code, detail } => {
                // The runner bounds the text; a record read back is not trusted.
                if code.is_empty() || code.len() > MAX_FAILURE_CODE_LEN {
                    return Err("a procedure failure's code is empty or too long");
                }
                if detail.len() > MAX_FAILURE_DETAIL_LEN {
                    return Err("a procedure failure's detail is too long");
                }
                if !after_last_step(at, self) {
                    return Err("a procedure failure must come after the last step");
                }
                self.procedure_failed = Some(ProcedureFailure {
                    at: *at,
                    code: code.clone(),
                    detail: detail.clone(),
                });
            }
            Record::IdentityMismatch { identity } => {
                // A restart aborts on another vehicle's VIN or hardware part number only; a
                // software version that differs is an on-site ending (ADR-286 item 1).
                if *identity == IdentityKind::SoftwareVersion {
                    return Err("an identity abort names a VIN or a hardware part number");
                }
                self.identity_mismatch = Some(*identity);
            }
            Record::RunStopped { at, reason } => {
                if !after_last_step(at, self) {
                    return Err("a run's stop must come after the last step");
                }
                self.run_stopped = Some(StoppedRun {
                    at: *at,
                    reason: reason.clone(),
                });
            }
        }
        Ok(())
    }

    /// The transfer attempt, unless a resume interrupted it.
    fn open_transfer(&mut self) -> Option<&mut TransferAttempt> {
        self.transfer
            .as_mut()
            .filter(|transfer| !transfer.interrupted)
    }
}

/// One transfer attempt, from its transfer-start marker on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferAttempt {
    pub stage: StageId,
    /// The erase or RequestDownload the marker was committed before.
    pub started_at: StepRef,
    /// The last confirmed block (progress only, ADR-229 item 3).
    pub last_block: Option<u32>,
    pub exit: Option<TransferExit>,
    /// A resume came after the marker: this attempt takes no more blocks or post-transfer
    /// progress, and only a new transfer-start marker opens another.
    pub interrupted: bool,
}

/// The RequestTransferExit marker and the post-transfer progress after it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferExit {
    /// The RequestTransferExit the marker was committed before.
    pub intent_at: StepRef,
    /// The last step completed after the marker, until the post-transfer steps complete.
    pub last_post_step: Option<StepRef>,
    /// The post-transfer steps reached their end boundary.
    pub complete: bool,
}

/// Everything read back from a journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalState {
    pub facts: RecoveryFacts,
    /// The newest VM state a step record or a run start carried (postcard `VmState`, opaque
    /// here), with the step it was taken after (for a run start, the step count it starts at).
    pub last_vm_state: Option<(StepRef, Vec<u8>)>,
    /// The VM state the one in `last_vm_state` replaced, if any. A redo of the transfer finds
    /// the entry state here when the newest state is the plan's end state (ADR-271 item 2).
    /// Two states are enough, by this invariant: at most one end state follows a pass's newest
    /// entry-standing state, because the end state is recorded only by a step from inside the
    /// plan and every run that starts from a restored entry state commits a run start
    /// (ADR-274). Memory stays bounded however long a loop runs.
    pub previous_vm_state: Option<(StepRef, Vec<u8>)>,
    /// The newest VM state of any record that carries one: a checkpoint, a run start or a step
    /// with a state (ADR-335 item 2). Unlike the two above it follows the checkpoints of a
    /// plain procedure, which they do not (the flash-plan restart reads those only). A
    /// checkpoint and a step are at the step they completed, a run start at the step count it
    /// starts at.
    ///
    /// Only `fold_record` writes it in a way that keeps
    /// [`JournalState::last_completed_state`] consistent.
    pub latest_checkpoint: Option<(StepRef, Vec<u8>)>,
    /// The state of the newest completed step (a checkpoint or a step with a state) while run
    /// starts hold `latest_checkpoint`; `None` otherwise, and when there is no such step. Read
    /// through [`JournalState::last_completed_state`].
    completed_before_run_start: Option<(StepRef, Vec<u8>)>,
    /// `latest_checkpoint` is a run start's state.
    latest_is_run_start: bool,
    /// Records in the journal.
    pub records: u64,
    /// What the job was created with (ADR-485); `None` in a journal written before that
    /// decision, and when a torn tail cut the record off. Kept apart from `facts`, so the
    /// summary sent for handover carries no hash.
    pub job_content: Option<JobContent>,
    /// The journal holds a run start, which the hook that said Go precedes (ADR-513).
    run_started: bool,
    /// Read through [`JournalState::open_controls`]. Kept apart from `facts`, so the summary sent
    /// for handover carries none.
    open_controls: OpenControls,
    /// The final VM state of a run that completed while it held something (ADR-606).
    completed_state: Option<Vec<u8>>,
    /// A cleanup pass recorded that the run was interrupted inside a section (ADR-605 item 8).
    section_interrupted: bool,
    /// Read through [`JournalState::open_sections`].
    open_sections: Option<BTreeSet<u32>>,
    /// The cleanup-only passes restarts have begun (ADR-606).
    cleanup_passes: u16,
}

/// The IO controls and routines held, in the order they were first started, as the control
/// records fold into them (ADR-605 items 2 and 3). The journal's state keeps one, and the runner
/// keeps one for the run it is making, which a job without a journal has too.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenControls(Vec<OpenControl>);

/// What a job holds until it gives it back (ADR-605 item 2). Its variant order is part of the
/// journal format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ControlItem {
    /// Control of the outputs of a data identifier (InputOutputControlByIdentifier).
    IoControl { did: u16 },
    /// A started routine (RoutineControl).
    Routine { rid: u16 },
}

/// A request that takes control or starts a routine, as it is journaled before it is sent
/// (ADR-605 item 3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlStart {
    /// The target's index in `Program::targets`, 0 for a program that lists none.
    pub target: u8,
    pub item: ControlItem,
    /// The request that gives the item back, from its SID on, without the control enable mask:
    /// the returnControlToECU or stopRoutine request.
    pub request: Vec<u8>,
    /// The control enable mask bits this request takes, `None` for a routine and for an IO
    /// control whose returnControlToECU takes no mask.
    pub mask: Option<Vec<u8>>,
}

/// An IO control or routine that was started and is not settled, as
/// [`JournalState::open_controls`] folds it from the records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenControl {
    pub target: u8,
    pub item: ControlItem,
    /// [`ControlStart::request`] of the newest start.
    pub request: Vec<u8>,
    /// The bits taken and not settled: the union of the starts' masks less the settled bits.
    pub mask: Option<Vec<u8>>,
    /// Why the newest attempt to give it back failed; a later start clears it.
    pub not_returned: Option<NotReturned>,
    /// What [`SettledBy::NotTaken`] goes back to: set by a start, cleared by any outcome.
    undo: Option<Undo>,
    /// When the run may hold the control no longer, by the agent's monotonic clock. Kept only
    /// in the run's registry ([`OpenControls::limit_until`]): the journal holds no time.
    deadline: Option<tokio::time::Instant>,
    /// The return the run sent at the deadline got its end, so the cleanup does not send it
    /// again.
    returned_at_deadline: bool,
}

/// The item as it was before its newest start.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Undo {
    /// The start opened it.
    Remove,
    Restore {
        request: Vec<u8>,
        mask: Option<Vec<u8>>,
        not_returned: Option<NotReturned>,
        deadline: Option<tokio::time::Instant>,
    },
}

impl OpenControl {
    /// Whether the time limit of the control has passed at `now`.
    pub(crate) fn expired(&self, now: tokio::time::Instant) -> bool {
        self.deadline.is_some_and(|deadline| deadline <= now)
    }

    /// Whether the run already sent the return of this control at its time limit and recorded
    /// how that ended.
    pub(crate) fn returned_at_deadline(&self) -> bool {
        self.returned_at_deadline
    }

    /// The request that gives back everything still held: `request`, then the mask.
    pub fn cleanup_request(&self) -> Vec<u8> {
        let mask = self.mask.as_deref().unwrap_or_default();
        [self.request.as_slice(), mask].concat()
    }
}

/// What showed that an item, or some of its mask bits, is no longer held (ADR-605 items 4 and
/// 7). The variant order is part of the journal format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SettledBy {
    /// A positive answer to a returnControlToECU or stopRoutine, the procedure's or the
    /// cleanup's.
    Answer,
    /// A negative answer with an NRC the item's definition lists.
    ListedNrc(u8),
    /// A positive answer to a change to the default session or to an ECUReset on the target.
    SessionEnded,
    /// The item's newest start was answered negatively or is known not to have been sent. It
    /// undoes that start alone: what the item held before stays held. It takes no mask, and
    /// is refused once another outcome of the item followed the start.
    NotTaken,
}

/// Why an item could not be given back. The variant order is part of the journal format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NotReturned {
    /// A negative answer with an NRC that does not settle the item.
    Nrc(u8),
    /// The request was sent and no answer came.
    NoAnswer,
    /// The request was not sent: no link, or the vehicle did not pass its checks.
    NotSent,
}

/// How an attempt on an open item ended. The variant order is part of the journal format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ControlOutcome {
    /// The item is given back. With a `mask`, only the bits it names are: the item stays open
    /// while any other bit is held. Without one, the whole item is.
    Settled {
        by: SettledBy,
        mask: Option<Vec<u8>>,
    },
    /// The item stays open.
    NotReturned(NotReturned),
}

/// What a job was created with, as the journal binds it (ADR-485): the SHA-256 of the job
/// document's bytes, or, for a job that is a program only, of the program's postcard encoding.
/// A restart compares it with the job it was handed, so a replaced program or document is not
/// resumed. The kind is part of the value: a document and a program never match, whatever their
/// bytes. The variant order is part of the journal format.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobContent {
    /// The job document's own hash (`JobDocument::sha256`).
    Document([u8; 32]),
    /// The hash of the encoded program, for a job without a document.
    Program([u8; 32]),
}

/// The hash is not printed: it identifies the job's content and logs name the reason only.
impl std::fmt::Debug for JobContent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Document(_) => "Document(<hash>)",
            Self::Program(_) => "Program(<hash>)",
        })
    }
}

/// One journal record. Variants are only ever appended: postcard encodes the variant index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum Record {
    Step {
        at: StepRef,
        vm_state: Option<Vec<u8>>,
    },
    Block {
        block: u32,
    },
    EcuHardwarePartNumber(Vec<u8>),
    PreEraseSoftwareVersion(Vec<u8>),
    Resume {
        stage: StageId,
        count: u16,
        attempt_key: Option<Vec<u8>>,
    },
    TransferStart {
        stage: StageId,
        at: StepRef,
    },
    TransferExitIntent {
        at: StepRef,
    },
    PostTransferComplete,
    /// Appended for ADR-253.
    Intent {
        at: StepRef,
    },
    /// The job's target VIN; only before any other record.
    TargetVin(Vin),
    /// The software version the job intends to write (ADR-268); only in the creation prefix,
    /// after the target VIN when there is one.
    IntendedSoftwareVersion(Vec<u8>),
    /// The VM state a run starts from, committed before the run's first step (ADR-272). Folds
    /// like a step that carries a state, and changes no fact.
    RunStart {
        at: StepRef,
        vm_state: Vec<u8>,
    },
    /// The procedure ended itself as failed (ADR-280); the job's last record except the
    /// control records. Changes no fact but `procedure_failed`.
    ProcedureFailed {
        at: StepRef,
        code: String,
        detail: String,
    },
    /// The restart ended on a failed identity check (ADR-286); the job's last record except the
    /// control records. Changes no fact but `identity_mismatch`.
    IdentityMismatch {
        identity: IdentityKind,
    },
    /// A run stopped on the step limit or on an instruction the VM refused (ADR-288); the job's
    /// last record except the control records. Changes no fact but `run_stopped`.
    RunStopped {
        at: StepRef,
        reason: RunStop,
    },
    /// The VM state after the diagnostic primitive at `at`, outside every plan's range
    /// (ADR-335 item 2). Changes no fact; the state folds into `latest_checkpoint` only.
    Checkpoint {
        at: StepRef,
        vm_state: Vec<u8>,
    },
    /// A request the primitive at `at` is about to send, committed before it: a primitive
    /// outside the plans that is not safe to repeat (ADR-335 item 2).
    Request {
        at: StepRef,
    },
    /// The SHA-256 of the job's flash artifact (ADR-344); only in the creation prefix, after the
    /// target VIN and the intended software version when there are any. Appended last: the
    /// variant index is part of the encoding.
    ArtifactSha256([u8; 32]),
    /// The run ended with the request marker at `at` committed and the request provably unsent
    /// (ADR-392): a refusal before the start, or a cancel before the send. Changes no fact but
    /// `last_request_unsent`. Appended last: the variant index is part of the encoding.
    RequestNotSent {
        at: StepRef,
    },
    /// What the job was created with (ADR-485); the last record of the creation prefix, after
    /// the target VIN, the intended software version and the artifact hash when there are any.
    /// Changes no recovery fact: it folds into `JournalState::job_content`. Appended last: the
    /// variant index is part of the encoding.
    JobContent(JobContent),
    /// Committed before a request that takes control or starts a routine is sent (ADR-605
    /// item 3). Changes no recovery fact and may follow a terminal record: it folds into
    /// `JournalState::open_controls`. Appended last: the variant index is part of the encoding.
    ControlStarted(ControlStart),
    /// The end of an attempt on an open item (ADR-605 item 3). Like `ControlStarted`, it changes
    /// no recovery fact and may follow a terminal record. Appended last: the variant index is
    /// part of the encoding.
    ControlSettled {
        target: u8,
        item: ControlItem,
        outcome: ControlOutcome,
    },
    /// The program ran to its end while the job still held something to give back, with the
    /// final VM state (ADR-606). The job's last record except the control records and the
    /// cleanup pass's records; folds into `JournalState::completed_state`. Appended last: the
    /// variant index is part of the encoding.
    RunCompleted {
        vm_state: Vec<u8>,
    },
    /// A cleanup-only pass found the run interrupted inside a section that may not be
    /// interrupted (ADR-605 item 8). Changes no recovery fact. Appended last: the variant index
    /// is part of the encoding.
    SectionInterrupted,
    /// A restart began a cleanup-only pass (ADR-606): `count` is one more than the passes
    /// recorded before. From this record on the job's program never runs again. Changes no
    /// recovery fact and takes no stage's resume count. Appended last: the variant index is part
    /// of the encoding.
    CleanupPass {
        count: u16,
    },
    /// A pass through instructions that may not be interrupted was entered: committed before the
    /// pass's first diagnostic primitive, keyed by the instruction the pass began at (ADR-607).
    /// Changes no recovery fact: it folds into `JournalState::open_sections`. No record of
    /// this kind follows a verdict. Appended last: the variant index is part of the encoding.
    SectionEntered {
        entry_pc: u32,
    },
    /// The pass keyed `entry_pc` left the instructions that may not be interrupted (ADR-607).
    /// Refused for a pass that is not open. Appended last: the variant index is part of the
    /// encoding.
    SectionLeft {
        entry_pc: u32,
    },
}

#[derive(Debug, Serialize, Deserialize)]
struct Header {
    key: JobKey,
    /// 0: none. MAC and encryption get their own values (design 5.5).
    protection: u8,
    created_unix_ms: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct Entry {
    seq: u64,
    at_unix_ms: u64,
    record: Record,
}

#[derive(Debug, thiserror::Error)]
pub enum JournalError {
    #[error("no journal for this job and generation")]
    NotFound,
    #[error("a journal for this job and generation already exists")]
    AlreadyExists,
    #[error("job ID {0:?} cannot name a journal file")]
    InvalidJobId(String),
    #[error("journal I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("an earlier commit failed; the journal takes no more records")]
    Poisoned,
    #[error("journal format version {0} is not supported")]
    UnsupportedVersion(u32),
    #[error("the journal belongs to another job or generation")]
    WrongJob,
    /// `source` is the decoder's error when a header or record did not decode.
    #[error("the journal is corrupt at byte {offset}: {reason}")]
    Corrupt {
        offset: u64,
        reason: &'static str,
        #[source]
        source: Option<postcard::Error>,
    },
    #[error("the record does not fit the journal: {0}")]
    Invariant(&'static str),
    #[error("the record is larger than a journal frame")]
    TooLarge,
    /// The record could not be encoded.
    #[error("the record cannot be encoded")]
    Unencodable(#[source] postcard::Error),
    /// A block count does not fit the journal's range.
    #[error("the record does not fit the journal: the block count is beyond the journal's range")]
    BlockCount(#[source] std::num::TryFromIntError),
    /// Another `Journal` of this job and generation is open for writing, in this process or
    /// another (ADR-255).
    #[error("the journal is open for writing elsewhere")]
    InUse,
}

/// Where commits go. A commit is durable once `append_sync` returns `Ok`.
pub trait Store {
    fn append_sync(&mut self, bytes: &[u8]) -> io::Result<()>;
}

/// The journal file, and the writer lock held for as long as it is open.
pub struct FileStore {
    file: File,
    len: u64,
    _writer: WriterLock,
}

impl std::fmt::Debug for FileStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileStore").finish_non_exhaustive()
    }
}

/// An exclusive OS lock on the journal's sidecar `.journal.lock` file (ADR-255). It makes the
/// `Journal` that holds it the journal's only writer. Dropping it unlocks the file; the OS drops
/// the lock with the file handle when the process dies, so a crashed run never blocks the next one. The sidecar is
/// never deleted: a process that locked a recreated file would not exclude one still holding
/// the old one. It is a separate file so that [`Journal::read`] works while a job writes, also
/// where file locks are mandatory (Windows).
pub(crate) struct WriterLock(File);

impl Drop for WriterLock {
    /// Unlocks before the handle closes. The lock belongs to the open file description, which a
    /// child process spawned meanwhile shares until it runs its program, so closing this handle
    /// alone would leave the journal locked for that moment and a writer that opens it then would
    /// get [`JournalError::InUse`]. Unlocking releases it for every handle to the description.
    fn drop(&mut self) {
        // An unlock that fails leaves the release to the close, as before.
        let _ = self.0.unlock();
    }
}

impl WriterLock {
    fn take(journal: &Path) -> Result<Self, JournalError> {
        Self::at(&journal.with_extension("journal.lock"))
    }

    /// Takes the exclusive lock on the file at `lock`, which it creates when missing. The
    /// communication log keeps its own lock this way (ADR-347).
    pub(crate) fn at(lock: &Path) -> Result<Self, JournalError> {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock)?;
        match file.try_lock() {
            Ok(()) => Ok(Self(file)),
            Err(fs::TryLockError::WouldBlock) => Err(JournalError::InUse),
            Err(fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }
}

impl Store for FileStore {
    fn append_sync(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(self.len))?;
        self.file.write_all(bytes)?;
        self.file.sync_all()?;
        self.len += bytes.len() as u64;
        Ok(())
    }
}

/// An open journal. Every `commit_*` returns only after the record is durable, and changes
/// [`Journal::state`] only then. After a failed write the journal is poisoned: a failed sync
/// can drop data the OS had accepted, so a later commit could claim what was lost.
pub struct Journal<S = FileStore> {
    store: S,
    state: JournalState,
    poisoned: bool,
}

impl<S> std::fmt::Debug for Journal<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Journal").finish_non_exhaustive()
    }
}

impl Journal<FileStore> {
    /// Creates the journal of `key` in `dir`. The file appears complete or not at all: the
    /// header is written and synced under a temporary name, then linked to the journal's name,
    /// which fails if that name exists. The journal's writer lock is taken first, so another
    /// writer of the same job gets [`JournalError::InUse`]. The job's `target_vin`, when it names
    /// one, is the first record and, as are the job's `intended_software_version` (next, or first
    /// without a VIN) and `artifact_sha256` (after both, ADR-344), part of the same write, so the
    /// journal exists with them or not at all. The job's `content` (ADR-485) is always the last
    /// record of that prefix.
    pub fn create(
        dir: &Path,
        key: &JobKey,
        target_vin: Option<&Vin>,
        intended_software_version: Option<&[u8]>,
        artifact_sha256: Option<&[u8; 32]>,
        content: &JobContent,
    ) -> Result<Self, JournalError> {
        let path = journal_path(dir, key)?;
        let writer = WriterLock::take(&path)?;
        let tmp = path.with_extension("journal.tmp");
        let mut bytes = Vec::with_capacity(64);
        bytes.extend_from_slice(&MAGIC);
        bytes.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
        let header = Header {
            key: key.clone(),
            protection: 0,
            created_unix_ms: unix_ms(),
        };
        push_frame(&mut bytes, &encode(&header)?)?;
        let mut facts = RecoveryFacts::new(key.clone());
        let mut records = 0;
        let prefix = target_vin
            .map(|vin| Record::TargetVin(vin.clone()))
            .into_iter()
            .chain(intended_software_version.map(|v| Record::IntendedSoftwareVersion(v.to_vec())))
            .chain(artifact_sha256.map(|hash| Record::ArtifactSha256(*hash)))
            .chain(std::iter::once(Record::JobContent(*content)));
        for record in prefix {
            creation_prefix_allowed(&record, records, &facts).map_err(JournalError::Invariant)?;
            facts.apply(&record).map_err(JournalError::Invariant)?;
            let entry = Entry {
                seq: records,
                at_unix_ms: unix_ms(),
                record,
            };
            push_frame(&mut bytes, &encode(&entry)?)?;
            records += 1;
        }
        let file = match create_linked(dir, &path, &tmp, &bytes, OpenOptions::new()) {
            Ok(file) => file,
            Err(CreateLinkedError::AlreadyExists) => return Err(JournalError::AlreadyExists),
            Err(CreateLinkedError::Io(error)) => return Err(error.into()),
        };
        Ok(Self {
            store: FileStore {
                file,
                len: bytes.len() as u64,
                _writer: writer,
            },
            state: JournalState {
                facts,
                last_vm_state: None,
                previous_vm_state: None,
                latest_checkpoint: None,
                completed_before_run_start: None,
                latest_is_run_start: false,
                records,
                job_content: Some(*content),
                run_started: false,
                open_controls: OpenControls::default(),
                completed_state: None,
                section_interrupted: false,
                open_sections: None,
                cleanup_passes: 0,
            },
            poisoned: false,
        })
    }

    /// Opens the journal of `key` in `dir` and reads it back. A frame left half-written by a
    /// commit that never returned is cut off; anything else that does not read back is
    /// [`JournalError::Corrupt`].
    ///
    /// Only the writer of a journal opens it: the journal's writer lock is taken before the file
    /// is read, so a second writer of the same job gets [`JournalError::InUse`] and never cuts off
    /// a frame the first one is writing (ADR-255). Other readers use [`Journal::read`], which
    /// takes no lock. A missing journal is [`JournalError::NotFound`] and leaves no lock file.
    pub fn open(dir: &Path, key: &JobKey) -> Result<Self, JournalError> {
        let path = journal_path(dir, key)?;
        match fs::metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(JournalError::NotFound);
            }
            Err(error) => return Err(error.into()),
            Ok(_) => {}
        }
        let writer = WriterLock::take(&path)?;
        let (file, bytes) = read_file(&path, true)?;
        let loaded = load(&bytes, key)?;
        if loaded.len < bytes.len() {
            tracing::warn!(
                external = %crate::oplog::External(path.display()),
                cut = bytes.len() - loaded.len,
                "journal ends in a frame its commit did not finish; cutting it off"
            );
            file.set_len(loaded.len as u64)?;
            file.sync_all()?;
        }
        Ok(Self {
            store: FileStore {
                file,
                len: loaded.len as u64,
                _writer: writer,
            },
            state: loaded.state,
            poisoned: false,
        })
    }
}

impl Journal {
    /// Reads the journal of `key` in `dir` without changing it: a half-written last frame is
    /// left in place and not counted. For readers other than the journal's writer (a summary,
    /// an audit upload).
    pub fn read(dir: &Path, key: &JobKey) -> Result<JournalState, JournalError> {
        let (_, bytes) = read_file(&journal_path(dir, key)?, false)?;
        Ok(load(&bytes, key)?.state)
    }
}

/// Opens `path` and reads it whole.
fn read_file(path: &Path, write: bool) -> Result<(File, Vec<u8>), JournalError> {
    let mut file = match OpenOptions::new().read(true).write(write).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(JournalError::NotFound);
        }
        Err(error) => return Err(error.into()),
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok((file, bytes))
}

impl<S: Store> Journal<S> {
    /// A journal that holds `state` on `store`, for tests of a commit that fails.
    #[cfg(test)]
    pub(crate) fn holding(store: S, state: JournalState) -> Self {
        Self {
            store,
            state,
            poisoned: false,
        }
    }

    /// A new, empty journal of `key` on `store`, for tests of the code that commits to it.
    #[cfg(test)]
    pub(crate) fn on_store(store: S, key: JobKey) -> Self {
        Self {
            store,
            state: JournalState {
                facts: RecoveryFacts::new(key),
                last_vm_state: None,
                previous_vm_state: None,
                latest_checkpoint: None,
                completed_before_run_start: None,
                latest_is_run_start: false,
                records: 0,
                job_content: None,
                run_started: false,
                open_controls: OpenControls::default(),
                completed_state: None,
                section_interrupted: false,
                open_sections: None,
                cleanup_passes: 0,
            },
            poisoned: false,
        }
    }

    /// The state as if the journal had been created with `content`, without a record in the
    /// store, for tests of a resume on a hand-built journal (ADR-485).
    #[cfg(test)]
    pub(crate) fn with_job_content(mut self, content: JobContent) -> Self {
        self.state.job_content = Some(content);
        self
    }

    /// Records the intended software version on a journal made by `on_store`, for tests.
    #[cfg(test)]
    pub(crate) fn commit_intended_software_version(
        &mut self,
        version: &[u8],
    ) -> Result<(), JournalError> {
        self.commit(Record::IntendedSoftwareVersion(version.to_vec()))
    }

    /// Records the target VIN on a journal made by `on_store`, for tests.
    #[cfg(test)]
    pub(crate) fn commit_target_vin(&mut self, vin: &Vin) -> Result<(), JournalError> {
        self.commit(Record::TargetVin(vin.clone()))
    }

    pub fn state(&self) -> &JournalState {
        &self.state
    }

    /// The checkpoint summary for handover: the facts, unchanged.
    pub fn summary(&self) -> RecoveryFacts {
        self.state.facts.clone()
    }

    /// Records a completed step and, optionally, the VM state after it.
    pub fn commit_step(
        &mut self,
        at: StepRef,
        vm_state: Option<&[u8]>,
    ) -> Result<(), JournalError> {
        // Refused before it is copied: a state this large cannot fit a frame.
        if vm_state.is_some_and(|state| state.len() > MAX_FRAME as usize) {
            return Err(JournalError::TooLarge);
        }
        self.commit(Record::Step {
            at,
            vm_state: vm_state.map(<[u8]>::to_vec),
        })
    }

    /// Records the VM state a run starts from, before the run's first step or request is sent
    /// (ADR-272). `at.steps` is the run's first step count.
    pub fn commit_run_start(&mut self, at: StepRef, vm_state: &[u8]) -> Result<(), JournalError> {
        if vm_state.len() > MAX_FRAME as usize {
            return Err(JournalError::TooLarge);
        }
        self.commit(Record::RunStart {
            at,
            vm_state: vm_state.to_vec(),
        })
    }

    /// Records a block the ECU confirmed, counted from the start of the transfer.
    pub fn commit_block(&mut self, block: u32) -> Result<(), JournalError> {
        self.commit(Record::Block { block })
    }

    pub fn commit_ecu_hardware_part_number(&mut self, value: &[u8]) -> Result<(), JournalError> {
        self.commit(Record::EcuHardwarePartNumber(value.to_vec()))
    }

    /// Records the software version read before the erase; refused once a transfer started.
    pub fn commit_pre_erase_software_version(&mut self, value: &[u8]) -> Result<(), JournalError> {
        self.commit(Record::PreEraseSoftwareVersion(value.to_vec()))
    }

    /// Counts a resume of `stage` and records the attempt's key with it in one record, and
    /// returns the new count. Committed before the resume's first request to the ECU.
    pub fn commit_resume(
        &mut self,
        stage: StageId,
        attempt_key: Option<&[u8]>,
    ) -> Result<u16, JournalError> {
        let count =
            self.state
                .facts
                .resume_count(stage)
                .checked_add(1)
                .ok_or(JournalError::Invariant(
                    "the resume count is at its maximum",
                ))?;
        self.commit(Record::Resume {
            stage,
            count,
            attempt_key: attempt_key.map(<[u8]>::to_vec),
        })?;
        Ok(count)
    }

    /// The transfer-start marker, committed before the first erase or RequestDownload of an
    /// attempt is sent. It clears the previous attempt's exit marker and post-transfer progress.
    pub fn commit_transfer_start(
        &mut self,
        stage: StageId,
        at: StepRef,
    ) -> Result<(), JournalError> {
        self.commit(Record::TransferStart { stage, at })
    }

    /// The RequestTransferExit marker, committed before the request is sent.
    pub fn commit_transfer_exit_intent(&mut self, at: StepRef) -> Result<(), JournalError> {
        self.commit(Record::TransferExitIntent { at })
    }

    /// Records that the post-transfer steps reached their end boundary.
    pub fn commit_post_transfer_complete(&mut self) -> Result<(), JournalError> {
        self.commit(Record::PostTransferComplete)
    }

    /// A request intent, committed before a request at or past a plan's recovery-required point
    /// (ADR-253), or before the first request of a pass through a `RecoveryRequired` section
    /// outside every plan (ADR-291), is sent, so a crash before its response still places the
    /// interruption at it.
    pub fn commit_intent(&mut self, at: StepRef) -> Result<(), JournalError> {
        self.commit(Record::Intent { at })
    }

    /// Records that the procedure ended itself as failed at `at`, the `Fail` instruction
    /// (ADR-280). Nothing can be committed after it. The text is bounded by the caller.
    pub fn commit_procedure_failed(
        &mut self,
        at: StepRef,
        code: &str,
        detail: &str,
    ) -> Result<(), JournalError> {
        self.commit(Record::ProcedureFailed {
            at,
            code: code.to_owned(),
            detail: detail.to_owned(),
        })
    }

    /// Records that the restart ended on a failed `identity` check (ADR-286). Only the control
    /// records can be committed after it.
    pub fn commit_identity_mismatch(&mut self, identity: IdentityKind) -> Result<(), JournalError> {
        self.commit(Record::IdentityMismatch { identity })
    }

    /// Records that a run stopped at `at` for `reason` (ADR-288). Only the control records can be
    /// committed after it.
    pub fn commit_run_stopped(&mut self, at: StepRef, reason: RunStop) -> Result<(), JournalError> {
        self.commit(Record::RunStopped { at, reason })
    }

    /// Records that the program ran to its end with something still held, and its final VM state
    /// (ADR-606). Only the control records and the cleanup pass's records can follow it.
    pub fn commit_run_completed(&mut self, vm_state: &[u8]) -> Result<(), JournalError> {
        if vm_state.len() > MAX_FRAME as usize {
            return Err(JournalError::TooLarge);
        }
        self.commit(Record::RunCompleted {
            vm_state: vm_state.to_vec(),
        })
    }

    /// Counts a cleanup-only pass of a restart (ADR-606) and returns the new count. Committed
    /// before the pass's first request to the ECU.
    pub fn commit_cleanup_pass(&mut self) -> Result<u16, JournalError> {
        let count = self
            .state
            .cleanup_passes
            .checked_add(1)
            .ok_or(JournalError::Invariant(
                "the cleanup pass count is at its maximum",
            ))?;
        self.commit(Record::CleanupPass { count })?;
        Ok(count)
    }

    /// Records that a cleanup pass found the run interrupted inside a section that may not be
    /// interrupted (ADR-605 item 8).
    pub fn commit_section_interrupted(&mut self) -> Result<(), JournalError> {
        self.commit(Record::SectionInterrupted)
    }

    /// Records that the pass keyed `entry_pc` through instructions that may not be interrupted
    /// is about to send its first request (ADR-607).
    pub fn commit_section_entered(&mut self, entry_pc: u32) -> Result<(), JournalError> {
        self.commit(Record::SectionEntered { entry_pc })
    }

    /// Records that the pass keyed `entry_pc` got past those instructions (ADR-607).
    pub fn commit_section_left(&mut self, entry_pc: u32) -> Result<(), JournalError> {
        self.commit(Record::SectionLeft { entry_pc })
    }

    /// Records the VM state after the diagnostic primitive at `at`, outside every plan's range
    /// (ADR-335 item 2), unless the step carries a boundary state already.
    pub fn commit_checkpoint(&mut self, at: StepRef, vm_state: &[u8]) -> Result<(), JournalError> {
        if vm_state.len() > MAX_FRAME as usize {
            return Err(JournalError::TooLarge);
        }
        self.commit(Record::Checkpoint {
            at,
            vm_state: vm_state.to_vec(),
        })
    }

    /// A request marker, committed before a primitive outside the plans that is not safe to
    /// repeat is sent, so a crash before its response still shows that it may have been
    /// (ADR-335 item 2).
    pub fn commit_request(&mut self, at: StepRef) -> Result<(), JournalError> {
        self.commit(Record::Request { at })
    }

    /// Withdraws the request marker at `at`, the newest, because the run ended with its request
    /// provably unsent (ADR-392): the marker then counts as no request, as the restart reads it.
    /// Never committed for a request that may have reached the ECU.
    pub fn commit_request_not_sent(&mut self, at: StepRef) -> Result<(), JournalError> {
        self.commit(Record::RequestNotSent { at })
    }

    /// Records a request that takes control or starts a routine, before it is sent (ADR-605
    /// item 3). Accepted also after a terminal record. A start of an item that is open adds its
    /// mask bits to it.
    pub fn commit_control_started(&mut self, start: ControlStart) -> Result<(), JournalError> {
        self.commit(Record::ControlStarted(start))
    }

    /// Records how an attempt on an open item ended (ADR-605 item 3). Accepted also after a
    /// terminal record.
    pub fn commit_control_settled(
        &mut self,
        target: u8,
        item: ControlItem,
        outcome: ControlOutcome,
    ) -> Result<(), JournalError> {
        self.commit(Record::ControlSettled {
            target,
            item,
            outcome,
        })
    }

    fn commit(&mut self, record: Record) -> Result<(), JournalError> {
        if self.poisoned {
            return Err(JournalError::Poisoned);
        }
        creation_prefix_allowed(&record, self.state.records, &self.state.facts)
            .map_err(JournalError::Invariant)?;
        self.state
            .checkpoint_in_order(&record)
            .map_err(JournalError::Invariant)?;
        self.state
            .check_control(&record)
            .map_err(JournalError::Invariant)?;
        let mut facts = self.state.facts.clone();
        facts.apply(&record).map_err(JournalError::Invariant)?;
        let entry = Entry {
            seq: self.state.records,
            at_unix_ms: unix_ms(),
            record,
        };
        let mut frame = Vec::new();
        push_frame(&mut frame, &encode(&entry)?)?;
        if let Err(error) = self.store.append_sync(&frame) {
            self.poisoned = true;
            return Err(error.into());
        }
        self.state.facts = facts;
        self.state.fold_record(entry.record);
        self.state.records += 1;
        Ok(())
    }
}

impl JournalState {
    /// The resumes made in all stages together.
    pub fn resume_total(&self) -> u64 {
        self.facts
            .resume_counts
            .iter()
            .map(|(_, count)| u64::from(*count))
            .sum::<u64>()
            + u64::from(self.cleanup_passes)
    }

    /// The VM state the newest completed step left, with that step: `latest_checkpoint`, or,
    /// where a run start replaced it, the state it replaced. A run start says where a run begins,
    /// not that anything completed since, so it does not move where the vehicle was left. A run
    /// start's own state places nothing, even one that does not decode.
    pub fn last_completed_state(&self) -> Option<&(StepRef, Vec<u8>)> {
        if self.latest_is_run_start {
            self.completed_before_run_start.as_ref()
        } else {
            self.latest_checkpoint.as_ref()
        }
    }

    /// Whether the job's run began (ADR-513): the journal holds a run start, or recorded progress
    /// that only a run makes (a completed step, an intent, a transfer or a first request), which
    /// a journal written before run starts existed (ADR-272) holds without one. A journal that
    /// was only created, or holds a resume and nothing else, reads as not begun.
    pub fn begun(&self) -> bool {
        self.run_started || self.holds_progress()
    }

    /// Whether the journal records progress that only a run makes: a completed step, an intent, a
    /// transfer, a first request, something held, or the program's end. A journal that holds none
    /// restarts the program from its first instruction and loses nothing.
    pub fn holds_progress(&self) -> bool {
        let facts = &self.facts;
        !self.open_controls().is_empty()
            || self.cleanup_passes > 0
            || self.completed_state.is_some()
            || facts.last_step.is_some()
            || facts.last_intent.is_some()
            || facts.transfer.is_some()
            || facts.first_request.is_some()
    }

    /// The IO controls and routines that were started and are not fully settled (ADR-605
    /// items 2 and 3), in the order they were first started; the cleanup goes through them from
    /// the last to the first. A later start of an open item does not move it.
    pub fn open_controls(&self) -> &[OpenControl] {
        self.open_controls.entries()
    }

    /// The final VM state, encoded, of a run that completed while it still held something to
    /// give back (ADR-606).
    pub fn completed_state(&self) -> Option<&[u8]> {
        self.completed_state.as_deref()
    }

    /// The cleanup-only passes restarts have begun (ADR-606).
    pub fn cleanup_passes(&self) -> u16 {
        self.cleanup_passes
    }

    /// The passes through instructions that may not be interrupted which were entered and not
    /// left, each by the instruction it began at (ADR-607). `None` when the journal holds no
    /// section record, as one written before them does.
    pub fn open_sections(&self) -> Option<&BTreeSet<u32>> {
        self.open_sections.as_ref()
    }

    /// Whether a cleanup pass recorded that the run was interrupted inside a section that may not
    /// be interrupted (ADR-605 item 8).
    pub fn section_interrupted(&self) -> bool {
        self.section_interrupted
    }

    /// Whether a control record fits the open items, and whether a completed run allows
    /// `record`. Other records always do.
    fn check_control(&self, record: &Record) -> Result<(), &'static str> {
        let after_completion = matches!(
            record,
            Record::ControlStarted(_)
                | Record::ControlSettled { .. }
                | Record::CleanupPass { .. }
                | Record::SectionInterrupted
        );
        if self.completed_state.is_some() && !after_completion {
            return Err("no record follows a completed run");
        }
        match record {
            Record::SectionLeft { entry_pc }
                if !self
                    .open_sections
                    .as_ref()
                    .is_some_and(|open| open.contains(entry_pc)) =>
            {
                Err("a section is left that was not entered")
            }
            Record::CleanupPass { count } if self.cleanup_passes.checked_add(1) != Some(*count) => {
                Err("a cleanup pass must count one more")
            }
            Record::ControlStarted(start) => self.open_controls.check_start(start),
            Record::ControlSettled {
                target,
                item,
                outcome,
            } => self.open_controls.check_settle(*target, *item, outcome),
            _ => Ok(()),
        }
    }
    /// Whether `record` keeps the checkpoints in order: a checkpoint is not behind the latest
    /// state record (a run start, a step with a state, or a checkpoint). A checkpoint and the
    /// run start or checkpoint before it can share a step count, so the relation is not strict.
    fn checkpoint_in_order(&self, record: &Record) -> Result<(), &'static str> {
        match (record, &self.latest_checkpoint) {
            (Record::Checkpoint { at, .. }, Some((last, _))) if at.steps < last.steps => {
                Err("a checkpoint must not precede the latest checkpoint")
            }
            _ => Ok(()),
        }
    }

    /// Folds what `record` holds beyond the facts: the job's content, its open controls and its VM
    /// state. A step's or a run start's state is taken as the newest one; the one it replaces
    /// becomes the previous one. A checkpoint's state is not one of these (the
    /// flash-plan restart reads them, ADR-335 item 2); it and the others fold into
    /// `latest_checkpoint`.
    fn fold_record(&mut self, record: Record) {
        if matches!(record, Record::RunStart { .. }) {
            self.run_started = true;
        }
        match record {
            Record::Step {
                at,
                vm_state: Some(vm_state),
            } => {
                self.completed(at, vm_state.clone());
                self.previous_vm_state = self.last_vm_state.replace((at, vm_state));
            }
            Record::RunStart { at, vm_state } => {
                let replaced = self.latest_checkpoint.replace((at, vm_state.clone()));
                // A second run start in a row replaces a run start, which is not kept.
                if !std::mem::replace(&mut self.latest_is_run_start, true) {
                    self.completed_before_run_start = replaced;
                }
                self.previous_vm_state = self.last_vm_state.replace((at, vm_state));
            }
            Record::Checkpoint { at, vm_state } => self.completed(at, vm_state),
            Record::JobContent(content) => self.job_content = Some(content),
            Record::ControlStarted(start) => self.open_controls.start(start),
            Record::ControlSettled {
                target,
                item,
                outcome,
            } => self.open_controls.settle(target, item, &outcome),
            Record::RunCompleted { vm_state } => self.completed_state = Some(vm_state),
            Record::SectionInterrupted => self.section_interrupted = true,
            Record::CleanupPass { count } => self.cleanup_passes = count,
            Record::SectionEntered { entry_pc } => {
                self.open_sections
                    .get_or_insert_with(BTreeSet::new)
                    .insert(entry_pc);
            }
            Record::SectionLeft { entry_pc } => {
                if let Some(open) = self.open_sections.as_mut() {
                    open.remove(&entry_pc);
                }
            }
            _ => {}
        }
    }

    /// Takes the state a completed step left as the latest one.
    fn completed(&mut self, at: StepRef, vm_state: Vec<u8>) {
        self.latest_checkpoint = Some((at, vm_state));
        self.latest_is_run_start = false;
        self.completed_before_run_start = None;
    }
}

impl OpenControls {
    /// The registry holding `entries`, as a journal's fold gave them.
    pub(crate) fn of(entries: &[OpenControl]) -> Self {
        Self(entries.to_vec())
    }

    /// The items held, in the order they were first started.
    pub(crate) fn entries(&self) -> &[OpenControl] {
        &self.0
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The item `item` of `target`, when it is held.
    pub(crate) fn get(&self, target: u8, item: ControlItem) -> Option<&OpenControl> {
        self.0.get(self.position(target, item)?)
    }

    fn position(&self, target: u8, item: ControlItem) -> Option<usize> {
        self.0
            .iter()
            .position(|open| open.target == target && open.item == item)
    }

    /// Limits the time the item is held to `deadline`. An item that has a deadline keeps the
    /// earlier of the two, so a later take never extends it and may shorten it. A take undone
    /// as not taken gives the deadline it had back.
    pub(crate) fn limit_until(
        &mut self,
        target: u8,
        item: ControlItem,
        deadline: tokio::time::Instant,
    ) {
        if let Some(index) = self.position(target, item) {
            let held = &mut self.0[index].deadline;
            *held = Some(held.map_or(deadline, |held| held.min(deadline)));
        }
    }

    /// Records that the run sent the item's return at its deadline.
    pub(crate) fn mark_returned_at_deadline(&mut self, target: u8, item: ControlItem) {
        if let Some(index) = self.position(target, item) {
            self.0[index].returned_at_deadline = true;
        }
    }

    /// Whether `start` fits the items held.
    pub(crate) fn check_start(&self, start: &ControlStart) -> Result<(), &'static str> {
        if usize::from(start.target) >= diag_ir::MAX_TARGETS {
            return Err("a control's target is beyond the targets a program may list");
        }
        if !gives_back(start.item, &start.request) {
            return Err("a control's request does not give its item back");
        }
        if start
            .mask
            .as_ref()
            .is_some_and(|mask| mask.iter().all(|&byte| byte == 0))
        {
            return Err("a control's mask takes no bit");
        }
        if start.mask.is_some() && matches!(start.item, ControlItem::Routine { .. }) {
            return Err("a routine has no mask");
        }
        if let Some(open) = self.get(start.target, start.item)
            && open.mask.as_ref().map(Vec::len) != start.mask.as_ref().map(Vec::len)
        {
            return Err("a control's mask does not have the width it had");
        }
        Ok(())
    }

    /// Whether `outcome` fits the item it is of.
    pub(crate) fn check_settle(
        &self,
        target: u8,
        item: ControlItem,
        outcome: &ControlOutcome,
    ) -> Result<(), &'static str> {
        let open = self
            .get(target, item)
            .ok_or("a control that is not open cannot be settled")?;
        if let ControlOutcome::Settled {
            mask: Some(bits), ..
        } = outcome
            && open.mask.as_ref().map(Vec::len) != Some(bits.len())
        {
            return Err("the settled mask does not have the control's width");
        }
        if let ControlOutcome::Settled {
            by: SettledBy::NotTaken,
            mask,
        } = outcome
        {
            if mask.is_some() {
                return Err("a start that was not taken is undone without a mask");
            }
            if open.undo.is_none() {
                return Err("the control has no start that could be not taken");
            }
        }
        Ok(())
    }

    /// Folds a start that [`Self::check_start`] accepted.
    pub(crate) fn start(&mut self, start: ControlStart) {
        match self.position(start.target, start.item) {
            Some(index) => {
                let open = &mut self.0[index];
                open.undo = Some(Undo::Restore {
                    request: std::mem::replace(&mut open.request, start.request),
                    // A snapshot: the union below changes the mask in place.
                    mask: open.mask.clone(),
                    not_returned: open.not_returned.take(),
                    deadline: open.deadline,
                });
                if let (Some(held), Some(taken)) = (&mut open.mask, &start.mask) {
                    for (held, taken) in held.iter_mut().zip(taken) {
                        *held |= taken;
                    }
                }
            }
            None => self.0.push(OpenControl {
                target: start.target,
                item: start.item,
                request: start.request,
                mask: start.mask,
                not_returned: None,
                undo: Some(Undo::Remove),
                deadline: None,
                returned_at_deadline: false,
            }),
        }
    }

    /// Folds an outcome that [`Self::check_settle`] accepted.
    pub(crate) fn settle(&mut self, target: u8, item: ControlItem, outcome: &ControlOutcome) {
        let Some(index) = self.position(target, item) else {
            return;
        };
        let open = &mut self.0[index];
        let undo = open.undo.take();
        match outcome {
            ControlOutcome::Settled {
                by: SettledBy::NotTaken,
                ..
            } => match undo {
                Some(Undo::Restore {
                    request,
                    mask,
                    not_returned,
                    deadline,
                }) => {
                    open.deadline = deadline;
                    open.request = request;
                    open.mask = mask;
                    open.not_returned = not_returned;
                }
                // `check_settle` refuses the outcome without a start to undo.
                Some(Undo::Remove) | None => {
                    self.0.remove(index);
                }
            },
            ControlOutcome::NotReturned(why) => open.not_returned = Some(*why),
            ControlOutcome::Settled { mask: None, .. } => {
                self.0.remove(index);
            }
            ControlOutcome::Settled {
                mask: Some(bits), ..
            } => {
                if let Some(held) = &mut open.mask {
                    for (held, bit) in held.iter_mut().zip(bits) {
                        *held &= !bit;
                    }
                    if held.iter().all(|&byte| byte == 0) {
                        self.0.remove(index);
                    }
                }
            }
        }
    }
}

/// Whether `request` is what gives `item` back: returnControlToECU of its data identifier, or
/// stopRoutine (with or without suppressPosRspMsgIndicationBit) of its routine identifier,
/// which may go on with further bytes.
fn gives_back(item: ControlItem, request: &[u8]) -> bool {
    match item {
        ControlItem::IoControl { did } => {
            let [high, low] = did.to_be_bytes();
            request == [0x2F, high, low, 0x00]
        }
        ControlItem::Routine { rid } => matches!(
            request,
            [0x31, sub, high, low, ..]
                if sub & 0x7F == 0x02 && u16::from_be_bytes([*high, *low]) == rid
        ),
    }
}

/// Where the creation-prefix records may sit, on commit and on read-back alike, with
/// `records_so_far` records and `facts` before `record`: the target VIN only as the first record;
/// the intended software version only as the first, or as the second after a target VIN; the
/// artifact hash only after those two when set and nothing else (ADR-344); the job's content
/// only after all three when set and nothing else (ADR-485), which also refuses a second one.
/// A second one of the others is refused by `RecoveryFacts::apply`. Other records fit anywhere.
fn creation_prefix_allowed(
    record: &Record,
    records_so_far: u64,
    facts: &RecoveryFacts,
) -> Result<(), &'static str> {
    match record {
        Record::TargetVin(_) if records_so_far != 0 => {
            Err("the target VIN must be the first record")
        }
        // With one record before it that is a target VIN: only a VIN may be first, and it is
        // the only record that sets `target_vin`.
        Record::IntendedSoftwareVersion(_)
            if records_so_far != 0 && !(records_so_far == 1 && facts.target_vin.is_some()) =>
        {
            Err("the intended software version must follow only the target VIN")
        }
        // Only the target VIN and the intended version precede it, so the record count equals
        // how many of the two are set.
        Record::ArtifactSha256(_)
            if records_so_far
                != u64::from(facts.target_vin.is_some())
                    + u64::from(facts.intended_software_version.is_some()) =>
        {
            Err("the artifact hash must follow only the target VIN and the intended version")
        }
        // The three before it set up to three of the records so far, and nothing else precedes it.
        Record::JobContent(_)
            if records_so_far
                != u64::from(facts.target_vin.is_some())
                    + u64::from(facts.intended_software_version.is_some())
                    + u64::from(facts.artifact_sha256.is_some()) =>
        {
            Err(
                "the job content must follow only the target VIN, the intended version and the artifact hash",
            )
        }
        _ => Ok(()),
    }
}

/// `{job_id}.g{generation}`, the name the job's files share (the journal, the communication
/// log). The job ID must be a plain name (a UUID is).
pub(crate) fn job_file_stem(key: &JobKey) -> Result<String, JournalError> {
    let id = &key.job_id.0;
    if id.is_empty()
        || id.len() > 64
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err(JournalError::InvalidJobId(id.clone()));
    }
    Ok(format!("{id}.g{}", key.generation))
}

/// `{job_id}.g{generation}.journal` in `dir`.
fn journal_path(dir: &Path, key: &JobKey) -> Result<PathBuf, JournalError> {
    Ok(dir.join(format!("{}.journal", job_file_stem(key)?)))
}

/// Why [`create_linked`] did not create the file.
pub(crate) enum CreateLinkedError {
    /// The final name exists.
    AlreadyExists,
    Io(io::Error),
}

/// Creates the file `path` in `dir` holding `bytes` so that it appears complete or not at all:
/// the bytes are written and synced under the temporary name `tmp` (opened with `tmp_options`,
/// to which the new-file and write flags are added), which is then hard-linked to `path`, a
/// link that fails when `path` exists, and removed. A temporary file left by an earlier attempt
/// that crashed is removed first. The directory entry is synced, and the file reopened for
/// reading and writing is synced too, since syncing a directory does nothing on Windows. The
/// journal and the debug key store both create their files this way.
pub(crate) fn create_linked(
    dir: &Path,
    path: &Path,
    tmp: &Path,
    bytes: &[u8],
    mut tmp_options: OpenOptions,
) -> Result<File, CreateLinkedError> {
    match fs::remove_file(tmp) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            return Err(CreateLinkedError::Io(error));
        }
        _ => {}
    }
    let written = (|| {
        let mut file = tmp_options.write(true).create_new(true).open(tmp)?;
        file.write_all(bytes)?;
        file.sync_all()
    })();
    if let Err(error) = written {
        let _ = fs::remove_file(tmp);
        return Err(CreateLinkedError::Io(error));
    }
    let linked = fs::hard_link(tmp, path);
    let _ = fs::remove_file(tmp);
    match linked {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            return Err(CreateLinkedError::AlreadyExists);
        }
        Err(error) => return Err(CreateLinkedError::Io(error)),
    }
    sync_dir(dir).map_err(CreateLinkedError::Io)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(CreateLinkedError::Io)?;
    // Where the directory cannot be synced, the file's own sync covers its entry.
    file.sync_all().map_err(CreateLinkedError::Io)?;
    Ok(file)
}

/// The write-job journal's directory for `mode`: the `journal` sub-directory of the state root,
/// private to the agent's account (ADR-460), checked for hard-link support the first time this
/// process resolves it. The journal is linked into place (`create_linked`), which FAT and exFAT
/// cannot do, so a directory on such a file system is refused when it is resolved and not
/// halfway into a job's first record. The error names the reason, no path.
pub fn journal_dir(mode: OperatingMode) -> Result<PathBuf, StateDirError> {
    static PROBED: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let dir = crate::state::private_subdir(mode, JOURNAL_DIR_NAME)?;
    probe_once(&PROBED, &dir, &COUNT, &|from, to| fs::hard_link(from, to))?;
    Ok(dir)
}

/// Where the journals and communication logs are, resolved at each use so that a failure to
/// resolve is that use's (the intake's job, a log request).
pub type DirSource = std::sync::Arc<dyn Fn() -> io::Result<PathBuf> + Send + Sync>;

/// The [`DirSource`] of `mode`: [`journal_dir`] at each call.
pub fn dir_source(mode: OperatingMode) -> DirSource {
    std::sync::Arc::new(move || journal_dir(mode).map_err(io::Error::other))
}

/// Probes `dir` unless `probed` already lists it, and lists it once a probe succeeds. The lock
/// is held across the probe, so one process probes each directory once; a failed probe is not
/// listed, so the next call probes again.
fn probe_once(
    probed: &std::sync::Mutex<Vec<PathBuf>>,
    dir: &Path,
    count: &AtomicU64,
    link: &dyn Fn(&Path, &Path) -> io::Result<()>,
) -> Result<(), StateDirError> {
    let mut probed = probed
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !probed.iter().any(|known| known == dir) {
        probe_hard_links(dir, count, link)?;
        probed.push(dir.to_path_buf());
    }
    Ok(())
}

/// [`journal_dir`] for the environment `var` reads, with `link` as the hard-link operation the
/// probe uses (a test makes it fail). It probes on every call.
#[cfg(test)]
pub(crate) fn journal_dir_from(
    mode: OperatingMode,
    var: &dyn Fn(&str) -> Option<OsString>,
    link: &dyn Fn(&Path, &Path) -> io::Result<()>,
) -> Result<PathBuf, StateDirError> {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let dir = crate::state::private_subdir_from(mode, var, JOURNAL_DIR_NAME)?;
    probe_hard_links(&dir, &COUNT, link)?;
    Ok(dir)
}

/// The state sub-directory the journals live in.
const JOURNAL_DIR_NAME: &str = "journal";

/// Creates a file in `dir`, hard-links it and removes both. The names carry the process ID and
/// the next value of `count`, so probes running at once never remove each other's files, and
/// they never look like a journal's. A name already taken (a probe a crashed process left, its
/// ID since reused, or a process of another PID namespace sharing the root) is skipped for the
/// next count, up to [`PROBE_ATTEMPTS`] names. A probe is left behind only when the process dies
/// between creating and removing it: an empty file nothing reads.
fn probe_hard_links(
    dir: &Path,
    count: &AtomicU64,
    link: &dyn Fn(&Path, &Path) -> io::Result<()>,
) -> Result<(), StateDirError> {
    for _ in 0..PROBE_ATTEMPTS {
        let stem = format!(
            ".link-probe-{}-{}",
            std::process::id(),
            count.fetch_add(1, Ordering::Relaxed)
        );
        let source = dir.join(&stem);
        let target = dir.join(format!("{stem}.linked"));
        match File::create_new(&source) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(StateDirError::new(format!(
                    "cannot create the link probe in the journal directory: {:?}",
                    error.kind()
                )));
            }
        }
        let result = link(&source, &target);
        if result.is_ok() {
            let _ = fs::remove_file(&target);
        }
        let _ = fs::remove_file(&source);
        match result {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(StateDirError::new(format!(
                    "cannot hard-link in the journal directory, which the journal needs \
                     (FAT and exFAT have no hard links): {:?}",
                    error.kind()
                )));
            }
        }
    }
    Err(StateDirError::new(
        "every link probe name tried in the journal directory is taken",
    ))
}

/// How many probe names [`probe_hard_links`] tries before it gives up.
const PROBE_ATTEMPTS: u32 = 16;

/// Makes a new directory entry durable. NTFS logs the entry with the file's metadata, which
/// the file's own sync covers.
pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Makes a rename durable once it has happened: on Unix the directory is synced; on Windows,
/// where a directory cannot be synced, the final file is reopened and synced, which covers its
/// entry too. `final_path` is the new name of the renamed file.
pub(crate) fn sync_after_rename(dir: &Path, final_path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let _ = final_path;
        sync_dir(dir)
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        OpenOptions::new().write(true).open(final_path)?.sync_all()
    }
}

/// Opens an existing file for reading and writing.
pub(crate) fn open_rw(path: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).write(true).open(path)
}

/// Whether `id` can name a file: a run of 1 to 64 letters, digits and hyphens. The outbox and
/// the upload ledger name their files by agent ID.
pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Why [`take_writer_lock`] did not take the lock.
pub(crate) enum LockFailure {
    /// Another writer holds it.
    InUse,
    Io(io::Error),
}

/// Takes the writer lock on the file `lock` and sorts a failure into the two kinds a store of
/// one file cares about (the outbox and the upload ledger both open this way).
pub(crate) fn take_writer_lock(lock: &Path) -> Result<WriterLock, LockFailure> {
    WriterLock::at(lock).map_err(|error| match error {
        JournalError::InUse => LockFailure::InUse,
        JournalError::Io(error) => LockFailure::Io(error),
        other => LockFailure::Io(io::Error::other(other.to_string())),
    })
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            // Saturates in about 585 million years.
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

pub(crate) fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>, JournalError> {
    postcard::to_allocvec(value).map_err(JournalError::Unencodable)
}

/// The `Debug` text of the record a committed frame holds, for tests of what the runner commits
/// and in what order.
#[cfg(test)]
pub(crate) fn committed_record(frame: &[u8]) -> String {
    let entry: Entry = postcard::from_bytes(&frame[FRAME_HEADER..]).expect("a committed entry");
    format!("{:?}", entry.record)
}

pub(crate) fn push_frame(out: &mut Vec<u8>, payload: &[u8]) -> Result<(), JournalError> {
    let len = u32::try_from(payload.len())
        .ok()
        .filter(|len| *len <= MAX_FRAME)
        .ok_or(JournalError::TooLarge)?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&crc32(payload).to_le_bytes());
    out.extend_from_slice(payload);
    Ok(())
}

/// How a frame at some offset reads.
pub(crate) enum FrameRead<'a> {
    Ok {
        payload: &'a [u8],
        next: usize,
    },
    /// What a commit that never finished can leave: the frame runs past the end of the file,
    /// or it is the last thing in the file and fails its checksum (zeros or old data where the
    /// write did not land).
    Torn,
    /// A complete frame that fails its checksum with more bytes after it, which no single
    /// unfinished commit leaves.
    Bad,
}

pub(crate) fn read_frame(bytes: &[u8], offset: usize) -> FrameRead<'_> {
    let rest = &bytes[offset..];
    let Some((head, body)) = rest.split_first_chunk::<FRAME_HEADER>() else {
        return FrameRead::Torn;
    };
    let len = u32::from_le_bytes([head[0], head[1], head[2], head[3]]);
    let crc = u32::from_le_bytes([head[4], head[5], head[6], head[7]]);
    if len == 0 || len > MAX_FRAME || len as usize > body.len() {
        return FrameRead::Torn;
    }
    let payload = &body[..len as usize];
    let next = offset + FRAME_HEADER + payload.len();
    if crc32(payload) == crc {
        FrameRead::Ok { payload, next }
    } else if next == bytes.len() {
        FrameRead::Torn
    } else {
        FrameRead::Bad
    }
}

struct Loaded {
    state: JournalState,
    /// Bytes up to the end of the last whole frame.
    len: usize,
}

fn load(bytes: &[u8], key: &JobKey) -> Result<Loaded, JournalError> {
    let corrupt = |offset: usize, reason| JournalError::Corrupt {
        offset: offset as u64,
        reason,
        source: None,
    };
    if bytes.len() < PREAMBLE || bytes[..MAGIC.len()] != MAGIC {
        return Err(corrupt(0, "not a journal"));
    }
    let version = u32::from_le_bytes(bytes[MAGIC.len()..PREAMBLE].try_into().expect("four bytes"));
    if version != FORMAT_VERSION {
        return Err(JournalError::UnsupportedVersion(version));
    }
    // `create` makes the header durable before the file has its name, so it is never torn.
    let FrameRead::Ok { payload, next } = read_frame(bytes, PREAMBLE) else {
        return Err(corrupt(PREAMBLE, "the header does not read back"));
    };
    let header: Header = postcard::from_bytes(payload).map_err(|source| JournalError::Corrupt {
        offset: PREAMBLE as u64,
        reason: "the header does not decode",
        source: Some(source),
    })?;
    if header.key != *key {
        return Err(JournalError::WrongJob);
    }
    if header.protection != 0 {
        return Err(corrupt(PREAMBLE, "unknown protection"));
    }
    let mut state = JournalState {
        facts: RecoveryFacts::new(header.key),
        last_vm_state: None,
        previous_vm_state: None,
        latest_checkpoint: None,
        completed_before_run_start: None,
        latest_is_run_start: false,
        records: 0,
        job_content: None,
        run_started: false,
        open_controls: OpenControls::default(),
        completed_state: None,
        section_interrupted: false,
        open_sections: None,
        cleanup_passes: 0,
    };
    let entry_seq = |payload: &[u8]| postcard::from_bytes::<Entry>(payload).ok().map(|e| e.seq);
    let mut offset = next;
    while offset < bytes.len() {
        let (payload, next) = match read_frame(bytes, offset) {
            FrameRead::Ok { payload, next } => (payload, next),
            // One unfinished commit leaves at most one frame, and no record after it.
            FrameRead::Torn
                if bytes.len() - offset <= FRAME_HEADER + MAX_FRAME as usize
                    && !record_follows(bytes, offset, state.records, entry_seq) =>
            {
                break;
            }
            FrameRead::Torn => return Err(corrupt(offset, "a record does not read back")),
            FrameRead::Bad => return Err(corrupt(offset, "a record fails its checksum")),
        };
        let entry: Entry =
            postcard::from_bytes(payload).map_err(|source| JournalError::Corrupt {
                offset: offset as u64,
                reason: "a record does not decode",
                source: Some(source),
            })?;
        if entry.seq != state.records {
            return Err(corrupt(offset, "a record is out of sequence"));
        }
        creation_prefix_allowed(&entry.record, state.records, &state.facts)
            .map_err(|reason| corrupt(offset, reason))?;
        state
            .checkpoint_in_order(&entry.record)
            .map_err(|reason| corrupt(offset, reason))?;
        state
            .check_control(&entry.record)
            .map_err(|reason| corrupt(offset, reason))?;
        state
            .facts
            .apply(&entry.record)
            .map_err(|reason| corrupt(offset, reason))?;
        state.fold_record(entry.record);
        state.records += 1;
        offset = next;
    }
    Ok(Loaded { state, len: offset })
}

/// Whether committed records numbered `records` or later follow the frame at `torn` that does
/// not read back: a run of whole records with consecutive numbers after it. A damaged length
/// field or a zeroed region reads like a torn frame, but records committed after it show that
/// it is damage, not an unfinished commit.
///
/// A frame can also lie inside a torn record's payload (a VM state can hold any bytes). Inside
/// the extent the torn frame's own length claims, a run therefore counts only if it ends
/// exactly at the end of the file, which a write cut inside a payload does not leave unless it
/// stops exactly on a nested frame's end. Beyond that extent, a run counts however it ends, so
/// a newest commit torn after earlier damage does not hide the records in between.
///
/// `number` reads a frame's record number from its payload, `None` when the payload is not a
/// record; the journal and the outbox store the number differently.
pub(crate) fn record_follows(
    bytes: &[u8],
    torn: usize,
    records: u64,
    number: impl Fn(&[u8]) -> Option<u64>,
) -> bool {
    let claimed_end = bytes[torn..]
        .first_chunk::<4>()
        .map(|len| u32::from_le_bytes(*len))
        .filter(|len| (1..=MAX_FRAME).contains(len))
        .map_or(torn + 1, |len| torn + FRAME_HEADER + len as usize);
    (torn + 1..bytes.len()).any(|start| {
        let mut offset = start;
        let mut expected = None;
        while let FrameRead::Ok { payload, next } = read_frame(bytes, offset) {
            let Some(seq) = number(payload) else {
                break;
            };
            if seq < records || expected.is_some_and(|expected| seq != expected) {
                break;
            }
            let Some(following) = seq.checked_add(1) else {
                break;
            };
            expected = Some(following);
            offset = next;
        }
        expected.is_some() && (offset == bytes.len() || start >= claimed_end)
    })
}

/// CRC-32 with the reflected polynomial 0xEDB88320, initial value and final XOR all ones (the
/// checksum zlib's `crc32` computes).
fn crc32(bytes: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0u32; 256];
        let mut index = 0u32;
        while index < 256 {
            let mut crc = index;
            let mut bit = 0;
            while bit < 8 {
                crc = if crc & 1 != 0 {
                    0xEDB8_8320 ^ (crc >> 1)
                } else {
                    crc >> 1
                };
                bit += 1;
            }
            table[index as usize] = crc;
            index += 1;
        }
        table
    };
    !bytes.iter().fold(!0u32, |crc, byte| {
        TABLE[((crc ^ u32::from(*byte)) & 0xFF) as usize] ^ (crc >> 8)
    })
}

/// Cuts the file's last frame off. For a journal `create` just made that is the job content,
/// which leaves the file an agent wrote before ADR-485 (or a creation whose last frame was
/// torn off): the header and the VIN, version and artifact records.
#[cfg(test)]
pub(crate) fn without_job_content(bytes: &mut Vec<u8>) {
    let FrameRead::Ok { next, .. } = read_frame(bytes, PREAMBLE) else {
        panic!("header");
    };
    let (mut last, mut offset) = (next, next);
    while offset < bytes.len() {
        let FrameRead::Ok { next, .. } = read_frame(bytes, offset) else {
            panic!("frame at {offset}");
        };
        (last, offset) = (offset, next);
    }
    assert!(last > PREAMBLE, "the file has a record");
    bytes.truncate(last);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static COUNT: AtomicU32 = AtomicU32::new(0);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos();
            let pid = std::process::id();
            let path = std::env::temp_dir().join(format!(
                "ngr-journal-{pid}-{nanos}-{}",
                COUNT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).expect("temporary directory");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// The content the tests create their journals with.
    fn content() -> JobContent {
        JobContent::Document([7; 32])
    }

    /// A journal as an agent wrote it before ADR-485: the header and `records`, numbered from 0,
    /// with no job content.
    fn legacy_journal(dir: &TempDir, records: Vec<Record>) {
        drop(Journal::create(&dir.0, &key(), None, None, None, &content()).expect("create"));
        let mut bytes = fs::read(path(dir)).expect("read");
        without_job_content(&mut bytes);
        fs::write(path(dir), &bytes).expect("write");
        for (seq, record) in (0..).zip(records) {
            append_entry(dir, seq, record);
        }
    }

    fn key() -> JobKey {
        JobKey {
            job_id: JobId("0190f5a8-7c2e-7d4b-9a6e-3f1c2b4d5e6f".to_owned()),
            generation: 1,
        }
    }

    fn at(pc: u32, steps: u64) -> StepRef {
        StepRef { pc, steps }
    }

    const STAGE: StageId = StageId(1);

    /// A store that keeps nothing, for tests of the folds.
    struct NullStore;

    impl Store for NullStore {
        fn append_sync(&mut self, _: &[u8]) -> io::Result<()> {
            Ok(())
        }
    }

    /// Every kind of commit, in a write job's order, with a second attempt and a procedure failure
    /// at the end.
    fn script<S: Store>(journal: &mut Journal<S>, after_each: impl FnMut(&Journal<S>)) {
        script_of(journal, false, after_each);
    }

    /// [`script`], and with `new_records` a request marker and a checkpoint (ADR-335) after the
    /// first step and again before the second attempt's step, in step order.
    fn script_of<S: Store>(
        journal: &mut Journal<S>,
        new_records: bool,
        mut after_each: impl FnMut(&Journal<S>),
    ) {
        type Commit<S> = fn(&mut Journal<S>) -> Result<(), JournalError>;
        let commits: [Commit<S>; 15] = [
            |j| j.commit_ecu_hardware_part_number(b"HW-1"),
            |j| j.commit_pre_erase_software_version(b"1.0.0"),
            |j| j.commit_step(at(2, 10), Some(b"vm-1")),
            |j| j.commit_transfer_start(STAGE, at(3, 11)),
            |j| j.commit_step(at(3, 11), None),
            |j| j.commit_block(0),
            |j| j.commit_block(1),
            |j| j.commit_transfer_exit_intent(at(5, 20)),
            |j| j.commit_step(at(5, 20), None),
            |j| j.commit_post_transfer_complete(),
            |j| j.commit_resume(STAGE, Some(b"attempt-1")).map(drop),
            |j| j.commit_transfer_start(STAGE, at(3, 30)),
            |j| j.commit_step(at(3, 30), Some(b"vm-2")),
            |j| j.commit_block(0),
            // The job's last record (ADR-280).
            |j| j.commit_procedure_failed(at(6, 40), "ERASE_REFUSED", "detail"),
        ];
        let mut commits = Vec::from(commits);
        if new_records {
            // The later pair first, so the indexes stay those of the base script.
            commits.insert(12, |j| j.commit_checkpoint(at(9, 32), b"cp-2"));
            commits.insert(12, |j| j.commit_request(at(9, 31)));
            commits.insert(3, |j| j.commit_checkpoint(at(8, 13), b"cp-1"));
            commits.insert(3, |j| j.commit_request(at(8, 12)));
        }
        for commit in commits {
            commit(journal).expect("the script commits");
            after_each(journal);
        }
    }

    fn path(dir: &TempDir) -> PathBuf {
        journal_path(&dir.0, &key()).expect("valid key")
    }

    #[test]
    fn crc32_matches_the_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn reads_back_what_it_committed() {
        let dir = TempDir::new();
        let mut journal =
            Journal::create(&dir.0, &key(), None, None, None, &content()).expect("create");
        script(&mut journal, |_| {});
        let (state, summary) = (journal.state().clone(), journal.summary());
        drop(journal);
        let reopened = Journal::open(&dir.0, &key()).expect("open");
        assert_eq!(reopened.state(), &state);
        assert_eq!(reopened.summary(), summary);
        let facts = reopened.summary();
        assert_eq!(facts.resume_counts, [(STAGE, 1)]);
        assert_eq!(facts.attempt_key.as_deref(), Some(&b"attempt-1"[..]));
        assert_eq!(
            facts.transfer,
            Some(TransferAttempt {
                stage: STAGE,
                started_at: at(3, 30),
                last_block: Some(0),
                exit: None,
                interrupted: false,
            })
        );
        assert_eq!(
            reopened.state().last_vm_state,
            Some((at(3, 30), b"vm-2".to_vec()))
        );
        assert_eq!(reopened.state().records, 16);
        assert_eq!(
            facts.procedure_failed.map(|f| (f.at, f.code)),
            Some((at(6, 40), "ERASE_REFUSED".to_owned()))
        );
    }

    /// The checkpoint and request records read back as written (ADR-335 item 2).
    #[test]
    fn reads_back_the_checkpoints_and_requests() {
        let dir = TempDir::new();
        let mut journal =
            Journal::create(&dir.0, &key(), None, None, None, &content()).expect("create");
        script_of(&mut journal, true, |_| {});
        let state = journal.state().clone();
        drop(journal);
        let reopened = Journal::open(&dir.0, &key()).expect("open");
        assert_eq!(reopened.state(), &state);
        assert_eq!(state.records, 20);
        assert_eq!(state.facts.first_request, Some(at(8, 12)));
        assert_eq!(state.facts.last_request, Some(at(9, 31)));
        // The second attempt's step carries a newer state than the checkpoints.
        assert_eq!(state.latest_checkpoint, Some((at(3, 30), b"vm-2".to_vec())));
    }

    /// The withdrawal of a request (ADR-392) names the newest request and nothing else; a record
    /// that does not is refused and changes nothing. It changes no other fact, survives a reopen,
    /// and a newer request is not withdrawn by it.
    #[test]
    fn folds_a_withdrawn_request_and_asserts_it_is_the_last() {
        let dir = TempDir::new();
        let mut journal =
            Journal::create(&dir.0, &key(), None, None, None, &content()).expect("create");
        journal.commit_run_start(at(0, 0), b"init").unwrap();
        // None to withdraw.
        assert!(matches!(
            journal.commit_request_not_sent(at(1, 1)),
            Err(JournalError::Invariant(_))
        ));
        journal.commit_request(at(1, 1)).unwrap();
        journal.commit_request(at(3, 3)).unwrap();
        let before = journal.state().clone();
        // Not the last request.
        assert!(matches!(
            journal.commit_request_not_sent(at(1, 1)),
            Err(JournalError::Invariant(_))
        ));
        assert!(matches!(
            journal.commit_request_not_sent(at(2, 2)),
            Err(JournalError::Invariant(_))
        ));
        assert_eq!(journal.state(), &before);
        assert!(!journal.state().facts.last_request_withdrawn());

        journal.commit_request_not_sent(at(3, 3)).unwrap();
        let facts = &journal.state().facts;
        assert_eq!(facts.last_request_unsent, Some(at(3, 3)));
        assert!(facts.last_request_withdrawn());
        assert_eq!(
            (facts.first_request, facts.last_request),
            (Some(at(1, 1)), Some(at(3, 3)))
        );
        assert_eq!(journal.state().records, before.records + 1);
        // Once only.
        assert!(matches!(
            journal.commit_request_not_sent(at(3, 3)),
            Err(JournalError::Invariant(_))
        ));
        // A completed step after the request makes the withdrawal late.
        let mut late = Journal::on_store(NullStore, key());
        late.commit_request(at(1, 1)).unwrap();
        late.commit_step(at(2, 2), None).unwrap();
        assert!(matches!(
            late.commit_request_not_sent(at(1, 1)),
            Err(JournalError::Invariant(_))
        ));
        // A newer request is its own.
        journal.commit_request(at(5, 5)).unwrap();
        assert!(!journal.state().facts.last_request_withdrawn());
        journal.commit_request_not_sent(at(5, 5)).unwrap();

        let state = journal.state().clone();
        drop(journal);
        let reopened = Journal::open(&dir.0, &key()).expect("open");
        assert_eq!(reopened.state(), &state);
        assert_eq!(state.facts.last_request_unsent, Some(at(5, 5)));
    }

    /// The new records add facts and change none of the flash plan's (ADR-335 item 2): the
    /// journal of the script with them folds to the same facts and states as without, apart
    /// from the request facts and the newest state in between.
    #[test]
    fn the_new_records_change_no_flash_plan_fact() {
        let mut plain = Journal::on_store(NullStore, key());
        let mut plain_states = Vec::new();
        script_of(&mut plain, false, |j| plain_states.push(j.state().clone()));
        let mut extended = Journal::on_store(NullStore, key());
        let mut seen = Vec::new();
        script_of(&mut extended, true, |j| seen.push(j.state().clone()));
        assert_eq!(seen.len(), plain_states.len() + 4);
        // The base commit each extended state stands at: the new records are numbers 3, 4, 14
        // and 15, and change nothing the flash plan reads.
        let base = |index: usize| match index {
            0..=2 => index,
            3 | 4 => 2,
            5..=13 => index - 2,
            14 | 15 => 11,
            _ => index - 4,
        };
        let flash_view = |state: &JournalState| {
            let mut view = state.clone();
            view.facts.first_request = None;
            view.facts.last_request = None;
            view.facts.standing_request = None;
            view.facts.standing_before_last_request = None;
            view.latest_checkpoint = None;
            view.records = 0;
            view
        };
        for (index, state) in seen.iter().enumerate() {
            assert_eq!(
                flash_view(state),
                flash_view(&plain_states[base(index)]),
                "state {index}"
            );
        }
        // A checkpoint is the newest state, but not one the flash plan's restart reads.
        let after_checkpoint = &seen[4];
        assert_eq!(
            after_checkpoint.latest_checkpoint.as_ref().map(|c| c.0),
            Some(at(8, 13))
        );
        assert_eq!(
            after_checkpoint.last_vm_state,
            Some((at(2, 10), b"vm-1".to_vec()))
        );
        assert_eq!(after_checkpoint.previous_vm_state, None);
    }

    /// The folds of the new facts: the newest state of any kind, and the first and last request
    /// (ADR-335 item 2); a record out of place is refused and changes nothing.
    #[test]
    fn folds_the_latest_checkpoint_and_the_first_and_last_request() {
        let mut journal = Journal::on_store(NullStore, key());
        journal.commit_run_start(at(0, 0), b"init").unwrap();
        let state = journal.state();
        assert_eq!(state.latest_checkpoint, Some((at(0, 0), b"init".to_vec())));
        assert_eq!(
            (state.facts.first_request, state.facts.last_request),
            (None, None)
        );

        journal.commit_checkpoint(at(1, 1), b"c1").unwrap();
        let state = journal.state();
        assert_eq!(state.latest_checkpoint, Some((at(1, 1), b"c1".to_vec())));
        assert_eq!(state.last_vm_state, Some((at(0, 0), b"init".to_vec())));
        assert_eq!(state.previous_vm_state, None);

        journal.commit_step(at(2, 2), Some(b"s")).unwrap();
        let state = journal.state();
        assert_eq!(state.latest_checkpoint, Some((at(2, 2), b"s".to_vec())));
        assert_eq!(state.last_vm_state, Some((at(2, 2), b"s".to_vec())));
        assert_eq!(state.previous_vm_state, Some((at(0, 0), b"init".to_vec())));

        journal.commit_request(at(3, 3)).unwrap();
        journal.commit_request(at(4, 4)).unwrap();
        journal.commit_request(at(6, 6)).unwrap();
        let facts = &journal.state().facts;
        assert_eq!(
            (facts.first_request, facts.last_request),
            (Some(at(3, 3)), Some(at(6, 6)))
        );
        // The state a request is not.
        assert_eq!(
            journal.state().latest_checkpoint,
            Some((at(2, 2), b"s".to_vec()))
        );

        // Out of place: a request that does not come after the last one, a step that was
        // completed already, and a state too large for a frame. Nothing is recorded.
        let before = journal.state().clone();
        journal
            .commit_request(at(6, 6))
            .expect_err("not after the last request");
        journal
            .commit_request(at(2, 2))
            .expect_err("not after the last step");
        journal
            .commit_checkpoint(at(2, 2), b"c")
            .expect_err("not after the last step");
        assert!(matches!(
            journal.commit_checkpoint(at(9, 9), &vec![0; MAX_FRAME as usize + 1]),
            Err(JournalError::TooLarge)
        ));
        assert_eq!(journal.state(), &before);
        journal.commit_checkpoint(at(7, 7), b"c7").unwrap();
        assert_eq!(
            journal.state().latest_checkpoint,
            Some((at(7, 7), b"c7".to_vec()))
        );
    }

    /// A checkpoint is not behind the last request or the latest checkpoint; it may share a step
    /// count with either (the request marker and the checkpoint of one primitive do).
    #[test]
    fn a_checkpoint_does_not_go_backwards() {
        let mut journal = Journal::on_store(NullStore, key());
        journal.commit_run_start(at(0, 0), b"init").unwrap();
        journal.commit_request(at(10, 10)).unwrap();
        let before = journal.state().clone();
        journal
            .commit_checkpoint(at(5, 5), b"c5")
            .expect_err("behind the last request");
        assert_eq!(journal.state(), &before);
        journal.commit_checkpoint(at(10, 10), b"c10").unwrap();
        journal.commit_checkpoint(at(12, 12), b"c12").unwrap();
        // Behind the latest checkpoint, with no newer request in the way.
        let mut other = Journal::on_store(NullStore, key());
        other.commit_run_start(at(0, 0), b"init").unwrap();
        other.commit_checkpoint(at(8, 8), b"c8").unwrap();
        other
            .commit_checkpoint(at(7, 7), b"c7")
            .expect_err("behind the latest checkpoint");
        other.commit_checkpoint(at(8, 8), b"c8b").unwrap();
    }

    /// Every prefix of the file reads back as the state after its last whole frame: the
    /// prefixes are what a crash during an append can leave.
    #[test]
    fn every_cut_reads_back_as_the_last_whole_commit() {
        let vin = Vin::new("WDB12345678901234".to_owned());
        for (target_vin, new_records) in [None, Some(&vin)]
            .into_iter()
            .flat_map(|vin| [(vin, false), (vin, true)])
        {
            let dir = TempDir::new();
            let mut journal = Journal::create(&dir.0, &key(), target_vin, None, None, &content())
                .expect("create");
            let mut boundaries = vec![(
                usize::try_from(journal.store.len).unwrap(),
                journal.state().clone(),
            )];
            script_of(&mut journal, new_records, |j| {
                boundaries.push((usize::try_from(j.store.len).unwrap(), j.state().clone()));
            });
            let bytes = fs::read(path(&dir)).expect("read");
            assert_eq!(bytes.len(), boundaries.last().expect("some").0);
            // A cut inside a creation-prefix frame models storage damage (a crash cannot tear
            // one: `create` makes the file complete or not at all): the state after the frames
            // before it. The job content is the last of them, so a cut inside it leaves the
            // prefix without it, and a cut inside the VIN frame the header alone.
            let FrameRead::Ok {
                next: header_end, ..
            } = read_frame(&bytes, PREAMBLE)
            else {
                panic!("header");
            };
            let empty = JournalState {
                facts: RecoveryFacts::new(key()),
                last_vm_state: None,
                previous_vm_state: None,
                latest_checkpoint: None,
                completed_before_run_start: None,
                latest_is_run_start: false,
                records: 0,
                job_content: None,
                run_started: false,
                open_controls: OpenControls::default(),
                completed_state: None,
                section_interrupted: false,
                open_sections: None,
                cleanup_passes: 0,
            };
            if let Some(vin) = target_vin {
                let FrameRead::Ok { next: vin_end, .. } = read_frame(&bytes, header_end) else {
                    panic!("vin frame");
                };
                let mut with_vin = empty.clone();
                with_vin.facts.target_vin = Some(vin.clone());
                with_vin.records = 1;
                boundaries.insert(0, (vin_end, with_vin));
            }
            boundaries.insert(0, (header_end, empty));
            for cut in 0..=bytes.len() {
                let loaded = load(&bytes[..cut], &key());
                match boundaries.iter().rev().find(|(len, _)| *len <= cut) {
                    None => assert!(
                        matches!(loaded, Err(JournalError::Corrupt { .. })),
                        "cut {cut}"
                    ),
                    Some((len, state)) => {
                        let loaded = loaded.unwrap_or_else(|error| panic!("cut {cut}: {error}"));
                        assert_eq!((loaded.len, &loaded.state), (*len, state), "cut {cut}");
                    }
                }
            }
            // The failure is the last commit: whole, it is the fact; torn, it reads back as the
            // state before it (ADR-280).
            let [.., (before_len, before), (_, whole)] = boundaries.as_slice() else {
                panic!("boundaries");
            };
            assert!(whole.facts.procedure_failed.is_some());
            assert_eq!(before.facts.procedure_failed, None);
            let torn = load(&bytes[..bytes.len() - 1], &key()).expect("torn tail");
            assert_eq!((torn.len, &torn.state), (*before_len, before));
            assert_eq!(
                load(&bytes, &key())
                    .expect("whole")
                    .state
                    .facts
                    .procedure_failed,
                whole.facts.procedure_failed
            );
        }
    }

    /// Documented behaviour: storage damage that zeroes the VIN frame while it is the last
    /// frame reads like a torn tail, so the journal reads back as empty, with no VIN. A crash
    /// cannot cause it: `create` syncs the frame with the header before the file has its name
    /// (ADR-261). Either part of the frame may be zeroed, or all of it.
    #[test]
    fn a_damaged_target_vin_frame_reads_back_as_an_empty_journal() {
        for whole in [false, true] {
            let dir = TempDir::new();
            let vin = Vin::new("WDB12345678901234".to_owned());
            drop(
                Journal::create(&dir.0, &key(), Some(&vin), None, None, &content())
                    .expect("create"),
            );
            let mut bytes = fs::read(path(&dir)).expect("read");
            // The job content, written after the VIN, is not part of this case.
            without_job_content(&mut bytes);
            let FrameRead::Ok { next, .. } = read_frame(&bytes, PREAMBLE) else {
                panic!("header");
            };
            let from = if whole { next } else { next + FRAME_HEADER };
            bytes[from..].fill(0);
            let loaded = load(&bytes, &key()).expect("a torn tail reads back");
            assert_eq!(loaded.len, next);
            assert_eq!(loaded.state.facts.target_vin, None);
            assert_eq!(loaded.state.records, 0);

            // The writer's open cuts the file off at the header, and the next record is the
            // journal's first (sequence number 0).
            fs::write(path(&dir), &bytes).expect("damage");
            let mut journal = Journal::open(&dir.0, &key()).expect("open");
            assert_eq!(fs::metadata(path(&dir)).expect("meta").len(), next as u64);
            journal.commit_step(at(1, 1), None).expect("first record");
            drop(journal);
            let state = Journal::read(&dir.0, &key()).expect("read back");
            assert_eq!((state.records, state.facts.target_vin), (1, None));
        }
    }

    #[test]
    fn a_torn_tail_is_cut_off_and_the_journal_continues() {
        for tail in [vec![0u8; 64], vec![0xA5; 3], {
            // A whole frame whose payload did not land.
            let mut frame = Vec::new();
            push_frame(&mut frame, &[1, 2, 3, 4]).expect("frame");
            frame[FRAME_HEADER..].fill(0);
            frame
        }] {
            let dir = TempDir::new();
            let mut journal =
                Journal::create(&dir.0, &key(), None, None, None, &content()).expect("create");
            journal.commit_block(0).expect_err("no transfer yet");
            journal
                .commit_ecu_hardware_part_number(b"HW-1")
                .expect("commit");
            let committed = journal.state().clone();
            drop(journal);
            let mut file = OpenOptions::new()
                .append(true)
                .open(path(&dir))
                .expect("open");
            file.write_all(&tail).expect("append");
            drop(file);

            let mut journal = Journal::open(&dir.0, &key()).expect("open");
            assert_eq!(journal.state(), &committed, "{tail:02X?}");
            journal
                .commit_pre_erase_software_version(b"1.0.0")
                .expect("commit after the cut");
            let state = journal.state().clone();
            drop(journal);
            let reopened = Journal::open(&dir.0, &key()).expect("reopen");
            assert_eq!(reopened.state(), &state);
        }
    }

    #[test]
    fn a_damaged_record_with_records_after_it_is_corrupt() {
        let dir = TempDir::new();
        let mut journal =
            Journal::create(&dir.0, &key(), None, None, None, &content()).expect("create");
        let header_end = usize::try_from(journal.store.len).unwrap();
        script(&mut journal, |_| {});
        drop(journal);
        let mut bytes = fs::read(path(&dir)).expect("read");
        // The first record's payload.
        bytes[header_end + FRAME_HEADER] ^= 0x40;
        fs::write(path(&dir), &bytes).expect("write");
        assert!(matches!(
            Journal::open(&dir.0, &key()),
            Err(JournalError::Corrupt { offset, .. }) if offset == header_end as u64
        ));
    }

    #[test]
    fn refuses_a_file_it_cannot_trust() {
        let dir = TempDir::new();
        drop(Journal::create(&dir.0, &key(), None, None, None, &content()).expect("create"));
        let good = fs::read(path(&dir)).expect("read");

        let other = JobKey {
            generation: 2,
            ..key()
        };
        fs::copy(path(&dir), journal_path(&dir.0, &other).expect("key")).expect("copy");
        assert!(matches!(
            Journal::open(&dir.0, &other),
            Err(JournalError::WrongJob)
        ));

        let mut newer = good.clone();
        newer[MAGIC.len()..PREAMBLE].copy_from_slice(&(FORMAT_VERSION + 1).to_le_bytes());
        fs::write(path(&dir), &newer).expect("write");
        assert!(matches!(
            Journal::open(&dir.0, &key()),
            Err(JournalError::UnsupportedVersion(v)) if v == FORMAT_VERSION + 1
        ));

        let mut foreign = good.clone();
        foreign[0] = b'X';
        fs::write(path(&dir), &foreign).expect("write");
        assert!(matches!(
            Journal::open(&dir.0, &key()),
            Err(JournalError::Corrupt { offset: 0, .. })
        ));

        // A header cut short is not a torn tail: `create` never leaves one.
        let FrameRead::Ok {
            next: header_end, ..
        } = read_frame(&good, PREAMBLE)
        else {
            panic!("header");
        };
        fs::write(path(&dir), &good[..header_end - 1]).expect("write");
        assert!(matches!(
            Journal::open(&dir.0, &key()),
            Err(JournalError::Corrupt { .. })
        ));
    }

    #[test]
    fn create_and_open_check_the_file() {
        let dir = TempDir::new();
        assert!(matches!(
            Journal::open(&dir.0, &key()),
            Err(JournalError::NotFound)
        ));
        drop(Journal::create(&dir.0, &key(), None, None, None, &content()).expect("create"));
        assert!(matches!(
            Journal::create(&dir.0, &key(), None, None, None, &content()),
            Err(JournalError::AlreadyExists)
        ));
        // The journal and its writer lock's sidecar; no temporary file is left.
        let mut names: Vec<_> = fs::read_dir(&dir.0)
            .expect("list")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                path(&dir).file_name().expect("name").to_owned(),
                path(&dir)
                    .with_extension("journal.lock")
                    .file_name()
                    .expect("name")
                    .to_owned(),
            ]
        );
        for id in ["", "../x", "a/b", "a.b", "a\\b"] {
            let key = JobKey {
                job_id: JobId(id.to_owned()),
                generation: 0,
            };
            assert!(
                matches!(
                    Journal::create(&dir.0, &key, None, None, None, &content()),
                    Err(JournalError::InvalidJobId(_))
                ),
                "{id:?}"
            );
        }
    }

    #[test]
    fn the_target_vin_is_the_first_record_and_reads_back() {
        let dir = TempDir::new();
        let vin = Vin::new("WDB12345678901234".to_owned());
        let mut j =
            Journal::create(&dir.0, &key(), Some(&vin), None, None, &content()).expect("create");
        assert_eq!(j.state().facts.target_vin.as_ref(), Some(&vin));
        assert_eq!(j.state().records, 2);
        // A second target VIN is refused.
        assert!(matches!(
            j.commit_target_vin(&vin),
            Err(JournalError::Invariant(_))
        ));
        j.commit_step(at(1, 1), None).expect("step");
        drop(j);
        let state = Journal::read(&dir.0, &key()).expect("read back");
        assert_eq!(state.facts.target_vin, Some(vin.clone()));
        assert_eq!(state.records, 3);
        // No VIN in any debug output.
        assert!(!format!("{state:?} {:?}", state.facts).contains("WDB"));

        // A journal made without one has none.
        let dir = TempDir::new();
        drop(Journal::create(&dir.0, &key(), None, None, None, &content()).expect("create"));
        assert_eq!(
            Journal::read(&dir.0, &key())
                .expect("read")
                .facts
                .target_vin,
            None
        );
    }

    #[test]
    fn a_target_vin_after_another_record_is_refused() {
        let vin = Vin::new("WDB12345678901234".to_owned());
        let mut j = memory();
        j.commit_step(at(1, 1), None).expect("step");
        assert!(matches!(
            j.commit_target_vin(&vin),
            Err(JournalError::Invariant(_))
        ));
        // The rule is tied to being the first record by design: a journal that starts with it
        // takes no second.
        let mut j = memory();
        j.commit_target_vin(&vin).expect("first");
        assert!(matches!(
            j.commit_target_vin(&vin),
            Err(JournalError::Invariant(_))
        ));
        j.commit_step(at(1, 1), None).expect("step");
    }

    /// A file whose second record is a target VIN does not read back.
    #[test]
    fn a_file_with_a_late_target_vin_is_corrupt() {
        let dir = TempDir::new();
        let vin = Vin::new("WDB12345678901234".to_owned());
        let mut j = Journal::create(&dir.0, &key(), None, None, None, &content()).expect("create");
        j.commit_step(at(1, 1), None).expect("step");
        drop(j);
        let mut frame = Vec::new();
        let entry = Entry {
            seq: 2,
            at_unix_ms: 0,
            record: Record::TargetVin(vin),
        };
        push_frame(&mut frame, &encode(&entry).expect("encode")).expect("frame");
        let mut file = OpenOptions::new()
            .append(true)
            .open(path(&dir))
            .expect("open");
        file.write_all(&frame).expect("append");
        drop(file);
        assert!(matches!(
            Journal::read(&dir.0, &key()),
            Err(JournalError::Corrupt { .. })
        ));
    }

    const VERSION: &[u8] = b"SW-2.0";

    /// Appends a frame holding `record` as the journal file's next record, numbered from what
    /// the file holds, so a test that expects a refusal gets the rule it names.
    fn append_next(dir: &TempDir, record: Record) {
        let records = Journal::read(&dir.0, &key())
            .expect("a readable file")
            .records;
        append_entry(dir, records, record);
    }

    /// Appends a frame holding `record` as sequence number `seq` to the journal file.
    fn append_entry(dir: &TempDir, seq: u64, record: Record) {
        let mut frame = Vec::new();
        let entry = Entry {
            seq,
            at_unix_ms: 0,
            record,
        };
        push_frame(&mut frame, &encode(&entry).expect("encode")).expect("frame");
        let mut file = OpenOptions::new()
            .append(true)
            .open(path(dir))
            .expect("open");
        file.write_all(&frame).expect("append");
    }

    #[test]
    fn the_intended_version_is_journaled_in_the_creating_write_and_reads_back() {
        let vin = Vin::new("WDB12345678901234".to_owned());
        for target_vin in [Some(&vin), None] {
            let dir = TempDir::new();
            let mut j =
                Journal::create(&dir.0, &key(), target_vin, Some(VERSION), None, &content())
                    .expect("create");
            assert_eq!(
                j.state().facts.intended_software_version.as_deref(),
                Some(VERSION)
            );
            assert_eq!(j.state().facts.target_vin.as_ref(), target_vin);
            assert_eq!(j.state().records, 2 + u64::from(target_vin.is_some()));
            // A second version is refused, and the journal goes on after the prefix.
            assert!(matches!(
                j.commit_intended_software_version(VERSION),
                Err(JournalError::Invariant(_))
            ));
            j.commit_step(at(1, 1), None).expect("step");
            drop(j);
            let state = Journal::read(&dir.0, &key()).expect("read back");
            assert_eq!(
                state.facts.intended_software_version.as_deref(),
                Some(VERSION)
            );
            assert_eq!(state.facts.target_vin.as_ref(), target_vin);
            let reopened = Journal::open(&dir.0, &key()).expect("open");
            assert_eq!(reopened.state(), &state);
        }

        // A journal made without one has none.
        let dir = TempDir::new();
        drop(Journal::create(&dir.0, &key(), None, None, None, &content()).expect("create"));
        let state = Journal::read(&dir.0, &key()).expect("read");
        assert_eq!(state.facts.intended_software_version, None);
    }

    /// The creation prefix on commit: the version only first or right after a VIN; the VIN
    /// only first.
    #[test]
    fn the_creation_prefix_order_is_enforced_on_commit() {
        let vin = Vin::new("WDB12345678901234".to_owned());
        let refused = |result: Result<(), JournalError>| {
            assert!(
                matches!(result, Err(JournalError::Invariant(_))),
                "{result:?}"
            );
        };
        // Version first, then a VIN: refused.
        let mut j = memory();
        j.commit_intended_software_version(VERSION).expect("first");
        refused(j.commit_target_vin(&vin));
        refused(j.commit_intended_software_version(VERSION));
        j.commit_step(at(1, 1), None).expect("step");
        // Version after a step: refused.
        let mut j = memory();
        j.commit_step(at(1, 1), None).expect("step");
        refused(j.commit_intended_software_version(VERSION));
        // Version after a VIN is fine, and after a VIN and a step is not.
        let mut j = memory();
        j.commit_target_vin(&vin).expect("vin");
        j.commit_step(at(1, 1), None).expect("step");
        refused(j.commit_intended_software_version(VERSION));
        let mut j = memory();
        j.commit_target_vin(&vin).expect("vin");
        j.commit_intended_software_version(VERSION)
            .expect("version");
        refused(j.commit_intended_software_version(VERSION));
        refused(j.commit_target_vin(&vin));
        // After another record at sequence number 1 that is not a VIN: refused.
        let mut j = memory();
        j.commit_ecu_hardware_part_number(b"HW-1").expect("record");
        refused(j.commit_intended_software_version(VERSION));
    }

    /// The same rule on read-back: a file that breaks it is corrupt.
    #[test]
    fn an_empty_intended_version_is_refused_and_creates_nothing() {
        let dir = TempDir::new();
        assert!(matches!(
            Journal::create(&dir.0, &key(), None, Some(&[]), None, &content()),
            Err(JournalError::Invariant(_))
        ));
        assert!(!path(&dir).exists());
        let dir = TempDir::new();
        legacy_journal(&dir, vec![Record::IntendedSoftwareVersion(Vec::new())]);
        assert!(matches!(
            Journal::read(&dir.0, &key()),
            Err(JournalError::Corrupt { .. })
        ));
    }

    #[test]
    fn the_artifact_hash_is_journaled_in_the_creating_write_and_reads_back() {
        let vin = Vin::new("WDB12345678901234".to_owned());
        let hash = [0xA5u8; 32];
        for (target_vin, version) in [
            (Some(&vin), Some(VERSION)),
            (Some(&vin), None),
            (None, Some(VERSION)),
            (None, None),
        ] {
            let dir = TempDir::new();
            let j = Journal::create(&dir.0, &key(), target_vin, version, Some(&hash), &content())
                .expect("create");
            assert_eq!(j.state().facts.artifact_sha256, Some(hash));
            drop(j);
            let reopened = Journal::open(&dir.0, &key()).expect("open");
            let facts = &reopened.state().facts;
            assert_eq!(facts.artifact_sha256, Some(hash));
            assert_eq!(facts.target_vin.as_ref(), target_vin);
            assert_eq!(facts.intended_software_version.as_deref(), version);
            assert_eq!(Journal::read(&dir.0, &key()).unwrap().facts, *facts);
        }
        // A journal created without one reads none.
        let dir = TempDir::new();
        drop(
            Journal::create(&dir.0, &key(), Some(&vin), Some(VERSION), None, &content())
                .expect("create"),
        );
        let facts = Journal::read(&dir.0, &key()).unwrap().facts;
        assert_eq!(facts.artifact_sha256, None);
    }

    #[test]
    fn the_artifact_hash_is_refused_outside_the_creation_prefix_and_twice() {
        let vin = Vin::new("WDB12345678901234".to_owned());
        let hash = [7u8; 32];
        let refused = |result: Result<(), JournalError>| {
            assert!(
                matches!(result, Err(JournalError::Invariant(_))),
                "{result:?}"
            );
        };
        // First, or after the VIN and the version: fine, once.
        let mut j = memory();
        j.commit(Record::ArtifactSha256(hash)).expect("first");
        refused(j.commit(Record::ArtifactSha256(hash)));
        let mut j = memory();
        j.commit_target_vin(&vin).expect("vin");
        j.commit_intended_software_version(VERSION)
            .expect("version");
        j.commit(Record::ArtifactSha256(hash)).expect("hash");
        refused(j.commit(Record::ArtifactSha256(hash)));
        // Before the version, the VIN or the version after it: refused.
        let mut j = memory();
        j.commit(Record::ArtifactSha256(hash)).expect("hash");
        refused(j.commit_intended_software_version(VERSION));
        refused(j.commit_target_vin(&vin));
        // After a step, or a VIN that leaves a gap, or another record: refused.
        let mut j = memory();
        j.commit_step(at(1, 1), None).expect("step");
        refused(j.commit(Record::ArtifactSha256(hash)));
        let mut j = memory();
        j.commit_ecu_hardware_part_number(b"HW-1").expect("record");
        refused(j.commit(Record::ArtifactSha256(hash)));
        let mut j = memory();
        j.commit_target_vin(&vin).expect("vin");
        j.commit_step(at(1, 1), None).expect("step");
        refused(j.commit(Record::ArtifactSha256(hash)));
        // On read-back the same rule makes the file corrupt.
        let dir = TempDir::new();
        drop(Journal::create(&dir.0, &key(), None, None, Some(&hash), &content()).expect("create"));
        append_entry(&dir, 2, Record::ArtifactSha256(hash));
        assert!(matches!(
            Journal::read(&dir.0, &key()),
            Err(JournalError::Corrupt { .. })
        ));
        // Without the job content after it, too.
        let dir = TempDir::new();
        legacy_journal(
            &dir,
            vec![Record::ArtifactSha256(hash), Record::ArtifactSha256(hash)],
        );
        assert!(matches!(
            Journal::read(&dir.0, &key()),
            Err(JournalError::Corrupt { .. })
        ));
        let dir = TempDir::new();
        legacy_journal(
            &dir,
            vec![
                Record::Step {
                    at: at(1, 1),
                    vm_state: None,
                },
                Record::ArtifactSha256(hash),
            ],
        );
        assert!(matches!(
            Journal::read(&dir.0, &key()),
            Err(JournalError::Corrupt { .. })
        ));
    }

    #[test]
    fn a_file_that_breaks_the_creation_prefix_order_is_corrupt() {
        let vin = Vin::new("WDB12345678901234".to_owned());
        let version = || Record::IntendedSoftwareVersion(VERSION.to_vec());
        let step = || Record::Step {
            at: at(1, 1),
            vm_state: None,
        };
        let cases = [
            ("version after a step", None, None, vec![step(), version()]),
            ("second version", None, Some(VERSION), vec![version()]),
            (
                "VIN after the version",
                None,
                Some(VERSION),
                vec![Record::TargetVin(vin.clone())],
            ),
            (
                "second version after VIN and version",
                Some(&vin),
                Some(VERSION),
                vec![version()],
            ),
            (
                "version after a hardware part number",
                None,
                None,
                vec![Record::EcuHardwarePartNumber(b"HW01".to_vec()), version()],
            ),
            (
                "version after VIN and step",
                Some(&vin),
                None,
                vec![step(), version()],
            ),
        ];
        for (name, target_vin, created_version, appended) in cases {
            // A file without job content, so that only the rule of the appended record is tested.
            let dir = TempDir::new();
            let created = target_vin
                .map(|vin| Record::TargetVin(vin.clone()))
                .into_iter()
                .chain(created_version.map(|v| Record::IntendedSoftwareVersion(v.to_vec())));
            legacy_journal(&dir, created.chain(appended).collect());
            assert!(
                matches!(
                    Journal::read(&dir.0, &key()),
                    Err(JournalError::Corrupt { .. })
                ),
                "{name}"
            );
        }
    }

    /// Documented behaviour, as for the VIN frame: a version frame that is the last frame and
    /// whose bytes are damaged reads like a torn tail. The journal then holds the VIN and no
    /// version; a resume that names the version ends in a difference (ADR-268).
    #[test]
    fn a_damaged_last_version_frame_reads_back_as_a_journal_without_it() {
        let vin = Vin::new("WDB12345678901234".to_owned());
        for target_vin in [Some(&vin), None] {
            for whole in [false, true] {
                let dir = TempDir::new();
                drop(
                    Journal::create(&dir.0, &key(), target_vin, Some(VERSION), None, &content())
                        .expect("create"),
                );
                let mut bytes = fs::read(path(&dir)).expect("read");
                // The job content, written after the version, is not part of this case.
                without_job_content(&mut bytes);
                let FrameRead::Ok { mut next, .. } = read_frame(&bytes, PREAMBLE) else {
                    panic!("header");
                };
                if target_vin.is_some() {
                    let FrameRead::Ok {
                        next: after_vin, ..
                    } = read_frame(&bytes, next)
                    else {
                        panic!("vin frame");
                    };
                    next = after_vin;
                }
                let from = if whole { next } else { next + FRAME_HEADER };
                bytes[from..].fill(0);
                let loaded = load(&bytes, &key()).expect("a torn tail reads back");
                assert_eq!(loaded.len, next);
                assert_eq!(loaded.state.facts.intended_software_version, None);
                assert_eq!(loaded.state.facts.target_vin.as_ref(), target_vin);
                assert_eq!(loaded.state.records, u64::from(target_vin.is_some()));
            }
        }
    }

    /// A zeroed VIN frame with a whole version frame after it is not a torn tail: a record
    /// follows the damage.
    #[test]
    fn a_damaged_vin_frame_before_a_whole_version_frame_is_corrupt() {
        for whole in [false, true] {
            let dir = TempDir::new();
            let vin = Vin::new("WDB12345678901234".to_owned());
            drop(
                Journal::create(&dir.0, &key(), Some(&vin), Some(VERSION), None, &content())
                    .expect("create"),
            );
            let mut bytes = fs::read(path(&dir)).expect("read");
            let FrameRead::Ok { next: vin_at, .. } = read_frame(&bytes, PREAMBLE) else {
                panic!("header");
            };
            let FrameRead::Ok { next: vin_end, .. } = read_frame(&bytes, vin_at) else {
                panic!("vin frame");
            };
            let from = if whole { vin_at } else { vin_at + FRAME_HEADER };
            bytes[from..vin_end].fill(0);
            assert!(
                matches!(load(&bytes, &key()), Err(JournalError::Corrupt { .. })),
                "whole {whole}"
            );
        }
    }

    /// A damaged version or artifact frame with the job content after it is not a torn tail:
    /// a record follows the damage (ADR-485).
    #[test]
    fn a_damaged_version_or_artifact_frame_before_the_job_content_is_corrupt() {
        let vin = Vin::new("WDB12345678901234".to_owned());
        let hash = [3u8; 32];
        // Frame index (after the header) of the record to damage.
        for (damaged, version, artifact) in [
            (1usize, Some(VERSION), None),
            (2, Some(VERSION), Some(&hash)),
        ] {
            for whole in [false, true] {
                let dir = TempDir::new();
                drop(
                    Journal::create(&dir.0, &key(), Some(&vin), version, artifact, &content())
                        .expect("create"),
                );
                let mut bytes = fs::read(path(&dir)).expect("read");
                let mut offset = PREAMBLE;
                let mut frames = Vec::new();
                while offset < bytes.len() {
                    let FrameRead::Ok { next, .. } = read_frame(&bytes, offset) else {
                        panic!("frame");
                    };
                    frames.push((offset, next));
                    offset = next;
                }
                // Header, VIN, version, [artifact], content.
                let (from, to) = frames[1 + damaged];
                let from = if whole { from } else { from + FRAME_HEADER };
                bytes[from..to].fill(0);
                assert!(
                    matches!(load(&bytes, &key()), Err(JournalError::Corrupt { .. })),
                    "{damaged} {whole}"
                );
            }
        }
        // Damage in the artifact frame alone, without a version.
        let dir = TempDir::new();
        drop(Journal::create(&dir.0, &key(), None, None, Some(&hash), &content()).expect("create"));
        let mut bytes = fs::read(path(&dir)).expect("read");
        let FrameRead::Ok { next: start, .. } = read_frame(&bytes, PREAMBLE) else {
            panic!("header");
        };
        let FrameRead::Ok { next: end, .. } = read_frame(&bytes, start) else {
            panic!("artifact frame");
        };
        bytes[start + FRAME_HEADER..end].fill(0);
        assert!(matches!(
            load(&bytes, &key()),
            Err(JournalError::Corrupt { .. })
        ));
    }

    #[test]
    fn records_out_of_order_are_refused() {
        let dir = TempDir::new();
        let mut j = Journal::create(&dir.0, &key(), None, None, None, &content()).expect("create");
        let refused = |result: Result<(), JournalError>| {
            assert!(
                matches!(result, Err(JournalError::Invariant(_))),
                "{result:?}"
            );
        };
        refused(j.commit_block(0));
        refused(j.commit_transfer_exit_intent(at(1, 1)));
        refused(j.commit_post_transfer_complete());
        j.commit_step(at(1, 5), None).expect("step");
        refused(j.commit_step(at(1, 5), None));
        refused(j.commit_transfer_start(STAGE, at(2, 4)));
        j.commit_transfer_start(STAGE, at(2, 6)).expect("start");
        refused(j.commit_pre_erase_software_version(b"1.0.0"));
        j.commit_block(3).expect("block");
        refused(j.commit_block(3));
        j.commit_transfer_exit_intent(at(3, 7)).expect("exit");
        refused(j.commit_block(4));
        refused(j.commit_transfer_exit_intent(at(3, 8)));
        j.commit_post_transfer_complete().expect("complete");
        refused(j.commit_post_transfer_complete());
        // A step after completion is not post-transfer progress.
        j.commit_step(at(4, 9), None).expect("step");
        let exit = j.summary().transfer.and_then(|t| t.exit).expect("exit");
        assert_eq!((exit.last_post_step, exit.complete), (None, true));

        let refused_state = j.state().clone();
        let records = j.state().records;
        drop(j);
        let reopened = Journal::open(&dir.0, &key()).expect("open");
        assert_eq!(reopened.state(), &refused_state);
        assert_eq!(reopened.state().records, records);
    }

    #[test]
    fn the_resume_count_stops_at_its_maximum() {
        let mut facts = RecoveryFacts::new(key());
        facts.resume_counts = vec![(STAGE, u16::MAX)];
        let mut j = Journal {
            store: Memory::default(),
            state: JournalState {
                facts,
                last_vm_state: None,
                previous_vm_state: None,
                latest_checkpoint: None,
                completed_before_run_start: None,
                latest_is_run_start: false,
                records: 0,
                job_content: None,
                run_started: false,
                open_controls: OpenControls::default(),
                completed_state: None,
                section_interrupted: false,
                open_sections: None,
                cleanup_passes: 0,
            },
            poisoned: false,
        };
        assert!(matches!(
            j.commit_resume(STAGE, None),
            Err(JournalError::Invariant(_))
        ));
        assert_eq!(j.commit_resume(StageId(2), None).expect("resume"), 1);
        assert!(j.store.0.len() == 1);
    }

    #[test]
    fn a_new_transfer_start_clears_the_exit_marker_and_post_transfer_progress() {
        let mut j = memory();
        j.commit_resume(STAGE, None).expect("resume");
        j.commit_transfer_start(STAGE, at(3, 1)).expect("start");
        j.commit_block(0).expect("block");
        j.commit_transfer_exit_intent(at(5, 2)).expect("exit");
        j.commit_step(at(5, 2), None).expect("post step");
        assert!(j.summary().transfer.and_then(|t| t.exit).is_some());
        j.commit_transfer_start(STAGE, at(3, 3)).expect("restart");
        let facts = j.summary();
        assert_eq!(
            facts.transfer,
            Some(TransferAttempt {
                stage: STAGE,
                started_at: at(3, 3),
                last_block: None,
                exit: None,
                interrupted: false,
            })
        );
        assert_eq!(facts.resume_counts, [(STAGE, 1)]);
        assert_eq!(facts.last_step, Some(at(5, 2)));
    }

    /// A damaged length field or a zeroed region reads like a torn frame, but the records
    /// committed after it must not be cut off with it.
    #[test]
    fn damage_with_records_after_it_is_not_a_torn_tail() {
        let dir = TempDir::new();
        let mut journal =
            Journal::create(&dir.0, &key(), None, None, None, &content()).expect("create");
        let header_end = usize::try_from(journal.store.len).unwrap();
        journal
            .commit_ecu_hardware_part_number(b"HW-1")
            .expect("commit");
        let second = usize::try_from(journal.store.len).unwrap();
        journal
            .commit_transfer_start(STAGE, at(3, 11))
            .expect("commit");
        let third = usize::try_from(journal.store.len).unwrap();
        journal.commit_block(0).expect("commit");
        journal
            .commit_transfer_exit_intent(at(5, 20))
            .expect("commit");
        drop(journal);
        let good = fs::read(path(&dir)).expect("read");

        let mut damaged = Vec::new();
        // One bit of the transfer-start frame's length.
        let mut bytes = good.clone();
        bytes[second] ^= 0x01;
        damaged.push(bytes);
        // Its length zeroed.
        let mut bytes = good.clone();
        bytes[second..second + 4].fill(0);
        damaged.push(bytes);
        // A length larger than a frame can be.
        let mut bytes = good.clone();
        bytes[second..second + 4].fill(0xFF);
        damaged.push(bytes);
        // Two whole records zeroed.
        let mut bytes = good;
        bytes[header_end..third].fill(0);
        damaged.push(bytes);
        for (index, bytes) in damaged.iter().enumerate() {
            fs::write(path(&dir), bytes).expect("write");
            assert!(
                matches!(
                    Journal::open(&dir.0, &key()),
                    Err(JournalError::Corrupt { .. })
                ),
                "damage {index}"
            );
            assert_eq!(
                fs::read(path(&dir)).expect("read"),
                *bytes,
                "damage {index} is left in place"
            );
        }
    }

    /// Earlier damage, records committed after it, then a newest commit that was torn: the
    /// records in between still make the journal corrupt.
    #[test]
    fn damage_followed_by_records_and_a_torn_tail_is_corrupt() {
        let dir = TempDir::new();
        let mut journal =
            Journal::create(&dir.0, &key(), None, None, None, &content()).expect("create");
        journal
            .commit_ecu_hardware_part_number(b"HW-1")
            .expect("commit");
        let damaged = usize::try_from(journal.store.len).unwrap();
        journal
            .commit_transfer_start(STAGE, at(3, 11))
            .expect("commit");
        journal
            .commit_transfer_exit_intent(at(5, 20))
            .expect("commit");
        let end = usize::try_from(journal.store.len).unwrap();
        journal
            .commit_step(at(5, 20), Some(&[0x33; 40]))
            .expect("commit");
        drop(journal);
        let full = fs::read(path(&dir)).expect("read");
        for (name, change) in [("length zeroed", [0u8; 4]), ("length too large", [0xFF; 4])] {
            // The newest commit stopped halfway.
            let mut bytes = full[..end + (full.len() - end) / 2].to_vec();
            bytes[damaged..damaged + 4].copy_from_slice(&change);
            fs::write(path(&dir), &bytes).expect("write");
            assert!(
                matches!(
                    Journal::open(&dir.0, &key()),
                    Err(JournalError::Corrupt { .. })
                ),
                "{name}"
            );
            assert_eq!(fs::read(path(&dir)).expect("read"), bytes, "{name}");
        }
    }

    /// A record numbered at the very end of the range is garbage, not a reason to panic.
    #[test]
    fn a_record_numbered_u64_max_does_not_panic() {
        let dir = TempDir::new();
        let mut journal =
            Journal::create(&dir.0, &key(), None, None, None, &content()).expect("create");
        journal
            .commit_ecu_hardware_part_number(b"HW-1")
            .expect("commit");
        let damaged = usize::try_from(journal.store.len).unwrap();
        journal
            .commit_ecu_hardware_part_number(b"HW-2")
            .expect("commit");
        drop(journal);
        let mut bytes = fs::read(path(&dir)).expect("read");
        bytes[damaged..damaged + 4].fill(0);
        for tail_complete in [true, false] {
            let mut file = bytes.clone();
            push_frame(
                &mut file,
                &encode(&Entry {
                    seq: u64::MAX,
                    at_unix_ms: 0,
                    record: Record::PostTransferComplete,
                })
                .expect("encode"),
            )
            .expect("frame");
            if !tail_complete {
                file.extend_from_slice(&[9, 0, 0, 0]);
            }
            fs::write(path(&dir), &file).expect("write");
            // Either outcome is a defined one; the call must return.
            let _ = Journal::open(&dir.0, &key());
        }
    }

    /// A torn step whose VM state holds the bytes of a whole frame is still a torn tail.
    #[test]
    fn a_frame_inside_a_torn_payload_is_not_a_later_record() {
        let dir = TempDir::new();
        let mut journal =
            Journal::create(&dir.0, &key(), None, None, None, &content()).expect("create");
        journal
            .commit_ecu_hardware_part_number(b"HW-1")
            .expect("commit");
        let committed = journal.state().clone();
        let before = usize::try_from(journal.store.len).unwrap();
        let mut nested = Vec::new();
        let entry = Entry {
            seq: 2,
            at_unix_ms: 0,
            record: Record::Block { block: 0 },
        };
        push_frame(&mut nested, &encode(&entry).expect("encode")).expect("frame");
        let mut vm_state = nested.clone();
        vm_state.extend_from_slice(&[0x55; 32]);
        journal
            .commit_step(at(1, 1), Some(&vm_state))
            .expect("commit");
        drop(journal);
        let bytes = fs::read(path(&dir)).expect("read");
        let nested_at = before
            + bytes[before..]
                .windows(nested.len())
                .position(|window| window == nested)
                .expect("the nested frame is in the file");
        // The step's write stopped inside or after the nested frame.
        for cut in [
            nested_at + 3,
            nested_at + nested.len() - 1,
            nested_at + nested.len() + 1,
            nested_at + nested.len() + 7,
        ] {
            fs::write(path(&dir), &bytes[..cut]).expect("write");
            let journal = Journal::open(&dir.0, &key()).expect("a torn tail");
            assert_eq!(journal.state(), &committed, "cut {cut}");
            assert_eq!(
                fs::metadata(path(&dir)).expect("metadata").len(),
                before as u64
            );
        }
        // Stopped exactly at the nested frame's end, the frame cannot be told from a committed
        // record: the journal reads as corrupt, the cautious outcome, and is left untouched.
        let cut = nested_at + nested.len();
        fs::write(path(&dir), &bytes[..cut]).expect("write");
        assert!(matches!(
            Journal::open(&dir.0, &key()),
            Err(JournalError::Corrupt { .. })
        ));
        assert_eq!(
            fs::metadata(path(&dir)).expect("metadata").len(),
            cut as u64
        );
    }

    #[test]
    fn read_leaves_a_torn_tail_in_place() {
        let dir = TempDir::new();
        let mut journal =
            Journal::create(&dir.0, &key(), None, None, None, &content()).expect("create");
        journal
            .commit_ecu_hardware_part_number(b"HW-1")
            .expect("commit");
        let committed = journal.state().clone();
        drop(journal);
        let mut file = OpenOptions::new()
            .append(true)
            .open(path(&dir))
            .expect("open");
        file.write_all(&[7, 0, 0, 0, 1]).expect("append");
        drop(file);
        let before = fs::read(path(&dir)).expect("read");
        assert_eq!(Journal::read(&dir.0, &key()).expect("read"), committed);
        assert_eq!(fs::read(path(&dir)).expect("read"), before);
        assert!(matches!(
            Journal::read(
                &dir.0,
                &JobKey {
                    generation: 9,
                    ..key()
                }
            ),
            Err(JournalError::NotFound)
        ));
    }

    /// After a resume, the interrupted attempt takes no more progress: the recovery's steps are
    /// not its post-transfer steps, and only a new transfer-start marker opens a transfer.
    #[test]
    fn a_resume_closes_the_interrupted_attempt() {
        for exit_marked in [false, true] {
            let mut j = memory();
            j.commit_transfer_start(STAGE, at(3, 11)).expect("start");
            j.commit_block(0).expect("block");
            if exit_marked {
                j.commit_transfer_exit_intent(at(5, 20)).expect("exit");
                j.commit_step(at(5, 20), None).expect("post step");
            }
            let before = j.summary().transfer.expect("transfer");
            j.commit_resume(STAGE, None).expect("resume");
            // A replayed pre-erase step.
            j.commit_step(at(1, 21), None).expect("step");
            let refused = |result: Result<(), JournalError>| {
                assert!(
                    matches!(result, Err(JournalError::Invariant(_))),
                    "{result:?}"
                );
            };
            refused(j.commit_block(1));
            refused(j.commit_transfer_exit_intent(at(5, 22)));
            refused(j.commit_post_transfer_complete());
            assert_eq!(
                j.summary().transfer,
                Some(TransferAttempt {
                    interrupted: true,
                    ..before
                }),
                "exit marked: {exit_marked}"
            );
            j.commit_transfer_start(STAGE, at(3, 22))
                .expect("new attempt");
            j.commit_block(0).expect("block of the new attempt");
        }
    }

    #[test]
    fn the_hardware_part_number_is_fixed_once_the_transfer_started() {
        let mut j = memory();
        j.commit_ecu_hardware_part_number(b"HW-A")
            .expect("first read");
        j.commit_ecu_hardware_part_number(b"HW-B")
            .expect("before the transfer");
        j.commit_transfer_start(STAGE, at(3, 1)).expect("start");
        j.commit_ecu_hardware_part_number(b"HW-B")
            .expect("the same value again");
        assert!(matches!(
            j.commit_ecu_hardware_part_number(b"HW-A"),
            Err(JournalError::Invariant(_))
        ));
        assert_eq!(
            j.summary().ecu_hardware_part_number.as_deref(),
            Some(&b"HW-B"[..])
        );
    }

    /// A request intent comes after the last step, in step order, and reads back from the file.
    #[test]
    fn a_request_intent_is_ordered_and_reads_back() {
        let mut j = memory();
        j.commit_step(at(2, 10), None).expect("step");
        assert!(matches!(
            j.commit_intent(at(3, 10)),
            Err(JournalError::Invariant(_))
        ));
        j.commit_intent(at(3, 11)).expect("intent after the step");
        assert!(matches!(
            j.commit_intent(at(4, 11)),
            Err(JournalError::Invariant(_))
        ));
        assert_eq!(j.summary().last_intent, Some(at(3, 11)));
        // A step after the intent's request completed does not clear it.
        j.commit_step(at(3, 11), None)
            .expect("the request's own step");
        assert_eq!(j.summary().last_intent, Some(at(3, 11)));

        let dir = TempDir::new();
        let mut journal =
            Journal::create(&dir.0, &key(), None, None, None, &content()).expect("create");
        journal.commit_intent(at(7, 70)).expect("intent");
        drop(journal);
        let reopened = Journal::open(&dir.0, &key()).expect("open");
        assert_eq!(reopened.summary().last_intent, Some(at(7, 70)));
    }

    /// One writer per journal (ADR-255): a second `create` or `open` while a journal is open
    /// is refused without touching the file, and works once the writer is gone. Readers are
    /// not locked out.
    #[test]
    fn a_journal_has_one_writer() {
        let dir = TempDir::new();
        let mut journal =
            Journal::create(&dir.0, &key(), None, None, None, &content()).expect("create");
        journal
            .commit_ecu_hardware_part_number(b"HW")
            .expect("commit");
        let bytes = fs::read(path(&dir)).expect("read");
        assert!(matches!(
            Journal::open(&dir.0, &key()),
            Err(JournalError::InUse)
        ));
        assert!(matches!(
            Journal::create(&dir.0, &key(), None, None, None, &content()),
            Err(JournalError::InUse)
        ));
        assert_eq!(fs::read(path(&dir)).expect("read"), bytes);
        assert_eq!(
            Journal::read(&dir.0, &key()).expect("read").facts,
            journal.summary()
        );
        drop(journal);
        assert!(matches!(
            Journal::create(&dir.0, &key(), None, None, None, &content()),
            Err(JournalError::AlreadyExists)
        ));
        let reopened = Journal::open(&dir.0, &key()).expect("open after the writer is gone");
        assert!(matches!(
            Journal::open(&dir.0, &key()),
            Err(JournalError::InUse)
        ));
        drop(reopened);
        Journal::open(&dir.0, &key()).expect("open again");
    }

    /// A dropped writer releases the lock even while another handle to the lock file's open file
    /// description is still open, as a child process spawned while the journal was locked holds
    /// one until it runs its program.
    #[test]
    fn a_dropped_writer_releases_the_lock_a_shared_handle_still_holds() {
        let dir = TempDir::new();
        let journal =
            Journal::create(&dir.0, &key(), None, None, None, &content()).expect("create");
        let shared = journal
            .store
            ._writer
            .0
            .try_clone()
            .expect("duplicate the lock handle");
        drop(journal);
        let reopened = Journal::open(&dir.0, &key()).expect("open while a shared handle is open");
        drop(reopened);
        drop(shared);
    }

    #[test]
    fn the_vm_state_names_its_step() {
        let mut j = memory();
        j.commit_step(at(2, 10), Some(b"vm-1")).expect("step");
        j.commit_step(at(5, 20), None)
            .expect("step without a state");
        assert_eq!(j.state().last_vm_state, Some((at(2, 10), b"vm-1".to_vec())));
    }

    /// A run start (ADR-272) is the newest state, survives a reopen, changes no fact, and comes
    /// right after the creation prefix.
    #[test]
    fn a_run_start_reads_back_as_the_newest_state() {
        let vin = Vin::new("WDB12345678901234".to_owned());
        for target_vin in [Some(&vin), None] {
            let dir = TempDir::new();
            let mut j =
                Journal::create(&dir.0, &key(), target_vin, Some(VERSION), None, &content())
                    .expect("create");
            let facts = j.summary();
            let prefix = j.state().records;
            j.commit_run_start(at(0, 0), b"initial").expect("run start");
            assert_eq!(j.summary(), facts);
            j.commit_step(at(2, 1), Some(b"vm-1")).expect("step");
            j.commit_run_start(at(0, 2), b"second").expect("second run");
            drop(j);
            let state = Journal::read(&dir.0, &key()).expect("read back");
            assert_eq!(state.last_vm_state, Some((at(0, 2), b"second".to_vec())));
            assert_eq!(state.facts.last_step, Some(at(2, 1)));
            // The state the newest replaced is kept, and no older one.
            assert_eq!(state.previous_vm_state, Some((at(2, 1), b"vm-1".to_vec())));
            assert_eq!(state.records, prefix + 3);
            assert_eq!(Journal::open(&dir.0, &key()).expect("open").state(), &state);
        }
    }

    /// Run starts move the latest checkpoint and keep the newest completed step's state, until a
    /// later step completes, on commit and on read-back.
    #[test]
    fn a_run_start_keeps_the_last_completed_state() {
        let dir = TempDir::new();
        let mut j = Journal::create(&dir.0, &key(), None, None, None, &content()).expect("create");
        let read = || Journal::read(&dir.0, &key()).expect("read back");
        j.commit_run_start(at(0, 0), b"initial").expect("run start");
        assert_eq!(j.state().last_completed_state(), None);
        j.commit_checkpoint(at(2, 1), b"vm-1").expect("checkpoint");
        for steps in [2, 3] {
            j.commit_run_start(at(0, steps), b"again")
                .expect("run start");
            assert_eq!(
                j.state().latest_checkpoint,
                Some((at(0, steps), b"again".to_vec()))
            );
            assert_eq!(
                j.state().last_completed_state(),
                Some(&(at(2, 1), b"vm-1".to_vec()))
            );
            assert_eq!(&read(), j.state());
        }
        // A step without a state leaves no newer one.
        j.commit_step(at(3, 4), None).expect("step without a state");
        assert_eq!(
            j.state().last_completed_state(),
            Some(&(at(2, 1), b"vm-1".to_vec()))
        );
        assert_eq!(&read(), j.state());
        j.commit_step(at(3, 5), Some(b"vm-2")).expect("step");
        assert_eq!(
            j.state().last_completed_state(),
            Some(&(at(3, 5), b"vm-2".to_vec()))
        );
        assert_eq!(&read(), j.state());
    }

    #[test]
    fn a_journal_is_begun_only_once_it_holds_a_run_start() {
        for target_vin in [Some(Vin::new("WDB12345678901234".to_owned())), None] {
            let dir = TempDir::new();
            let mut j = Journal::create(
                &dir.0,
                &key(),
                target_vin.as_ref(),
                Some(VERSION),
                None,
                &content(),
            )
            .expect("create");
            assert!(!j.state().begun());
            assert!(!Journal::read(&dir.0, &key()).expect("read").begun());
            j.commit_run_start(at(0, 0), b"initial").expect("run start");
            assert!(j.state().begun());
            drop(j);
            assert!(Journal::read(&dir.0, &key()).expect("read").begun());
            assert!(Journal::open(&dir.0, &key()).expect("open").state().begun());
        }
    }

    /// A journal written before run starts existed (ADR-272) holds progress and no run start.
    #[test]
    fn a_journal_with_recorded_progress_and_no_run_start_is_begun() {
        let progress = [
            Record::Step {
                at: at(1, 1),
                vm_state: None,
            },
            Record::Intent { at: at(2, 2) },
            Record::Request { at: at(2, 2) },
            Record::TransferStart {
                stage: STAGE,
                at: at(3, 3),
            },
        ];
        for record in progress {
            let dir = TempDir::new();
            legacy_journal(&dir, vec![record]);
            assert!(Journal::read(&dir.0, &key()).expect("read").begun());
        }
        let dir = TempDir::new();
        legacy_journal(&dir, Vec::new());
        assert!(!Journal::read(&dir.0, &key()).expect("read").begun());
    }

    /// A crash while the run start was being written leaves a torn frame, which is cut off.
    #[test]
    fn a_torn_run_start_reads_as_not_begun() {
        let dir = TempDir::new();
        drop(
            Journal::create(&dir.0, &key(), None, Some(VERSION), None, &content()).expect("create"),
        );
        let before = fs::read(path(&dir)).expect("read");
        let mut j = Journal::open(&dir.0, &key()).expect("open");
        j.commit_run_start(at(0, 0), b"initial").expect("run start");
        drop(j);
        let whole = fs::read(path(&dir)).expect("read");
        assert!(whole.len() > before.len() + 1);
        fs::write(path(&dir), &whole[..whole.len() - 1]).expect("tear");
        assert!(!Journal::read(&dir.0, &key()).expect("read").begun());
    }

    /// A resume counted before the run start was committed is not a begun run.
    #[test]
    fn a_resume_and_a_crash_before_the_run_start_read_as_not_begun_with_the_resume_counted() {
        let dir = TempDir::new();
        let mut j =
            Journal::create(&dir.0, &key(), None, Some(VERSION), None, &content()).expect("create");
        j.commit_resume(STAGE, None).expect("resume");
        drop(j);
        let state = Journal::read(&dir.0, &key()).expect("read");
        assert!(!state.begun());
        assert_eq!(state.resume_total(), 1);
    }

    #[test]
    fn the_resume_total_sums_the_resumes_of_every_stage() {
        let dir = TempDir::new();
        let mut j =
            Journal::create(&dir.0, &key(), None, Some(VERSION), None, &content()).expect("create");
        assert_eq!(j.state().resume_total(), 0);
        j.commit_run_start(at(0, 0), b"initial").expect("run start");
        assert_eq!(j.state().resume_total(), 0);
        j.commit_resume(STAGE, None).expect("first");
        j.commit_resume(STAGE, None).expect("second");
        j.commit_resume(StageId(STAGE.0 + 1), None)
            .expect("other stage");
        assert_eq!(j.state().resume_total(), 3);
        drop(j);
        assert_eq!(
            Journal::read(&dir.0, &key()).expect("read").resume_total(),
            3
        );
    }

    #[test]
    fn a_run_start_must_come_after_the_last_step() {
        let mut j = memory();
        j.commit_step(at(2, 5), None).expect("step");
        for steps in [4, 5] {
            assert!(matches!(
                j.commit_run_start(at(0, steps), b"s"),
                Err(JournalError::Invariant(_))
            ));
        }
        assert_eq!(j.state().last_vm_state, None);
        j.commit_run_start(at(0, 6), b"s").expect("after the step");

        let dir = TempDir::new();
        let mut j = Journal::create(&dir.0, &key(), None, None, None, &content()).expect("create");
        j.commit_step(at(2, 5), None).expect("step");
        drop(j);
        append_next(
            &dir,
            Record::RunStart {
                at: at(0, 5),
                vm_state: b"s".to_vec(),
            },
        );
        assert!(matches!(
            Journal::read(&dir.0, &key()),
            Err(JournalError::Corrupt { .. })
        ));
    }

    /// A procedure failure (ADR-280) comes after the last step, reads back as the fact, and is
    /// the journal's last record: no commit and no record read from the file may follow it.
    #[test]
    fn a_procedure_failure_is_the_last_record() {
        let mut j = memory();
        j.commit_transfer_start(STAGE, at(3, 1)).expect("start");
        j.commit_step(at(3, 1), None).expect("step");
        for steps in [0, 1] {
            assert!(matches!(
                j.commit_procedure_failed(at(4, steps), "E", "d"),
                Err(JournalError::Invariant(_))
            ));
        }
        assert_eq!(j.summary().procedure_failed, None);
        j.commit_procedure_failed(at(4, 2), "E", "d")
            .expect("failure");
        let failure = j.summary().procedure_failed.expect("the fact");
        assert_eq!(
            (failure.at, failure.code.as_str(), failure.detail.as_str()),
            (at(4, 2), "E", "d")
        );
        let records = j.state().records;
        assert!(matches!(
            j.commit_step(at(5, 3), None),
            Err(JournalError::Invariant(
                "no record follows a procedure failure"
            ))
        ));
        assert!(matches!(
            j.commit_resume(STAGE, None),
            Err(JournalError::Invariant(_))
        ));
        assert!(matches!(
            j.commit_procedure_failed(at(4, 4), "E", "d"),
            Err(JournalError::Invariant(_))
        ));
        assert_eq!(j.state().records, records);

        let dir = TempDir::new();
        let mut j = Journal::create(&dir.0, &key(), None, None, None, &content()).expect("create");
        j.commit_step(at(3, 1), None).expect("step");
        j.commit_procedure_failed(at(4, 2), "E", "d")
            .expect("failure");
        drop(j);
        let state = Journal::read(&dir.0, &key()).expect("read back");
        assert_eq!(
            state.facts.procedure_failed.as_ref().map(|f| f.at),
            Some(at(4, 2))
        );
        assert_eq!(state.facts.last_step, Some(at(3, 1)));
        assert_eq!(Journal::open(&dir.0, &key()).expect("open").state(), &state);

        // A record appended to the file behind it is corrupt, not ignored.
        append_next(
            &dir,
            Record::Step {
                at: at(9, 9),
                vm_state: None,
            },
        );
        assert!(matches!(
            Journal::read(&dir.0, &key()),
            Err(JournalError::Corrupt { .. })
        ));
    }

    /// An identity abort (ADR-286) reads back as the fact and is terminal: nothing follows it,
    /// and it cannot follow a procedure failure either.
    #[test]
    fn an_identity_mismatch_is_the_last_record() {
        let mut j = memory();
        j.commit_step(at(3, 1), None).expect("step");
        assert_eq!(j.summary().identity_mismatch, None);
        j.commit_identity_mismatch(IdentityKind::HardwarePartNumber)
            .expect("abort");
        assert_eq!(
            j.summary().identity_mismatch,
            Some(IdentityKind::HardwarePartNumber)
        );
        let records = j.state().records;
        assert!(matches!(
            j.commit_step(at(5, 3), None),
            Err(JournalError::Invariant(
                "no record follows an identity mismatch"
            ))
        ));
        assert!(matches!(
            j.commit_procedure_failed(at(6, 4), "E", "d"),
            Err(JournalError::Invariant(_))
        ));
        assert!(matches!(
            j.commit_identity_mismatch(IdentityKind::Vin),
            Err(JournalError::Invariant(_))
        ));
        assert_eq!(j.state().records, records);

        // The other order is refused too.
        let mut j = memory();
        j.commit_procedure_failed(at(1, 1), "E", "d")
            .expect("failure");
        assert!(matches!(
            j.commit_identity_mismatch(IdentityKind::Vin),
            Err(JournalError::Invariant(
                "no record follows a procedure failure"
            ))
        ));
        assert_eq!(j.summary().identity_mismatch, None);

        let mut j = memory();
        assert!(matches!(
            j.commit_identity_mismatch(IdentityKind::SoftwareVersion),
            Err(JournalError::Invariant(
                "an identity abort names a VIN or a hardware part number"
            ))
        ));
        assert_eq!(j.summary().identity_mismatch, None);

        let dir = TempDir::new();
        let mut j = Journal::create(&dir.0, &key(), None, None, None, &content()).expect("create");
        j.commit_step(at(3, 1), None).expect("step");
        j.commit_identity_mismatch(IdentityKind::Vin)
            .expect("abort");
        drop(j);
        let state = Journal::read(&dir.0, &key()).expect("read back");
        assert_eq!(state.facts.identity_mismatch, Some(IdentityKind::Vin));
        assert_eq!(state.facts.last_step, Some(at(3, 1)));
        assert_eq!(Journal::open(&dir.0, &key()).expect("open").state(), &state);

        // A record appended behind it is corrupt, not ignored.
        append_next(
            &dir,
            Record::Step {
                at: at(9, 9),
                vm_state: None,
            },
        );
        assert!(matches!(
            Journal::read(&dir.0, &key()),
            Err(JournalError::Corrupt { .. })
        ));
    }

    /// A run's stop (ADR-288) reads back as the fact and is terminal: nothing follows it, it
    /// comes after the last step, and it cannot follow the other terminal records.
    #[test]
    fn a_run_stop_is_the_last_record() {
        let mut j = memory();
        j.commit_step(at(3, 1), None).expect("step");
        assert!(matches!(
            j.commit_run_stopped(at(3, 1), RunStop::StepLimit),
            Err(JournalError::Invariant(
                "a run's stop must come after the last step"
            ))
        ));
        assert_eq!(j.summary().run_stopped, None);
        j.commit_run_stopped(at(4, 2), RunStop::Vm(VmError::StackUnderflow))
            .expect("stop");
        assert_eq!(
            j.summary().run_stopped,
            Some(StoppedRun {
                at: at(4, 2),
                reason: RunStop::Vm(VmError::StackUnderflow),
            })
        );
        let records = j.state().records;
        assert!(matches!(
            j.commit_step(at(5, 3), None),
            Err(JournalError::Invariant("no record follows a stopped run"))
        ));
        assert!(matches!(
            j.commit_procedure_failed(at(6, 4), "E", "d"),
            Err(JournalError::Invariant(_))
        ));
        assert!(matches!(
            j.commit_identity_mismatch(IdentityKind::Vin),
            Err(JournalError::Invariant(_))
        ));
        assert!(matches!(
            j.commit_run_stopped(at(6, 4), RunStop::StepLimit),
            Err(JournalError::Invariant(_))
        ));
        assert_eq!(j.state().records, records);

        // The other orders are refused too.
        let mut j = memory();
        j.commit_procedure_failed(at(1, 1), "E", "d")
            .expect("failure");
        assert!(matches!(
            j.commit_run_stopped(at(2, 2), RunStop::StepLimit),
            Err(JournalError::Invariant(
                "no record follows a procedure failure"
            ))
        ));
        let mut j = memory();
        j.commit_identity_mismatch(IdentityKind::Vin)
            .expect("abort");
        assert!(matches!(
            j.commit_run_stopped(at(2, 2), RunStop::StepLimit),
            Err(JournalError::Invariant(
                "no record follows an identity mismatch"
            ))
        ));
        assert_eq!(j.summary().run_stopped, None);

        let dir = TempDir::new();
        let mut j = Journal::create(&dir.0, &key(), None, None, None, &content()).expect("create");
        j.commit_step(at(3, 1), None).expect("step");
        j.commit_run_stopped(at(4, 2), RunStop::StepLimit)
            .expect("stop");
        drop(j);
        let state = Journal::read(&dir.0, &key()).expect("read back");
        assert_eq!(
            state.facts.run_stopped,
            Some(StoppedRun {
                at: at(4, 2),
                reason: RunStop::StepLimit,
            })
        );
        assert_eq!(state.facts.last_step, Some(at(3, 1)));
        assert_eq!(Journal::open(&dir.0, &key()).expect("open").state(), &state);

        // A record appended behind it is corrupt, not ignored.
        append_next(
            &dir,
            Record::Step {
                at: at(9, 9),
                vm_state: None,
            },
        );
        assert!(matches!(
            Journal::read(&dir.0, &key()),
            Err(JournalError::Corrupt { .. })
        ));
    }

    /// A torn run-stop record reads back as the state before it, as a crash before its commit
    /// leaves the journal (ADR-288 Consequences); whole, it is the fact.
    #[test]
    fn a_torn_run_stop_reads_back_as_the_state_before_it() {
        let dir = TempDir::new();
        let mut j = Journal::create(&dir.0, &key(), None, None, None, &content()).expect("create");
        j.commit_step(at(3, 1), Some(b"vm")).expect("step");
        let before = (usize::try_from(j.store.len).unwrap(), j.state().clone());
        j.commit_run_stopped(at(4, 2), RunStop::Vm(VmError::Overflow))
            .expect("stop");
        let whole = j.state().clone();
        drop(j);
        let bytes = fs::read(path(&dir)).expect("read");
        for cut in before.0..bytes.len() {
            let loaded = load(&bytes[..cut], &key()).unwrap_or_else(|e| panic!("cut {cut}: {e}"));
            assert_eq!(
                (loaded.len, &loaded.state),
                (before.0, &before.1),
                "cut {cut}"
            );
        }
        assert_eq!(load(&bytes, &key()).expect("whole").state, whole);
    }

    /// A failure record's text is bounded on commit and on read-back (ADR-280).
    #[test]
    fn a_procedure_failure_with_unbounded_text_is_refused() {
        let long_code = "c".repeat(MAX_FAILURE_CODE_LEN + 1);
        let long_detail = "d".repeat(MAX_FAILURE_DETAIL_LEN + 1);
        let mut j = memory();
        for (code, detail) in [
            ("", "d"),
            (long_code.as_str(), "d"),
            ("E", long_detail.as_str()),
        ] {
            assert!(matches!(
                j.commit_procedure_failed(at(1, 1), code, detail),
                Err(JournalError::Invariant(_))
            ));
        }
        assert_eq!(j.state().records, 0);
        let longest = "d".repeat(MAX_FAILURE_DETAIL_LEN);
        j.commit_procedure_failed(at(1, 1), &"c".repeat(MAX_FAILURE_CODE_LEN), &longest)
            .expect("at the limits");

        let dir = TempDir::new();
        drop(Journal::create(&dir.0, &key(), None, None, None, &content()).expect("create"));
        append_next(
            &dir,
            Record::ProcedureFailed {
                at: at(1, 1),
                code: long_code,
                detail: "d".to_owned(),
            },
        );
        assert!(matches!(
            Journal::read(&dir.0, &key()),
            Err(JournalError::Corrupt { .. })
        ));
    }

    #[test]
    fn a_run_start_larger_than_a_frame_is_refused() {
        let mut j = memory();
        assert!(matches!(
            j.commit_run_start(at(0, 0), &vec![0; MAX_FRAME as usize + 1]),
            Err(JournalError::TooLarge)
        ));
        assert_eq!(j.state().records, 0);
    }

    #[derive(Default)]
    struct Memory(Vec<Vec<u8>>);

    impl Store for Memory {
        fn append_sync(&mut self, bytes: &[u8]) -> io::Result<()> {
            self.0.push(bytes.to_vec());
            Ok(())
        }
    }

    fn memory() -> Journal<Memory> {
        Journal {
            store: Memory::default(),
            state: JournalState {
                facts: RecoveryFacts::new(key()),
                last_vm_state: None,
                previous_vm_state: None,
                latest_checkpoint: None,
                completed_before_run_start: None,
                latest_is_run_start: false,
                records: 0,
                job_content: None,
                run_started: false,
                open_controls: OpenControls::default(),
                completed_state: None,
                section_interrupted: false,
                open_sections: None,
                cleanup_passes: 0,
            },
            poisoned: false,
        }
    }

    struct Failing;

    impl Store for Failing {
        fn append_sync(&mut self, _: &[u8]) -> io::Result<()> {
            Err(io::Error::other("disk full"))
        }
    }

    #[test]
    fn a_failed_write_changes_nothing_and_poisons_the_journal() {
        let mut j = Journal {
            store: Failing,
            state: memory().state,
            poisoned: false,
        };
        let before = j.state().clone();
        assert!(matches!(
            j.commit_transfer_start(STAGE, at(1, 1)),
            Err(JournalError::Io(_))
        ));
        assert_eq!(j.state(), &before);
        assert!(matches!(
            j.commit_step(at(1, 1), None),
            Err(JournalError::Poisoned)
        ));
    }

    #[test]
    fn an_oversized_record_is_refused_without_poisoning() {
        let mut j = memory();
        // Too large for a frame on its own, and too large once framed with its record.
        for len in [MAX_FRAME as usize + 1, MAX_FRAME as usize] {
            let blob = vec![0u8; len];
            assert!(
                matches!(
                    j.commit_step(at(1, 1), Some(&blob)),
                    Err(JournalError::TooLarge)
                ),
                "{len}"
            );
        }
        j.commit_step(at(1, 1), Some(b"vm"))
            .expect("a smaller one fits");
    }

    /// postcard encodes the variant index: a reordered or removed variant would misread every
    /// journal already written.
    #[test]
    fn record_variants_keep_their_index() {
        let records = [
            Record::Step {
                at: at(0, 0),
                vm_state: None,
            },
            Record::Block { block: 0 },
            Record::EcuHardwarePartNumber(Vec::new()),
            Record::PreEraseSoftwareVersion(Vec::new()),
            Record::Resume {
                stage: STAGE,
                count: 1,
                attempt_key: None,
            },
            Record::TransferStart {
                stage: STAGE,
                at: at(0, 0),
            },
            Record::TransferExitIntent { at: at(0, 0) },
            Record::PostTransferComplete,
            Record::Intent { at: at(0, 0) },
            Record::TargetVin(Vin::new(String::new())),
            Record::IntendedSoftwareVersion(Vec::new()),
            Record::RunStart {
                at: at(0, 0),
                vm_state: Vec::new(),
            },
            Record::ProcedureFailed {
                at: at(0, 0),
                code: String::new(),
                detail: String::new(),
            },
            Record::IdentityMismatch {
                identity: IdentityKind::Vin,
            },
            Record::RunStopped {
                at: at(0, 0),
                reason: RunStop::StepLimit,
            },
            Record::Checkpoint {
                at: at(0, 0),
                vm_state: Vec::new(),
            },
            Record::Request { at: at(0, 0) },
            Record::ArtifactSha256([0; 32]),
            Record::RequestNotSent { at: at(0, 0) },
            Record::JobContent(JobContent::Document([0; 32])),
            Record::ControlStarted(io_start(0, 0, &[])),
            Record::ControlSettled {
                target: 0,
                item: io(0),
                outcome: ControlOutcome::NotReturned(NotReturned::NoAnswer),
            },
            Record::RunCompleted {
                vm_state: Vec::new(),
            },
            Record::SectionInterrupted,
            Record::CleanupPass { count: 1 },
            Record::SectionEntered { entry_pc: 0 },
            Record::SectionLeft { entry_pc: 0 },
        ];
        for (index, record) in records.iter().enumerate() {
            assert_eq!(
                postcard::to_allocvec(record).expect("encode")[0] as usize,
                index,
                "{record:?}"
            );
        }
    }

    /// Takes of one item with these deadlines, and what the registry holds them to.
    #[test]
    fn a_control_is_held_to_the_earliest_deadline_of_its_takes() {
        let item = ControlItem::IoControl { did: 0x1100 };
        let start = || ControlStart {
            target: 0,
            item,
            request: vec![0x2F, 0x11, 0x00, 0x00],
            mask: None,
        };
        let now = tokio::time::Instant::now();
        let at = |secs| now + std::time::Duration::from_secs(secs);
        let mut held = OpenControls::default();
        let take = |held: &mut OpenControls, secs| {
            held.start(start());
            held.limit_until(0, item, at(secs));
        };
        let expired =
            |held: &OpenControls, secs| held.entries().iter().any(|o| o.expired(at(secs)));
        take(&mut held, 10);
        take(&mut held, 20);
        assert!(!expired(&held, 9));
        assert!(expired(&held, 10), "a later take does not extend");
        take(&mut held, 5);
        assert!(expired(&held, 5), "a shorter limit shortens");
        held.settle(
            0,
            item,
            &ControlOutcome::Settled {
                by: SettledBy::NotTaken,
                mask: None,
            },
        );
        assert!(
            !expired(&held, 9),
            "a take not taken gives the deadline back"
        );
        assert!(expired(&held, 10));
        held.settle(
            0,
            item,
            &ControlOutcome::Settled {
                by: SettledBy::Answer,
                mask: None,
            },
        );
        take(&mut held, 30);
        assert!(!expired(&held, 29), "a take after the return counts anew");
    }

    /// The run-stop record holds `RunStop` and `diag_ir::VmError`, which postcard encodes by
    /// variant index, so both orders are part of the journal format (ADR-288): reordering either
    /// would make an existing journal read back another reason.
    #[test]
    fn the_run_stop_record_keeps_its_reason_encoding() {
        let errors = [
            VmError::SchemaMismatch {
                program: 0,
                runtime: 0,
            },
            VmError::StateSchemaMismatch {
                program: 0,
                state: 0,
            },
            VmError::ProgramTooLarge,
            VmError::StepLimit,
            VmError::BadPc(0),
            VmError::BadReturnPc(0),
            VmError::StackUnderflow,
            VmError::StackOverflow,
            VmError::CallDepthExceeded,
            VmError::TypeMismatch,
            VmError::Overflow,
            VmError::DivisionByZero,
            VmError::ShiftOutOfRange(0),
            VmError::BadConstant(0),
            VmError::InvalidUtf8 {
                constant: 0,
                cause: String::new(),
            },
            VmError::UndefinedVariable(0),
            VmError::IndexOutOfRange(0),
            VmError::ByteOutOfRange {
                value: 0,
                cause: String::new(),
            },
            VmError::BytesTooLong(0),
            VmError::FloatNotConvertible,
            VmError::NoDeclarations,
            VmError::UnknownField {
                service: 0,
                field: 0,
            },
            VmError::ShapedField {
                service: 0,
                field: 0,
            },
            VmError::Undecodable {
                service: 0,
                cause: String::new(),
            },
            VmError::UnknownService { service: 0 },
            VmError::WaitOutOfRange {
                millis: 0,
                cause: String::new(),
            },
            VmError::UnknownFlashSession { session: 0 },
            VmError::UnknownFlashSegment {
                session: 0,
                segment: 0,
            },
            VmError::ZeroBlockSize {
                session: 0,
                segment: 0,
            },
            VmError::BlockOutOfRange {
                session: 0,
                segment: 0,
                index: 0,
                cause: None,
            },
            VmError::ArtifactLength {
                expected: 0,
                got: 0,
            },
            VmError::BadHmiForm(0),
            VmError::HmiFormTooLong(0),
            VmError::BadTarget(0),
            VmError::UnsignedOutOfRange {
                cause: String::new(),
            },
        ];
        // The match fails to compile when a variant is added, so the list above stays complete.
        for error in &errors {
            match error {
                VmError::SchemaMismatch { .. }
                | VmError::StateSchemaMismatch { .. }
                | VmError::ProgramTooLarge
                | VmError::StepLimit
                | VmError::BadPc(_)
                | VmError::BadReturnPc(_)
                | VmError::StackUnderflow
                | VmError::StackOverflow
                | VmError::CallDepthExceeded
                | VmError::TypeMismatch
                | VmError::Overflow
                | VmError::DivisionByZero
                | VmError::ShiftOutOfRange(_)
                | VmError::BadConstant(_)
                | VmError::InvalidUtf8 { .. }
                | VmError::UndefinedVariable(_)
                | VmError::IndexOutOfRange(_)
                | VmError::ByteOutOfRange { .. }
                | VmError::BytesTooLong(_)
                | VmError::FloatNotConvertible
                | VmError::NoDeclarations
                | VmError::UnknownField { .. }
                | VmError::ShapedField { .. }
                | VmError::Undecodable { .. }
                | VmError::UnknownService { .. }
                | VmError::WaitOutOfRange { .. }
                | VmError::UnknownFlashSession { .. }
                | VmError::UnknownFlashSegment { .. }
                | VmError::ZeroBlockSize { .. }
                | VmError::BlockOutOfRange { .. }
                | VmError::ArtifactLength { .. }
                | VmError::BadHmiForm(_)
                | VmError::HmiFormTooLong(_)
                | VmError::BadTarget(_)
                | VmError::UnsignedOutOfRange { .. } => {}
            }
        }
        let encoded = |reason: RunStop| {
            postcard::to_allocvec(&Record::RunStopped {
                at: at(0, 0),
                reason,
            })
            .expect("encode")
        };
        // The record's index, the position's two varints, then the reason.
        assert_eq!(encoded(RunStop::StepLimit), [14, 0, 0, 0]);
        assert_eq!(
            encoded(RunStop::ControlRefused { did: 1 }),
            [14, 0, 0, 2, 1]
        );
        assert_eq!(
            encoded(RunStop::ControlTimeLimit { did: 1 }),
            [14, 0, 0, 3, 1]
        );
        for (index, error) in errors.into_iter().enumerate() {
            let bytes = encoded(RunStop::Vm(error.clone()));
            assert_eq!(
                bytes[..5],
                [14, 0, 0, 1, u8::try_from(index).unwrap()],
                "{error:?}"
            );
        }
    }

    /// The abort record holds `diag_ir::IdentityKind`, which postcard encodes by variant index, so
    /// that enum's order is part of the journal format (ADR-286): reordering it would make an
    /// existing journal read back another identity.
    #[test]
    fn the_abort_record_keeps_its_identity_encoding() {
        for (identity, index) in [
            (IdentityKind::Vin, 0),
            (IdentityKind::HardwarePartNumber, 1),
        ] {
            assert_eq!(
                postcard::to_allocvec(&Record::IdentityMismatch { identity }).expect("encode"),
                [13, index],
                "{identity:?}"
            );
        }
    }

    /// An environment whose user state directory is `base` on either platform, so the tests run
    /// in a release build too, where the debug override does not exist.
    fn user_env(base: &Path) -> impl Fn(&str) -> Option<OsString> + use<> {
        let base = base.as_os_str().to_owned();
        move |name: &str| matches!(name, "XDG_STATE_HOME" | "LOCALAPPDATA").then(|| base.clone())
    }

    fn real_link(from: &Path, to: &Path) -> io::Result<()> {
        fs::hard_link(from, to)
    }

    /// The journal directory is the `journal` sub-directory of the state root, created private,
    /// and the probe leaves nothing in it; a second call succeeds.
    #[test]
    fn the_journal_directory_is_private_and_found_again() {
        let temp = TempDir::new();
        let var = user_env(&temp.0);
        let dir = journal_dir_from(OperatingMode::User, &var, &real_link).unwrap();
        assert_eq!(dir, temp.0.join("nekoguruma").join("journal"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        assert_eq!(
            journal_dir_from(OperatingMode::User, &var, &real_link).unwrap(),
            dir
        );
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    }

    /// Each mode has its own journal directory under its own root (here the debug override, the
    /// only way a test reaches the device root).
    #[cfg(debug_assertions)]
    #[test]
    fn each_mode_has_its_journal_directory() {
        for mode in [OperatingMode::User, OperatingMode::Device] {
            let temp = TempDir::new();
            let root = temp.0.join(format!("{mode:?}"));
            let value = root.as_os_str().to_owned();
            let var =
                move |name: &str| (name == crate::state::STATE_DIR_VAR).then(|| value.clone());
            let dir = journal_dir_from(mode, &var, &real_link).unwrap();
            assert_eq!(dir, root.join("journal"));
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        }
    }

    /// Probes running at once in one directory do not disturb each other.
    #[test]
    fn probes_running_at_once_all_succeed() {
        let temp = TempDir::new();
        let base = temp.0.clone();
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let base = base.clone();
                std::thread::spawn(move || {
                    let var = user_env(&base);
                    for _ in 0..200 {
                        journal_dir_from(OperatingMode::User, &var, &real_link).unwrap();
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        let dir = base.join("nekoguruma").join("journal");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    }

    /// Probe files a crashed process with this process's ID left behind are skipped and stay
    /// untouched, and a taken `.linked` name alone is skipped too.
    #[test]
    fn taken_probe_names_are_skipped() {
        let temp = TempDir::new();
        let dir = journal_dir_from(OperatingMode::User, &user_env(&temp.0), &real_link).unwrap();
        let pid = std::process::id();
        fs::write(dir.join(format!(".link-probe-{pid}-0")), b"").unwrap();
        fs::write(dir.join(format!(".link-probe-{pid}-1.linked")), b"").unwrap();
        let count = AtomicU64::new(0);
        probe_hard_links(&dir, &count, &real_link).unwrap();
        assert_eq!(count.load(Ordering::Relaxed), 3);
        let mut left: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                format!(".link-probe-{pid}-0"),
                format!(".link-probe-{pid}-1.linked")
            ]
        );
    }

    /// When every name tried is taken the probe gives up instead of looping.
    #[test]
    fn a_probe_gives_up_after_its_attempts() {
        let temp = TempDir::new();
        let dir = journal_dir_from(OperatingMode::User, &user_env(&temp.0), &real_link).unwrap();
        let taken = |_: &Path, _: &Path| Err(io::Error::from(io::ErrorKind::AlreadyExists));
        let count = AtomicU64::new(0);
        let error = probe_hard_links(&dir, &count, &taken).unwrap_err();
        assert!(error.to_string().contains("taken"), "{error}");
        assert_eq!(count.load(Ordering::Relaxed), u64::from(PROBE_ATTEMPTS));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    }

    /// A directory is probed once while its probe succeeds, and again after one that failed.
    #[test]
    fn a_directory_is_probed_once_per_process() {
        let temp = TempDir::new();
        let dir = journal_dir_from(OperatingMode::User, &user_env(&temp.0), &real_link).unwrap();
        let probed = std::sync::Mutex::new(Vec::new());
        let count = AtomicU64::new(0);
        let links = AtomicU64::new(0);
        let fail = std::sync::atomic::AtomicBool::new(true);
        let link = |from: &Path, to: &Path| {
            links.fetch_add(1, Ordering::Relaxed);
            if fail.load(Ordering::Relaxed) {
                Err(io::Error::from(io::ErrorKind::Unsupported))
            } else {
                fs::hard_link(from, to)
            }
        };
        probe_once(&probed, &dir, &count, &link).unwrap_err();
        fail.store(false, Ordering::Relaxed);
        probe_once(&probed, &dir, &count, &link).unwrap();
        probe_once(&probed, &dir, &count, &link).unwrap();
        assert_eq!(links.load(Ordering::Relaxed), 2);
    }

    /// A file system without hard links is refused with the reason, no path, and the probe's
    /// file is removed.
    #[test]
    fn a_file_system_without_hard_links_is_refused() {
        let temp = TempDir::new();
        let var = user_env(&temp.0);
        let no_links = |_: &Path, _: &Path| Err(io::Error::from(io::ErrorKind::Unsupported));
        let error = journal_dir_from(OperatingMode::User, &var, &no_links).unwrap_err();
        let text = error.to_string();
        assert!(text.contains("hard-link"), "{text}");
        assert!(text.contains("Unsupported"), "{text}");
        assert!(!text.contains(temp.0.to_str().unwrap()), "{text}");
        let dir = temp.0.join("nekoguruma").join("journal");
        assert_eq!(fs::read_dir(dir).unwrap().count(), 0);
    }

    // ---- The job content (ADR-485) ----

    /// The records of the journal file, in order, as written.
    fn records_in(dir: &TempDir) -> Vec<Record> {
        let bytes = fs::read(path(dir)).expect("read");
        let FrameRead::Ok { next, .. } = read_frame(&bytes, PREAMBLE) else {
            panic!("header");
        };
        let mut offset = next;
        let mut records = Vec::new();
        while offset < bytes.len() {
            let FrameRead::Ok { payload, next } = read_frame(&bytes, offset) else {
                panic!("frame at {offset}");
            };
            let entry: Entry = postcard::from_bytes(payload).expect("entry");
            assert_eq!(entry.seq, records.len() as u64);
            records.push(entry.record);
            offset = next;
        }
        records
    }

    fn is_corrupt<T>(result: &Result<T, JournalError>) -> bool {
        matches!(result, Err(JournalError::Corrupt { .. }))
    }

    /// `create` writes the content as the last record of the prefix, whatever of the VIN, the
    /// version and the artifact hash the job has, and its state equals what `open` and `read`
    /// give back (ADR-485 item 2).
    #[test]
    fn the_job_content_is_the_last_record_of_the_creation_prefix() {
        let vin = Vin::new("WDB12345678901234".to_owned());
        let hash = [0xA5u8; 32];
        for mask in 0..8u8 {
            for kind in [JobContent::Document([9; 32]), JobContent::Program([9; 32])] {
                let target_vin = (mask & 1 != 0).then_some(&vin);
                let version = (mask & 2 != 0).then_some(VERSION);
                let artifact = (mask & 4 != 0).then_some(&hash);
                let dir = TempDir::new();
                let journal = Journal::create(&dir.0, &key(), target_vin, version, artifact, &kind)
                    .expect("create");
                let present = u64::from(mask & 1) + u64::from(mask >> 1 & 1) + u64::from(mask >> 2);
                assert_eq!(journal.state().records, present + 1, "{mask}");
                assert_eq!(journal.state().job_content, Some(kind), "{mask}");
                let state = journal.state().clone();
                drop(journal);
                let records = records_in(&dir);
                assert_eq!(records.len() as u64, present + 1, "{mask}");
                assert_eq!(
                    records[usize::try_from(present).unwrap()],
                    Record::JobContent(kind),
                    "{mask}"
                );
                assert_eq!(
                    Journal::read(&dir.0, &key()).expect("read"),
                    state,
                    "{mask}"
                );
                let reopened = Journal::open(&dir.0, &key()).expect("open");
                assert_eq!(reopened.state(), &state, "{mask}");
            }
        }
    }

    /// The two kinds keep their variant index in the encoding, and the record does not change
    /// the format version (ADR-485 item 2).
    #[test]
    fn the_job_content_keeps_its_encoding_and_the_format_version() {
        assert_eq!(FORMAT_VERSION, 2);
        let document = postcard::to_allocvec(&JobContent::Document([3; 32])).expect("encode");
        let program = postcard::to_allocvec(&JobContent::Program([3; 32])).expect("encode");
        assert_eq!((document[0], program[0]), (0, 1));
        assert_eq!((document.len(), program.len()), (33, 33));
        // Not printed: logs name the reason, not the hash.
        let shown = format!("{:?}", JobContent::Document([0xAB; 32]));
        assert!(!shown.contains("171") && !shown.contains("AB"), "{shown}");
    }

    /// A journal without the record, as an older agent wrote it, reads back with no content and
    /// is not corrupt; the journal goes on from there (ADR-485).
    #[test]
    fn a_journal_without_job_content_reads_back_with_none() {
        let vin = Vin::new("WDB12345678901234".to_owned());
        let dir = TempDir::new();
        legacy_journal(
            &dir,
            vec![
                Record::TargetVin(vin.clone()),
                Record::IntendedSoftwareVersion(VERSION.to_vec()),
                Record::ArtifactSha256([1; 32]),
            ],
        );
        let state = Journal::read(&dir.0, &key()).expect("read");
        assert_eq!(state.job_content, None);
        assert_eq!(state.records, 3);
        assert_eq!(state.open_controls(), []);
        assert_eq!(state.facts.target_vin, Some(vin));
        let mut journal = Journal::open(&dir.0, &key()).expect("open");
        assert_eq!(journal.state(), &state);
        journal.commit_step(at(1, 1), None).expect("step");
        assert_eq!(journal.state().job_content, None);
        // An empty file with only the header reads back too.
        let dir = TempDir::new();
        legacy_journal(&dir, Vec::new());
        assert_eq!(
            Journal::read(&dir.0, &key()).expect("read").job_content,
            None
        );
    }

    /// The content is refused after any other record, and twice, on commit (ADR-485 item 2).
    #[test]
    fn the_job_content_is_refused_outside_the_creation_prefix_and_twice() {
        let vin = Vin::new("WDB12345678901234".to_owned());
        let content = Record::JobContent(JobContent::Program([5; 32]));
        let refused = |result: Result<(), JournalError>| {
            assert!(
                matches!(result, Err(JournalError::Invariant(_))),
                "{result:?}"
            );
        };
        let mut j = memory();
        j.commit_step(at(1, 1), None).expect("step");
        refused(j.commit(content.clone()));
        let mut j = memory();
        j.commit_run_start(at(0, 0), b"vm").expect("run start");
        refused(j.commit(content.clone()));
        let mut j = memory();
        j.commit_ecu_hardware_part_number(b"HW-1").expect("record");
        refused(j.commit(content.clone()));
        let mut j = memory();
        j.commit_step(at(1, 1), None).expect("step");
        j.commit_procedure_failed(at(2, 2), "CODE", "detail")
            .expect("failure");
        refused(j.commit(content.clone()));
        // After a VIN with a gap, and as the creating write leaves it: once.
        let mut j = memory();
        j.commit_target_vin(&vin).expect("vin");
        j.commit_step(at(1, 1), None).expect("step");
        refused(j.commit(content.clone()));
        let dir = TempDir::new();
        let mut j = Journal::create(
            &dir.0,
            &key(),
            Some(&vin),
            None,
            None,
            &content_of(&content),
        )
        .expect("create");
        let before = j.state().clone();
        refused(j.commit(content.clone()));
        assert_eq!(j.state(), &before);
        // On its own as the first record, it is fine, once.
        let mut j = memory();
        j.commit(content.clone()).expect("first");
        assert_eq!(j.state().job_content, Some(content_of(&content)));
        refused(j.commit(content));
    }

    fn content_of(record: &Record) -> JobContent {
        match record {
            Record::JobContent(content) => *content,
            other => panic!("{other:?}"),
        }
    }

    /// On read-back the same rule makes the file corrupt: after a step, run start, hardware part
    /// number or terminal record, twice, and in any order against the others (ADR-485 item 2).
    #[test]
    fn a_file_with_the_job_content_out_of_place_is_corrupt() {
        let vin = Vin::new("WDB12345678901234".to_owned());
        let content = || Record::JobContent(JobContent::Document([5; 32]));
        let step = || Record::Step {
            at: at(1, 1),
            vm_state: None,
        };
        let cases: Vec<(&str, Vec<Record>)> = vec![
            ("after a step", vec![step(), content()]),
            (
                "after a run start",
                vec![
                    Record::RunStart {
                        at: at(0, 0),
                        vm_state: Vec::new(),
                    },
                    content(),
                ],
            ),
            (
                "after a hardware part number",
                vec![Record::EcuHardwarePartNumber(b"HW".to_vec()), content()],
            ),
            (
                "after a terminal record",
                vec![
                    step(),
                    Record::ProcedureFailed {
                        at: at(2, 2),
                        code: "C".to_owned(),
                        detail: String::new(),
                    },
                    content(),
                ],
            ),
            ("twice", vec![content(), content()]),
            (
                "before the VIN",
                vec![content(), Record::TargetVin(vin.clone())],
            ),
            (
                "before the version",
                vec![content(), Record::IntendedSoftwareVersion(VERSION.to_vec())],
            ),
            (
                "between the VIN and the version",
                vec![
                    Record::TargetVin(vin.clone()),
                    content(),
                    Record::IntendedSoftwareVersion(VERSION.to_vec()),
                ],
            ),
            (
                "before the artifact hash",
                vec![content(), Record::ArtifactSha256([1; 32])],
            ),
            (
                "between the version and the artifact hash",
                vec![
                    Record::TargetVin(vin.clone()),
                    Record::IntendedSoftwareVersion(VERSION.to_vec()),
                    content(),
                    Record::ArtifactSha256([1; 32]),
                ],
            ),
        ];
        for (name, records) in cases {
            let dir = TempDir::new();
            legacy_journal(&dir, records);
            assert!(is_corrupt(&Journal::read(&dir.0, &key())), "{name}");
            assert!(is_corrupt(&Journal::open(&dir.0, &key())), "{name}");
        }
        // The whole prefix in its order reads back.
        let dir = TempDir::new();
        legacy_journal(
            &dir,
            vec![
                Record::TargetVin(vin),
                Record::IntendedSoftwareVersion(VERSION.to_vec()),
                Record::ArtifactSha256([1; 32]),
                content(),
                step(),
            ],
        );
        let state = Journal::read(&dir.0, &key()).expect("read");
        assert_eq!(state.job_content, Some(JobContent::Document([5; 32])));
        assert_eq!(state.records, 5);
    }

    /// A content frame that is damaged while it is the last frame reads like a torn tail: the
    /// journal reads back without it and the writer's open cuts it off, so every resume finds no
    /// content (ADR-485 item 5). With a record after it, or with a record before it that is
    /// damaged, it is corrupt instead.
    #[test]
    fn a_damaged_job_content_frame_is_a_torn_tail_only_while_it_is_last() {
        let vin = Vin::new("WDB12345678901234".to_owned());
        let hash = [4u8; 32];
        for whole in [false, true] {
            // Last: a torn tail.
            let dir = TempDir::new();
            drop(
                Journal::create(&dir.0, &key(), Some(&vin), None, Some(&hash), &content())
                    .expect("create"),
            );
            let mut bytes = fs::read(path(&dir)).expect("read");
            let mut cut = bytes.clone();
            without_job_content(&mut cut);
            let from = if whole {
                cut.len()
            } else {
                cut.len() + FRAME_HEADER
            };
            bytes[from..].fill(0);
            let state = Journal::read(&dir.0, &key()).expect("whole");
            assert_eq!(state.job_content, Some(content()));
            fs::write(path(&dir), &bytes).expect("damage");
            let state = Journal::read(&dir.0, &key()).expect("a torn tail reads back");
            assert_eq!((state.job_content, state.records), (None, 2), "{whole}");
            assert_eq!(state.facts.artifact_sha256, Some(hash));
            let journal = Journal::open(&dir.0, &key()).expect("open");
            assert_eq!(journal.state().job_content, None);
            drop(journal);
            assert_eq!(
                fs::metadata(path(&dir)).expect("meta").len(),
                cut.len() as u64
            );

            // Followed by a record: damage.
            let dir = TempDir::new();
            let mut journal =
                Journal::create(&dir.0, &key(), Some(&vin), None, Some(&hash), &content())
                    .expect("create");
            journal.commit_step(at(1, 1), None).expect("step");
            drop(journal);
            let mut bytes = fs::read(path(&dir)).expect("read");
            // The frame before the step is the content's.
            let mut offset = PREAMBLE;
            let mut starts = Vec::new();
            while offset < bytes.len() {
                let FrameRead::Ok { next, .. } = read_frame(&bytes, offset) else {
                    panic!("frame");
                };
                starts.push((offset, next));
                offset = next;
            }
            let (content_at, content_end) = starts[starts.len() - 2];
            let from = if whole {
                content_at
            } else {
                content_at + FRAME_HEADER
            };
            bytes[from..content_end].fill(0);
            fs::write(path(&dir), &bytes).expect("damage");
            assert!(is_corrupt(&Journal::read(&dir.0, &key())), "{whole}");
            assert!(is_corrupt(&Journal::open(&dir.0, &key())), "{whole}");

            // A damaged record before the content, with the content after it: damage.
            let dir = TempDir::new();
            drop(
                Journal::create(&dir.0, &key(), Some(&vin), None, Some(&hash), &content())
                    .expect("create"),
            );
            let mut bytes = fs::read(path(&dir)).expect("read");
            let FrameRead::Ok { next: vin_at, .. } = read_frame(&bytes, PREAMBLE) else {
                panic!("header");
            };
            let FrameRead::Ok { next: vin_end, .. } = read_frame(&bytes, vin_at) else {
                panic!("vin frame");
            };
            let from = if whole { vin_at } else { vin_at + FRAME_HEADER };
            bytes[from..vin_end].fill(0);
            assert!(is_corrupt(&load(&bytes, &key())), "{whole}");
        }
    }

    /// A content record whose inner kind is unknown, or whose payload is short, does not decode:
    /// the journal is corrupt, not read as a journal without content (ADR-485).
    #[test]
    fn a_job_content_record_that_does_not_decode_is_corrupt() {
        let entry = Entry {
            seq: 0,
            at_unix_ms: 0,
            record: Record::JobContent(JobContent::Document([6; 32])),
        };
        let encoded = encode(&entry).expect("encode");
        let kind_at = encoded.len() - 33;
        assert_eq!(encoded[kind_at], 0);
        let mut unknown_kind = encoded.clone();
        unknown_kind[kind_at] = 2;
        let short = encoded[..encoded.len() - 1].to_vec();
        for (name, payload) in [("unknown kind", unknown_kind), ("short hash", short)] {
            let dir = TempDir::new();
            legacy_journal(&dir, Vec::new());
            let mut frame = Vec::new();
            push_frame(&mut frame, &payload).expect("frame");
            // Another whole frame after it, so the damage is not read as a torn tail.
            let after = Entry {
                seq: 1,
                at_unix_ms: 0,
                record: Record::Block { block: 0 },
            };
            push_frame(&mut frame, &encode(&after).expect("encode")).expect("frame");
            let mut file = OpenOptions::new()
                .append(true)
                .open(path(&dir))
                .expect("open");
            file.write_all(&frame).expect("append");
            drop(file);
            assert!(is_corrupt(&Journal::read(&dir.0, &key())), "{name}");
        }
    }

    /// The returnControlToECU request of `did`, without its mask.
    fn return_control(did: u16) -> Vec<u8> {
        let [high, low] = did.to_be_bytes();
        vec![0x2F, high, low, 0x00]
    }

    fn io(did: u16) -> ControlItem {
        ControlItem::IoControl { did }
    }

    const ROUTINE: ControlItem = ControlItem::Routine { rid: 0x0210 };

    /// A take of `mask`'s bits of `did`; an empty `mask` for a returnControl with none.
    fn io_start(target: u8, did: u16, mask: &[u8]) -> ControlStart {
        ControlStart {
            target,
            item: io(did),
            request: return_control(did),
            mask: (!mask.is_empty()).then(|| mask.to_vec()),
        }
    }

    fn routine_start(target: u8) -> ControlStart {
        ControlStart {
            target,
            item: ROUTINE,
            request: vec![0x31, 0x02, 0x02, 0x10],
            mask: None,
        }
    }

    fn settled(mask: Option<&[u8]>) -> ControlOutcome {
        ControlOutcome::Settled {
            by: SettledBy::Answer,
            mask: mask.map(<[u8]>::to_vec),
        }
    }

    fn not_taken(mask: Option<&[u8]>) -> ControlOutcome {
        ControlOutcome::Settled {
            by: SettledBy::NotTaken,
            mask: mask.map(<[u8]>::to_vec),
        }
    }

    /// Each open item as its target, item and the request that would give back what is held.
    fn open_of(state: &JournalState) -> Vec<(u8, ControlItem, Vec<u8>)> {
        state
            .open_controls()
            .iter()
            .map(|open| (open.target, open.item, open.cleanup_request()))
            .collect()
    }

    #[test]
    fn open_controls_are_folded_in_the_order_they_were_first_started() {
        let mut j = memory();
        j.commit_control_started(io_start(0, 0x1100, &[0x80]))
            .expect("take");
        j.commit_control_started(routine_start(0)).expect("start");
        // The same DID on another target is another item.
        j.commit_control_started(io_start(1, 0x1100, &[0x01]))
            .expect("take");
        // A second take of an open item adds its bits and leaves it where it was.
        j.commit_control_started(io_start(0, 0x1100, &[0x01]))
            .expect("take");
        assert_eq!(
            open_of(j.state()),
            [
                (0, io(0x1100), vec![0x2F, 0x11, 0x00, 0x00, 0x81]),
                (0, ROUTINE, vec![0x31, 0x02, 0x02, 0x10]),
                (1, io(0x1100), vec![0x2F, 0x11, 0x00, 0x00, 0x01]),
            ]
        );
        j.commit_control_settled(0, ROUTINE, settled(None))
            .expect("stopped");
        assert_eq!(
            open_of(j.state())
                .iter()
                .map(|(target, item, _)| (*target, *item))
                .collect::<Vec<_>>(),
            [(0, io(0x1100)), (1, io(0x1100))]
        );
        // Settled and started again, an item is the newest.
        j.commit_control_settled(0, io(0x1100), settled(None))
            .expect("returned");
        j.commit_control_started(io_start(0, 0x1100, &[0x40]))
            .expect("take");
        assert_eq!(
            open_of(j.state()),
            [
                (1, io(0x1100), vec![0x2F, 0x11, 0x00, 0x00, 0x01]),
                (0, io(0x1100), vec![0x2F, 0x11, 0x00, 0x00, 0x40]),
            ]
        );
    }

    #[test]
    fn a_settle_with_a_mask_leaves_the_other_bits_held() {
        let mut j = memory();
        j.commit_control_started(io_start(0, 0x1100, &[0xC0, 0x01]))
            .expect("take");
        // Bits that are not held change nothing.
        j.commit_control_settled(0, io(0x1100), settled(Some(&[0x40, 0x02])))
            .expect("part");
        assert_eq!(
            open_of(j.state()),
            [(0, io(0x1100), vec![0x2F, 0x11, 0x00, 0x00, 0x80, 0x01])]
        );
        j.commit_control_settled(0, io(0x1100), settled(Some(&[0x80, 0x01])))
            .expect("rest");
        assert_eq!(j.state().open_controls(), []);
    }

    #[test]
    fn a_control_not_returned_stays_open_until_it_is_started_or_settled_again() {
        let mut j = memory();
        j.commit_control_started(io_start(0, 0x1100, &[]))
            .expect("take");
        j.commit_control_settled(
            0,
            io(0x1100),
            ControlOutcome::NotReturned(NotReturned::Nrc(0x33)),
        )
        .expect("refused");
        let open = &j.state().open_controls()[0];
        assert_eq!(open.not_returned, Some(NotReturned::Nrc(0x33)));
        assert_eq!(open.cleanup_request(), return_control(0x1100));
        j.commit_control_started(io_start(0, 0x1100, &[]))
            .expect("take again");
        assert_eq!(j.state().open_controls()[0].not_returned, None);
        j.commit_control_settled(0, io(0x1100), settled(None))
            .expect("returned");
        assert_eq!(j.state().open_controls(), []);
    }

    #[test]
    fn a_control_record_that_does_not_fit_the_open_controls_is_refused() {
        let mut j = memory();
        j.commit_control_started(io_start(0, 0x1100, &[0x80]))
            .expect("take");
        j.commit_control_started(routine_start(0)).expect("start");
        let before = j.state().clone();
        let mut no_request = io_start(0, 0x1200, &[]);
        no_request.request.clear();
        let mut empty_mask = io_start(0, 0x1200, &[]);
        empty_mask.mask = Some(Vec::new());
        let zero_mask = io_start(0, 0x1200, &[0x00, 0x00]);
        let beyond = io_start(8, 0x1200, &[]);
        let mut masked_routine = routine_start(1);
        masked_routine.mask = Some(vec![1]);
        for start in [
            no_request,
            empty_mask,
            zero_mask,
            beyond,
            masked_routine,
            io_start(0, 0x1100, &[0x80, 0x00]),
            io_start(0, 0x1100, &[]),
        ] {
            let shown = format!("{start:?}");
            assert!(
                matches!(
                    j.commit_control_started(start),
                    Err(JournalError::Invariant(_))
                ),
                "{shown}"
            );
        }
        for (target, item, outcome) in [
            (0, io(0x1200), settled(None)),
            (1, io(0x1100), settled(None)),
            (0, io(0x1100), settled(Some(&[0x80, 0x00]))),
            (0, ROUTINE, settled(Some(&[0x80]))),
            (0, io(0x1100), not_taken(Some(&[0x80]))),
        ] {
            assert!(
                matches!(
                    j.commit_control_settled(target, item, outcome),
                    Err(JournalError::Invariant(_))
                ),
                "{target} {item:?}"
            );
        }
        assert_eq!(j.state(), &before);
        // A file that holds such a record is corrupt.
        let dir = TempDir::new();
        legacy_journal(
            &dir,
            vec![Record::ControlSettled {
                target: 0,
                item: io(1),
                outcome: settled(None),
            }],
        );
        assert!(is_corrupt(&Journal::read(&dir.0, &key())));
        assert!(is_corrupt(&Journal::open(&dir.0, &key())));
    }

    #[test]
    fn a_request_that_does_not_give_its_item_back_is_refused() {
        let request = |item, request: &[u8]| ControlStart {
            target: 0,
            item,
            request: request.to_vec(),
            mask: None,
        };
        let did = io(0x1100);
        let refused: [(ControlItem, &[u8]); 9] = [
            (did, &[0x11, 0x01]),
            (did, &[0x22, 0x11, 0x00, 0x00]),
            // A take, another DID, and bytes after the control parameter.
            (did, &[0x2F, 0x11, 0x00, 0x03]),
            (did, &[0x2F, 0x11, 0x01, 0x00]),
            (did, &[0x2F, 0x11, 0x00, 0x00, 0x80]),
            (ROUTINE, &[0x2F, 0x02, 0x10, 0x00]),
            // startRoutine, another routine, and a short request.
            (ROUTINE, &[0x31, 0x01, 0x02, 0x10]),
            (ROUTINE, &[0x31, 0x02, 0x02, 0x11]),
            (ROUTINE, &[0x31, 0x02, 0x02]),
        ];
        for (item, bytes) in refused {
            assert!(
                matches!(
                    memory().commit_control_started(request(item, bytes)),
                    Err(JournalError::Invariant(_))
                ),
                "{item:?} {bytes:02X?}"
            );
        }
        // The suppressPosRspMsgIndicationBit and constants after the routine identifier.
        memory()
            .commit_control_started(request(ROUTINE, &[0x31, 0x82, 0x02, 0x10, 0x05]))
            .expect("a stop request");
        // Read back from a file, the same request makes it corrupt, as does a target beyond
        // the targets a program may list.
        for start in [request(did, &[0x11, 0x01]), io_start(8, 0x1100, &[])] {
            let dir = TempDir::new();
            legacy_journal(&dir, vec![Record::ControlStarted(start)]);
            assert!(is_corrupt(&Journal::read(&dir.0, &key())));
        }
    }

    /// A start that was not taken undoes itself only: what an earlier start holds stays.
    #[test]
    fn a_later_start_that_was_not_taken_leaves_what_was_held() {
        let cases = [
            (ROUTINE, routine_start(0), routine_start(0)),
            (
                io(0x1100),
                io_start(0, 0x1100, &[]),
                io_start(0, 0x1100, &[]),
            ),
            (
                io(0x1100),
                io_start(0, 0x1100, &[0x80]),
                io_start(0, 0x1100, &[0x80]),
            ),
            (
                io(0x1100),
                io_start(0, 0x1100, &[0xC0]),
                io_start(0, 0x1100, &[0x41]),
            ),
        ];
        for (item, first, again) in cases {
            let mut j = memory();
            j.commit_control_started(first).expect("start");
            let held = open_of(j.state());
            j.commit_control_started(again.clone())
                .expect("start again");
            j.commit_control_settled(0, item, not_taken(None))
                .expect("refused");
            assert_eq!(open_of(j.state()), held, "{again:?}");
            // There is no other start to undo.
            assert!(matches!(
                j.commit_control_settled(0, item, not_taken(None)),
                Err(JournalError::Invariant(_))
            ));
            assert_eq!(open_of(j.state()), held);
        }
    }

    #[test]
    fn a_start_that_was_not_taken_restores_why_the_item_was_not_returned() {
        let mut j = memory();
        j.commit_control_started(io_start(0, 0x1100, &[0x80]))
            .expect("take");
        let why = ControlOutcome::NotReturned(NotReturned::Nrc(0x22));
        j.commit_control_settled(0, io(0x1100), why)
            .expect("refused");
        j.commit_control_started(io_start(0, 0x1100, &[0x01]))
            .expect("take again");
        j.commit_control_settled(0, io(0x1100), not_taken(None))
            .expect("not taken");
        assert_eq!(
            j.state().open_controls()[0].not_returned,
            Some(NotReturned::Nrc(0x22))
        );
        // A first start that was not taken leaves nothing.
        j.commit_control_started(routine_start(0)).expect("start");
        j.commit_control_settled(0, ROUTINE, not_taken(None))
            .expect("not taken");
        assert_eq!(
            open_of(j.state()),
            [(0, io(0x1100), vec![0x2F, 0x11, 0x00, 0x00, 0x80])]
        );
    }

    /// The control records hold these types, which postcard encodes by variant index and field
    /// order: both are part of the journal format.
    #[test]
    fn the_control_records_keep_their_encoding() {
        fn bytes(value: &impl Serialize) -> Vec<u8> {
            postcard::to_allocvec(value).expect("encode")
        }
        assert_eq!(bytes(&io(0x1100)), [0, 0x80, 0x22]);
        assert_eq!(bytes(&ROUTINE), [1, 0x90, 0x04]);
        for (by, expected) in [
            (SettledBy::Answer, &[0][..]),
            (SettledBy::ListedNrc(0x24), &[1, 0x24]),
            (SettledBy::SessionEnded, &[2]),
            (SettledBy::NotTaken, &[3]),
        ] {
            assert_eq!(bytes(&by), expected, "{by:?}");
        }
        for (why, expected) in [
            (NotReturned::Nrc(0x33), &[0, 0x33][..]),
            (NotReturned::NoAnswer, &[1]),
            (NotReturned::NotSent, &[2]),
        ] {
            assert_eq!(bytes(&why), expected, "{why:?}");
        }
        assert_eq!(bytes(&settled(Some(&[0x80]))), [0, 0, 1, 1, 0x80]);
        assert_eq!(bytes(&settled(None)), [0, 0, 0]);
        let not_returned = ControlOutcome::NotReturned(NotReturned::NoAnswer);
        assert_eq!(bytes(&not_returned), [1, 1]);
        assert_eq!(
            bytes(&Record::ControlStarted(io_start(1, 0x1100, &[0x80]))),
            [20, 1, 0, 0x80, 0x22, 4, 0x2F, 0x11, 0x00, 0x00, 1, 1, 0x80]
        );
        let settle = Record::ControlSettled {
            target: 1,
            item: ROUTINE,
            outcome: settled(None),
        };
        assert_eq!(bytes(&settle), [21, 1, 1, 0x90, 0x04, 0, 0, 0]);
    }

    /// The control records, and only they, follow each terminal record (ADR-605 item 3), and
    /// read back with the verdict unchanged.
    #[test]
    fn controls_are_journaled_after_a_terminal_record() {
        type End = fn(&mut Journal) -> Result<(), JournalError>;
        let ends: [End; 3] = [
            |j| j.commit_procedure_failed(at(2, 2), "CODE", "detail"),
            |j| j.commit_identity_mismatch(IdentityKind::Vin),
            |j| j.commit_run_stopped(at(2, 2), RunStop::StepLimit),
        ];
        for end in ends {
            let dir = TempDir::new();
            let mut j =
                Journal::create(&dir.0, &key(), None, None, None, &content()).expect("create");
            j.commit_control_started(io_start(0, 0x1100, &[0x80]))
                .expect("take");
            end(&mut j).expect("end");
            let verdict = j.summary();
            j.commit_control_started(routine_start(0)).expect("start");
            j.commit_control_settled(0, io(0x1100), settled(None))
                .expect("settle");
            assert!(matches!(
                j.commit_step(at(3, 3), None),
                Err(JournalError::Invariant(_))
            ));
            assert!(matches!(
                j.commit_request(at(3, 3)),
                Err(JournalError::Invariant(_))
            ));
            assert_eq!(j.summary(), verdict);
            let state = j.state().clone();
            drop(j);
            assert_eq!(Journal::read(&dir.0, &key()).expect("read"), state);
            assert_eq!(
                open_of(&state),
                [(0, ROUTINE, vec![0x31, 0x02, 0x02, 0x10])]
            );
        }
    }

    /// A crash after a start and before its outcome is durable, at every cut of the outcome's
    /// frame, leaves the item open, and the writer goes on to settle it.
    #[test]
    fn a_crash_before_the_outcome_is_durable_leaves_the_control_open() {
        let dir = TempDir::new();
        let mut j = Journal::create(&dir.0, &key(), None, None, None, &content()).expect("create");
        j.commit_control_started(io_start(0, 0x1100, &[0x80]))
            .expect("take");
        let started = fs::read(path(&dir)).expect("read").len();
        let held = j.state().clone();
        j.commit_control_settled(0, io(0x1100), settled(None))
            .expect("returned");
        drop(j);
        let bytes = fs::read(path(&dir)).expect("read");
        for cut in started..bytes.len() {
            fs::write(path(&dir), &bytes[..cut]).expect("cut");
            let mut j = Journal::open(&dir.0, &key()).expect("open");
            assert_eq!(j.state(), &held, "cut at {cut}");
            j.commit_control_settled(0, io(0x1100), settled(None))
                .expect("settle");
            assert_eq!(j.state().open_controls(), []);
        }
    }

    /// Passes through non-interruptible instructions fold into the set of open keys and read
    /// back; on their own they are no progress (ADR-607).
    #[test]
    fn section_passes_fold_into_the_open_keys_and_read_back() {
        let dir = TempDir::new();
        let mut j = Journal::create(&dir.0, &key(), None, None, None, &content()).expect("create");
        assert_eq!(j.state().open_sections(), None, "no section record yet");
        j.commit_section_entered(3).expect("entered");
        assert!(!j.state().holds_progress(), "a pass alone is not progress");
        j.commit_section_entered(9).expect("entered");
        j.commit_section_entered(3).expect("entered again");
        j.commit_section_left(3).expect("left");
        let open = |state: &JournalState| {
            state
                .open_sections()
                .map(|open| open.iter().copied().collect::<Vec<_>>())
        };
        assert_eq!(open(j.state()), Some(vec![9]));
        for key in [3, 4] {
            assert!(
                matches!(j.commit_section_left(key), Err(JournalError::Invariant(_))),
                "{key} is not open"
            );
        }
        j.commit_section_left(9).expect("left");
        assert_eq!(open(j.state()), Some(Vec::new()), "records, none open");
        let state = j.state().clone();
        drop(j);
        assert_eq!(Journal::read(&dir.0, &key()).expect("read"), state);
    }

    /// No section record follows a verdict, a completed run's included (ADR-607).
    #[test]
    fn a_section_record_does_not_follow_a_verdict() {
        type End = fn(&mut Journal) -> Result<(), JournalError>;
        let ends: [End; 4] = [
            |j| j.commit_procedure_failed(at(2, 2), "CODE", "detail"),
            |j| j.commit_identity_mismatch(IdentityKind::Vin),
            |j| j.commit_run_stopped(at(2, 2), RunStop::StepLimit),
            |j| j.commit_run_completed(b"vm"),
        ];
        for end in ends {
            let dir = TempDir::new();
            let mut j =
                Journal::create(&dir.0, &key(), None, None, None, &content()).expect("create");
            j.commit_section_entered(1).expect("entered");
            end(&mut j).expect("end");
            for refused in [j.commit_section_entered(2), j.commit_section_left(1)] {
                assert!(
                    matches!(refused, Err(JournalError::Invariant(_))),
                    "{refused:?}"
                );
            }
        }
    }

    /// Every part of the control records survives the encoding.
    #[test]
    fn control_records_read_back_as_they_were_committed() {
        let dir = TempDir::new();
        let mut j = Journal::create(&dir.0, &key(), None, None, None, &content()).expect("create");
        let mut records = vec![
            Record::ControlStarted(io_start(7, 0xF00D, &[0xA5, 0x5A])),
            Record::ControlStarted(routine_start(7)),
        ];
        for outcome in [
            ControlOutcome::NotReturned(NotReturned::Nrc(0x22)),
            ControlOutcome::NotReturned(NotReturned::NoAnswer),
            ControlOutcome::NotReturned(NotReturned::NotSent),
        ] {
            records.push(Record::ControlSettled {
                target: 7,
                item: ROUTINE,
                outcome,
            });
        }
        for by in [
            SettledBy::Answer,
            SettledBy::ListedNrc(0x24),
            SettledBy::SessionEnded,
        ] {
            records.push(Record::ControlSettled {
                target: 7,
                item: io(0xF00D),
                outcome: ControlOutcome::Settled {
                    by,
                    mask: Some(vec![0x01, 0x00]),
                },
            });
        }
        records.push(Record::ControlStarted(io_start(7, 0xF00D, &[0x01, 0x00])));
        records.push(Record::ControlSettled {
            target: 7,
            item: io(0xF00D),
            outcome: not_taken(None),
        });
        for record in records.clone() {
            j.commit(record).expect("commit");
        }
        drop(j);
        // After the job content `create` wrote.
        assert_eq!(records_in(&dir)[1..], records);
    }
}
