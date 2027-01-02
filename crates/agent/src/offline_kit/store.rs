//! The held offline kit and its run count (design 5.7.2; ADR-523, ADR-594).
//!
//! [`KitStore`] keeps one file per agent,
//! `<state>/registration/<agent-id>.offline-kit.v1.json`: the format version, the agent ID, the
//! kit's signed envelope in base64 and the number of runs counted. It is replaced whole (a synced
//! temporary file, a rename, a directory sync), and the store holds the lock file
//! `offline-kit.lock` while it is open.
//!
//! Every read opens the stored envelope again with [`super::open`]'s checks. A file that does not
//! parse, has another version or agent ID, or whose envelope does not open is an error: the agent
//! never repairs, deletes or overwrites it.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use shared_crypto::{PublicKey, instruction};
use worker_host::service::OperatingMode;

use super::{VerifiedKit, reason_code, verify};
use crate::deadline::{Clock, IssueMark, MarkError, Verdict};
use crate::instruction::{Refusal, hex};
use crate::journal::{LockFailure, WriterLock, take_writer_lock};
use crate::outbox::Probe;
use crate::registration::record;
use crate::state::{StateDirError, private_subdir};

/// The store file's format version.
pub const FORMAT_VERSION: u32 = 1;
/// The longest store file the reader takes, in bytes: more than the base64 of the largest
/// envelope.
const MAX_FILE: u64 = 128 * 1024;
/// The store file's name ends with this; the agent ID comes first.
const FILE_SUFFIX: &str = ".offline-kit.v1.json";
/// The lock file: held while the store is open, and never deleted.
const LOCK_FILE: &str = "offline-kit.lock";

/// The file's content.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    version: u32,
    agent_id: String,
    envelope: String,
    runs_used: u32,
}

/// Why the store cannot be opened, read or written.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("the offline kit store cannot be read or written")]
    Io(#[from] io::Error),
    #[error("the state directory")]
    State(#[from] StateDirError),
    /// The file is not what the store writes. The second field is the JSON or base64 error.
    #[error("the offline kit store is corrupt and is left as it is: {0}")]
    Corrupt(
        &'static str,
        #[source] Option<Box<dyn std::error::Error + Send + Sync>>,
    ),
    /// The stored envelope does not pass the kit's gate.
    #[error("the stored offline kit does not open and is left as it is: {code}")]
    Unopenable {
        code: &'static str,
        #[source]
        source: Option<Box<dyn std::error::Error + Send + Sync>>,
    },
    #[error("the issue-time mark")]
    Mark(#[from] MarkError),
    #[error("the issue-time mark is another agent's")]
    ForeignMark,
    #[error("the offline kit store is open elsewhere")]
    InUse,
    #[error("the agent ID cannot name the offline kit store's file")]
    BadAgentId,
}

impl StoreError {
    /// The error's name, as the log carries it.
    pub fn code(&self) -> &'static str {
        match self {
            StoreError::Io(_) => "storeIo",
            StoreError::State(_) => "stateDirectory",
            StoreError::Corrupt(..) => "storeCorrupt",
            StoreError::Unopenable { .. } => "storeUnopenable",
            StoreError::Mark(_) => "issueMark",
            StoreError::ForeignMark => "foreignMark",
            StoreError::InUse => "storeInUse",
            StoreError::BadAgentId => "badAgentId",
        }
    }

    /// The cause as the log carries it. It quotes nothing of the file: a parser's text can.
    fn log_cause(&self) -> String {
        match self {
            StoreError::Io(error) => format!("{self}: {:?}", error.kind()),
            StoreError::State(error) => format!("{self}: {error}"),
            StoreError::Mark(error) => format!("{self}: {error}"),
            StoreError::Unopenable {
                source: Some(source),
                ..
            } => format!("{self}: {source}"),
            StoreError::Corrupt(_, source) => match source
                .as_deref()
                .and_then(|source| source.downcast_ref::<serde_json::Error>())
            {
                Some(json) => format!(
                    "{self} ({:?} error at line {} column {})",
                    json.classify(),
                    json.line(),
                    json.column()
                ),
                None => self.to_string(),
            },
            StoreError::Unopenable { source: None, .. }
            | StoreError::ForeignMark
            | StoreError::InUse
            | StoreError::BadAgentId => self.to_string(),
        }
    }
}

/// Why [`KitStore::keep`] did not keep a kit. The kit held before stays.
#[derive(Debug, thiserror::Error)]
pub enum KeepError {
    /// The held kit was issued at the same time or later, and is another kit.
    #[error("the offline kit is not later than the held one")]
    Stale,
    /// The kit was opened for another agent or under another key than the store's.
    #[error("the offline kit does not open for this store: {code}")]
    Unopenable {
        code: &'static str,
        /// The fingerprint the envelope offered, kept for an unknown key only.
        offered: Option<[u8; instruction::FINGERPRINT_LEN]>,
        #[source]
        source: Option<Box<dyn std::error::Error + Send + Sync>>,
    },
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// Why [`KitStore::begin_run`] permits no run.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error("no offline kit is held")]
    NoKit,
    /// `by_mark` is true when the device clock alone would not have said so (ADR-486).
    #[error("the offline kit has expired")]
    Expired { by_mark: bool },
    #[error("the offline kit's runs are used up")]
    RunsUsedUp,
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// What [`KitStore::keep`] did with a kit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kept {
    /// The kit is held: the first one, or the held one delivered again, with its count.
    Kept,
    /// The kit replaced an earlier one, and no run of it is counted.
    Replaced,
}

/// The kit the store holds.
#[derive(Debug)]
pub struct HeldKit {
    kit: VerifiedKit,
    runs_used: u32,
}

impl HeldKit {
    pub fn kit(&self) -> &VerifiedKit {
        &self.kit
    }

    /// The runs counted against the kit.
    pub fn runs_used(&self) -> u32 {
        self.runs_used
    }
}

/// A counted run: the permission to start one procedure of `kit`.
#[derive(Debug)]
pub struct RunPermit {
    kit: VerifiedKit,
    run: u32,
}

impl RunPermit {
    /// The kit the run is counted against.
    pub fn kit(&self) -> &VerifiedKit {
        &self.kit
    }

    /// The run's number under that kit, from 1.
    pub fn run(&self) -> u32 {
        self.run
    }
}

/// The store of one agent's offline kit.
pub struct KitStore {
    dir: PathBuf,
    agent_id: String,
    trusted_key: PublicKey,
    marks: IssueMark,
    clock: Arc<dyn Clock>,
    /// One read-and-write at a time.
    io: Mutex<Probe>,
    _lock: WriterLock,
}

impl std::fmt::Debug for KitStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KitStore").finish_non_exhaustive()
    }
}

impl KitStore {
    /// Opens the store of `agent_id` in the agent's registration directory for `mode`.
    /// `trusted_key` is the instruction key, and `marks` the issue-time mark of the same agent.
    pub fn open(
        mode: OperatingMode,
        agent_id: &str,
        trusted_key: PublicKey,
        marks: IssueMark,
        clock: Arc<dyn Clock>,
    ) -> Result<KitStore, StoreError> {
        let dir = private_subdir(mode, record::DIR_NAME)
            .map_err(StoreError::from)
            .inspect_err(log_store_error)?;
        Self::open_in(&dir, agent_id, trusted_key, marks, clock)
    }

    /// Opens the store of `agent_id` in `dir` and takes its lock. The file is not read.
    pub fn open_in(
        dir: &Path,
        agent_id: &str,
        trusted_key: PublicKey,
        marks: IssueMark,
        clock: Arc<dyn Clock>,
    ) -> Result<KitStore, StoreError> {
        Self::open_with(
            dir,
            agent_id,
            trusted_key,
            marks,
            clock,
            Box::new(|_| Ok(())),
        )
    }

    /// [`KitStore::open_in`] with a hook on the write path, for tests.
    #[doc(hidden)]
    pub fn open_with(
        dir: &Path,
        agent_id: &str,
        trusted_key: PublicKey,
        marks: IssueMark,
        clock: Arc<dyn Clock>,
        probe: Probe,
    ) -> Result<KitStore, StoreError> {
        let lock = lock(dir, agent_id, &marks).inspect_err(log_store_error)?;
        Ok(KitStore {
            dir: dir.to_owned(),
            agent_id: agent_id.to_owned(),
            trusted_key,
            marks,
            clock,
            io: Mutex::new(probe),
            _lock: lock,
        })
    }

    /// The held kit and its count, or `None` when the agent holds none.
    pub fn held(&self) -> Result<Option<HeldKit>, StoreError> {
        let _io = self.lock_io();
        self.read().inspect_err(log_store_error)
    }

    /// The instruction key the store opens kits with.
    pub(super) fn trusted_key(&self) -> &PublicKey {
        &self.trusted_key
    }

    /// The agent whose kit the store holds.
    pub(super) fn agent_id(&self) -> &str {
        &self.agent_id
    }

    /// Whether `kit`, not yet held, has expired, judged as a run is (ADR-486). Its
    /// issue time raises the issue-time mark first, which is synced, so a kit refused on the
    /// way to [`KitStore::keep`] raises it too.
    ///
    /// Blocking (file syncs).
    pub fn expired(&self, kit: &VerifiedKit) -> Result<bool, StoreError> {
        self.marks.raise(kit.kit().issued_at);
        self.marks
            .sync()
            .map_err(StoreError::from)
            .inspect_err(log_store_error)?;
        let judged = self.marks.judge(&*self.clock, kit.kit().expires_at);
        Ok(matches!(judged, Verdict::Expired { .. }))
    }

    /// Keeps `kit`, which the caller has judged ([`super::judge`]). With no kit held, or the
    /// same envelope again, it is held with the count so far; a kit issued later than the held
    /// one replaces it and starts at no runs; any other is refused. The kit's issue time raises
    /// the issue-time mark, which is synced before the store is written. The expiry is judged by
    /// [`KitStore::begin_run`], not here.
    ///
    /// Blocking (file syncs).
    pub fn keep(&self, kit: &VerifiedKit) -> Result<Kept, KeepError> {
        let io = self.lock_io();
        self.keep_locked(&io, kit)
            .inspect_err(|error| log_keep_error(kit, error))
    }

    /// Refuses `kit` as [`KitStore::keep`] would for the held one, writing nothing: a caller can
    /// refuse a stale kit before it fetches a document. The mark is not raised here.
    ///
    /// Blocking (file reads).
    pub(super) fn check_later(&self, kit: &VerifiedKit) -> Result<(), KeepError> {
        let _io = self.lock_io();
        self.read()
            .map_err(KeepError::from)
            .and_then(|held| standing(held.as_ref(), kit))
            .map(|_| ())
            .inspect_err(|error| log_keep_error(kit, error))
    }

    fn keep_locked(&self, probe: &Probe, kit: &VerifiedKit) -> Result<Kept, KeepError> {
        // What is written must open again on the next read.
        verify(kit.envelope(), &self.trusted_key, &self.agent_id).map_err(
            |Refusal {
                 reason,
                 offered,
                 source,
             }| KeepError::Unopenable {
                code: reason_code(reason),
                offered,
                source,
            },
        )?;
        self.marks.raise(kit.kit().issued_at);
        self.marks.sync().map_err(StoreError::from)?;
        let (kept, runs_used) = standing(self.read()?.as_ref(), kit)?;
        // A redelivery writes too: an earlier write may have failed after its rename, and
        // success means the file is durable.
        self.write(probe, kit, runs_used)?;
        Ok(kept)
    }

    /// Counts one run of the held kit and permits it. The kit is read again, refused when it is
    /// expired by the issue-time mark's judgement (ADR-486) or its runs are used up, and the
    /// new count is durable before the permit is returned. A write that fails permits nothing,
    /// though the run may stay counted.
    ///
    /// Blocking (file syncs).
    pub fn begin_run(&self) -> Result<RunPermit, RunError> {
        let io = self.lock_io();
        let held = match self.read() {
            Ok(Some(held)) => held,
            Ok(None) => {
                log_refused(None, "noKit");
                return Err(RunError::NoKit);
            }
            Err(error) => {
                log_store_error(&error);
                return Err(error.into());
            }
        };
        let kit = held.kit.kit();
        if let Verdict::Expired { by_mark } = self.marks.judge(&*self.clock, kit.expires_at) {
            log_refused(Some(&kit.kit_id), "expired");
            return Err(RunError::Expired { by_mark });
        }
        if held.runs_used >= kit.run_limit {
            log_refused(Some(&kit.kit_id), "runsUsedUp");
            return Err(RunError::RunsUsedUp);
        }
        let run = held.runs_used + 1;
        self.write(&io, &held.kit, run)
            .inspect_err(log_store_error)?;
        Ok(RunPermit { kit: held.kit, run })
    }

    fn lock_io(&self) -> MutexGuard<'_, Probe> {
        // The guarded value is the test hook, which a panic cannot leave half changed.
        self.io.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn path(&self) -> PathBuf {
        self.dir.join(format!("{}{FILE_SUFFIX}", self.agent_id))
    }

    fn read(&self) -> Result<Option<HeldKit>, StoreError> {
        let corrupt = |what| StoreError::Corrupt(what, None);
        let bytes = match record::read_bounded(&self.path(), MAX_FILE)? {
            record::Bounded::Absent => return Ok(None),
            record::Bounded::NotAFile => {
                return Err(corrupt("not a regular file of the expected size"));
            }
            record::Bounded::Bytes(bytes) => bytes,
        };
        let stored: Stored = serde_json::from_slice(&bytes)
            .map_err(|e| StoreError::Corrupt("not the expected object", Some(Box::new(e))))?;
        if stored.version != FORMAT_VERSION {
            return Err(corrupt("unknown version"));
        }
        if stored.agent_id != self.agent_id {
            return Err(corrupt("another agent ID"));
        }
        let envelope = STANDARD
            .decode(&stored.envelope)
            .map_err(|e| StoreError::Corrupt("the envelope is not base64", Some(Box::new(e))))?;
        let kit = verify(&envelope, &self.trusted_key, &self.agent_id).map_err(
            |Refusal { reason, source, .. }| StoreError::Unopenable {
                code: reason_code(reason),
                source,
            },
        )?;
        Ok(Some(HeldKit {
            kit,
            runs_used: stored.runs_used,
        }))
    }

    fn write(&self, probe: &Probe, kit: &VerifiedKit, runs_used: u32) -> Result<(), StoreError> {
        let mut bytes = serde_json::to_vec(&Stored {
            version: FORMAT_VERSION,
            agent_id: self.agent_id.clone(),
            envelope: STANDARD.encode(kit.envelope()),
            runs_used,
        })
        .map_err(io::Error::other)?;
        bytes.push(b'\n');
        let tmp = self.dir.join(format!("{}{FILE_SUFFIX}.tmp", self.agent_id));
        record::replace_private(&self.dir, &self.path(), &tmp, &bytes, &**probe)?;
        Ok(())
    }
}

/// What keeping `kit` with `held` in the store comes to: what is done, and the runs it then has.
fn standing(held: Option<&HeldKit>, kit: &VerifiedKit) -> Result<(Kept, u32), KeepError> {
    match held {
        None => Ok((Kept::Kept, 0)),
        Some(held) if held.kit.envelope() == kit.envelope() => Ok((Kept::Kept, held.runs_used)),
        Some(held) if kit.kit().issued_at > held.kit.kit().issued_at => Ok((Kept::Replaced, 0)),
        Some(_) => Err(KeepError::Stale),
    }
}

/// The entry of why `kit` is not kept.
fn log_keep_error(kit: &VerifiedKit, error: &KeepError) {
    match error {
        KeepError::Store(error) => log_store_error(error),
        KeepError::Stale => log_refused(Some(&kit.kit().kit_id), "stale"),
        KeepError::Unopenable {
            code,
            offered,
            source,
        } => tracing::warn!(
            kit_id = %kit.kit().kit_id,
            reason = code,
            offered_key = offered.map(|fingerprint| tracing::field::display(hex(&fingerprint))),
            error = source
                .as_deref()
                .map(|source| source as &(dyn std::error::Error + 'static)),
            "offline kit refused"
        ),
    }
}

/// Takes the store's lock in `dir`, for an agent ID that can name the file and is the one
/// `marks` belongs to.
fn lock(dir: &Path, agent_id: &str, marks: &IssueMark) -> Result<WriterLock, StoreError> {
    if !shared_proto::is_canonical_uuid(agent_id) {
        return Err(StoreError::BadAgentId);
    }
    if !marks.is_of(agent_id) {
        return Err(StoreError::ForeignMark);
    }
    take_writer_lock(&dir.join(LOCK_FILE)).map_err(|failure| match failure {
        LockFailure::InUse => StoreError::InUse,
        LockFailure::Io(error) => StoreError::Io(error),
    })
}

/// The entry of a kit that is not kept, or of a run that is not permitted.
fn log_refused(kit_id: Option<&str>, code: &'static str) {
    tracing::warn!(
        kit_id = kit_id.map(tracing::field::display),
        reason = code,
        "offline kit refused"
    );
}

/// The entry of a store that cannot be used. The kit ID is not known from such a store.
fn log_store_error(error: &StoreError) {
    tracing::warn!(
        reason = error.code(),
        error = error.log_cause(),
        "offline kit store failed"
    );
}

#[cfg(test)]
mod tests;
