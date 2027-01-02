//! The flow of `ngr-agent connect` (design 5.3, 6.4; ADR-471; `crates/agent/docs/ngr-agent.md`):
//! it runs the control channel session ([`crate::control`]) until a stop: a signal, or under the
//! service control manager a service stop or pre-shutdown ([`crate::service`], ADR-543). The end of the
//! session task or of the job intake task without a stop ends the command too.
//!
//! The order, where the first step that fails decides:
//!
//! 0. The installation file ([`crate::installation`], ADR-494), read by the binary before this
//!    flow starts: the origin it names is passed to [`run`].
//! 1. [`crate::control::open`]: the connection lock, the registration lock and the registration
//!    record, whose origin must be the installed one (a record for another server is exit 1,
//!    "register again"). A missing record ends the command before the key store is touched.
//!    A `local_port` that differs from the registered one is logged as a warning and changes
//!    nothing else (ADR-578). The on-site approval listener takes the registered one while a job
//!    waits ([`crate::intake::listener`], ADR-579).
//! 2. The agent's outbox ([`crate::outbox::Outbox::open`], ADR-478): the file of the record's
//!    agent ID, created when missing. One that does not read back is corrupt, and the owner
//!    registers again (exit 1); another process holding it, or a directory that cannot be used,
//!    is exit 3.
//! 3. The issue-time mark ([`crate::deadline::IssueMark::open`], ADR-486): the file of the record's
//!    agent ID in the registration directory, read when present and not created. One that does
//!    not read back is corrupt and the owner registers again (exit 1); another process holding it,
//!    an unusable directory or a read that fails is exit 3.
//! 4. The outcome record ([`crate::outcome_record::OutcomeRecord`], ADR-511 item 7) and then the
//!    received-jobs ledger ([`crate::received_jobs::ReceivedJobs::open_held`], ADR-489, ADR-513):
//!    the files of the record's agent ID in the registration directory, read when present and not
//!    created, a torn last frame cut off. The ledger's open leaves out the jobs the outcome record
//!    says have ended and returns the others, which the intake runs again first (ADR-513). One
//!    that does not read back is corrupt and the owner registers again (exit 1); another process
//!    holding it, an unusable directory or a read that fails is exit 3. The same holds for the
//!    resume-attempts file ([`crate::resume_attempts::ResumeAttempts::open`], ADR-513 item 14),
//!    opened next, and then for the on-site decisions file
//!    ([`crate::on_site_decisions::OnSiteDecisions::open`], ADR-564).
//! 5. The upload ledger ([`crate::upload_ledger::UploadLedger::open`], ADR-493 item 11): the
//!    file of the record's agent ID in `<state>/uploads/`, created when missing, an entry a
//!    crash tore cut off. One that does not read back is corrupt and the owner registers again
//!    (exit 1); another process holding it (a `debug enqueue` that has not ended, or a second
//!    agent), an unusable directory or a read that fails is exit 3. It is opened with the other
//!    state, before the key store, so that nothing starts on a file that is refused.
//! 6. The VCI lookup ([`crate::vci_shell::RegisteredVcis`]): the lock directory
//!    ([`resolve_lock_dir`], ADR-532), the installation file's `lock_dir`, which must be an
//!    existing directory owned by the system under ancestors no regular user can change (a
//!    missing or untrusted one is exit 1, one that cannot be examined exit 3; ADR-535), or the
//!    default directory, made when missing (a failure to make it is exit 3), and the worker
//!    directory beside the executable (exit 3). It is resolved after the state above is opened,
//!    so their statuses stand, and before the key store, any lock a job takes, any worker or any
//!    connection.
//! 7. The agent key, through [`crate::identity::agent_key`] (the create-once routine). A key
//!    store that is unavailable, or a creation lock held past its wait, is tried again with the
//!    session's delays until the stop signal; any other error (a refused identity directory, a
//!    lock that cannot be opened) ends the command at once. A key this run had to create, or one
//!    that is not the record's, means registering again.
//! 8. The uploader ([`crate::uploader::start`], design 5.2, ADR-493 item 10), then
//!    [`crate::control::Opened::start`]: two tasks, each with its own token exchange, and neither
//!    ends the other. Then a wait for the stop signal or for the session task to end (a task that
//!    ends alone is an error: exit 1 when its outbox or its ledger, poisoned and opened again,
//!    was corrupt, otherwise the same exit with a generic text). An uploader that ends alone
//!    (its ledger did not read back after a reopen) is logged once at error level and the session
//!    goes on: `connect`'s exit status is the session's. Then both tasks are stopped (the
//!    session closes with 1001), the session is awaited, and the uploader is awaited for
//!    [`STOP_BOUND`] at most. The job intake ([`crate::intake`], ADR-511) is started with the
//!    session, over the object cache ([`crate::fetch::store::ObjectStore`], opened with the other
//!    state: one that another process holds is exit 3) and the outcome record
//!    ([`crate::outcome_record::OutcomeRecord`], opened before the received-jobs ledger).
//!    It runs the instructions the session takes, across the session's connections, and is
//!    stopped after the session and awaited for [`STOP_BOUND`] at most, as the uploader is. An
//!    intake that ends alone (a panic) ends the command with exit 3, which the unit restarts: the
//!    session would acknowledge jobs nothing runs.
//!
//! The command prints and logs nothing the server sent and no token; its messages are fixed
//! wording.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use shared_crypto::PublicKey;
use shared_proto::{CapabilitiesReport, JobId};
use worker_host::service::OperatingMode;

use ngr_library_resolver::TrustedOwner;

use crate::capabilities::{self, Reporter};
use crate::control::{self, Collaborators, ControlError, SharedOutbox};
use crate::deadline::{IssueMark, MarkError, SystemClock};
use crate::fetch::Fetcher;
use crate::fetch::store::{ObjectStore, StoreError};
use crate::identity::{AgentKey, IdentityError, agent_key};
use crate::intake;
use crate::journal::{JobKey, dir_source};
use crate::log_upload::LogUploader;
use crate::offline_kit::receive::Receiver;
use crate::offline_kit::store::{KitStore, StoreError as KitStoreError};
use crate::on_site_decisions::{DecisionFileError, OnSiteDecisions};
use crate::outbox::{Outbox, OutboxError};
use crate::outcome_record::{OutcomeRecord, RecordError as OutcomeError};
use crate::received_jobs::{HeldJob, LedgerError, ReceivedJobs};
use crate::registration::origin::ServerOrigin;
use crate::registration::record::{Record, RecordError};
use crate::resume_attempts::{AttemptError, ResumeAttempts};
use crate::upload_ledger::{LedgerError as UploadLedgerError, UploadLedger};
use crate::uploader::{self, SharedLedger};
use crate::vci_shell::{
    LaunchedWorkers, LockDirError, RegisteredVcis, VciLookup, WorkerSupply, resolve_lock_dir,
};

/// The first wait before the key store is tried again, as the session's own delay starts.
const RETRY_INITIAL: Duration = Duration::from_secs(1);
/// The longest wait between two tries of the key store.
const RETRY_CAP: Duration = Duration::from_secs(60);

/// How long a stop waits for the uploader and the intake to end. The uploader drops the request in
/// flight at once and awaits only a file write that is running. The intake awaits a cancelled run
/// for [`intake::RUN_STOP_BOUND`] and then syncs the end's records; the bound is that plus 10
/// seconds for them, and keeps a stuck write from holding the process.
const STOP_BOUND: Duration = Duration::from_secs(intake::RUN_STOP_BOUND.as_secs() + 10);

const _: () = assert!(
    STOP_BOUND.as_secs() >= intake::RUN_STOP_BOUND.as_secs() + 10,
    "a stop must wait for the intake's run bound and the end's record syncs"
);

/// How long `ngr-agent connect` gives the runtime's blocking tasks to end once the command has
/// returned, before the process ends without them.
pub const RUNTIME_SHUTDOWN_BOUND: Duration = Duration::from_secs(2);

/// The longest a stop takes: the session's Close, then the intake and the uploader, one after the
/// other, each for [`STOP_BOUND`], then the runtime's shutdown.
const STOP_TOTAL_BOUND: Duration = Duration::from_secs(
    crate::control::CLOSE_BOUND.as_secs()
        + 2 * STOP_BOUND.as_secs()
        + RUNTIME_SHUTDOWN_BOUND.as_secs(),
);

const _: () = assert!(
    crate::service::STOP_WAIT_HINT.as_secs() >= STOP_TOTAL_BOUND.as_secs(),
    "the wait hint a service reports for its stop must cover the longest stop"
);

/// The exit status of a command that did not end by a stop signal (the usage text lists them; a
/// stop is 0 and a usage error 2, which the caller decides).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    /// 1: the agent cannot connect as it is: not registered, register again, no key store.
    CannotConnect,
    /// 3: a session or a registration is running, or something local is unusable for now: a lock
    /// or the state directory, the identity directory, the identity creation lock (it cannot be
    /// opened, or stays held past its wait), the key store, or a registration record that cannot
    /// be read for an I/O reason.
    Unavailable,
    /// 4: the key is present and unusable.
    KeyUnusable,
}

impl Exit {
    pub fn code(self) -> u8 {
        match self {
            Exit::CannotConnect => 1,
            Exit::Unavailable => 3,
            Exit::KeyUnusable => 4,
        }
    }
}

/// Why the command ended without a stop signal. The text names no path, no content of the record
/// and nothing the server sent.
#[derive(Debug)]
pub struct ConnectError {
    exit: Exit,
    message: String,
}

impl ConnectError {
    pub fn exit(&self) -> Exit {
        self.exit
    }

    pub fn exit_code(&self) -> u8 {
        self.exit.code()
    }
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ConnectError {}

fn fail(exit: Exit, message: impl Into<String>) -> ConnectError {
    ConnectError {
        exit,
        message: message.into(),
    }
}

const REGISTER_AGAIN: &str = "register again: run `ngr-agent register --replace` for this key";

fn control_error(error: &ControlError) -> ConnectError {
    match error {
        ControlError::AlreadyRunning => fail(
            Exit::Unavailable,
            "a control channel session is already running",
        ),
        ControlError::RegistrationRunning => fail(
            Exit::Unavailable,
            "a registration is running; try again when it ends",
        ),
        ControlError::Lock(_) => fail(
            Exit::Unavailable,
            "a lock or the state directory is unusable; nothing changed, try again",
        ),
        ControlError::NotRegistered => fail(
            Exit::CannotConnect,
            "not registered: run `ngr-agent register` first",
        ),
        // A record that cannot be read for an I/O reason may read later: registering again is not
        // the advice.
        ControlError::Record(RecordError::Io(kind)) => fail(
            Exit::Unavailable,
            format!("the registration record cannot be read: {kind:?}; nothing changed, try again"),
        ),
        ControlError::Record(_) => fail(
            Exit::CannotConnect,
            "the registration record cannot be used; register again with `ngr-agent register --replace`",
        ),
        ControlError::KeyMismatch => fail(
            Exit::CannotConnect,
            "register again: the agent key is not the one the registration record names",
        ),
        ControlError::ServerMismatch => fail(
            Exit::CannotConnect,
            "register again: the registration record names another server than the installation \
             file; run `ngr-agent register --replace`",
        ),
    }
}

/// The exit and the text of an error that ends the open of the outbox. The texts are NGR's own.
fn outbox_error(error: &OutboxError) -> ConnectError {
    match error {
        OutboxError::Corrupt(..) => fail(
            Exit::CannotConnect,
            "the outbox is corrupt and is not repaired; register again with `ngr-agent register --replace`",
        ),
        OutboxError::BadAgentId => fail(
            Exit::CannotConnect,
            "the registration record cannot be used; register again with `ngr-agent register --replace`",
        ),
        OutboxError::InUse => fail(
            Exit::Unavailable,
            "the outbox is open in another process; nothing changed, try again",
        ),
        other => fail(
            Exit::Unavailable,
            format!("the outbox cannot be opened: {other}; nothing changed, try again"),
        ),
    }
}

/// The exit and the text of an error that ends the open of the issue-time mark. The texts are
/// NGR's own.
fn mark_error(error: &MarkError) -> ConnectError {
    match error {
        MarkError::Corrupt(..) => fail(
            Exit::CannotConnect,
            "the issue-time mark file is corrupt and is not repaired; register again with `ngr-agent register --replace`",
        ),
        MarkError::BadAgentId => fail(
            Exit::CannotConnect,
            "the registration record cannot be used; register again with `ngr-agent register --replace`",
        ),
        MarkError::InUse => fail(
            Exit::Unavailable,
            "the issue-time mark is open in another process; nothing changed, try again",
        ),
        other => fail(
            Exit::Unavailable,
            format!("the issue-time mark cannot be opened: {other}; nothing changed, try again"),
        ),
    }
}

/// What went wrong in opening one of the agent's frame-file stores, for [`store_error`].
#[derive(Clone, Copy)]
enum StoreFault<'a> {
    /// The file does not read back: never repaired.
    Corrupt,
    /// The agent ID cannot name the file.
    BadAgentId,
    /// Another process holds the store.
    InUse,
    /// Anything else, with its text.
    Other(&'a dyn std::fmt::Display),
}

/// The exit and the text of an error that ends the open of the store `what` names (the received-jobs
/// ledger, the upload ledger, the outcome record, the resume-attempts file). The texts are NGR's
/// own.
fn store_error(what: &str, fault: StoreFault<'_>) -> ConnectError {
    match fault {
        StoreFault::Corrupt => fail(
            Exit::CannotConnect,
            format!(
                "the {what} is corrupt and is not repaired; register again with `ngr-agent register --replace`"
            ),
        ),
        StoreFault::BadAgentId => fail(
            Exit::CannotConnect,
            "the registration record cannot be used; register again with `ngr-agent register --replace`",
        ),
        StoreFault::InUse => fail(
            Exit::Unavailable,
            format!("the {what} is open in another process; nothing changed, try again"),
        ),
        StoreFault::Other(error) => fail(
            Exit::Unavailable,
            format!("the {what} cannot be opened: {error}; nothing changed, try again"),
        ),
    }
}

fn ledger_error(error: &LedgerError) -> ConnectError {
    store_error(
        "received-jobs ledger",
        match error {
            LedgerError::Corrupt(..) => StoreFault::Corrupt,
            LedgerError::BadAgentId => StoreFault::BadAgentId,
            LedgerError::InUse => StoreFault::InUse,
            other => StoreFault::Other(other),
        },
    )
}

fn upload_ledger_error(error: &UploadLedgerError) -> ConnectError {
    store_error(
        "upload ledger",
        match error {
            UploadLedgerError::Corrupt(..) => StoreFault::Corrupt,
            UploadLedgerError::BadAgentId => StoreFault::BadAgentId,
            UploadLedgerError::InUse => StoreFault::InUse,
            other => StoreFault::Other(other),
        },
    )
}

fn outcome_record_error(error: &OutcomeError) -> ConnectError {
    store_error(
        "outcome record",
        match error {
            OutcomeError::Corrupt(..) => StoreFault::Corrupt,
            OutcomeError::BadAgentId => StoreFault::BadAgentId,
            OutcomeError::InUse => StoreFault::InUse,
            other => StoreFault::Other(other),
        },
    )
}

fn attempts_error(error: &AttemptError) -> ConnectError {
    store_error(
        "resume-attempts file",
        match error {
            AttemptError::Corrupt(..) => StoreFault::Corrupt,
            AttemptError::BadAgentId => StoreFault::BadAgentId,
            AttemptError::InUse => StoreFault::InUse,
            other => StoreFault::Other(other),
        },
    )
}

/// The exit and the text of an error that ends the open of the on-site decisions file, as the
/// received-jobs ledger's.
fn decisions_error(error: &DecisionFileError) -> ConnectError {
    store_error(
        "on-site decisions file",
        match error {
            DecisionFileError::Corrupt(..) => StoreFault::Corrupt,
            DecisionFileError::BadAgentId => StoreFault::BadAgentId,
            DecisionFileError::InUse => StoreFault::InUse,
            other => StoreFault::Other(other),
        },
    )
}

/// The exit and the text of an error that ends the open of the object cache. The texts are NGR's
/// own.
fn object_store_error(error: &StoreError) -> ConnectError {
    match error {
        StoreError::InUse => fail(
            Exit::Unavailable,
            "the object cache is open in another process (a `debug fetch` that has not ended, or a second agent); nothing changed, try again",
        ),
        other => fail(
            Exit::Unavailable,
            format!("the object cache cannot be opened: {other}; nothing changed, try again"),
        ),
    }
}

/// The server's instruction key, which the record holds.
fn instruction_key(record: &Record) -> Result<PublicKey, ControlError> {
    PublicKey::from_spki_pem(&record.instruction_key_pem).map_err(|source| {
        ControlError::Record(RecordError::Unparsed {
            field: "instruction_key_pem",
            source: Box::new(source),
        })
    })
}

/// The exit and the text of an error that ends the open of the offline kit store.
fn kit_store_error(error: &KitStoreError) -> ConnectError {
    let chain = crate::oplog::error_chain(error);
    store_error(
        "offline kit store",
        match error {
            KitStoreError::Corrupt(..) => StoreFault::Corrupt,
            KitStoreError::BadAgentId | KitStoreError::ForeignMark => StoreFault::BadAgentId,
            KitStoreError::InUse => StoreFault::InUse,
            KitStoreError::Io(_)
            | KitStoreError::State(_)
            | KitStoreError::Unopenable { .. }
            | KitStoreError::Mark(_) => StoreFault::Other(&chain),
        },
    )
}

/// The exit and the text of a key error that ends the load, as `register` reports it. The retried
/// errors ([`IdentityError::retry_class`]) never get here.
fn identity_error(error: &IdentityError) -> ConnectError {
    let exit = match error {
        IdentityError::Unavailable(_)
        | IdentityError::CreationLockBusy
        | IdentityError::LocalFault(_) => Exit::Unavailable,
        IdentityError::KeyUnusable(..) => Exit::KeyUnusable,
        IdentityError::NoStore(_) | IdentityError::NotProvisioned | IdentityError::Random(_) => {
            Exit::CannotConnect
        }
    };
    fail(exit, error.to_string())
}

/// Runs the session of `mode` to the server `installed` (the installation file's) until `stop`
/// resolves. `Ok` is a stop by the signal. Jobs run on the workers the agent launches, for the
/// VCIs the registration definitions name, taking their locks in `lock_dir`, the installation
/// file's, or the default directory without one ([`resolve_lock_dir`], ADR-532). The directory
/// is resolved after the registration state is opened and before the key store, any worker or
/// connection: an installed one that does not exist ends the session (exit 1).
pub async fn run(
    mode: OperatingMode,
    installed: &ServerOrigin,
    lock_dir: Option<&Path>,
    lock_owners: &[TrustedOwner],
    local_port: u16,
    stop: impl Future<Output = ()>,
) -> Result<(), ConnectError> {
    // The lookup is made after the registration state is opened, where the lookup of a hardware
    // check is taken, so the statuses of the steps before it stay as they were.
    let vcis = move || -> Result<Arc<dyn VciLookup + Send + Sync>, ConnectError> {
        Ok(Arc::new(agent_lookup(
            mode,
            lock_dir,
            &crate::installation::trusted_owners(),
            lock_owners,
        )?))
    };
    run_session(
        mode,
        installed,
        Some(local_port),
        stop,
        Arc::new(LaunchedWorkers),
        vcis,
        None,
    )
    .await
}

/// The lookup of [`run`]: the lock directory of `mode` ([`resolve_lock_dir`]) and the worker
/// directory beside the executable. An installed `lock_dir` that is not an existing directory, or
/// that `owners` do not hold, is exit 1, one that cannot be examined or a default that cannot be
/// made exit 3.
fn agent_lookup(
    mode: OperatingMode,
    lock_dir: Option<&Path>,
    owners: &ngr_library_resolver::Policy,
    lock_owners: &[TrustedOwner],
) -> Result<RegisteredVcis, ConnectError> {
    let locks =
        resolve_lock_dir(mode, lock_dir, owners, lock_owners).map_err(|error| match error {
            LockDirError::InstalledMissing | LockDirError::InstalledUntrusted(_) => {
                fail(Exit::CannotConnect, error.to_string())
            }
            LockDirError::InstalledUnreadable(_)
            | LockDirError::Default(_)
            | LockDirError::Owners(_) => fail(Exit::Unavailable, error.to_string()),
        })?;
    RegisteredVcis::with_locks(locks).map_err(|error| {
        fail(
            Exit::Unavailable,
            format!("cannot locate the worker directory: {error}"),
        )
    })
}

/// [`run`], with each job's worker from `workers` and its VCI from `vcis` (ADR-514 item 4): a
/// hardware check's supply hands every job its guarded worker client (design 13.5 "Guarded VCI
/// access"). The session sends `capabilities` as its report and never rebuilds it, since the
/// agent's own report judges the workers beside its executable, which the supply replaces
/// (ADR-521); [`capabilities::supplied`] makes one. Built only with the `harness-worker` feature.
#[cfg(feature = "harness-worker")]
pub async fn run_with<S: WorkerSupply>(
    mode: OperatingMode,
    installed: &ServerOrigin,
    stop: impl Future<Output = ()>,
    workers: Arc<S>,
    vcis: Arc<dyn VciLookup + Send + Sync>,
    capabilities: CapabilitiesReport,
) -> Result<(), ConnectError> {
    run_session(
        mode,
        installed,
        None,
        stop,
        workers,
        move || Ok(vcis),
        Some(capabilities),
    )
    .await
}

/// The session of [`run`] and [`run_with`]. `vcis` gives the lookup at the point where the
/// agent's own lookup locates its directories, so a failure there ends the session in the same
/// order as before the lookup became a parameter. `local_port` is the installation file's, and
/// `None` for a hardware check, which opens no listener.
async fn run_session<S: WorkerSupply>(
    mode: OperatingMode,
    installed: &ServerOrigin,
    local_port: Option<u16>,
    stop: impl Future<Output = ()>,
    workers: Arc<S>,
    vcis: impl FnOnce() -> Result<Arc<dyn VciLookup + Send + Sync>, ConnectError>,
    fixed_report: Option<CapabilitiesReport>,
) -> Result<(), ConnectError> {
    // Both locks and the record first: no record ends the command with the key store untouched.
    let opened = control::open(mode, installed).map_err(|error| control_error(&error))?;
    // The browser learns the port from the server, which holds the registered one (ADR-578).
    let listener_port = local_port.map(|local_port| {
        let registered = opened.record().registered_local_port();
        if local_port != registered {
            tracing::warn!(
                configured = local_port,
                registered,
                "the installation file's local_port is not the registered one and is not in \
                 effect until `register --replace`"
            );
        }
        registered
    });
    // After the record (it names the agent ID) and before the key store, which a corrupt outbox
    // need not wait for. Dropping `opened` on the error releases both locks.
    let outbox =
        Outbox::open(mode, &opened.record().agent_id).map_err(|error| outbox_error(&error))?;
    let outbox = SharedOutbox::new(outbox);
    let marks =
        IssueMark::open(mode, &opened.record().agent_id).map_err(|error| mark_error(&error))?;
    // The outcome record first: the ledger's open leaves out the jobs it says have ended (ADR-513).
    let outcomes = OutcomeRecord::open(mode, &opened.record().agent_id)
        .map_err(|error| outcome_record_error(&error))?;
    let (ledger, held) =
        ReceivedJobs::open_held(mode, &opened.record().agent_id, |job_id, generation| {
            outcomes
                .standing(&JobKey {
                    job_id: JobId(job_id.to_owned()),
                    generation,
                })
                .is_some()
        })
        .map_err(|error| ledger_error(&error))?;
    let attempts = ResumeAttempts::open(mode, &opened.record().agent_id)
        .map_err(|error| attempts_error(&error))?;
    let decisions = OnSiteDecisions::open(mode, &opened.record().agent_id)
        .map_err(|error| decisions_error(&error))?;
    let uploads = UploadLedger::open(mode, &opened.record().agent_id)
        .map_err(|error| upload_ledger_error(&error))?;
    let uploads = SharedLedger::new(uploads);
    let objects = ObjectStore::open(mode).map_err(|error| object_store_error(&error))?;
    let kits = KitStore::open(
        mode,
        &opened.record().agent_id,
        instruction_key(opened.record()).map_err(|error| control_error(&error))?,
        marks.clone(),
        Arc::new(SystemClock),
    )
    .map_err(|error| kit_store_error(&error))?;
    let kits = Arc::new(kits);
    let vcis = vcis()?;
    let capabilities = match fixed_report {
        Some(report) => Reporter::fixed(Some(report)),
        None => Reporter::spawn(
            capabilities::for_agent(mode),
            outcomes.watch_ends(),
            capabilities::REBUILD_PERIOD,
        ),
    };
    let parts = SessionParts {
        mode,
        held,
        ledger,
        attempts,
        decisions,
        outbox,
        marks,
        uploads: uploads.clone(),
        outcomes,
        objects,
        kits,
        vcis,
        workers,
        capabilities,
        listener_port,
    };
    run_opened(
        opened,
        move || agent_key(mode),
        move |record, key| uploader::start(record, key, uploads),
        |opened, key| start_session_and_intake(opened, key, parts),
        STOP_BOUND,
        stop,
    )
    .await
}

/// What the job intake and the control session are built over.
struct SessionParts<S> {
    mode: OperatingMode,
    held: Vec<HeldJob>,
    ledger: ReceivedJobs,
    attempts: ResumeAttempts,
    decisions: OnSiteDecisions,
    outbox: SharedOutbox,
    marks: IssueMark,
    uploads: SharedLedger,
    outcomes: OutcomeRecord,
    objects: ObjectStore,
    kits: Arc<KitStore>,
    vcis: Arc<dyn VciLookup + Send + Sync>,
    workers: Arc<S>,
    capabilities: Reporter,
    listener_port: Option<u16>,
}

/// Starts the job intake and the control session of the opened registration with its key: one
/// [`Fetcher`] serves the intake's jobs and the [`Receiver`] of offline kits.
fn start_session_and_intake<S: WorkerSupply>(
    opened: control::Opened,
    key: &AgentKey,
    parts: SessionParts<S>,
) -> Result<Started, ControlError> {
    let SessionParts {
        mode,
        held,
        ledger,
        attempts,
        decisions,
        outbox,
        marks,
        uploads,
        outcomes,
        objects,
        kits,
        vcis,
        workers,
        capabilities,
        listener_port,
    } = parts;
    let log_uploads = LogUploader::new(mode, ledger.clone(), uploads.clone());
    let fetcher = Arc::new(Fetcher::new(opened.record(), key, objects)?);
    let record = opened.record();
    let trust = intake::Trust {
        instruction_key: instruction_key(record)?,
        agent_id: record.agent_id.clone(),
        owner_id: record.owner_id.clone(),
        preset: record.preset.clone(),
    };
    let (job_intake, intake_handle) = intake::start(intake::Parts {
        resume: intake::Resume {
            held,
            ledger: ledger.clone(),
            attempts,
            decisions,
            trust: Arc::new(trust),
        },
        objects: Arc::<Fetcher>::clone(&fetcher),
        vcis,
        workers,
        mode,
        journal_dir: dir_source(mode),
        outbox: outbox.clone(),
        uploads,
        marks: marks.clone(),
        clock: Arc::new(SystemClock),
        outcomes: outcomes.clone(),
    });
    // Independent of the session: it opens while a job waits, connected or not (ADR-579).
    if let Some(port) = listener_port {
        job_intake.listen_for_decisions(port, opened.record().server_origin.clone());
    }
    let receiver = Receiver {
        owner_id: opened.record().owner_id.clone(),
        preset: opened.record().preset.clone(),
        store: kits,
        fetcher,
    };
    let session = opened.start(
        key,
        Collaborators {
            intake: job_intake,
            outbox,
            marks,
            clock: Arc::new(SystemClock),
            ledger,
            outcomes,
            log_uploads: Arc::new(log_uploads),
            offline_kits: Arc::new(receiver),
            capabilities,
        },
    )?;
    Ok(Started {
        session,
        intake: Some(intake_handle),
    })
}

/// What the session's start gives back: the session, and the job intake that serves what the
/// session takes, which is stopped after it.
struct Started {
    session: control::Handle,
    intake: Option<intake::Handle>,
}

impl From<control::Handle> for Started {
    fn from(session: control::Handle) -> Self {
        Started {
            session,
            intake: None,
        }
    }
}

/// The steps after `open`, with the key's source and the session's start as seams for tests.
async fn run_opened(
    opened: control::Opened,
    load_key: impl Fn() -> Result<AgentKey, IdentityError> + Clone + Send + 'static,
    start_uploader: impl FnOnce(&Record, &AgentKey) -> Result<uploader::Handle, ControlError>,
    start: impl FnOnce(control::Opened, &AgentKey) -> Result<Started, ControlError>,
    stop_bound: Duration,
    stop: impl Future<Output = ()>,
) -> Result<(), ConnectError> {
    tokio::pin!(stop);
    let Some(key) = load_key_retrying(load_key, stop.as_mut()).await? else {
        tracing::info!("control channel session stopped before it started");
        return Ok(());
    };
    // A key this run created cannot be the record's: the server never saw it.
    if key.created() {
        return Err(fail(Exit::CannotConnect, REGISTER_AGAIN));
    }
    // The record's checks come before either task is spawned (the session makes them again).
    opened
        .check(&key.public_key())
        .map_err(|error| control_error(&error))?;
    // The uploader first, over the key by reference, as the session's start does. A start
    // that fails drops the uploader's handle, which stops it.
    let uploader = start_uploader(opened.record(), &key).map_err(|error| control_error(&error))?;
    let Started {
        session: handle,
        intake,
    } = start(opened, &key).map_err(|error| control_error(&error))?;
    tracing::info!("control channel session started");
    // The task also ends without a stop when it panics (release builds unwind): the locks are
    // then free and no session is left, so the process must not stay up.
    let mut uploader_ended = false;
    let mut session_ended = false;
    let mut intake_ended = false;
    let outcome = loop {
        tokio::select! {
            biased;
            () = stop.as_mut() => break Ok(()),
            () = handle.stopped() => {
                session_ended = true;
                break Err(match handle.ended() {
                    Some(control::Ended::OutboxUnusable) => {
                        outbox_error(&OutboxError::Corrupt("reopen", None))
                    }
                    Some(control::Ended::LedgerUnusable) => {
                        ledger_error(&LedgerError::Corrupt("reopen", None))
                    }
                    None => fail(
                        Exit::CannotConnect,
                        "the control channel session ended unexpectedly",
                    ),
                });
            }
            // The intake ended on its own: the session would acknowledge jobs nothing runs, and
            // their redeliveries would be duplicates, so the command ends. The task ends alone
            // only by a panic, which a restart can repair: exit 3, which the unit restarts.
            () = async {
                match &intake {
                    Some(intake) => intake.stopped().await,
                    None => std::future::pending().await,
                }
            } => {
                intake_ended = true;
                tracing::error!("the job intake ended; the agent ends with it");
                break Err(fail(
                    Exit::Unavailable,
                    "the job intake ended unexpectedly",
                ));
            }
            // Neither channel ends the other: the session goes on without uploads.
            () = uploader.stopped(), if !uploader_ended => {
                uploader_ended = true;
                tracing::error!(
                    reason = ?uploader.ended(),
                    "the uploader ended; nothing is uploaded until the agent restarts, and the control channel session goes on"
                );
            }
        }
    };
    // The session is stopped on every path but its own end: a stop, or the intake's end.
    if !session_ended {
        handle.stop();
        handle.stopped().await;
        tracing::info!("control channel session stopped");
    }
    // The intake is stopped after the session, on the error path too: it leaves a job it was
    // running open, and the process then ends within a short timeout.
    if let Some(intake) = &intake
        && !intake_ended
    {
        intake.stop();
        let mut ended = tokio::time::timeout(stop_bound, intake.stopped())
            .await
            .is_ok();
        // A run that is giving back what it holds is waited for (ADR-605).
        if !ended && let Some(until) = intake.cleanup_until(stop_bound) {
            ended = tokio::time::timeout_at(until, intake.stopped())
                .await
                .is_ok();
        }
        if !ended {
            tracing::warn!("the job intake did not stop in time; the agent exits without it");
        } else {
            tracing::info!("job intake stopped");
        }
    }
    // The uploader is awaited on the error path too: the process then ends within a short
    // timeout, which must not cut a ledger rewrite that is running.
    uploader.stop();
    if !uploader_ended {
        if tokio::time::timeout(stop_bound, uploader.stopped())
            .await
            .is_err()
        {
            tracing::warn!("the uploader did not stop in time; the agent exits without it");
        } else {
            tracing::info!("uploader stopped");
        }
    }
    outcome
}

/// Loads the key, trying again after each unavailable store or busy creation lock with the
/// session's delays (1 second, doubling to 60) until it comes or `stop` resolves (`None`). Any
/// other error ends the load.
async fn load_key_retrying(
    load_key: impl Fn() -> Result<AgentKey, IdentityError> + Clone + Send + 'static,
    mut stop: std::pin::Pin<&mut impl Future<Output = ()>>,
) -> Result<Option<AgentKey>, ConnectError> {
    let mut delay = RETRY_INITIAL;
    loop {
        // The store and the creation lock block, so the call runs off the runtime's threads.
        let load = tokio::task::spawn_blocking(load_key.clone());
        let result = tokio::select! {
            biased;
            () = stop.as_mut() => return Ok(None),
            result = load => result,
        };
        let result = match result {
            Ok(result) => result,
            Err(_) => {
                return Err(fail(
                    Exit::CannotConnect,
                    "the key load failed unexpectedly",
                ));
            }
        };
        match result {
            Ok(key) => return Ok(Some(key)),
            Err(error) => {
                let Some(class) = error.retry_class() else {
                    return Err(identity_error(&error));
                };
                tracing::warn!(
                    class,
                    retry_in_secs = delay.as_secs(),
                    "the agent key is unavailable; trying again"
                );
                tokio::select! {
                    biased;
                    () = stop.as_mut() => return Ok(None),
                    () = tokio::time::sleep(delay) => {}
                }
                delay = (delay * 2).min(RETRY_CAP);
            }
        }
    }
}

/// The stop signal: SIGINT or SIGTERM on Unix, Ctrl-C, Ctrl-Break or the console closing on
/// Windows. Ctrl-Break is the one a process started in a process group of its own can be sent
/// (design 13.4). The handlers are installed when this returns, and the future resolves on the
/// first signal.
#[cfg(unix)]
pub fn stop_signal() -> std::io::Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
    })
}

/// The stop signal (see the Unix variant), and the end of the user's session: a hidden window
/// learns of a logoff or shutdown, and holds Windows back until the returned future is dropped,
/// for at most `session_end::END_WAIT` (design 6.5, ADR-548). The owner drops it once the stop
/// is done.
#[cfg(windows)]
pub fn stop_signal() -> std::io::Result<impl Future<Output = ()>> {
    use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close};
    let mut interrupt = ctrl_c()?;
    let mut brk = ctrl_break()?;
    let mut close = ctrl_close()?;
    let session_end = crate::session_end::SessionEnd::watch()?;
    Ok(windows_stop(
        async move {
            tokio::select! {
                _ = interrupt.recv() => {}
                _ = brk.recv() => {}
                _ = close.recv() => {}
            }
        },
        session_end,
    ))
}

/// The stop future over `signals` and the end of the session, which owns the window.
#[cfg(windows)]
fn windows_stop(
    signals: impl Future<Output = ()> + Send + 'static,
    mut session_end: crate::session_end::SessionEnd,
) -> WindowsStop {
    let ended = session_end.ended();
    WindowsStop {
        signals: Box::pin(async move {
            tokio::select! {
                () = signals => {}
                () = ended => {}
            }
        }),
        _session_end: session_end,
    }
}

/// The Windows stop future. The window lives as long as this does, not only until a signal: an
/// async block would drop it as soon as it resolved, and the held `WM_ENDSESSION` would return
/// before the Close was sent.
#[cfg(windows)]
struct WindowsStop {
    signals: std::pin::Pin<Box<dyn Future<Output = ()> + Send>>,
    _session_end: crate::session_end::SessionEnd,
}

#[cfg(windows)]
impl Future for WindowsStop {
    type Output = ();

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<()> {
        self.signals.as_mut().poll(cx)
    }
}

#[cfg(test)]
mod tests;
