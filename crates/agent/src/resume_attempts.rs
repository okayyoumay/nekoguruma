//! The resume attempts of the jobs the agent holds (design 6.7, ADR-513 item 14): how often a job
//! was started again without any progress, so that a job that cannot get anywhere ends instead of
//! being started for ever.
//!
//! One file per agent ID, `<state>/registration/<agent-id>.resume-attempts.v1`, beside the
//! received-jobs ledger. Each record names a job and generation and the baseline the attempt
//! started from: `None` when the job had no journal, otherwise the journal's resume total. The
//! intake writes and syncs a record before it starts a held job, so a job that crashes the agent
//! is counted. [`ResumeAttempts::count`] is the number of trailing records of the job that share
//! the baseline it is given: progress (a journal where there was none, or one more resume) is a
//! different baseline, so it starts the count again. A further record takes one attempt back
//! ([`ResumeAttempts::withdraw`], for a dequeue that put the job back to wait for its on-site
//! approval, ADR-564): it is the same fields followed by one marker byte. Records are only ever
//! appended.
//!
//! The file's layout, its open, its torn tail and its poisoning after a failed write are
//! [`crate::frame_file`]'s, as the received-jobs ledger's are. A file that does not read back is
//! [`AttemptError::Corrupt`] and is never repaired.

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use worker_host::service::OperatingMode;

use crate::frame_file::{FileError, FrameFile, Layout};
use crate::journal::FRAME_HEADER;
use crate::outbox::Probe;
use crate::registration::record;
use crate::state::{StateDirError, private_subdir};

/// The format this build writes and reads.
pub const FORMAT_VERSION: u32 = 1;

const MAGIC: [u8; 8] = *b"NGRRATT\0";
/// The file's name ends with this; the agent ID comes first.
const FILE_SUFFIX: &str = ".resume-attempts.v1";
/// The lock file: held while the store is open, and never deleted.
const LOCK_FILE: &str = "resume-attempts.lock";
/// The byte after the fields of a record that takes an attempt back.
const WITHDRAWN: u8 = 1;
/// The longest a frame that a crash left unfinished can be: a record is a number, a job ID, a
/// generation and a baseline.
const MAX_TORN: usize = FRAME_HEADER + 128;

const LAYOUT: Layout = Layout {
    magic: MAGIC,
    version: FORMAT_VERSION,
    suffix: FILE_SUFFIX,
    lock_file: LOCK_FILE,
    max_torn: MAX_TORN,
    what: "resume-attempts file",
};

/// Why the file cannot be opened or written. The texts name no path and no job.
#[derive(Debug, thiserror::Error)]
pub enum AttemptError {
    #[error("the resume-attempts file cannot be read or written: {0:?}")]
    Io(io::ErrorKind),
    #[error("the state directory: {0}")]
    State(#[from] StateDirError),
    /// The file is not what the writer makes (never repaired).
    #[error("the resume-attempts file is corrupt: {0}")]
    Corrupt(&'static str, #[source] Option<postcard::Error>),
    /// Another store of this directory is open, in this process or another.
    #[error("the resume-attempts file is open for writing elsewhere")]
    InUse,
    #[error("the agent ID cannot name the resume-attempts file")]
    BadAgentId,
    /// A write failed (in this call or an earlier one); open the file again.
    #[error("a write to the resume-attempts file failed")]
    Poisoned,
    /// The job ID is not a canonical UUID: nothing is written.
    #[error("the record is not one the resume-attempts file holds")]
    Refused,
    /// The record could not be encoded or framed.
    #[error("the record is not one the resume-attempts file holds")]
    Unencodable(#[source] crate::journal::JournalError),
}

impl From<FileError> for AttemptError {
    fn from(error: FileError) -> Self {
        match error {
            FileError::Io(kind) => AttemptError::Io(kind),
            FileError::Corrupt(reason, source) => AttemptError::Corrupt(reason, source),
            FileError::InUse => AttemptError::InUse,
            FileError::Poisoned => AttemptError::Poisoned,
            FileError::Unencodable(source) => AttemptError::Unencodable(source),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Entry {
    seq: u64,
    job_id: String,
    generation: u64,
    baseline: Option<u64>,
}

/// The newest baseline of a job and how many records in a row, ending at the newest, have it.
#[derive(Clone, Copy)]
struct Streak {
    baseline: Option<u64>,
    length: u32,
}

type Streaks = HashMap<(String, u64), Streak>;

fn withdraw_record(streaks: &mut Streaks, entry: &Entry) {
    if let Some(streak) = streaks.get_mut(&(entry.job_id.clone(), entry.generation))
        && streak.baseline == entry.baseline
    {
        streak.length = streak.length.saturating_sub(1);
    }
}

fn count_record(streaks: &mut Streaks, entry: &Entry) {
    let streak = streaks
        .entry((entry.job_id.clone(), entry.generation))
        .or_insert(Streak {
            baseline: entry.baseline,
            length: 0,
        });
    if streak.baseline == entry.baseline {
        streak.length = streak.length.saturating_add(1);
    } else {
        *streak = Streak {
            baseline: entry.baseline,
            length: 1,
        };
    }
}

/// The open file, the only writer of its agent ID's file. Cloning is cheap.
#[derive(Clone)]
pub struct ResumeAttempts {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for ResumeAttempts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResumeAttempts").finish_non_exhaustive()
    }
}

struct Inner {
    /// Changed only after a record is synced, or by a reopen that read the file again.
    streaks: Mutex<Streaks>,
    file: Mutex<FrameFile>,
}

impl ResumeAttempts {
    /// Opens the file of `agent_id` in the agent's registration directory for `mode`.
    pub fn open(mode: OperatingMode, agent_id: &str) -> Result<ResumeAttempts, AttemptError> {
        Self::open_in(&private_subdir(mode, record::DIR_NAME)?, agent_id)
    }

    /// Opens the file of `agent_id` in `dir`: takes the lock, then reads the file. An absent file
    /// is an empty one and is not created.
    pub fn open_in(dir: &Path, agent_id: &str) -> Result<ResumeAttempts, AttemptError> {
        Self::open_with(dir, agent_id, Box::new(|_| Ok(())))
    }

    /// [`ResumeAttempts::open_in`] with a hook on the write path, for tests.
    #[doc(hidden)]
    pub fn open_with(
        dir: &Path,
        agent_id: &str,
        probe: Probe,
    ) -> Result<ResumeAttempts, AttemptError> {
        if !shared_proto::is_canonical_uuid(agent_id) {
            return Err(AttemptError::BadAgentId);
        }
        let mut file = FrameFile::new(dir, agent_id, LAYOUT, probe);
        let mut streaks = Streaks::new();
        file.open_state(
            &mut |seq, payload| read(&mut streaks, seq, payload),
            &seq_of,
        )?;
        Ok(ResumeAttempts {
            inner: Arc::new(Inner {
                streaks: Mutex::new(streaks),
                file: Mutex::new(file),
            }),
        })
    }

    /// How many attempts in a row the job has behind it from `baseline`: the trailing records of
    /// the job that carry it. From memory.
    pub fn count(&self, job_id: &str, generation: u64, baseline: Option<u64>) -> u32 {
        self.streaks()
            .get(&(job_id.to_owned(), generation))
            .filter(|streak| streak.baseline == baseline)
            .map_or(0, |streak| streak.length)
    }

    /// The baseline of the newest record of the job, `None` when it has none or its newest
    /// attempt began with no journal. From memory.
    pub fn last_baseline(&self, job_id: &str, generation: u64) -> Option<u64> {
        self.streaks()
            .get(&(job_id.to_owned(), generation))
            .and_then(|streak| streak.baseline)
    }

    fn streaks(&self) -> std::sync::MutexGuard<'_, Streaks> {
        self.inner.streaks.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Makes an attempt of `job_id` under `generation` from `baseline` durable, and only then
    /// counts it. The first record creates the file. Blocking (file syncs). An error leaves the
    /// count as it was and poisons the file (a refusal writes nothing and does not).
    pub fn record(
        &self,
        job_id: &str,
        generation: u64,
        baseline: Option<u64>,
    ) -> Result<(), AttemptError> {
        self.write(job_id, generation, baseline, false)
    }

    /// Takes back one attempt of `job_id` under `generation` from `baseline`: the newest streak
    /// is one shorter when it has that baseline, and as it was otherwise. Durable and blocking,
    /// with the errors of [`ResumeAttempts::record`].
    pub fn withdraw(
        &self,
        job_id: &str,
        generation: u64,
        baseline: Option<u64>,
    ) -> Result<(), AttemptError> {
        self.write(job_id, generation, baseline, true)
    }

    fn write(
        &self,
        job_id: &str,
        generation: u64,
        baseline: Option<u64>,
        withdrawn: bool,
    ) -> Result<(), AttemptError> {
        let mut file = self.inner.file.lock().unwrap_or_else(|e| e.into_inner());
        if file.is_poisoned() {
            return Err(AttemptError::Poisoned);
        }
        if !shared_proto::is_canonical_uuid(job_id) {
            return Err(AttemptError::Refused);
        }
        let entry = Entry {
            seq: file.next(),
            job_id: job_id.to_owned(),
            generation,
            baseline,
        };
        let mut payload = FrameFile::encode(&entry)?;
        if withdrawn {
            payload.push(WITHDRAWN);
            file.append(&payload)?;
            withdraw_record(&mut self.streaks(), &entry);
        } else {
            file.append(&payload)?;
            count_record(&mut self.streaks(), &entry);
        }
        Ok(())
    }

    /// Opens the file again when it is poisoned, as [`crate::received_jobs::ReceivedJobs::reopen_if_poisoned`]
    /// does: `Ok(true)` when it did, `Ok(false)` when it was not poisoned. Blocking.
    pub fn reopen_if_poisoned(&self) -> Result<bool, AttemptError> {
        let mut file = self.inner.file.lock().unwrap_or_else(|e| e.into_inner());
        if !file.is_poisoned() {
            return Ok(false);
        }
        let mut streaks = Streaks::new();
        file.reopen_if_poisoned(
            &mut |seq, payload| read(&mut streaks, seq, payload),
            &seq_of,
        )?;
        *self.streaks() = streaks;
        Ok(true)
    }
}

/// A record frame's number, `None` when the payload is not a record.
fn seq_of(payload: &[u8]) -> Option<u64> {
    postcard::from_bytes::<Entry>(payload).ok().map(|e| e.seq)
}

fn read(streaks: &mut Streaks, seq: u64, payload: &[u8]) -> Result<(), FileError> {
    let (entry, mark): (Entry, &[u8]) = postcard::take_from_bytes(payload)
        .map_err(|e| FileError::Corrupt("a record does not decode", Some(e)))?;
    if entry.seq != seq {
        return Err(FileError::Corrupt(
            "record numbers are not contiguous",
            None,
        ));
    }
    if !shared_proto::is_canonical_uuid(&entry.job_id) {
        return Err(FileError::Corrupt("a job ID is not a canonical UUID", None));
    }
    match mark {
        [] => count_record(streaks, &entry),
        [WITHDRAWN] => withdraw_record(streaks, &entry),
        _ => return Err(FileError::Corrupt("a record has bytes after it", None)),
    }
    Ok(())
}

#[cfg(test)]
mod tests;
