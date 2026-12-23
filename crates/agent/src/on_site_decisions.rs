//! The approvals and refusals taken at the vehicle (design 6.3, ADR-564): what was decided of each
//! job and generation, and whether its report is in the outbox.
//!
//! One file per agent ID, `<state>/registration/<agent-id>.on-site-decisions.v1`, beside the
//! received-jobs ledger. A decision is written and synced as a `Decided` record before its event
//! is appended to the outbox, and a `Reported` record follows the append, so a decision with no
//! `Reported` record is one whose report is owed. The first decision of a job and generation
//! stands: the store refuses a second.
//!
//! The file's layout, its open, its torn tail and its poisoning after a failed write are
//! [`crate::frame_file`]'s, as the received-jobs ledger's are. A file that does not read back is
//! [`DecisionFileError::Corrupt`] and is never repaired.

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

const MAGIC: [u8; 8] = *b"NGRODEC\0";
/// The file's name ends with this; the agent ID comes first.
const FILE_SUFFIX: &str = ".on-site-decisions.v1";
/// The lock file: held while the store is open, and never deleted.
const LOCK_FILE: &str = "on-site-decisions.lock";
/// The longest a frame that a crash left unfinished can be: the longest record is a decision, with
/// an operator ID of [`shared_proto::MAX_STRING_LEN`] bytes.
const MAX_TORN: usize = FRAME_HEADER + shared_proto::MAX_STRING_LEN + 128;

const LAYOUT: Layout = Layout {
    magic: MAGIC,
    version: FORMAT_VERSION,
    suffix: FILE_SUFFIX,
    lock_file: LOCK_FILE,
    max_torn: MAX_TORN,
    what: "on-site decisions file",
};

/// Why the file cannot be opened or written. The texts name no path, job or operator.
#[derive(Debug, thiserror::Error)]
pub enum DecisionFileError {
    #[error("the on-site decisions file cannot be read or written: {0:?}")]
    Io(io::ErrorKind),
    #[error("the state directory: {0}")]
    State(#[from] StateDirError),
    /// The file is not what the writer makes (never repaired).
    #[error("the on-site decisions file is corrupt: {0}")]
    Corrupt(&'static str, #[source] Option<postcard::Error>),
    /// Another store of this directory is open, in this process or another.
    #[error("the on-site decisions file is open for writing elsewhere")]
    InUse,
    #[error("the agent ID cannot name the on-site decisions file")]
    BadAgentId,
    /// A write failed (in this call or an earlier one); open the file again.
    #[error("a write to the on-site decisions file failed")]
    Poisoned,
    /// The record is not one the file takes: a job ID that is not a canonical UUID, an operator ID
    /// out of bounds, a second decision of a job and generation, or a report of none. Nothing is
    /// written.
    #[error("the record is not one the on-site decisions file holds: {0}")]
    Refused(&'static str),
    /// The record could not be encoded or framed.
    #[error("the record is not one the on-site decisions file holds")]
    Unencodable(#[source] crate::journal::JournalError),
}

impl From<FileError> for DecisionFileError {
    fn from(error: FileError) -> Self {
        match error {
            FileError::Io(kind) => DecisionFileError::Io(kind),
            FileError::Corrupt(reason, source) => DecisionFileError::Corrupt(reason, source),
            FileError::InUse => DecisionFileError::InUse,
            FileError::Poisoned => DecisionFileError::Poisoned,
            FileError::Unencodable(source) => DecisionFileError::Unencodable(source),
        }
    }
}

/// What a person at the vehicle decided of one job and generation.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedDecision {
    pub job_id: String,
    pub generation: u64,
    /// False for a refusal.
    pub approved: bool,
    /// The operator the approval token named.
    pub operator_id: String,
    /// The device clock when the decision was taken, in Unix seconds.
    pub decided_at: u64,
}

/// Prints nothing of the operator.
impl std::fmt::Debug for RecordedDecision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordedDecision")
            .field("job_id", &self.job_id)
            .field("generation", &self.generation)
            .field("approved", &self.approved)
            .finish_non_exhaustive()
    }
}

#[derive(Serialize, Deserialize)]
enum Record {
    Decided(RecordedDecision),
    Reported { job_id: String, generation: u64 },
}

#[derive(Serialize, Deserialize)]
struct Entry {
    seq: u64,
    record: Record,
}

type Key = (String, u64);

/// What the file says, by job and generation.
#[derive(Default)]
struct Index {
    decisions: HashMap<Key, (RecordedDecision, bool)>,
    /// The keys in the order they were decided.
    order: Vec<Key>,
}

impl Index {
    /// Takes `record` in, or says why the file cannot hold it.
    fn check(&self, record: &Record) -> Result<(), &'static str> {
        match record {
            Record::Decided(decision) => {
                if !shared_proto::is_canonical_uuid(&decision.job_id) {
                    return Err("a job ID is not a canonical UUID");
                }
                if decision.operator_id.is_empty()
                    || decision.operator_id.len() > shared_proto::MAX_STRING_LEN
                {
                    return Err("an operator ID is out of bounds");
                }
                let key = (decision.job_id.clone(), decision.generation);
                if self.decisions.contains_key(&key) {
                    return Err("a job and generation is decided twice");
                }
            }
            Record::Reported { job_id, generation } => {
                if !self.decisions.contains_key(&(job_id.clone(), *generation)) {
                    return Err("a report names a decision the file does not hold");
                }
            }
        }
        Ok(())
    }

    fn apply(&mut self, record: Record) {
        match record {
            Record::Decided(decision) => {
                let key = (decision.job_id.clone(), decision.generation);
                self.order.push(key.clone());
                self.decisions.insert(key, (decision, false));
            }
            Record::Reported { job_id, generation } => {
                if let Some((_, reported)) = self.decisions.get_mut(&(job_id, generation)) {
                    *reported = true;
                }
            }
        }
    }
}

/// The open file, the only writer of its agent ID's file. Cloning is cheap.
#[derive(Clone)]
pub struct OnSiteDecisions {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for OnSiteDecisions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OnSiteDecisions").finish_non_exhaustive()
    }
}

struct Inner {
    /// Changed only after a record is synced, or by a reopen that read the file again.
    index: Mutex<Index>,
    file: Mutex<FrameFile>,
}

impl OnSiteDecisions {
    /// Opens the file of `agent_id` in the agent's registration directory for `mode`.
    pub fn open(mode: OperatingMode, agent_id: &str) -> Result<OnSiteDecisions, DecisionFileError> {
        Self::open_in(&private_subdir(mode, record::DIR_NAME)?, agent_id)
    }

    /// Opens the file of `agent_id` in `dir`: takes the lock, then reads the file. An absent file
    /// is an empty one and is not created.
    pub fn open_in(dir: &Path, agent_id: &str) -> Result<OnSiteDecisions, DecisionFileError> {
        Self::open_with(dir, agent_id, Box::new(|_| Ok(())))
    }

    /// [`OnSiteDecisions::open_in`] with a hook on the write path, for tests.
    #[doc(hidden)]
    pub fn open_with(
        dir: &Path,
        agent_id: &str,
        probe: Probe,
    ) -> Result<OnSiteDecisions, DecisionFileError> {
        if !shared_proto::is_canonical_uuid(agent_id) {
            return Err(DecisionFileError::BadAgentId);
        }
        let mut file = FrameFile::new(dir, agent_id, LAYOUT, probe);
        let mut index = Index::default();
        file.open_state(&mut |seq, payload| read(&mut index, seq, payload), &seq_of)?;
        Ok(OnSiteDecisions {
            inner: Arc::new(Inner {
                index: Mutex::new(index),
                file: Mutex::new(file),
            }),
        })
    }

    /// The decision of the job and generation. From memory.
    pub fn get(&self, job_id: &str, generation: u64) -> Option<RecordedDecision> {
        self.index()
            .decisions
            .get(&(job_id.to_owned(), generation))
            .map(|(decision, _)| decision.clone())
    }

    /// The decisions with no `Reported` record, in the order they were taken. From memory.
    pub fn owed(&self) -> Vec<RecordedDecision> {
        let index = self.index();
        index
            .order
            .iter()
            .filter_map(|key| index.decisions.get(key))
            .filter(|(_, reported)| !reported)
            .map(|(decision, _)| decision.clone())
            .collect()
    }

    /// Whether the job and generation is decided and has no `Reported` record. From memory.
    pub fn is_owed(&self, job_id: &str, generation: u64) -> bool {
        self.index()
            .decisions
            .get(&(job_id.to_owned(), generation))
            .is_some_and(|(_, reported)| !reported)
    }

    /// Whether a write failed and the file has not been opened again. Does not wait for a write
    /// in progress, which answers false.
    pub(crate) fn is_poisoned(&self) -> bool {
        match self.inner.file.try_lock() {
            Ok(file) => file.is_poisoned(),
            Err(std::sync::TryLockError::Poisoned(file)) => file.into_inner().is_poisoned(),
            Err(std::sync::TryLockError::WouldBlock) => false,
        }
    }

    fn index(&self) -> std::sync::MutexGuard<'_, Index> {
        self.inner.index.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Makes `decision` durable, and only then keeps it. The first record creates the file.
    /// Blocking (file syncs). An error poisons the file, except a refusal, which writes nothing.
    pub fn decided(&self, decision: RecordedDecision) -> Result<(), DecisionFileError> {
        self.write(Record::Decided(decision))
    }

    /// Records that the decision's event is in the outbox. Blocking, as
    /// [`OnSiteDecisions::decided`].
    pub fn reported(&self, job_id: &str, generation: u64) -> Result<(), DecisionFileError> {
        self.write(Record::Reported {
            job_id: job_id.to_owned(),
            generation,
        })
    }

    fn write(&self, record: Record) -> Result<(), DecisionFileError> {
        let mut file = self.inner.file.lock().unwrap_or_else(|e| e.into_inner());
        if file.is_poisoned() {
            return Err(DecisionFileError::Poisoned);
        }
        self.index()
            .check(&record)
            .map_err(DecisionFileError::Refused)?;
        let entry = Entry {
            seq: file.next(),
            record,
        };
        file.append(&FrameFile::encode(&entry)?)?;
        self.index().apply(entry.record);
        Ok(())
    }

    /// Opens the file again when it is poisoned, as
    /// [`crate::received_jobs::ReceivedJobs::reopen_if_poisoned`] does: `Ok(true)` when it did,
    /// `Ok(false)` when it was not poisoned. Blocking.
    pub fn reopen_if_poisoned(&self) -> Result<bool, DecisionFileError> {
        let mut file = self.inner.file.lock().unwrap_or_else(|e| e.into_inner());
        if !file.is_poisoned() {
            return Ok(false);
        }
        let mut index = Index::default();
        file.reopen_if_poisoned(&mut |seq, payload| read(&mut index, seq, payload), &seq_of)?;
        *self.index() = index;
        Ok(true)
    }
}

/// A record frame's number, `None` when the payload is not a record.
fn seq_of(payload: &[u8]) -> Option<u64> {
    postcard::from_bytes::<Entry>(payload).ok().map(|e| e.seq)
}

fn read(index: &mut Index, seq: u64, payload: &[u8]) -> Result<(), FileError> {
    let entry: Entry = postcard::from_bytes(payload)
        .map_err(|e| FileError::Corrupt("a record does not decode", Some(e)))?;
    if entry.seq != seq {
        return Err(FileError::Corrupt(
            "record numbers are not contiguous",
            None,
        ));
    }
    index
        .check(&entry.record)
        .map_err(|why| FileError::Corrupt(why, None))?;
    index.apply(entry.record);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outbox::Step;

    const AGENT: &str = "0194f0a2-7c3e-7d11-8a52-3f6f9b1c2d4e";
    const JOB: &str = "0194f0a2-7c3e-7d11-8a52-000000000001";

    fn decision(generation: u64, approved: bool) -> RecordedDecision {
        RecordedDecision {
            job_id: JOB.to_owned(),
            generation,
            approved,
            operator_id: "operator".to_owned(),
            decided_at: 1_000,
        }
    }

    #[test]
    fn decisions_and_their_reports_read_back_at_the_next_open() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = OnSiteDecisions::open_in(dir.path(), AGENT).unwrap();
            store.decided(decision(1, true)).unwrap();
            store.decided(decision(2, false)).unwrap();
            store.reported(JOB, 1).unwrap();
        }
        let store = OnSiteDecisions::open_in(dir.path(), AGENT).unwrap();
        assert_eq!(store.get(JOB, 1), Some(decision(1, true)));
        assert_eq!(store.owed(), vec![decision(2, false)]);
        assert_eq!(store.get(JOB, 3), None);
    }

    #[test]
    fn the_first_decision_stands_and_a_report_needs_a_decision() {
        let dir = tempfile::tempdir().unwrap();
        let store = OnSiteDecisions::open_in(dir.path(), AGENT).unwrap();
        assert!(matches!(
            store.reported(JOB, 1),
            Err(DecisionFileError::Refused(_))
        ));
        store.decided(decision(1, false)).unwrap();
        assert!(matches!(
            store.decided(decision(1, true)),
            Err(DecisionFileError::Refused(_))
        ));
        assert_eq!(store.get(JOB, 1), Some(decision(1, false)));
    }

    #[test]
    fn a_failed_write_poisons_until_a_reopen_reads_the_file_again() {
        let dir = tempfile::tempdir().unwrap();
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let probe: Probe = {
            let fail = Arc::clone(&fail);
            Box::new(move |step| {
                if step == Step::BeforeWrite && fail.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(io::Error::other("scripted"));
                }
                Ok(())
            })
        };
        let store = OnSiteDecisions::open_with(dir.path(), AGENT, probe).unwrap();
        store.decided(decision(1, true)).unwrap();
        fail.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(matches!(
            store.decided(decision(2, true)),
            Err(DecisionFileError::Io(_))
        ));
        fail.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(matches!(
            store.decided(decision(2, true)),
            Err(DecisionFileError::Poisoned)
        ));
        assert!(store.reopen_if_poisoned().unwrap());
        assert_eq!(store.get(JOB, 2), None);
        store.decided(decision(2, true)).unwrap();
        assert_eq!(store.get(JOB, 1), Some(decision(1, true)));
    }
}
