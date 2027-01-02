//! The control channel session library (design 5.2, 5.3, 6.4, 14.1; ADR-466, ADR-467, ADR-468,
//! ADR-470, ADR-471; `agentControl` in `api/asyncapi.yaml`): the agent's connection to the
//! server. `ngr-agent connect` (`crate::connect`) runs it. A job
//! command is verified by the connection's gate, recorded in the received-jobs ledger
//! ([`crate::received_jobs`], ADR-489), handed to an [`Intake`] and answered `commandAck`, or
//! answered `commandAck` alone when the ledger already holds the job, or answered
//! `commandRejected` with the reason.
//!
//! The API has two steps, and the library never touches the key store (the caller owns the key's
//! creation and the store's retry):
//!
//! 1. [`open`] takes the connection lock `<state>/control/connection.lock`, then the
//!    registration lock `<state>/registration/registration.lock`, then reads the registration
//!    record once with the strict reader. Each lock is tried once, and both are held until the
//!    task ends, waits included, so `ngr-agent register` exits 3 while a session lives.
//! 2. [`Opened::start`] compares the loaded key's fingerprint with the record's, spawns the loop
//!    with the [`Intake`] verified instructions go to and the [`SharedOutbox`] the loop sends and
//!    returns a [`Handle`] that stops it and shows its [`Status`].
//!
//! The loop is exchange, upgrade, `hello`, keepalive, wait ([`exchange`], [`channel`]). It is
//! driven only by `tokio::time`, with one writer, and stops through a `watch` signal. All socket
//! I/O goes through a private seam ([`dial`]): production opens a TCP stream to
//! `127.0.0.1:<port>` and nothing else. Only local facts end the library (a lock held, lock I/O,
//! the record absent or invalid, a key mismatch, stop); every answer of the server is retried
//! forever, one warning per failure class since the last `hello` and debug after that. The delay
//! is [`backoff`]'s.
//!
//! The loop sends the outbox's events and applies the server's `eventAck` ([`events`], design 5.3,
//! ADR-478), and appends a `received` event before it answers a verified command. A verified
//! command is also judged against its start deadline with the device [`Clock`] and the
//! [`IssueMark`], the highest issue time, which is synced to its file before the answer (design
//! 5.3, ADR-486); one past its deadline is recorded as `expired` and not handed over.
//! A poisoned ledger is reopened before a connection, as the outbox is.
//!
//! Never logged: the token, a challenge, a nonce, a proof, a body, a message's text, a
//! `commandId`, the text of a close reason, the record's path or content.

pub(crate) mod backoff;
mod channel;
pub(crate) mod dial;
mod events;
pub(crate) mod exchange;
mod gate;
#[cfg(test)]
mod tests;

/// The longest the session's close takes when it stops: the Close frame's write, then the drain
/// that reads until the peer's Close.
pub(crate) const CLOSE_BOUND: Duration =
    Duration::from_secs(channel::WRITE_TIMEOUT.as_secs() + channel::CLOSE_WAIT.as_secs());

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use shared_crypto::{PublicKey, RandomError, Signer};
use tokio::sync::watch;
use tokio::time::Instant;
use worker_host::service::OperatingMode;

use crate::answer_proof::{UNPROVEN_CAUSES, Verifier};
use crate::capabilities::Reporter;
use crate::deadline::{Clock, IssueMark, MarkError};
use crate::identity::AgentKey;
use crate::journal::{JournalError, WriterLock};
use crate::log_upload::{LogUploadError, LogUploads};
use crate::offline_kit::receive::OfflineKits;
use crate::outbox::OutboxError;
use crate::outcome_record::OutcomeRecord;
use crate::received_jobs::{LedgerError, ReceivedJobs};
use crate::registration::origin::ServerOrigin;
use crate::registration::record::{self, Record, RecordError};
use backoff::Backoff;
use dial::{Dial, Loopback};
pub use events::{EventError, SharedOutbox};
use exchange::Fail;
pub use gate::{Intake, IntakeError, LogIntake, Taken};

/// The sub-directory of the state directory that holds the connection lock.
pub const DIR_NAME: &str = "control";
/// The connection lock's file name: held for as long as a session lives, and never deleted.
pub const LOCK_FILE: &str = "connection.lock";

/// Why [`open`] or [`Opened::start`] failed. Nothing was sent, and both locks are released. The
/// texts name no path and no content of the record.
#[derive(Debug, thiserror::Error)]
pub enum ControlError {
    /// Another session holds the connection lock (in this process or another).
    #[error("a control channel session is already running")]
    AlreadyRunning,
    /// A registration, or the registration lock's other holder, is running.
    #[error("a registration is running")]
    RegistrationRunning,
    /// A lock or its directory cannot be used.
    #[error("cannot take a lock: {0}")]
    Lock(String),
    /// The agent has no registration record.
    #[error("the agent is not registered")]
    NotRegistered,
    /// The record cannot be read or is not valid.
    #[error(transparent)]
    Record(#[from] RecordError),
    /// The key's fingerprint is not the one the record was registered with: register again.
    #[error("the agent key is not the one the registration record names")]
    KeyMismatch,
    /// The record names another server than the installation file does (ADR-494): the
    /// installation changed after the registration, and the agent registers again.
    #[error("the registration record names another server than the installation file")]
    ServerMismatch,
}

/// Both locks and the record: the first step's result, not yet running. Dropping it releases the
/// locks.
pub struct Opened {
    locks: Locks,
    record: Record,
}

/// Fields drop in declaration order: the registration lock is released first and the connection
/// lock last, so a racing `open` that finds the connection lock free never fails on a
/// registration lock this session still holds, and one that finds it held sees `AlreadyRunning`.
struct Locks {
    _registration: WriterLock,
    _connection: WriterLock,
}

impl std::fmt::Debug for Opened {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Opened").finish_non_exhaustive()
    }
}

/// Step 1 for `mode`, to the server `installed` that the installation file names: the lock
/// directories are the mode's state sub-directories, created when missing (`crate::state`).
pub fn open(mode: OperatingMode, installed: &ServerOrigin) -> Result<Opened, ControlError> {
    let dir = |name| {
        crate::state::private_subdir(mode, name)
            .map_err(|error| ControlError::Lock(error.to_string()))
    };
    let control = dir(DIR_NAME)?;
    let registration = dir(record::DIR_NAME)?;
    open_in(&control, &registration, installed)
}

/// Step 1 in the existing directories `control_dir` and `registration_dir`. The record's origin
/// must be, byte for byte, the canonical text of the `installed` origin: a record written for
/// another server is [`ControlError::ServerMismatch`], and the locks are released.
pub fn open_in(
    control_dir: &Path,
    registration_dir: &Path,
    installed: &ServerOrigin,
) -> Result<Opened, ControlError> {
    let connection = take(&control_dir.join(LOCK_FILE), ControlError::AlreadyRunning)?;
    let registration = take(
        &registration_dir.join(record::LOCK_FILE),
        ControlError::RegistrationRunning,
    )?;
    let record = match Record::read(&registration_dir.join(record::RECORD_FILE)) {
        Ok(record) => record,
        Err(RecordError::Io(std::io::ErrorKind::NotFound)) => {
            return Err(ControlError::NotRegistered);
        }
        Err(error) => return Err(error.into()),
    };
    if record.server_origin != installed.as_str() {
        return Err(ControlError::ServerMismatch);
    }
    Ok(Opened {
        locks: Locks {
            _registration: registration,
            _connection: connection,
        },
        record,
    })
}

/// Tries one lock once: `held` when another holder has it.
fn take(path: &Path, held: ControlError) -> Result<WriterLock, ControlError> {
    WriterLock::at(path).map_err(|error| match error {
        JournalError::InUse => held,
        JournalError::Io(error) => ControlError::Lock(format!("{:?}", error.kind())),
        _ => ControlError::Lock("unexpected".to_owned()),
    })
}

/// What the loop is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// The challenge and the session token.
    Exchange,
    /// The upgrade handshake.
    Upgrade,
    /// Upgraded, `hello` not yet read.
    Hello,
    /// `hello` was read: heartbeats are exchanged.
    Connected,
    /// The connection is being closed.
    Closing,
    /// Waiting before the next attempt.
    Waiting,
    /// The task has ended.
    Stopped,
}

/// What [`Handle::status`] shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub phase: Phase,
    /// The interval `hello` named, while connected.
    pub heartbeat: Option<Duration>,
    /// The delay the next wait uses; while waiting, the wait in progress (a longer
    /// `Retry-After` included).
    pub next_delay: Duration,
    /// Job commands answered `commandAck`, over all connections.
    pub commands_acknowledged: u64,
    /// Job commands answered `commandRejected`, over all connections.
    pub commands_rejected: u64,
}

/// The sending side of [`Status`].
struct StatusTx(watch::Sender<Status>);

impl StatusTx {
    fn phase(&self, phase: Phase) {
        self.0.send_if_modified(|status| {
            // The interval is shown while connected only.
            let heartbeat = if phase == Phase::Connected {
                status.heartbeat
            } else {
                None
            };
            let changed = status.phase != phase || status.heartbeat != heartbeat;
            status.phase = phase;
            status.heartbeat = heartbeat;
            changed
        });
    }

    fn connected(&self, secs: u32) {
        self.0.send_modify(|status| {
            status.phase = Phase::Connected;
            status.heartbeat = Some(Duration::from_secs(u64::from(secs)));
        });
    }

    fn command_acknowledged(&self) {
        self.0
            .send_modify(|status| status.commands_acknowledged += 1);
    }

    fn command_rejected(&self) {
        self.0.send_modify(|status| status.commands_rejected += 1);
    }

    fn delay(&self, delay: Duration) {
        self.0.send_modify(|status| status.next_delay = delay);
    }

    fn waiting(&self, delay: Duration) {
        self.0.send_modify(|status| {
            status.phase = Phase::Waiting;
            status.heartbeat = None;
            status.next_delay = delay;
        });
    }
}

/// Why the task ended when no stop asked for it: a local fact it cannot go on past.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    /// A reopen found the outbox file corrupt, or the agent ID unusable for it (ADR-478 item 4).
    OutboxUnusable,
    /// A reopen found the received-jobs ledger corrupt, or the agent ID unusable for it (ADR-489).
    LedgerUnusable,
}

/// The running session. Dropping it stops the session, like [`Handle::stop`].
pub struct Handle {
    stop: watch::Sender<bool>,
    status: watch::Receiver<Status>,
    done: watch::Receiver<bool>,
    ended: Arc<OnceLock<Ended>>,
}

impl Handle {
    /// Asks the session to stop: a connection gets Close 1001, or is dropped when the stop comes
    /// during a stalled write. A second call does nothing more.
    pub fn stop(&self) {
        self.stop.send_replace(true);
    }

    /// Resolves once the task has ended and released both locks.
    pub async fn stopped(&self) {
        let mut done = self.done.clone();
        let _ = done.wait_for(|done| *done).await;
    }

    /// Why the task ended by itself, once it has; `None` for a stop and while it runs.
    pub fn ended(&self) -> Option<Ended> {
        self.ended.get().copied()
    }

    /// The session's phase, heartbeat interval, next delay and the counts of answered job commands.
    pub fn status(&self) -> watch::Receiver<Status> {
        self.status.clone()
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

/// The stop signal as the loop sees it. A handle that is gone is a stop too.
#[derive(Clone)]
struct Stop(watch::Receiver<bool>);

impl Stop {
    async fn requested(&self) {
        let mut stop = self.0.clone();
        let _ = stop.wait_for(|stop| *stop).await;
    }

    /// Whether a stop has been asked for, or the handle is gone, without waiting.
    fn is_set(&self) -> bool {
        *self.0.borrow() || self.0.has_changed().is_err()
    }
}

/// What the loop is wired to: the dial, the key and the record. The seams are what tests replace.
struct Wiring {
    dial: Arc<dyn Dial>,
    signer: Arc<dyn Signer + Send + Sync>,
    random: fn() -> Result<[u8; 32], RandomError>,
    /// The draw the reconnection wait's jitter takes (ADR-520 item 5).
    jitter: fn() -> u32,
    record: Record,
    /// The record's instruction key, which the gate verifies against.
    instruction_key: PublicKey,
    intake: Arc<dyn Intake>,
    outbox: SharedOutbox,
    /// The highest issue time verified so far, and the device clock a deadline is judged with
    /// (ADR-486).
    marks: IssueMark,
    clock: Arc<dyn Clock>,
    /// The jobs this agent has taken (ADR-489).
    ledger: ReceivedJobs,
    /// Which of them have their end in the outbox (ADR-511 item 7): the `reconcile` leaves those
    /// out (ADR-520 item 2).
    outcomes: OutcomeRecord,
    /// What a `logUploadCommand` goes to (ADR-508).
    log_uploads: Arc<dyn LogUploads>,
    /// What an `offlineKit` goes to (ADR-612).
    offline_kits: Arc<dyn OfflineKits>,
    /// The latest capabilities report, which each connection sends after `hello` and whenever it
    /// changes (ADR-521 item 3).
    capabilities: Reporter,
    /// The key, the audience and the agent ID the server's answers are checked with (ADR-504).
    verifier: Verifier,
    /// The `Host` header's value.
    host: String,
}

/// The warnings of one session: one per failure class since the last `hello`, debug after that,
/// and one per refusal until a token is issued again (the refusal flag).
#[derive(Default)]
struct Warnings {
    seen: HashSet<&'static str>,
    refused: bool,
}

impl Warnings {
    fn failure(&mut self, class: &'static str, status: Option<u16>) {
        if self.seen.insert(class) {
            tracing::warn!(class, status = ?status, "control channel attempt failed");
        } else {
            tracing::debug!(class, status = ?status, "control channel attempt failed");
        }
    }

    /// A failed upgrade attempt: [`Warnings::failure`], with the error that ended it when there
    /// is one.
    fn upgrade_failure(&mut self, fail: &channel::UpgradeFail) {
        let Some(source) = fail.source.as_deref() else {
            return self.failure(fail.class, fail.status);
        };
        let source = source as &(dyn std::error::Error + 'static);
        if self.seen.insert(fail.class) {
            tracing::warn!(class = fail.class, status = ?fail.status, error = source, "control channel attempt failed");
        } else {
            tracing::debug!(class = fail.class, status = ?fail.status, error = source, "control channel attempt failed");
        }
    }

    fn refusal(&mut self, class: &'static str, status: u16) {
        if self.refused {
            tracing::debug!(class, status, "control channel refused again");
        } else {
            self.refused = true;
            tracing::warn!(class, status, "control channel refused");
        }
    }

    /// An event could not be appended to the outbox: one warning per class since `hello`, debug
    /// after that. The error's text is NGR's own (`operational-log.md`).
    fn event_failure(&mut self, class: &'static str, error: &crate::outbox::OutboxError) {
        if self.seen.insert(class) {
            tracing::warn!(class, %error, "an event could not be recorded; the command is not acknowledged");
        } else {
            tracing::debug!(class, %error, "an event could not be recorded; the command is not acknowledged");
        }
    }

    /// The mark file could not be written: one warning per class since `hello`, debug after that.
    /// The command is not acknowledged and the connection closes with 1011.
    fn mark_failure(&mut self, error: &MarkError) {
        if self.seen.insert("mark-write") {
            tracing::warn!(class = "mark-write", %error, "the issue-time mark could not be written; the command is not acknowledged");
        } else {
            tracing::debug!(class = "mark-write", %error, "the issue-time mark could not be written; the command is not acknowledged");
        }
    }

    /// The received-jobs ledger could not be written: one warning per class since `hello`, debug
    /// after that. The command is not acknowledged and the connection closes with 1011.
    fn ledger_failure(&mut self, class: &'static str, error: &LedgerError) {
        if self.seen.insert(class) {
            tracing::warn!(class, %error, "the received-jobs ledger could not be written; the command is not acknowledged");
        } else {
            tracing::debug!(class, %error, "the received-jobs ledger could not be written; the command is not acknowledged");
        }
    }

    /// The intake could not take a recorded instruction: one warning per `hello` cycle, debug
    /// after that. The command is not acknowledged and the connection closes with 1011.
    fn intake_failure(&mut self, error: &IntakeError) {
        if self.seen.insert("intake") {
            tracing::warn!(class = "intake", %error, "the intake failed; the command is not acknowledged");
        } else {
            tracing::debug!(class = "intake", %error, "the intake failed; the command is not acknowledged");
        }
    }

    /// A `logUploadCommand` could not be handled: one warning per `hello` cycle, debug after
    /// that. The command is left unanswered, and the server asks again.
    fn log_upload_failure(&mut self, error: &LogUploadError) {
        if self.seen.insert("log-upload") {
            tracing::warn!(class = "log-upload", %error, "a log request could not be handled; it is not answered");
        } else {
            tracing::debug!(class = "log-upload", %error, "a log request could not be handled; it is not answered");
        }
    }

    /// The ledger could not be opened again: one warning per `hello` cycle, debug after that. It
    /// stays poisoned and is tried again before the next connection.
    fn ledger_reopen_failure(&mut self, error: &LedgerError) {
        if self.seen.insert("ledger-reopen") {
            tracing::warn!(class = "ledger-reopen", %error, "the received-jobs ledger could not be opened again; trying again before the next connection");
        } else {
            tracing::debug!(class = "ledger-reopen", %error, "the received-jobs ledger could not be opened again; trying again before the next connection");
        }
    }

    /// The outbox could not be opened again: one warning per `hello` cycle, debug after that. The
    /// outbox stays poisoned and is tried again before the next connection.
    fn reopen_failure(&mut self, error: &OutboxError) {
        if self.seen.insert("outbox-reopen") {
            tracing::warn!(class = "outbox-reopen", %error, "the outbox could not be opened again; trying again before the next connection");
        } else {
            tracing::debug!(class = "outbox-reopen", %error, "the outbox could not be opened again; trying again before the next connection");
        }
    }

    /// `hello` came: the classes warn again.
    fn hello(&mut self) {
        self.seen.clear();
    }

    /// An answer that had to carry the server's proof did not (ADR-504): one warning per class
    /// since `hello`, debug after that. The words name both causes and nothing of the answer.
    fn unproven(&mut self, class: &'static str, status: u16) {
        if self.seen.insert(class) {
            tracing::warn!(
                class,
                status,
                causes = UNPROVEN_CAUSES,
                "control channel answer is not proved by the server"
            );
        } else {
            tracing::debug!(
                class,
                status,
                causes = UNPROVEN_CAUSES,
                "control channel answer is not proved by the server"
            );
        }
    }

    /// A token was issued: the refusal is over.
    fn accepted(&mut self) {
        self.refused = false;
    }
}

/// What one attempt came to.
enum Outcome {
    /// Stop: the task ends.
    Stopped,
    /// A failed attempt: when it was decided, how to back off and whether the connection lived.
    Failed {
        decided_at: Instant,
        how: Fail,
        lived: bool,
    },
}

/// What a connection's loop reads and writes besides the socket.
struct SessionState<'a> {
    wiring: &'a Wiring,
    stop: &'a Stop,
    status: &'a StatusTx,
    warnings: &'a mut Warnings,
}

/// The test seams of [`Opened::start`].
struct Seams {
    dial: Arc<dyn Dial>,
    signer: Arc<dyn Signer + Send + Sync>,
    random: fn() -> Result<[u8; 32], RandomError>,
    jitter: fn() -> u32,
    intake: Arc<dyn Intake>,
    outbox: SharedOutbox,
    marks: IssueMark,
    clock: Arc<dyn Clock>,
    ledger: ReceivedJobs,
    outcomes: OutcomeRecord,
    log_uploads: Arc<dyn LogUploads>,
    offline_kits: Arc<dyn OfflineKits>,
    capabilities: Reporter,
}

/// What [`Opened::start`] connects the session to.
pub struct Collaborators {
    /// Takes every instruction the gate verifies and allows (ADR-483).
    pub intake: Arc<dyn Intake>,
    /// The open outbox of the record's agent ID, whose events each connection sends.
    pub outbox: SharedOutbox,
    /// The open store of the record's agent ID (ADR-486).
    pub marks: IssueMark,
    /// The device clock a job's start deadline is judged with.
    pub clock: Arc<dyn Clock>,
    /// The jobs this agent has taken (ADR-489).
    pub ledger: ReceivedJobs,
    /// The open outcome record of the record's agent ID (ADR-511 item 7), which says which of the
    /// ledger's jobs `reconcile` leaves out (ADR-520 item 2).
    pub outcomes: OutcomeRecord,
    /// Takes every `logUploadCommand` (ADR-508).
    pub log_uploads: Arc<dyn LogUploads>,
    /// Takes every `offlineKit` (ADR-612).
    pub offline_kits: Arc<dyn OfflineKits>,
    /// The capabilities report each connection sends (ADR-521).
    pub capabilities: Reporter,
}

impl std::fmt::Debug for Collaborators {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Collaborators").finish_non_exhaustive()
    }
}

impl Opened {
    /// The registration record the session runs with.
    pub fn record(&self) -> &Record {
        &self.record
    }

    /// Step 2: compares `key`'s fingerprint with the record's and starts the loop, whose first
    /// exchange begins at once, connected to `with` (the intake, the outbox, the issue-time marks,
    /// the clock, the ledger and the log requests' handling). Needs a running tokio runtime. On
    /// an error nothing was sent and both locks are released.
    pub fn start(self, key: &AgentKey, with: Collaborators) -> Result<Handle, ControlError> {
        let port = self.origin()?.port();
        let seams = Seams {
            dial: Arc::new(Loopback { port }),
            signer: key.signer(),
            random: shared_crypto::random_32,
            jitter: backoff::random_draw,
            intake: with.intake,
            outbox: with.outbox,
            marks: with.marks,
            clock: with.clock,
            ledger: with.ledger,
            outcomes: with.outcomes,
            log_uploads: with.log_uploads,
            offline_kits: with.offline_kits,
            capabilities: with.capabilities,
        };
        self.start_with(&key.public_key(), seams)
    }

    /// Test seam for the caller's handling of a task that ends on its own: starts a session whose
    /// dial panics, so the task ends without a stop.
    #[cfg(test)]
    pub(crate) fn start_panicking(
        self,
        key: &AgentKey,
        outbox: SharedOutbox,
        marks: IssueMark,
        ledger: ReceivedJobs,
        outcomes: OutcomeRecord,
    ) -> Result<Handle, ControlError> {
        struct PanicDial;
        impl Dial for PanicDial {
            fn dial(&self) -> dial::Dialled<'_> {
                panic!("a scripted panic in the task");
            }
        }
        let seams = Seams {
            dial: Arc::new(PanicDial),
            signer: key.signer(),
            random: shared_crypto::random_32,
            jitter: backoff::random_draw,
            intake: Arc::new(LogIntake),
            outbox,
            marks,
            clock: Arc::new(crate::deadline::SystemClock),
            ledger,
            outcomes,
            log_uploads: Arc::new(crate::log_upload::NoLogUploads),
            offline_kits: Arc::new(crate::offline_kit::receive::NoOfflineKits),
            capabilities: Reporter::fixed(None),
        };
        self.start_with(&key.public_key(), seams)
    }

    fn origin(&self) -> Result<ServerOrigin, ControlError> {
        Ok(self.record.origin()?)
    }

    /// The checks every start makes on the record and the key, before anything is spawned: the
    /// key is the record's, and the origin, the audience and the instruction key parse. `connect`
    /// runs it before it starts the uploader, so that a record the session would refuse starts
    /// neither task.
    pub fn check(&self, key: &PublicKey) -> Result<Checked, ControlError> {
        if key.fingerprint_hex() != self.record.agent_key_fingerprint {
            return Err(ControlError::KeyMismatch);
        }
        let origin = self.origin()?;
        let verifier = Verifier::from_record(&self.record)?;
        Ok(Checked { origin, verifier })
    }

    fn start_with(self, key: &PublicKey, seams: Seams) -> Result<Handle, ControlError> {
        let Checked { origin, verifier } = self.check(key)?;
        let wiring = Wiring {
            dial: seams.dial,
            signer: seams.signer,
            random: seams.random,
            jitter: seams.jitter,
            intake: seams.intake,
            outbox: seams.outbox,
            marks: seams.marks,
            clock: seams.clock,
            ledger: seams.ledger,
            outcomes: seams.outcomes,
            log_uploads: seams.log_uploads,
            offline_kits: seams.offline_kits,
            capabilities: seams.capabilities,
            instruction_key: verifier.key,
            record: self.record,
            verifier,
            host: origin.host_header(),
        };
        let (stop_tx, stop_rx) = watch::channel(false);
        let (status_tx, status_rx) = watch::channel(Status {
            phase: Phase::Exchange,
            heartbeat: None,
            next_delay: backoff::INITIAL,
            commands_acknowledged: 0,
            commands_rejected: 0,
        });
        let (done_tx, done_rx) = watch::channel(false);
        let guard = Guard {
            locks: Some(self.locks),
            done: done_tx,
        };
        let ended = Arc::new(OnceLock::new());
        let task_ended = Arc::clone(&ended);
        tokio::spawn(async move {
            let _guard = guard;
            run(wiring, Stop(stop_rx), StatusTx(status_tx), task_ended).await;
        });
        Ok(Handle {
            stop: stop_tx,
            status: status_rx,
            done: done_rx,
            ended,
        })
    }
}

/// What [`Opened::check`] parsed.
#[derive(Debug)]
pub struct Checked {
    origin: ServerOrigin,
    verifier: Verifier,
}

/// Releases both locks and then says the task has ended, however it ends: it returns, panics, is
/// aborted or is dropped with its runtime. The lock files are never deleted.
struct Guard {
    locks: Option<Locks>,
    done: watch::Sender<bool>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.locks.take();
        self.done.send_replace(true);
    }
}

/// The loop: attempts, each followed by a wait, until stop.
async fn run(wiring: Wiring, stop: Stop, status: StatusTx, ended: Arc<OnceLock<Ended>>) {
    let mut backoff = Backoff::new();
    let mut warnings = Warnings::default();
    loop {
        // A poisoned outbox is opened again before the next connection (ADR-478 item 4); the
        // wait above paced this. Only a file that does not read back ends the task.
        let reopened = tokio::select! {
            biased;
            () = stop.requested() => break,
            reopened = wiring.outbox.reopen_if_poisoned() => reopened,
        };
        match reopened {
            Ok(true) => tracing::info!("the outbox was opened again"),
            Ok(false) => {}
            Err(error @ (OutboxError::Corrupt(..) | OutboxError::BadAgentId)) => {
                tracing::error!(%error, "the outbox cannot be opened again; the session ends");
                let _ = ended.set(Ended::OutboxUnusable);
                break;
            }
            Err(error) => warnings.reopen_failure(&error),
        }
        // So is the ledger (ADR-489): a file that does not read back ends the task; another
        // failure is tried again before the next connection.
        let reopened = tokio::select! {
            biased;
            () = stop.requested() => break,
            reopened = reopen_ledger(&wiring.ledger) => reopened,
        };
        match reopened {
            Ok(true) => tracing::info!("the received-jobs ledger was opened again"),
            Ok(false) => {}
            Err(error @ (LedgerError::Corrupt(..) | LedgerError::BadAgentId)) => {
                tracing::error!(%error, "the received-jobs ledger cannot be opened again; the session ends");
                let _ = ended.set(Ended::LedgerUnusable);
                break;
            }
            Err(error) => warnings.ledger_reopen_failure(&error),
        }
        match attempt(&wiring, &stop, &status, &mut warnings).await {
            Outcome::Stopped => break,
            Outcome::Failed {
                decided_at,
                how,
                lived,
            } => {
                let mut retry_after = None;
                match how {
                    // The cap overrides the reset (G4, G5, C5, C6).
                    Fail::Cap => backoff.cap(),
                    Fail::RetryAfter(secs) => retry_after = Some(secs),
                    Fail::Ord => {}
                }
                if lived && how != Fail::Cap {
                    backoff.reset();
                }
                let wait = backoff.wait_jittered(retry_after, (wiring.jitter)());
                // The wait itself, with its jitter, which a longer Retry-After lengthens.
                status.waiting(wait);
                // With the attempt's own line below, this times the wait against the attempts a
                // peer sees; the wait runs from the decision, which may be earlier than the line
                // (a close handshake runs between them).
                let since_decided = decided_at.elapsed();
                tracing::debug!(
                    ?wait,
                    ?since_decided,
                    "waiting before the next control channel attempt"
                );
                // Never before the close handshake ended: the attempt returns after it.
                tokio::select! {
                    biased;
                    () = stop.requested() => break,
                    () = tokio::time::sleep_until(decided_at + wait) => {}
                }
                backoff.after_wait();
                status.delay(backoff.delay());
            }
        }
    }
    status.phase(Phase::Stopped);
}

/// Reopens the ledger on a blocking task when it is poisoned (see
/// [`ReceivedJobs::reopen_if_poisoned`]).
async fn reopen_ledger(ledger: &ReceivedJobs) -> Result<bool, LedgerError> {
    let ledger = ledger.clone();
    tokio::task::spawn_blocking(move || ledger.reopen_if_poisoned())
        .await
        .unwrap_or(Err(LedgerError::Io(std::io::ErrorKind::Other)))
}

/// One attempt: the exchange, the upgrade and the connection. A stop before the 101 drops the
/// call; after it the connection closes with 1001.
async fn attempt(w: &Wiring, stop: &Stop, status: &StatusTx, warnings: &mut Warnings) -> Outcome {
    let failed = |how| Outcome::Failed {
        decided_at: Instant::now(),
        how,
        lived: false,
    };
    tracing::debug!("control channel attempt begins");
    status.phase(Phase::Exchange);
    let seams = exchange::Seams {
        dial: &*w.dial,
        signer: &*w.signer,
        random: w.random,
        verifier: &w.verifier,
        host: &w.host,
    };
    let token = tokio::select! {
        biased;
        () = stop.requested() => return Outcome::Stopped,
        token = exchange::token(&seams, warnings) => token,
    };
    let token = match token {
        Ok(token) => token,
        Err(how) => return failed(how),
    };
    status.phase(Phase::Upgrade);
    let upgraded = tokio::select! {
        biased;
        () = stop.requested() => return Outcome::Stopped,
        upgraded = channel::upgrade(w, &token) => upgraded,
    };
    // The token served this one request (D9).
    drop(token);
    let socket = match upgraded {
        Ok(socket) => socket,
        Err(error) if error.unproven => {
            warnings.unproven(error.class, error.status.unwrap_or_default());
            return failed(Fail::Cap);
        }
        Err(error) => {
            warnings.upgrade_failure(&error);
            return failed(Fail::Ord);
        }
    };
    status.phase(Phase::Hello);
    let mut state = SessionState {
        wiring: w,
        stop,
        status,
        warnings,
    };
    channel::serve(socket, &mut state).await
}
