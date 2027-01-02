//! The key's retry, the end of the session and the error mapping of `ngr-agent connect`, on a
//! paused clock. The whole
//! command is driven as a process by `tests/connect.rs`.

use crate::control::LogIntake;
use crate::deadline::Clock;
use std::io;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use futures_util::{SinkExt, StreamExt};
use sha2::Digest;
use shared_crypto::{Signer, SigningKey, offline_token as token_envelope};
use shared_proto::{AgentId, CONTROL_SUBPROTOCOL, OfflineKit, OfflineToken};
use tokio::io::AsyncWriteExt;
use tokio::time::Instant;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;

use super::*;
use crate::answer_proof::TestProver;
use crate::control::exchange::{CHALLENGE_PATH, SESSION_PATH};
use crate::fetch::store::hex;
use crate::identity::load_or_create;
use crate::identity::store::{MemoryStore, SecretName};
use crate::log_upload::NoLogUploads;
use crate::offline_kit::receive::NoOfflineKits;
use crate::offline_kit::tests::{document as test_document, kit as test_kit, read_program, sealed};
use crate::registration::record;
use crate::uploader::fake::{accept_with, json, proved_json};
use crate::vci_shell::{VciRoute, VciShellError};

const AGENT_ID: &str = "0194f0a2-7c3e-7d11-8a52-3f6f9b1c2d4e";

/// The origin the fixture's record names, which the installation file names too.
const RECORD_ORIGIN: &str = "http://127.0.0.1:1";

/// The state directories with a record naming `key`, as `open_in` wants them.
struct Dirs {
    dir: tempfile::TempDir,
}

impl Dirs {
    fn new(key: &AgentKey) -> Dirs {
        Dirs::of_server(
            key,
            RECORD_ORIGIN,
            &SigningKey::generate().unwrap().public_key(),
        )
    }

    /// A record of the server at `origin`, whose instruction key is `instruction`.
    fn of_server(key: &AgentKey, origin: &str, instruction: &PublicKey) -> Dirs {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("control")).unwrap();
        std::fs::create_dir(dir.path().join("registration")).unwrap();
        let record = Record {
            agent_id: AGENT_ID.to_owned(),
            owner_id: "owner-1".to_owned(),
            preset: "personal".to_owned(),
            allow_remote: false,
            server_origin: origin.to_owned(),
            instruction_key_pem: instruction.to_spki_pem(),
            instruction_key_id: instruction.fingerprint_hex(),
            agent_key_fingerprint: key.public_key().fingerprint_hex(),
            approval_port: None,
        };
        std::fs::write(
            dir.path().join("registration").join(record::RECORD_FILE),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        Dirs { dir }
    }

    fn open(&self) -> Result<control::Opened, ControlError> {
        self.open_for(RECORD_ORIGIN)
    }

    fn open_for(&self, origin: &str) -> Result<control::Opened, ControlError> {
        control::open_in(
            &self.dir.path().join("control"),
            &self.dir.path().join("registration"),
            &ServerOrigin::parse(origin).unwrap(),
        )
    }
}

/// The outbox of the record's agent in `dir`, as `run` opens it.
fn outbox_in(dir: &std::path::Path) -> control::SharedOutbox {
    let dir = dir.join("outbox");
    std::fs::create_dir_all(&dir).unwrap();
    control::SharedOutbox::new(Outbox::open_in(&dir, AGENT_ID).unwrap())
}

/// The issue-time mark of the record's agent in `dir`, as `run` opens it.
fn marks_in(dir: &std::path::Path) -> IssueMark {
    IssueMark::open_in(&dir.join("registration"), AGENT_ID).unwrap()
}

/// The received-jobs ledger of the record's agent in `dir`, as `run` opens it.
fn ledger_in(dir: &std::path::Path) -> ReceivedJobs {
    ReceivedJobs::open_in(&dir.join("registration"), AGENT_ID).unwrap()
}

/// The outcome record of the record's agent in `dir`, as `run` opens it.
fn outcomes_in(dir: &std::path::Path) -> crate::outcome_record::OutcomeRecord {
    crate::outcome_record::OutcomeRecord::open_in(&dir.join("registration"), AGENT_ID).unwrap()
}

/// The upload ledger of the record's agent in `dir`, as `run` opens it.
fn uploads_in(dir: &std::path::Path) -> uploader::SharedLedger {
    let dir = dir.join("uploads");
    std::fs::create_dir_all(&dir).unwrap();
    uploader::SharedLedger::new(UploadLedger::open_in(&dir, AGENT_ID).unwrap())
}

/// The real session over `dir`'s state, which dials the record's closed port.
fn start_session(
    opened: control::Opened,
    key: &AgentKey,
    dir: &std::path::Path,
) -> Result<Started, ControlError> {
    opened
        .start(
            key,
            Collaborators {
                intake: Arc::new(LogIntake),
                outbox: outbox_in(dir),
                marks: marks_in(dir),
                clock: Arc::new(SystemClock),
                ledger: ledger_in(dir),
                outcomes: outcomes_in(dir),
                log_uploads: Arc::new(NoLogUploads),
                offline_kits: Arc::new(NoOfflineKits),
                capabilities: Reporter::fixed(None),
            },
        )
        .map(Started::from)
}

fn unavailable() -> IdentityError {
    IdentityError::Unavailable("the key store is unavailable: test".to_owned())
}

fn some_key() -> AgentKey {
    let store = MemoryStore::new();
    let name = SecretName::agent_key(OperatingMode::User);
    let lock_dir = tempfile::tempdir().unwrap();
    load_or_create(
        &store,
        &name,
        &|| Ok(lock_dir.path().to_owned()),
        Duration::from_millis(100),
    )
    .unwrap()
}

/// A key as the store gives it on a later run: not created by this call.
fn existing_key() -> AgentKey {
    let store = MemoryStore::new();
    let name = SecretName::agent_key(OperatingMode::User);
    let lock_dir = tempfile::tempdir().unwrap();
    let load = || {
        load_or_create(
            &store,
            &name,
            &|| Ok(lock_dir.path().to_owned()),
            Duration::from_millis(100),
        )
        .unwrap()
    };
    assert!(load().created());
    load()
}

/// Calls `load` until it settles, with `stop` resolving after `stop_after`.
async fn retrying(
    load: impl Fn() -> Result<AgentKey, IdentityError> + Clone + Send + 'static,
    stop_after: Duration,
) -> Result<Option<AgentKey>, ConnectError> {
    let stop = tokio::time::sleep(stop_after);
    tokio::pin!(stop);
    load_key_retrying(load, stop.as_mut()).await
}

#[tokio::test(start_paused = true)]
async fn an_unavailable_store_is_tried_again_with_doubling_delays_until_the_stop() {
    let started = Instant::now();
    let times = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&times);
    let result = retrying(
        move || {
            seen.lock().unwrap().push(started.elapsed());
            Err(unavailable())
        },
        Duration::from_secs(100),
    )
    .await;
    assert!(matches!(result, Ok(None)));
    let secs: Vec<u64> = times.lock().unwrap().iter().map(|t| t.as_secs()).collect();
    // 0, +1, +2, +4, +8, +16, +32, then the cap: +60 would be 123, after the stop.
    assert_eq!(secs, [0, 1, 3, 7, 15, 31, 63]);
}

#[tokio::test(start_paused = true)]
async fn the_delay_stops_doubling_at_the_cap() {
    let started = Instant::now();
    let times = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&times);
    let result = retrying(
        move || {
            seen.lock().unwrap().push(started.elapsed());
            Err(unavailable())
        },
        Duration::from_secs(300),
    )
    .await;
    assert!(matches!(result, Ok(None)));
    let secs: Vec<u64> = times.lock().unwrap().iter().map(|t| t.as_secs()).collect();
    assert_eq!(secs, [0, 1, 3, 7, 15, 31, 63, 123, 183, 243]);
}

#[tokio::test(start_paused = true)]
async fn a_store_that_comes_back_gives_its_key() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&calls);
    let key = some_key();
    let fingerprint = key.public_key().fingerprint_hex();
    let slot = Arc::new(Mutex::new(Some(key)));
    let result = retrying(
        move || {
            if counted.fetch_add(1, Ordering::SeqCst) < 2 {
                Err(unavailable())
            } else {
                Ok(slot.lock().unwrap().take().unwrap())
            }
        },
        Duration::from_secs(100),
    )
    .await;
    let key = result.unwrap().expect("a key, not a stop");
    assert_eq!(key.public_key().fingerprint_hex(), fingerprint);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

#[tokio::test(start_paused = true)]
async fn the_other_store_errors_end_the_load_without_a_retry() {
    for (error, exit) in [
        (IdentityError::KeyUnusable("test", None), 4),
        (IdentityError::NoStore("test"), 1),
        (IdentityError::NotProvisioned, 1),
        (
            IdentityError::LocalFault("the creation lock cannot be used".to_owned()),
            3,
        ),
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        let error = Arc::new(Mutex::new(Some(error)));
        let result = retrying(
            move || {
                counted.fetch_add(1, Ordering::SeqCst);
                Err(error.lock().unwrap().take().unwrap())
            },
            Duration::from_secs(100),
        )
        .await;
        let error = result.unwrap_err();
        assert_eq!(error.exit_code(), exit, "{error}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}

/// A fault no retry fixes carries its reason, as `register` prints it.
#[test]
fn a_local_fault_is_exit_3_with_its_reason() {
    let mapped = identity_error(&IdentityError::LocalFault(
        "the state directory cannot be used: refused".to_owned(),
    ));
    assert_eq!(mapped.exit_code(), 3);
    assert!(mapped.to_string().contains("refused"), "{mapped}");
    let mapped = identity_error(&IdentityError::NoStore("the reason"));
    assert!(mapped.to_string().contains("the reason"), "{mapped}");
    let mapped = identity_error(&IdentityError::KeyUnusable("the other reason", None));
    assert!(mapped.to_string().contains("the other reason"), "{mapped}");
}

/// A creation lock held past its wait is tried again, and the warning names a fixed class.
#[tokio::test(start_paused = true)]
async fn a_busy_creation_lock_is_tried_again_and_the_class_is_named() {
    let log = crate::test_log::capture(tracing::Level::INFO);
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&calls);
    let key = some_key();
    let slot = Arc::new(Mutex::new(Some(key)));
    let result = retrying(
        move || {
            if counted.fetch_add(1, Ordering::SeqCst) < 1 {
                Err(IdentityError::CreationLockBusy)
            } else {
                Ok(slot.lock().unwrap().take().unwrap())
            }
        },
        Duration::from_secs(100),
    )
    .await;
    assert!(result.unwrap().is_some());
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let text = log.text();
    assert!(text.contains("creation lock"), "{text}");
    assert!(!text.contains("key store"), "{text}");
}

/// A stop during the key retry ends the command with 0 and both locks free again.
#[tokio::test(start_paused = true)]
async fn a_stop_during_the_key_retry_is_ok_and_frees_the_locks() {
    let log = crate::test_log::capture(tracing::Level::INFO);
    let dirs = Dirs::new(&some_key());
    let opened = dirs.open().unwrap();
    let result = run_opened(
        opened,
        || Err(unavailable()),
        |_, _| unreachable!("the uploader must not start"),
        |_, _| unreachable!("the session must not start"),
        STOP_BOUND,
        tokio::time::sleep(Duration::from_secs(5)),
    )
    .await;
    result.unwrap();
    let text = log.text();
    assert!(text.contains("stopped before it started"), "{text}");
    assert!(text.contains("key store"), "{text}");
    dirs.open().expect("the locks are free");
}

/// A job intake that ends without a stop ends the command with exit 3, which the unit restarts (a
/// panic is repaired by a restart): a session that went on would acknowledge jobs nothing runs.
#[tokio::test(start_paused = true)]
async fn an_intake_that_ends_on_its_own_is_exit_3() {
    let key = existing_key();
    let dirs = Dirs::new(&key);
    let opened = dirs.open().unwrap();
    let slot = Arc::new(Mutex::new(Some(key)));
    let result = run_opened(
        opened,
        move || Ok(slot.lock().unwrap().take().unwrap()),
        |record, key| uploader::start(record, key, uploads_in(dirs.dir.path())),
        |opened, key| {
            start_session(opened, key, dirs.dir.path()).map(|started| Started {
                intake: Some(intake::Handle::ended_for_test()),
                ..started
            })
        },
        STOP_BOUND,
        std::future::pending::<()>(),
    )
    .await;
    let error = result.unwrap_err();
    assert_eq!(error.exit_code(), 3);
    assert_eq!(error.to_string(), "the job intake ended unexpectedly");
    dirs.open().expect("the locks are free");
}

/// A session task that ends without a stop (a panic) is exit 1, not a process that stays up.
#[tokio::test(start_paused = true)]
async fn a_session_that_ends_on_its_own_is_exit_1() {
    let key = existing_key();
    let dirs = Dirs::new(&key);
    let opened = dirs.open().unwrap();
    let slot = Arc::new(Mutex::new(Some(key)));
    let result = run_opened(
        opened,
        move || Ok(slot.lock().unwrap().take().unwrap()),
        |record, key| uploader::start(record, key, uploads_in(dirs.dir.path())),
        |opened, key| {
            opened
                .start_panicking(
                    key,
                    outbox_in(dirs.dir.path()),
                    marks_in(dirs.dir.path()),
                    ledger_in(dirs.dir.path()),
                    outcomes_in(dirs.dir.path()),
                )
                .map(Started::from)
        },
        STOP_BOUND,
        std::future::pending::<()>(),
    )
    .await;
    let error = result.unwrap_err();
    assert_eq!(error.exit_code(), 1);
    assert_eq!(
        error.to_string(),
        "the control channel session ended unexpectedly"
    );
    dirs.open().expect("the locks are free");
}

/// An uploader that ends on its own (its ledger does not read back) is logged once at error level
/// and the session goes on: the command ends only by the stop, with 0 (ADR-493 item 10).
#[tokio::test(start_paused = true)]
async fn an_uploader_that_ends_on_its_own_does_not_end_the_session() {
    use crate::upload_ledger::Step;
    let log = crate::test_log::capture(tracing::Level::INFO);
    let key = existing_key();
    let dirs = Dirs::new(&key);
    let opened = dirs.open().unwrap();
    let slot = Arc::new(Mutex::new(Some(key)));
    // An append that lands and whose sync fails poisons the ledger; the file is then replaced by
    // one that does not read back, so the uploader's reopen ends it.
    let uploads_dir = dirs.dir.path().join("uploads");
    std::fs::create_dir_all(&uploads_dir).unwrap();
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let probe_armed = Arc::clone(&armed);
    let probe: crate::upload_ledger::Probe = Box::new(move |step| {
        if step == Step::AfterSync && probe_armed.load(Ordering::SeqCst) {
            Err(io::Error::other("scripted"))
        } else {
            Ok(())
        }
    });
    let ledger = uploader::SharedLedger::new(
        UploadLedger::open_with(&uploads_dir, AGENT_ID, probe).unwrap(),
    );
    armed.store(true, Ordering::SeqCst);
    let key_of = crate::journal::JobKey {
        job_id: shared_proto::JobId("0194f0a2-7c3e-7d11-8a52-3f6f9b1c2d4f".to_owned()),
        generation: 1,
    };
    ledger
        .enqueue_result(key_of, vec![1, 2, 3])
        .await
        .unwrap_err();
    std::fs::write(uploads_dir.join(AGENT_ID), b"not a ledger").unwrap();
    let result = run_opened(
        opened,
        move || Ok(slot.lock().unwrap().take().unwrap()),
        move |record, key| uploader::start(record, key, ledger),
        |opened, key| start_session(opened, key, dirs.dir.path()),
        STOP_BOUND,
        tokio::time::sleep(Duration::from_secs(5)),
    )
    .await;
    assert!(result.is_ok(), "{result:?}");
    let text = log.text();
    assert_eq!(text.matches("the uploader ended").count(), 1, "{text}");
    assert!(!text.contains("uploader stopped"), "{text}");
    assert!(text.contains("control channel session stopped"), "{text}");
    dirs.open().expect("the locks are free");
}

/// A record or a key the session would refuse starts neither the uploader nor the session: a
/// record with an instruction key that does not parse does not open (exit 1), and a key that is not
/// the record's is exit 1 before the uploader starts, with nothing sent.
#[tokio::test(start_paused = true)]
async fn a_record_or_key_the_session_refuses_starts_neither_task() {
    let key = existing_key();
    let dirs = Dirs::new(&some_key());
    let opened = dirs.open().unwrap();
    let slot = Arc::new(Mutex::new(Some(key)));
    let result = run_opened(
        opened,
        move || Ok(slot.lock().unwrap().take().unwrap()),
        |_, _| unreachable!("the uploader must not start"),
        |_, _| unreachable!("the session must not start"),
        STOP_BOUND,
        std::future::pending::<()>(),
    )
    .await;
    assert_eq!(result.unwrap_err().exit_code(), 1);
    dirs.open().expect("the locks are free");

    let file = dirs
        .dir
        .path()
        .join("registration")
        .join(record::RECORD_FILE);
    let mut json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    json["instruction_key_pem"] = "not a key".into();
    std::fs::write(&file, serde_json::to_vec(&json).unwrap()).unwrap();
    let Err(error) = dirs.open() else {
        panic!("the record does not open");
    };
    assert_eq!(control_error(&error).exit_code(), 1);
}

/// A stop stops both tasks: the uploader's stop is logged once, no timeout is, and its ledger's
/// lock is free afterwards.
#[tokio::test(start_paused = true)]
async fn a_stop_stops_the_uploader_and_frees_its_ledger() {
    let log = crate::test_log::capture(tracing::Level::INFO);
    let key = existing_key();
    let dirs = Dirs::new(&key);
    let opened = dirs.open().unwrap();
    let slot = Arc::new(Mutex::new(Some(key)));
    let ledger = uploads_in(dirs.dir.path());
    let result = run_opened(
        opened,
        move || Ok(slot.lock().unwrap().take().unwrap()),
        move |record, key| uploader::start(record, key, ledger),
        |opened, key| start_session(opened, key, dirs.dir.path()),
        STOP_BOUND,
        tokio::time::sleep(Duration::from_secs(5)),
    )
    .await;
    assert!(result.is_ok(), "{result:?}");
    let text = log.text();
    assert_eq!(text.matches("uploader stopped").count(), 1, "{text}");
    assert!(!text.contains("did not stop in time"), "{text}");
    UploadLedger::open_in(&dirs.dir.path().join("uploads"), AGENT_ID)
        .expect("the uploader released the ledger");
}

/// An uploader that cannot stop in time (a ledger write stalled) is waited for 10 seconds at most:
/// the warning is logged and the command still ends with 0.
#[tokio::test]
async fn an_uploader_that_does_not_stop_is_waited_for_at_most_the_bound() {
    use crate::upload_ledger::Step;
    let log = crate::test_log::capture(tracing::Level::INFO);
    let key = existing_key();
    let dirs = Dirs::new(&key);
    let opened = dirs.open().unwrap();
    let slot = Arc::new(Mutex::new(Some(key)));
    let uploads_dir = dirs.dir.path().join("uploads");
    std::fs::create_dir_all(&uploads_dir).unwrap();
    // The first enqueue stalls inside the ledger, holding its lock; the uploader's first pass
    // waits for it.
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    let entered_tx = Mutex::new(entered_tx);
    let probe: crate::upload_ledger::Probe = Box::new(move |step| {
        if step == Step::BeforeWrite {
            let _ = entered_tx.lock().unwrap().send(());
            let _ = release_rx.lock().unwrap().recv();
        }
        Ok(())
    });
    let ledger = uploader::SharedLedger::new(
        UploadLedger::open_with(&uploads_dir, AGENT_ID, probe).unwrap(),
    );
    let stalled = ledger.clone();
    let job = crate::journal::JobKey {
        job_id: shared_proto::JobId("0194f0a2-7c3e-7d11-8a52-3f6f9b1c2d4f".to_owned()),
        generation: 1,
    };
    let enqueue = tokio::spawn(async move { stalled.enqueue_result(job, vec![1, 2, 3]).await });
    tokio::task::spawn_blocking(move || entered_rx.recv().unwrap())
        .await
        .unwrap();
    let result = run_opened(
        opened,
        move || Ok(slot.lock().unwrap().take().unwrap()),
        move |record, key| uploader::start(record, key, ledger),
        |opened, key| start_session(opened, key, dirs.dir.path()),
        Duration::from_millis(200),
        tokio::time::sleep(Duration::from_millis(100)),
    )
    .await;
    assert!(result.is_ok(), "{result:?}");
    let text = log.text();
    assert!(text.contains("did not stop in time"), "{text}");
    assert!(!text.contains("uploader stopped"), "{text}");
    release_tx.send(()).unwrap();
    enqueue.await.unwrap().unwrap();
}

/// A lookup that names no VCI: no job is offered.
struct NoVcis;

impl VciLookup for NoVcis {
    fn find(&self, vci: &str) -> Result<VciRoute, VciShellError> {
        Err(VciShellError::UnknownVci {
            vci: vci.to_owned(),
        })
    }
}

/// A server on a real listener: it proves the exchange and the upgrade, says hello, sends the
/// control message `offer` and gives the answer to it through the returned channel.
async fn kit_server(
    instruction: Arc<SigningKey>,
    offer: impl FnOnce(&str) -> String + Send + 'static,
) -> (String, tokio::sync::oneshot::Receiver<serde_json::Value>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let prover = Arc::new(TestProver::new(instruction, &origin, AGENT_ID));
    let offer = offer(&origin);
    let (answered, answer) = tokio::sync::oneshot::channel();
    let answered = Arc::new(Mutex::new(Some((offer, answered))));
    tokio::spawn(accept_with(
        listener,
        || None,
        move |seen, mut stream| {
            let prover = Arc::clone(&prover);
            let answered = Arc::clone(&answered);
            async move {
                let line = seen.request_line().to_owned();
                if line.contains(CHALLENGE_PATH) {
                    let body = format!(r#"{{"challenge":"{}"}}"#, STANDARD.encode([7u8; 32]));
                    let _ = stream.write_all(&json(200, &body)).await;
                } else if line.contains(SESSION_PATH) {
                    let body = format!(
                        r#"{{"token":"{}","expiresInSecs":300}}"#,
                        STANDARD.encode([1u8; 32])
                    );
                    let _ = stream
                        .write_all(&proved_json(&prover, &seen, 200, &body))
                        .await;
                } else {
                    // The upgrade of the control channel.
                    let target = line.split(' ').nth(1).unwrap();
                    let proof = prover.proof_of_request(
                        "GET",
                        target,
                        seen.header("ngr-nonce").as_deref(),
                        &[],
                        101,
                        &[],
                    );
                    let accept =
                        derive_accept_key(seen.header("sec-websocket-key").unwrap().as_bytes());
                    let head = format!(
                        "HTTP/1.1 101 X\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
                         Sec-WebSocket-Accept: {accept}\r\n\
                         Sec-WebSocket-Protocol: {CONTROL_SUBPROTOCOL}\r\n\
                         Ngr-Server-Proof: {proof}\r\n\r\n"
                    );
                    stream.write_all(head.as_bytes()).await.unwrap();
                    let mut ws = WebSocketStream::from_raw_socket(stream, Role::Server, None).await;
                    let Some((offer, answered)) = answered.lock().unwrap().take() else {
                        return;
                    };
                    let hello = r#"{"type":"hello","heartbeatSecs":20}"#;
                    ws.send(Message::text(hello)).await.unwrap();
                    ws.send(Message::text(offer)).await.unwrap();
                    while let Some(Ok(message)) = ws.next().await {
                        let Message::Text(text) = message else {
                            continue;
                        };
                        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                        if value["type"] == "offlineKitAnswer" {
                            let _ = answered.send(value);
                            break;
                        }
                    }
                    // Held open until the agent stops.
                    while let Some(Ok(_)) = ws.next().await {}
                }
            }
        },
    ));
    (origin, answer)
}

/// A kit offered over the control channel to the session and intake `connect` starts is fetched
/// for, judged, kept and answered `accepted`.
#[tokio::test]
async fn a_kit_offered_to_the_connected_agent_is_accepted() {
    let instruction = Arc::new(SigningKey::generate().unwrap());
    let document = test_document(Some(&read_program()));
    let digest: [u8; 32] = sha2::Sha256::digest(&document).into();
    let now = SystemClock.now_unix();
    let good = OfflineKit {
        agent_id: AgentId(AGENT_ID.to_owned()),
        operator_id: "owner-1".to_owned(),
        issued_at: now,
        expires_at: now + 3600,
        ..test_kit(vec![digest])
    };
    let token = OfflineToken::for_kit(&good).encode().unwrap();
    let offer = serde_json::json!({
        "type": "offlineKit",
        "kitId": good.kit_id,
        "kit": STANDARD.encode(sealed(&instruction, &good)),
        "offlineToken": STANDARD.encode(token_envelope::seal(&*instruction, &token).unwrap()),
    })
    .to_string();
    let server_key = instruction.public_key();
    let (origin, answer) = kit_server(instruction, move |_| offer).await;

    let key = existing_key();
    let dirs = Dirs::of_server(&key, &origin, &server_key);
    let state = dirs.dir.path();
    let objects_dir = state.join("objects");
    std::fs::create_dir(&objects_dir).unwrap();
    let objects = ObjectStore::open_in(&objects_dir).unwrap();
    // The document is cached, so the fetch needs no object server.
    std::fs::write(objects_dir.join("documents").join(hex(&digest)), &document).unwrap();
    let registration = state.join("registration");
    let marks = marks_in(state);
    let kits = KitStore::open_in(
        &registration,
        AGENT_ID,
        server_key,
        marks.clone(),
        Arc::new(SystemClock),
    )
    .unwrap();
    let kits = Arc::new(kits);
    let uploads = uploads_in(state);
    let (ledger, held) = ReceivedJobs::open_held_in(&registration, AGENT_ID, |_, _| false).unwrap();
    let parts = SessionParts {
        mode: OperatingMode::User,
        held,
        ledger,
        attempts: ResumeAttempts::open_in(&registration, AGENT_ID).unwrap(),
        decisions: OnSiteDecisions::open_in(&registration, AGENT_ID).unwrap(),
        outbox: outbox_in(state),
        marks,
        uploads: uploads.clone(),
        outcomes: outcomes_in(state),
        objects,
        kits: Arc::clone(&kits),
        vcis: Arc::new(NoVcis),
        workers: Arc::new(LaunchedWorkers),
        capabilities: Reporter::fixed(None),
        listener_port: None,
    };
    let (seen, outcome) = tokio::sync::oneshot::channel();
    let slot = Arc::new(Mutex::new(Some(key)));
    let result = run_opened(
        dirs.open_for(&origin).unwrap(),
        move || Ok(slot.lock().unwrap().take().unwrap()),
        move |record, key| uploader::start(record, key, uploads),
        |opened, key| start_session_and_intake(opened, key, parts),
        STOP_BOUND,
        async {
            let answer = tokio::time::timeout(Duration::from_secs(30), answer).await;
            let _ = seen.send(answer);
        },
    )
    .await;
    assert!(result.is_ok(), "{result:?}");
    let answer = outcome.await.unwrap().expect("an answer in time").unwrap();
    assert_eq!(answer["outcome"], "accepted", "{answer}");
    let kept = kits.held().unwrap().expect("the kit is kept");
    assert_eq!(kept.kit().kit().kit_id, good.kit_id);
}

/// Names every kit store error, so that a new one fails to compile here until it is given an exit.
fn kit_store_error_is_listed(error: &KitStoreError) {
    match error {
        KitStoreError::Io(_)
        | KitStoreError::State(_)
        | KitStoreError::Corrupt(..)
        | KitStoreError::Unopenable { .. }
        | KitStoreError::Mark(_)
        | KitStoreError::ForeignMark
        | KitStoreError::InUse
        | KitStoreError::BadAgentId => {}
    }
}

#[test]
fn every_kit_store_error_has_the_documented_exit() {
    let cases = [
        (KitStoreError::InUse, 3, "another process"),
        (KitStoreError::BadAgentId, 1, "register --replace"),
        (KitStoreError::ForeignMark, 1, "register --replace"),
        (
            KitStoreError::Corrupt("the kit file", None),
            1,
            "register --replace",
        ),
        (
            KitStoreError::Io(io::Error::other("the disk went away")),
            3,
            "the disk went away",
        ),
        (
            KitStoreError::State(crate::state::StateDirError::new("no state directory here")),
            3,
            "no state directory here",
        ),
        (
            KitStoreError::Unopenable {
                code: "badSignature",
                source: None,
            },
            3,
            "badSignature",
        ),
        (
            KitStoreError::Mark(crate::deadline::MarkError::Io(
                io::ErrorKind::PermissionDenied,
            )),
            3,
            "PermissionDenied",
        ),
    ];
    for (error, _, _) in &cases {
        kit_store_error_is_listed(error);
    }
    assert_eq!(cases.len(), 8, "one case per kit store error");
    for (error, exit, says) in cases {
        let mapped = kit_store_error(&error);
        assert_eq!(mapped.exit_code(), exit, "{mapped}");
        assert!(mapped.to_string().contains(says), "{error:?}: {mapped}");
    }
}

#[test]
fn every_control_error_has_the_documented_exit() {
    let record = RecordError::Json(serde_json::from_str::<u8>("").unwrap_err());
    for (error, exit) in [
        (
            ControlError::Record(RecordError::Io(io::ErrorKind::PermissionDenied)),
            3,
        ),
        (ControlError::Record(RecordError::NotARecord), 1),
        (ControlError::AlreadyRunning, 3),
        (ControlError::RegistrationRunning, 3),
        (ControlError::Lock("x".to_owned()), 3),
        (ControlError::NotRegistered, 1),
        (ControlError::Record(record), 1),
        (ControlError::KeyMismatch, 1),
        (ControlError::ServerMismatch, 1),
    ] {
        let mapped = control_error(&error);
        assert_eq!(mapped.exit_code(), exit, "{mapped}");
    }
    assert!(
        control_error(&ControlError::NotRegistered)
            .to_string()
            .contains("not registered")
    );
    // A record that cannot be read for an I/O reason does not say to register again.
    let unreadable = control_error(&ControlError::Record(RecordError::Io(
        io::ErrorKind::PermissionDenied,
    )))
    .to_string();
    assert!(unreadable.contains("PermissionDenied"), "{unreadable}");
    assert!(!unreadable.contains("register again"), "{unreadable}");
    assert!(
        control_error(&ControlError::KeyMismatch)
            .to_string()
            .contains("register again")
    );
    // H3: a record for another server says to register again, and names no origin.
    let mismatch = control_error(&ControlError::ServerMismatch).to_string();
    assert!(mismatch.contains("register again"), "{mismatch}");
    assert!(mismatch.contains("register --replace"), "{mismatch}");
    assert!(!mismatch.contains("127.0.0.1"), "{mismatch}");
}

/// ADR-478: an outbox that does not read back is exit 1 with the advice to register again; the
/// other failures to open it are exit 3, and none names a path.
#[test]
fn every_outbox_error_has_the_documented_exit() {
    for (error, exit) in [
        (OutboxError::Corrupt("a bad frame", None), 1),
        (OutboxError::BadAgentId, 1),
        (OutboxError::InUse, 3),
        (
            OutboxError::Io(io::Error::from(io::ErrorKind::PermissionDenied)),
            3,
        ),
        (OutboxError::Poisoned, 3),
    ] {
        let mapped = outbox_error(&error);
        assert_eq!(mapped.exit_code(), exit, "{mapped}");
    }
    assert!(
        outbox_error(&OutboxError::Corrupt("x", None))
            .to_string()
            .contains("register again")
    );
}

/// ADR-486: an issue-time mark that does not read back is exit 1 with the advice to register
/// again; the other failures to open it are exit 3, and none names a path.
#[test]
fn every_mark_error_has_the_documented_exit() {
    for (error, exit) in [
        (MarkError::Corrupt("a bad file", None), 1),
        (MarkError::BadAgentId, 1),
        (MarkError::InUse, 3),
        (MarkError::Io(io::ErrorKind::PermissionDenied), 3),
    ] {
        let mapped = mark_error(&error);
        assert_eq!(mapped.exit_code(), exit, "{mapped}");
    }
    assert!(
        mark_error(&MarkError::Corrupt("x", None))
            .to_string()
            .contains("register again")
    );
    assert!(
        !mark_error(&MarkError::Io(io::ErrorKind::PermissionDenied))
            .to_string()
            .contains("register again")
    );
}

/// A corrupt mark file does not open, whatever the outbox did, and a second store of the same
/// directory (a session still running) is in use, which is exit 3.
#[test]
fn a_corrupt_mark_file_does_not_open_and_one_in_use_is_exit_3() {
    let key = existing_key();
    let dirs = Dirs::new(&key);
    let registration = dirs.dir.path().join("registration");
    let file = registration.join(format!("{AGENT_ID}.issue-mark.v1.json"));
    std::fs::write(&file, b"not a mark").unwrap();
    let error =
        IssueMark::open_in(&registration, AGENT_ID).expect_err("a corrupt file does not open");
    assert!(matches!(error, MarkError::Corrupt(..)), "{error}");
    assert_eq!(mark_error(&error).exit_code(), 1);
    std::fs::remove_file(&file).unwrap();
    let first = IssueMark::open_in(&registration, AGENT_ID).unwrap();
    let error = IssueMark::open_in(&registration, AGENT_ID).expect_err("a second store is in use");
    assert_eq!(mark_error(&error).exit_code(), 3);
    drop(first);
}

/// A corrupt outbox file ends `connect` with exit 1 before any key is loaded, and both locks are
/// released. The real `run` is not used (it reads the state directory of the mode), so the same
/// two steps are run here.
#[test]
fn a_corrupt_outbox_file_does_not_open_and_maps_to_exit_1() {
    let key = existing_key();
    let dirs = Dirs::new(&key);
    let outbox_dir = dirs.dir.path().join("outbox");
    std::fs::create_dir_all(&outbox_dir).unwrap();
    std::fs::write(
        outbox_dir.join(format!("{AGENT_ID}.outbox")),
        b"not an outbox",
    )
    .unwrap();
    let opened = dirs.open().unwrap();
    let error = Outbox::open_in(&outbox_dir, &opened.record().agent_id)
        .expect_err("a corrupt file does not open");
    assert!(matches!(error, OutboxError::Corrupt(..)), "{error}");
    assert_eq!(outbox_error(&error).exit_code(), 1);
    drop(opened);
    dirs.open().expect("the locks are free");
}

/// ADR-513 item 14: the resume-attempts file's open errors map as its siblings' do, and the text
/// names the file.
#[test]
fn every_resume_attempts_error_has_the_documented_exit() {
    for (error, exit) in [
        (AttemptError::Corrupt("a bad file", None), 1),
        (AttemptError::BadAgentId, 1),
        (AttemptError::InUse, 3),
        (AttemptError::Io(io::ErrorKind::PermissionDenied), 3),
        (AttemptError::Poisoned, 3),
    ] {
        let mapped = attempts_error(&error);
        assert_eq!(mapped.exit_code(), exit, "{mapped}");
    }
    let corrupt = attempts_error(&AttemptError::Corrupt("x", None)).to_string();
    assert!(corrupt.contains("resume-attempts file") && corrupt.contains("register again"));
    assert!(
        !attempts_error(&AttemptError::Io(io::ErrorKind::PermissionDenied))
            .to_string()
            .contains("register again")
    );
}

/// ADR-564: a failure to open the on-site decisions file exits as its siblings' does, and the text
/// names the file.
#[test]
fn every_on_site_decisions_error_has_the_documented_exit() {
    for (error, exit) in [
        (DecisionFileError::Corrupt("a bad file", None), 1),
        (DecisionFileError::BadAgentId, 1),
        (DecisionFileError::InUse, 3),
        (DecisionFileError::Io(io::ErrorKind::PermissionDenied), 3),
        (DecisionFileError::Poisoned, 3),
    ] {
        let mapped = decisions_error(&error);
        assert_eq!(mapped.exit_code(), exit, "{mapped}");
    }
    let corrupt = decisions_error(&DecisionFileError::Corrupt("x", None)).to_string();
    assert!(corrupt.contains("on-site decisions file") && corrupt.contains("register again"));
}

/// ADR-489: a received-jobs ledger that does not read back is exit 1 with the advice to register
/// again; the other failures to open it are exit 3, and none names a path.
#[test]
fn every_ledger_error_has_the_documented_exit() {
    for (error, exit) in [
        (LedgerError::Corrupt("a bad file", None), 1),
        (LedgerError::BadAgentId, 1),
        (LedgerError::InUse, 3),
        (LedgerError::Io(io::ErrorKind::PermissionDenied), 3),
        (LedgerError::Poisoned, 3),
    ] {
        let mapped = ledger_error(&error);
        assert_eq!(mapped.exit_code(), exit, "{mapped}");
    }
    assert!(
        ledger_error(&LedgerError::Corrupt("x", None))
            .to_string()
            .contains("register again")
    );
    assert!(
        !ledger_error(&LedgerError::Io(io::ErrorKind::PermissionDenied))
            .to_string()
            .contains("register again")
    );
}

#[test]
fn every_upload_ledger_error_has_the_documented_exit() {
    for (error, exit) in [
        (UploadLedgerError::Corrupt("a bad file", None), 1),
        (UploadLedgerError::BadAgentId, 1),
        (UploadLedgerError::InUse, 3),
        (
            UploadLedgerError::Io(io::ErrorKind::PermissionDenied.into()),
            3,
        ),
        (UploadLedgerError::Poisoned, 3),
    ] {
        let mapped = upload_ledger_error(&error);
        assert_eq!(mapped.exit_code(), exit, "{mapped}");
    }
    assert!(
        upload_ledger_error(&UploadLedgerError::Corrupt("x", None))
            .to_string()
            .contains("register again")
    );
}

/// A corrupt ledger file does not open and maps to exit 1 and is left as it is; a second store of
/// the same directory (a session still running) is in use, which is exit 3.
#[test]
fn a_corrupt_ledger_file_does_not_open_and_one_in_use_is_exit_3() {
    let key = existing_key();
    let dirs = Dirs::new(&key);
    let registration = dirs.dir.path().join("registration");
    let file = registration.join(format!("{AGENT_ID}.received-jobs.v1"));
    std::fs::write(&file, b"not a ledger").unwrap();
    let error =
        ReceivedJobs::open_in(&registration, AGENT_ID).expect_err("a corrupt file does not open");
    assert!(matches!(error, LedgerError::Corrupt(..)), "{error}");
    assert_eq!(ledger_error(&error).exit_code(), 1);
    assert_eq!(
        std::fs::read(&file).unwrap(),
        b"not a ledger",
        "not repaired"
    );
    std::fs::remove_file(&file).unwrap();
    let first = ReceivedJobs::open_in(&registration, AGENT_ID).unwrap();
    let error =
        ReceivedJobs::open_in(&registration, AGENT_ID).expect_err("a second store is in use");
    assert_eq!(ledger_error(&error).exit_code(), 3);
    drop(first);
}

/// The agent's lookup takes its locks in the installation file's `lock_dir`, which a job must
/// not make (ADR-532).
#[cfg(debug_assertions)]
#[test]
fn the_lookup_takes_its_locks_in_the_installed_lock_dir() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("installed-locks");
    std::fs::create_dir(&dir).unwrap();
    let lookup = agent_lookup(
        OperatingMode::User,
        Some(&dir),
        &ngr_library_resolver::Policy::system().trusting_current_user(),
        &[],
    )
    .unwrap();
    let route = lookup.route(crate::launch::Api::J2534);
    assert_eq!(route.locks.path(), dir);
    assert_eq!(
        route.locks.policy(),
        crate::guards::DirPolicy::MustExist,
        "a job must not make the installer's directory"
    );
}

/// An installed `lock_dir` that a regular user could replace, here through the directory above
/// it, ends the lookup with exit 1 (ADR-535).
#[cfg(all(unix, debug_assertions))]
#[test]
fn an_untrusted_installed_lock_dir_ends_the_lookup_with_exit_1() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let outer = temp.path().join("outer");
    let dir = outer.join("locks");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&outer, std::fs::Permissions::from_mode(0o777)).unwrap();
    let error = agent_lookup(
        OperatingMode::User,
        Some(&dir),
        &ngr_library_resolver::Policy::system().trusting_current_user(),
        &[],
    )
    .unwrap_err();
    assert_eq!(error.exit(), Exit::CannotConnect);
}

/// An installed `lock_dir` that is not there ends the lookup with exit 1, and is not made.
#[test]
fn a_missing_installed_lock_dir_ends_the_lookup_with_exit_1() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("not-there");
    let error = agent_lookup(
        OperatingMode::User,
        Some(&dir),
        &ngr_library_resolver::Policy::system(),
        &[],
    )
    .unwrap_err();
    assert_eq!(error.exit(), Exit::CannotConnect);
    assert!(!dir.exists());
}

/// The end of the Windows session stops `connect`, and the window holds `WM_ENDSESSION` until the
/// stop is done: the message is sent once the session has started, and returns only after
/// `run_opened` has dropped the stop future, which it does when the session's Close and the waits
/// for its tasks are over (design 6.5, ADR-548). Real time, since the message is sent from a
/// thread of its own.
#[cfg(windows)]
#[tokio::test]
#[expect(
    unsafe_code,
    reason = "the test sends the window the session-end message through user32"
)]
async fn the_end_of_the_windows_session_stops_and_is_held_until_the_stop_is_done() {
    use std::time::Instant as Real;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        ENDSESSION_LOGOFF, SendMessageW, WM_ENDSESSION,
    };

    /// The stop future, marking the moment it is dropped, before the window is released.
    struct Marked {
        stop: super::WindowsStop,
        dropped: Arc<Mutex<Option<Real>>>,
    }
    impl Future for Marked {
        type Output = ();
        fn poll(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<()> {
            std::pin::Pin::new(&mut self.stop).poll(cx)
        }
    }
    impl Drop for Marked {
        fn drop(&mut self) {
            // The fields, the window's guard among them, are dropped after this.
            *self.dropped.lock().unwrap() = Some(Real::now());
        }
    }

    let log = crate::test_log::capture(tracing::Level::INFO);
    let key = existing_key();
    let dirs = Dirs::new(&key);
    let opened = dirs.open().unwrap();
    let slot = Arc::new(Mutex::new(Some(key)));
    let ledger = uploads_in(dirs.dir.path());
    let session_end = crate::session_end::SessionEnd::watch().unwrap();
    let address = session_end.window() as isize;
    let logoff = isize::try_from(ENDSESSION_LOGOFF).unwrap();
    let dropped = Arc::new(Mutex::new(None));
    let stop = Marked {
        stop: super::windows_stop(std::future::pending(), session_end),
        dropped: Arc::clone(&dropped),
    };
    let (returned_tx, returned_rx) = std::sync::mpsc::channel();
    let mut held = None;
    let result = run_opened(
        opened,
        move || Ok(slot.lock().unwrap().take().unwrap()),
        move |record, key| uploader::start(record, key, ledger),
        |opened, key| {
            let started = start_session(opened, key, dirs.dir.path());
            // The session and the uploader run: the end of the session comes now.
            held = Some(Real::now());
            std::thread::spawn(move || {
                // SAFETY: a window of this process, alive until the stop future is dropped; the
                // message carries no pointer.
                unsafe { SendMessageW(address as _, WM_ENDSESSION, 1, logoff) };
                let _ = returned_tx.send(Real::now());
            });
            started
        },
        STOP_BOUND,
        stop,
    )
    .await;
    assert!(result.is_ok(), "{result:?}");
    let text = log.text();
    assert_eq!(text.matches("uploader stopped").count(), 1, "{text}");
    let returned = returned_rx
        .recv_timeout(crate::session_end::END_WAIT * 2)
        .expect("WM_ENDSESSION did not return");
    let dropped = dropped
        .lock()
        .unwrap()
        .expect("the stop future was not dropped");
    let held = held.expect("the session did not start");
    assert!(
        returned >= dropped,
        "WM_ENDSESSION returned before the stop was done, or the stop took longer than the wait"
    );
    assert!(
        returned - held < crate::session_end::END_WAIT,
        "WM_ENDSESSION was held past the wait"
    );
}
