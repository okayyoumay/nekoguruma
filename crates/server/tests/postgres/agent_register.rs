//! `ngr-agent register` against a real local-profile server (design 6.4, ADR-463, ADR-465,
//! ADR-470): the agent binary runs as a process with the plain-file key store
//! (`NGR_AGENT_KEY_STORE=file`) and its own `NGR_AGENT_STATE_DIR` and home per child, over a
//! throwaway PostgreSQL. Most tests run the server in the test's process and issue codes through
//! the server's own issuance path (`registration::issue`); one starts the `ngr-server` binary
//! through `ngr-server-harness` and issues its code with `ngr-server registration-code`, as a
//! hardware check does (ADR-514). Keys are made by the agent itself.
//!
//! `ngr-agent` belongs to another package, so the test asks Cargo for it
//! (`crates/agent/tests/support/ngr_agent_binary.rs`): it builds `-p agent --bin ngr-agent`, or
//! finds it up to date, and uses the path Cargo reports.
//!
//! A release agent has no plain-file store, so this module is compiled in debug builds only.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use ngr_server_harness::agent;
use ngr_server_harness::postgres::{TestPostgres, random_password};
use ngr_server_harness::process::KillOnDrop;
use server::registration::{self, IssueRequest};
use shared_crypto::{PublicKey, Signer};

use crate::redeem::World;

#[path = "../../../agent/tests/support/ngr_agent_binary.rs"]
pub(crate) mod ngr_agent_binary;

/// The registration record as the agent wrote it: the strict reader is the agent's own and is
/// tested there, so this reads the fields the test compares.
struct Record {
    agent_id: String,
    owner_id: String,
    preset: String,
    allow_remote: bool,
    server_origin: String,
    instruction_key_pem: String,
    instruction_key_id: String,
    agent_key_fingerprint: String,
    approval_port: u64,
}

impl Record {
    fn read(path: &Path) -> Result<Record, String> {
        let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
        let json: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        let object = json.as_object().ok_or("not an object")?;
        assert_eq!(object.len(), 9, "the record has its nine fields: {json}");
        let text = |name: &str| {
            json[name]
                .as_str()
                .map(str::to_owned)
                .ok_or(name.to_owned())
        };
        Ok(Record {
            agent_id: text("agent_id")?,
            owner_id: text("owner_id")?,
            preset: text("preset")?,
            allow_remote: json["allow_remote"].as_bool().ok_or("allow_remote")?,
            server_origin: text("server_origin")?,
            instruction_key_pem: text("instruction_key_pem")?,
            instruction_key_id: text("instruction_key_id")?,
            agent_key_fingerprint: text("agent_key_fingerprint")?,
            approval_port: json["approval_port"].as_u64().ok_or("approval_port")?,
        })
    }
}

/// One agent's surroundings: its home and its state directory.
pub(crate) struct AgentEnv {
    pub(crate) home: tempfile::TempDir,
    pub(crate) state: tempfile::TempDir,
}

impl AgentEnv {
    /// An environment whose installation file (user mode) names a server at port 1, which only
    /// `identity` uses; [`AgentEnv::install`] names the real one.
    pub(crate) fn new() -> AgentEnv {
        let env = AgentEnv {
            home: tempfile::tempdir().unwrap(),
            state: tempfile::tempdir().unwrap(),
        };
        env.install(1);
        env
    }

    /// Writes the installation file for the server at `port`: user mode, the loopback origin.
    pub(crate) fn install(&self, port: u16) {
        agent::install(self.home.path(), port);
    }

    pub(crate) fn command(&self, args: &[String]) -> Command {
        self.command_with(&ngr_agent_binary::ngr_agent_path(), args)
    }

    /// As [`AgentEnv::command`], running the agent executable `exe` (a copy of the built binary,
    /// for a test that needs files beside it).
    pub(crate) fn command_with(&self, exe: &Path, args: &[String]) -> Command {
        agent::command(exe, args, self.home.path(), self.state.path())
    }

    /// As [`AgentEnv::command`], for an agent whose capabilities report lists `vci` as loadable,
    /// so that the server delivers its jobs (ADR-521 item 6). The executable is a link to the
    /// built agent with a `workers` directory beside it holding a placeholder J2534 worker for
    /// the agent's own ABI, and a registration definition names `vci` with the agent's own file
    /// as its library: the report judges both from their files, and nothing is ever loaded or
    /// started from them, since the jobs of these tests name no document.
    pub(crate) fn command_offering(&self, vci: &str, args: &[String]) -> Command {
        let built = ngr_agent_binary::ngr_agent_path();
        let root = self.home.path().join("offer");
        let bin = root.join("bin");
        let exe = bin.join("ngr-agent");
        let definitions = root.join("definitions");
        if !exe.is_file() {
            std::fs::create_dir_all(&bin).unwrap();
            if std::fs::hard_link(&built, &exe).is_err() {
                std::fs::copy(&built, &exe).unwrap();
            }
            let abi = worker_host::abi::detect_file(&exe).unwrap_or_else(|error| {
                panic!("the agent at {} has no known ABI: {error}", exe.display())
            });
            let layout = worker_host::service::WorkerLayout {
                root: bin.join("workers"),
            };
            let worker = layout.binary_path(worker_host::service::ServiceKind::J2534V0404, abi);
            std::fs::create_dir_all(worker.parent().unwrap()).unwrap();
            std::fs::write(&worker, b"").unwrap();
            std::fs::create_dir_all(&definitions).unwrap();
            j2534_0404_mock::write_definition(&definitions, vci, &exe).unwrap();
        }
        let mut command = self.command_with(&exe, args);
        command.env("NGR_J2534_DEFINITION_DIR", &definitions);
        command
    }

    fn record(&self) -> PathBuf {
        self.state
            .path()
            .join("registration")
            .join("registration.v1.json")
    }
}

/// Runs `command` on a blocking thread with `input` on its standard input, so that the server's
/// tasks keep running while it does.
pub(crate) async fn run(mut command: Command, input: String) -> Output {
    tokio::task::spawn_blocking(move || {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let _ = stdin.write_all(input.as_bytes());
        drop(stdin);
        child.wait_with_output().unwrap()
    })
    .await
    .unwrap()
}

pub(crate) fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// The agent key's fingerprint; the first call creates the key.
pub(crate) async fn fingerprint(env: &AgentEnv) -> String {
    let args = agent::IDENTITY_ARGS.map(str::to_owned).to_vec();
    let output = run(env.command(&args), String::new()).await;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    agent::fingerprint_of(&output.stdout)
}

/// A code issued for the agent key `fingerprint`, and the server key ID it was issued under.
pub(crate) async fn issue(world: &World, fingerprint: &str) -> (String, String) {
    let request = IssueRequest::new("alice", "Bench PC", fingerprint, None).unwrap();
    let issued = registration::issue(&world.pool, &request).await.unwrap();
    (issued.code.as_str().to_owned(), issued.server_key_id)
}

/// The `register` arguments: the server is the one `env`'s installation file names, which this
/// points at the test's server, and `--server` is left out unless `extra` gives it.
fn register_args(env: &AgentEnv, world: &World, server_key: &str, extra: &[&str]) -> Vec<String> {
    env.install(world.server.addr.port());
    let mut args = agent::register_args(server_key);
    args.extend(extra.iter().map(|a| (*a).to_owned()));
    args
}

fn assert_exit(output: &Output, code: i32) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "stderr: {}",
        text(&output.stderr)
    );
}

async fn agents(world: &World) -> String {
    world.sql("SELECT count(*) FROM agents").await
}

fn record_exists(env: &AgentEnv) -> bool {
    Path::new(&env.record()).exists()
}

/// An installation file without `local_port` registers the listener's default port, 8099
/// (ADR-578). Nothing connects, so no listener takes the port.
#[tokio::test(flavor = "multi_thread")]
async fn an_installation_without_a_local_port_registers_the_default() {
    let world = World::new().await;
    world.add_operator("alice").await;
    let env = AgentEnv::new();
    let fingerprint = fingerprint(&env).await;
    let (code, server_key) = issue(&world, &fingerprint).await;
    let installation = env.home.path().join("agent.toml");
    env.install(world.server.addr.port());
    let text = std::fs::read_to_string(&installation).unwrap();
    let without: String = text
        .lines()
        .filter(|line| !line.starts_with("local_port"))
        .map(|line| format!("{line}\n"))
        .collect();
    assert_ne!(without, text);
    std::fs::write(&installation, without).unwrap();

    let output = run(
        env.command(&agent::register_args(&server_key)),
        format!("{code}\n"),
    )
    .await;
    assert_exit(&output, 0);
    let record = Record::read(&env.record()).expect("the record is stored and valid");
    assert_eq!(record.approval_port, 8099);
    assert_eq!(
        world.sql("SELECT approval_port::text FROM agents").await,
        "8099"
    );
}

/// A registration against the real server: the record matches what the server stored, and what
/// the agent printed matches the record.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_registers_with_a_code_and_stores_the_record() {
    let world = World::new().await;
    let (_tenant, owner) = world.add_operator("alice").await;
    let env = AgentEnv::new();
    let fingerprint = fingerprint(&env).await;
    let (code, server_key) = issue(&world, &fingerprint).await;

    // `--server` may repeat the installed origin; the other tests leave it out.
    let url = format!("http://127.0.0.1:{}", world.server.addr.port());
    let output = run(
        env.command(&register_args(
            &env,
            &world,
            &server_key,
            &["--server", &url],
        )),
        format!("{code}\n"),
    )
    .await;
    assert_exit(&output, 0);
    let printed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let record = Record::read(&env.record()).expect("the record is stored and valid");

    // The server stored one agent, with the key the agent holds and the ID the agent recorded.
    assert_eq!(agents(&world).await, "1");
    assert_eq!(
        record.agent_id,
        world.sql("SELECT id::text FROM agents").await
    );
    assert_eq!(record.owner_id, owner);
    assert_eq!(record.preset, "personal");
    assert!(!record.allow_remote);
    assert_eq!(record.agent_key_fingerprint, fingerprint);
    assert_eq!(record.instruction_key_id, server_key);
    // The installation file's local_port was sent and stored (ADR-578).
    let installed = std::fs::read_to_string(env.home.path().join("agent.toml")).unwrap();
    assert!(
        installed.contains(&format!("local_port = {}\n", record.approval_port)),
        "{installed}"
    );
    assert_eq!(
        world.sql("SELECT approval_port::text FROM agents").await,
        record.approval_port.to_string()
    );
    assert_eq!(
        record.server_origin,
        format!("http://127.0.0.1:{}", world.server.addr.port())
    );
    let pinned = PublicKey::from_spki_pem(&record.instruction_key_pem).unwrap();
    assert_eq!(pinned.fingerprint_hex(), world.key.key_id());
    assert_eq!(printed["agent_id"], record.agent_id.as_str());
    assert_eq!(printed["replaced"], false);
    assert!(!text(&output.stdout).contains(&code));
    assert!(!text(&output.stderr).contains(&code));

    world.finish().await;
}

/// The way a hardware check sets up a server it started (ADR-514): the `ngr-server` binary
/// started by `ngr-server-harness`, a local user added and a registration code issued through the
/// binary's own commands. The user logs in through the Web API, and the agent registers with the
/// code and records the server key the command printed.
#[tokio::test(flavor = "multi_thread")]
async fn a_user_and_a_code_made_through_the_binarys_commands_log_in_and_register() {
    let pg = TestPostgres::start();
    let dir = tempfile::tempdir().unwrap();
    let binaries = crate::support::binaries();
    let (child, port, _) =
        binaries.start_with(dir.path(), &pg, std::time::Duration::from_secs(30), |_| {});
    let _server = KillOnDrop::new(child);
    let config = dir.path().join("ngr-server.toml");
    let password = random_password();

    let operator = binaries.add_user(&config, "alice", "Alice", &["worker"], &password);
    let addr = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port));
    let cookie = ngr_server_harness::http::login(addr, "alice", &password).await;
    assert!(cookie.starts_with("ngr_session="), "{cookie}");

    let env = AgentEnv::new();
    let fingerprint = fingerprint(&env).await;
    let issued = binaries.registration_code(&config, "alice", "Bench PC", &fingerprint);
    env.install(port);
    let args: Vec<String> = [
        "register",
        "--mode",
        "user",
        "--server-key",
        &issued.server_key_id,
    ]
    .map(str::to_owned)
    .to_vec();
    let output = run(env.command(&args), format!("{}\n", issued.code)).await;
    assert_exit(&output, 0);
    let record = Record::read(&env.record()).expect("the record is stored and valid");
    // The expiry the command printed is a UTC time of the form `YYYY-MM-DDTHH:MM:SSZ`.
    let expiry = issued.expires_at.as_bytes();
    assert!(
        expiry.len() == 20
            && expiry[10] == b'T'
            && expiry[19] == b'Z'
            && issued.expires_at.as_str() > "2026-01-01T00:00:00Z",
        "{}",
        issued.expires_at
    );
    assert_eq!(record.owner_id, operator);
    assert_eq!(record.preset, "personal");
    assert!(!record.allow_remote);
    assert_eq!(
        PublicKey::from_spki_pem(&record.instruction_key_pem)
            .unwrap()
            .fingerprint_hex(),
        issued.server_key_id
    );
    assert_eq!(record.instruction_key_id, issued.server_key_id);
    assert_eq!(record.agent_key_fingerprint, fingerprint);
    assert_eq!(record.server_origin, format!("http://127.0.0.1:{port}"));
}

/// A wrong code and a reused one are refused (exit 1) and no record is written.
#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_or_reused_code_is_refused_and_writes_no_record() {
    let world = World::new().await;
    world.add_operator("alice").await;
    let env = AgentEnv::new();
    let fingerprint = fingerprint(&env).await;
    let (code, server_key) = issue(&world, &fingerprint).await;

    // A well-formed code that was never issued.
    let never = shared_crypto::registration::RegistrationCode::generate()
        .unwrap()
        .as_str()
        .to_owned();
    let output = run(
        env.command(&register_args(&env, &world, &server_key, &[])),
        never.clone(),
    )
    .await;
    assert_exit(&output, 1);
    assert!(text(&output.stderr).contains("refused: the code is wrong"));
    assert!(!record_exists(&env));
    assert!(!text(&output.stderr).contains(&never));

    // The issued code works once; the second use is refused and the first record stays.
    let ok = run(
        env.command(&register_args(&env, &world, &server_key, &[])),
        code.clone(),
    )
    .await;
    assert_exit(&ok, 0);
    let first = std::fs::read(env.record()).unwrap();
    let again = run(
        env.command(&register_args(&env, &world, &server_key, &["--replace"])),
        code.clone(),
    )
    .await;
    assert_exit(&again, 1);
    assert!(text(&again.stderr).contains("refused: the code is wrong"));
    assert_eq!(std::fs::read(env.record()).unwrap(), first);
    assert_eq!(agents(&world).await, "1");

    world.finish().await;
}

/// K3: a well-formed server key that is not this server's: the server refuses the proof (403,
/// exit 1) and no record is written.
#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_server_key_is_refused_and_writes_no_record() {
    let world = World::new().await;
    world.add_operator("alice").await;
    let env = AgentEnv::new();
    let fingerprint = fingerprint(&env).await;
    let (code, _server_key) = issue(&world, &fingerprint).await;
    let other = shared_crypto::SigningKey::generate()
        .unwrap()
        .public_key()
        .fingerprint_hex();

    let output = run(env.command(&register_args(&env, &world, &other, &[])), code).await;
    assert_exit(&output, 1);
    assert!(text(&output.stderr).contains("--server-key is not this server's"));
    assert!(!record_exists(&env));
    assert_eq!(agents(&world).await, "0");

    world.finish().await;
}

/// An existing record is kept (exit 5) without `--replace`, and a new one replaces it with it. The
/// server gives a fresh agent ID for every registration (ADR-461 Decision item 8).
#[tokio::test(flavor = "multi_thread")]
async fn an_existing_record_needs_replace_and_the_new_one_has_a_new_agent_id() {
    let world = World::new().await;
    world.add_operator("alice").await;
    let env = AgentEnv::new();
    let fingerprint = fingerprint(&env).await;

    let (code1, server_key) = issue(&world, &fingerprint).await;
    let first = run(
        env.command(&register_args(&env, &world, &server_key, &[])),
        code1,
    )
    .await;
    assert_exit(&first, 0);
    let old_bytes = std::fs::read(env.record()).unwrap();
    let old = Record::read(&env.record()).unwrap();

    // Without --replace: exit 5, and the unused code is not spent.
    let (code2, _) = issue(&world, &fingerprint).await;
    let refused = run(
        env.command(&register_args(&env, &world, &server_key, &[])),
        code2.clone(),
    )
    .await;
    assert_exit(&refused, 5);
    assert_eq!(std::fs::read(env.record()).unwrap(), old_bytes);
    assert_eq!(agents(&world).await, "1");

    // With --replace: the same code now registers, and the record is new.
    let replaced = run(
        env.command(&register_args(&env, &world, &server_key, &["--replace"])),
        code2,
    )
    .await;
    assert_exit(&replaced, 0);
    let printed: serde_json::Value = serde_json::from_slice(&replaced.stdout).unwrap();
    assert_eq!(printed["replaced"], true);
    let new = Record::read(&env.record()).unwrap();
    assert_ne!(new.agent_id, old.agent_id);
    assert_eq!(new.agent_key_fingerprint, old.agent_key_fingerprint);

    world.finish().await;
}
