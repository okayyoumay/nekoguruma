//! A whole server for the browser tests: a throwaway PostgreSQL, `ngr-server` with the pinned
//! RustFS as its object server and a UI directory, one operator with the roles `worker`,
//! `actuatorTester` and `admin` to sign in as, a second with the role `worker` alone, a real
//! agent with the simulators, three stored documents and three more agents (ADR-572, ADR-575,
//! ADR-582).
//!
//! The real agent is a debug `ngr-agent` registered and connected as a process, whose J2534
//! worker loads `sim-vci` with a simulated ECU behind it. The stored documents are told apart by
//! variant name. Two are acquisitions: `sim` reads the ECU's VIN and one other identifier and
//! ends, and `sim-wait` reads the VIN and then waits two minutes, so that a test can cancel a job
//! the agent is running. `sim-actuator` has the program of `sim` marked an actuator test, so that
//! a job of it waits for on-site approval. The second operator is on no agent's allow-list and has
//! the same password. The three other agents are rows written
//! straight into the database, with no agent process behind them, so all offline. Two list the
//! operator as an allowed user and one does not (design 6.6).
//!
//! `ngr-e2e-server --server-bin <ngr-server> --ui-dir <dir> --port <port> --agent-bin <ngr-agent>
//! --worker-bin <j2534-0404-service> --sim-vci <cdylib> --ecu-config <file>`, with the operator's
//! password in `NGR_E2E_PASSWORD` and the RustFS binary in `NGR_TEST_RUSTFS_BIN`. Once the real
//! agent is listed online with the simulated VCI loadable, it prints `NGR_E2E_READY <origin>` as
//! the one line of its standard output, and it runs until a stop signal (SIGINT, SIGTERM) or the
//! end of its standard input, then stops everything it started. It fails when the server or the
//! agent ends by itself. Killed outright (SIGKILL), it leaves `ngr-server`, RustFS and
//! PostgreSQL running; on Linux the agent ends with it.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use ngr_server_harness::agent::{self, Connected, Layout};
use ngr_server_harness::http::{exchange, login, put_document, request};
use ngr_server_harness::postgres::TestPostgres;
use ngr_server_harness::process::{KillOnDrop, log_tail, wait_output};
use ngr_server_harness::server::{ServerBinary, rustfs_bin};
use ngr_server_harness::sim_worker;

use diag_ir::{Op, Program};

const USAGE: &str = "usage: ngr-e2e-server --server-bin <ngr-server> --ui-dir <dir> --port <port> \
     --agent-bin <ngr-agent> --worker-bin <j2534-0404-service> --sim-vci <cdylib> \
     --ecu-config <file>";
const PASSWORD_VARIABLE: &str = "NGR_E2E_PASSWORD";
const USERNAME: &str = "e2e-operator";
const DISPLAY_NAME: &str = "E2E Operator";
/// The roles that may create jobs, actuator tests included, list documents and write work records,
/// and `admin`, which may store the record template a test needs (design 6.8).
const ROLES: [&str; 3] = ["worker", "actuatorTester", "admin"];
/// A second user, without `actuatorTester`, for what the UI does not offer such an operator.
const WORKER_USERNAME: &str = "e2e-worker";
const WORKER_DISPLAY_NAME: &str = "E2E Worker";
/// The name the real agent is registered under.
const AGENT_NAME: &str = "E2E Bench Agent";
/// The VCI name of the simulated VCI's registration definition.
const VCI_NAME: &str = "sim-vci";
/// The variant name of the document whose job stays running until it is cancelled.
const WAITING_VARIANT: &str = "sim-wait";
/// The variant name of the actuator-test document, whose job waits for on-site approval.
const ACTUATOR_VARIANT: &str = "sim-actuator";
/// How long that job waits after its read, far longer than a test takes to cancel it.
const WAIT_MILLIS: u32 = 120_000;
/// An agent row for the agent list to show.
struct TestAgent {
    display_name: &'static str,
    mode: &'static str,
    preset: &'static str,
    allow_remote: bool,
    /// Whether the operator is on the agent's allow-list.
    allowed: bool,
}

const AGENTS: [TestAgent; 3] = [
    TestAgent {
        display_name: "E2E Workstation",
        mode: "user",
        preset: "personal",
        allow_remote: false,
        allowed: true,
    },
    TestAgent {
        display_name: "E2E Bay Device",
        mode: "device",
        preset: "shared",
        allow_remote: true,
        allowed: true,
    },
    TestAgent {
        display_name: "E2E Other Agent",
        mode: "user",
        preset: "personal",
        allow_remote: false,
        allowed: false,
    },
];

/// How long the server may take to answer, its object server's start included.
const START_LIMIT: Duration = Duration::from_secs(120);
/// How long one command of the agent may take.
const COMMAND_LIMIT: Duration = Duration::from_secs(30);
/// How long the connected agent may take to be listed online with the simulated VCI.
///
/// The Playwright configuration of `web/` waits 720 seconds for the ready line, more than the
/// bounded waits before it add up to: 60 for the database's start, [`START_LIMIT`] (120) for the
/// server, 60 each for the two `user add` commands and the `registration-code` command, 10 for the
/// login, 60 for each of the three documents, [`COMMAND_LIMIT`] (30) each for the agent's
/// `identity` and `register`, and this limit plus the 10 seconds of its last request (55): 665
/// seconds.
const ONLINE_LIMIT: Duration = Duration::from_secs(45);
/// How long after the server's end a stop signal still explains it. A signal sent to the process
/// group reaches the server too, which may end before this program has seen its own.
const SIGNAL_GRACE: Duration = Duration::from_secs(1);

#[derive(Debug)]
struct Arguments {
    server_bin: PathBuf,
    ui_dir: PathBuf,
    port: u16,
    agent_bin: PathBuf,
    worker_bin: PathBuf,
    sim_vci: PathBuf,
    ecu_config: PathBuf,
}

fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Arguments, String> {
    let mut server_bin = None;
    let mut ui_dir = None;
    let mut port = None;
    let mut agent_bin = None;
    let mut worker_bin = None;
    let mut sim_vci = None;
    let mut ecu_config = None;
    while let Some(arg) = args.next() {
        let slot = match arg.to_str() {
            Some("--server-bin") => &mut server_bin,
            Some("--ui-dir") => &mut ui_dir,
            Some("--port") => &mut port,
            Some("--agent-bin") => &mut agent_bin,
            Some("--worker-bin") => &mut worker_bin,
            Some("--sim-vci") => &mut sim_vci,
            Some("--ecu-config") => &mut ecu_config,
            _ => return Err(format!("unknown argument {}", arg.to_string_lossy())),
        };
        let value = args
            .next()
            .ok_or_else(|| format!("{} needs a value", arg.to_string_lossy()))?;
        if slot.replace(value).is_some() {
            return Err(format!("{} given twice", arg.to_string_lossy()));
        }
    }
    let port = port.ok_or("--port is required")?;
    let port = port
        .to_str()
        .and_then(|text| text.parse::<u16>().ok())
        .filter(|port| *port != 0)
        .ok_or_else(|| format!("--port {} is no port", port.to_string_lossy()))?;
    // Made absolute, since the agent and its worker are started with other directories.
    let path = |value: Option<OsString>, name: &str| -> Result<PathBuf, String> {
        let value = value.ok_or_else(|| format!("{name} is required"))?;
        std::path::absolute(&value)
            .map_err(|e| format!("cannot make {} absolute: {e}", value.to_string_lossy()))
    };
    Ok(Arguments {
        server_bin: path(server_bin, "--server-bin")?,
        ui_dir: path(ui_dir, "--ui-dir")?,
        port,
        agent_bin: path(agent_bin, "--agent-bin")?,
        worker_bin: path(worker_bin, "--worker-bin")?,
        sim_vci: path(sim_vci, "--sim-vci")?,
        ecu_config: path(ecu_config, "--ecu-config")?,
    })
}

/// The stop signals, installed before anything is started, so that one sent during the start
/// waits for it and then stops what it started.
struct Signals {
    #[cfg(unix)]
    term: tokio::signal::unix::Signal,
    #[cfg(unix)]
    int: tokio::signal::unix::Signal,
    #[cfg(windows)]
    ctrl_c: tokio::signal::windows::CtrlC,
}

impl Signals {
    fn install() -> std::io::Result<Signals> {
        #[cfg(unix)]
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Signals {
            #[cfg(unix)]
            term: signal(SignalKind::terminate())?,
            #[cfg(unix)]
            int: signal(SignalKind::interrupt())?,
            #[cfg(windows)]
            ctrl_c: tokio::signal::windows::ctrl_c()?,
        })
    }

    async fn next(&mut self) {
        #[cfg(unix)]
        tokio::select! { _ = self.term.recv() => {}, _ = self.int.recv() => {} }
        #[cfg(windows)]
        self.ctrl_c.recv().await;
    }
}

/// Resolves when standard input ends. A thread of its own reads it, so that a read still waiting
/// does not hold up the runtime's end.
fn input_ended() -> tokio::sync::oneshot::Receiver<()> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let mut input = std::io::stdin().lock();
        let mut buffer = [0u8; 256];
        while input.read(&mut buffer).is_ok_and(|read| read > 0) {}
        let _ = sender.send(());
    });
    receiver
}

/// Writes [`AGENTS`] into `database`, in the tenant of the operator `operator`.
async fn add_agents(database: &TestPostgres, operator: &str) -> Result<(), String> {
    let pool = database.pool();
    for agent in &AGENTS {
        // The key only has to differ between the rows: no agent connects with it.
        sqlx::query(
            "WITH agent AS ( \
                 INSERT INTO agents \
                     (id, tenant_id, display_name, mode, public_key, preset, allow_remote) \
                 SELECT gen_random_uuid(), tenant_id, $2, $3, convert_to($2, 'UTF8'), $4, $5 \
                 FROM operators WHERE id = $1::uuid \
                 RETURNING tenant_id, id) \
             INSERT INTO agent_allowed_operators (tenant_id, agent_id, operator_id) \
             SELECT tenant_id, id, $1::uuid FROM agent WHERE $6",
        )
        .bind(operator)
        .bind(agent.display_name)
        .bind(agent.mode)
        .bind(agent.preset)
        .bind(agent.allow_remote)
        .bind(agent.allowed)
        .execute(&pool)
        .await
        .map_err(|e| format!("cannot add the agent {}: {e}", agent.display_name))?;
    }
    pool.close().await;
    Ok(())
}

/// Runs `command` to its end with `input` on its standard input, and returns its standard output.
fn agent_command(mut command: Command, input: &str, what: &str) -> Result<Vec<u8>, String> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot start {what}: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        // A command that exits before it reads everything is judged by its status.
        let _ = stdin.write_all(input.as_bytes());
    }
    let output = wait_output(child, COMMAND_LIMIT);
    if !output.status.success() {
        return Err(format!(
            "{what} failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(output.stdout)
}

/// The real agent's process and the file its log goes to.
struct RealAgent {
    process: Connected,
    log: PathBuf,
}

impl RealAgent {
    /// Lays the agent out in `dir`, registers it as [`USERNAME`]'s with a code of the server
    /// whose configuration is `config`, and starts `connect`.
    fn start(
        dir: &Path,
        arguments: &Arguments,
        binary: &ServerBinary,
        config: &Path,
    ) -> Result<RealAgent, String> {
        let layout = Layout::new(
            dir,
            &arguments.agent_bin,
            &arguments.worker_bin,
            &arguments.sim_vci,
        );
        j2534_0404_mock::write_definition(&layout.definitions, VCI_NAME, &arguments.sim_vci)
            .map_err(|e| format!("cannot write the definition of {VCI_NAME}: {e}"))?;
        let home = dir.join("home");
        let state = dir.join("state");
        for path in [&home, &state] {
            std::fs::create_dir(path)
                .map_err(|e| format!("cannot create {}: {e}", path.display()))?;
        }
        agent::install(&home, arguments.port);
        let command = |args: &[String]| agent::command(&layout.agent_exe, args, &home, &state);

        let identity = agent_command(
            command(&agent::IDENTITY_ARGS.map(str::to_owned)),
            "",
            "ngr-agent identity",
        )?;
        let issued = binary.registration_code(
            config,
            USERNAME,
            AGENT_NAME,
            &agent::fingerprint_of(&identity),
        );
        agent_command(
            command(&agent::register_args(&issued.server_key_id)),
            &issued.code,
            "ngr-agent register",
        )?;

        let log = dir.join("connect.log");
        let stderr = std::fs::File::create(&log)
            .map_err(|e| format!("cannot create {}: {e}", log.display()))?;
        let mut connect = command(&agent::CONNECT_ARGS.map(str::to_owned));
        agent::in_own_group(&mut connect);
        layout.simulate(&mut connect, &arguments.ecu_config, &dir.join("ecu-state"));
        connect
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr);
        let child = connect
            .spawn()
            .map_err(|e| format!("cannot start ngr-agent connect: {e}"))?;
        Ok(RealAgent {
            process: Connected::new(child),
            log,
        })
    }

    /// The end of the agent's log.
    fn log_tail(&self) -> String {
        log_tail(&std::fs::read_to_string(&self.log).unwrap_or_default())
    }

    /// An error when the agent has ended.
    fn check_running(&mut self) -> Result<(), String> {
        match self.process.status() {
            Some(status) => Err(format!(
                "ngr-agent ended by itself ({status}):\n{}",
                self.log_tail()
            )),
            None => Ok(()),
        }
    }

    /// Waits until the server at `addr` lists the agent online with the simulated VCI loadable,
    /// which is when it delivers the agent's jobs.
    async fn wait_online(&mut self, addr: SocketAddr, cookie: &str) -> Result<(), String> {
        let headers = [format!("Cookie: {cookie}")];
        let deadline = Instant::now() + ONLINE_LIMIT;
        loop {
            self.check_running()?;
            let reply = exchange(addr, &request(addr, "GET", "/api/v1/agents", &headers, "")).await;
            if lists_as_ready(&reply.body) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "{AGENT_NAME} is not online with {VCI_NAME} (HTTP status {}: {}):\n{}",
                    reply.status,
                    reply.body,
                    self.log_tail()
                ));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// Whether `body`, the answer of `GET /api/v1/agents`, lists the real agent online with the
/// simulated VCI loadable.
fn lists_as_ready(body: &str) -> bool {
    let Ok(agents) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    agents.as_array().into_iter().flatten().any(|agent| {
        agent["displayName"] == AGENT_NAME
            && agent["online"] == true
            && agent["capabilities"]["vcis"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|vci| vci["vciId"] == VCI_NAME && vci["loadable"] == true)
    })
}

/// The procedure of [`WAITING_VARIANT`]: the VIN read that [`sim_worker::program`] starts with, then a wait of
/// [`WAIT_MILLIS`]. It declares no sections, so the agent takes a cancel while it waits.
fn waiting_program() -> Program {
    Program {
        code: vec![
            Op::PushBytes(0),
            Op::ServiceRequest { service: 0x22 },
            Op::Wait {
                millis: WAIT_MILLIS,
            },
        ],
        constants: vec![vec![0xF1, 0x90]],
        ..sim_worker::program()
    }
}

/// The procedure of [`ACTUATOR_VARIANT`]: the reads of [`sim_worker::program`], marked an
/// actuator test (ADR-558).
fn actuator_program() -> Program {
    Program {
        actuator_test: true,
        ..sim_worker::program()
    }
}

/// Stores the three documents through the server at `addr`.
async fn add_documents(addr: SocketAddr, cookie: &str) -> Result<(), String> {
    for bytes in [
        sim_worker::document(&sim_worker::program()),
        sim_worker::document_named(WAITING_VARIANT, &waiting_program()),
        sim_worker::document_named(ACTUATOR_VARIANT, &actuator_program()),
    ] {
        let reply = put_document(addr, cookie, &bytes).await;
        if reply.status / 100 != 2 {
            return Err(format!(
                "storing a document failed (HTTP status {}: {})",
                reply.status, reply.body
            ));
        }
    }
    Ok(())
}

async fn run(arguments: Arguments, password: String) -> Result<(), String> {
    let mut signals =
        Signals::install().map_err(|e| format!("cannot install the signal handlers: {e}"))?;
    // Declared in this order, so that a failure drops the agent first, then the server, then the
    // database, then the directory they use.
    let dir = tempfile::tempdir().map_err(|e| format!("cannot make a temporary directory: {e}"))?;
    let database = TestPostgres::start();
    let binary =
        ServerBinary::new(&arguments.server_bin, rustfs_bin()).with_ui_dir(&arguments.ui_dir);
    let mut server =
        KillOnDrop::new(binary.start_on(dir.path(), &database, arguments.port, START_LIMIT));
    let config = dir.path().join("ngr-server.toml");
    let operator = binary.add_user(&config, USERNAME, DISPLAY_NAME, &ROLES, &password);
    eprintln!("ngr-e2e-server: the user {USERNAME} has the roles {ROLES:?}");
    binary.add_user(
        &config,
        WORKER_USERNAME,
        WORKER_DISPLAY_NAME,
        &["worker"],
        &password,
    );
    add_agents(&database, &operator).await?;
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, arguments.port));
    let cookie = login(addr, USERNAME, &password).await;
    add_documents(addr, &cookie).await?;
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir(&agent_dir)
        .map_err(|e| format!("cannot create {}: {e}", agent_dir.display()))?;
    let mut real = RealAgent::start(&agent_dir, &arguments, &binary, &config)?;
    let mut input = input_ended();
    tokio::select! {
        biased;
        // Stopped before it was ready: everything stops as the values here are dropped.
        () = signals.next() => return Ok(()),
        _ = &mut input => return Ok(()),
        ready = real.wait_online(addr, &cookie) => ready?,
    }
    let origin = ngr_local_guard::pinned_origin(arguments.port);
    let mut out = std::io::stdout().lock();
    writeln!(out, "NGR_E2E_READY {origin}")
        .and_then(|()| out.flush())
        .map_err(|e| format!("cannot write to standard output: {e}"))?;
    drop(out);

    let mut poll = tokio::time::interval(Duration::from_millis(200));
    loop {
        tokio::select! {
            // A stop signal is looked at first, so that a server it ended is not reported.
            biased;
            () = signals.next() => break,
            _ = &mut input => break,
            _ = poll.tick() => {
                if let Some(status) = server.status() {
                    // The server is reaped, so it is not signalled again; what else was started
                    // stops as the values here are dropped.
                    if tokio::time::timeout(SIGNAL_GRACE, signals.next()).await.is_ok() {
                        return Ok(());
                    }
                    return Err(format!("ngr-server ended by itself ({status})"));
                }
                real.check_running()?;
            }
        }
    }
    // The agent is stopped first. A caller that signals this program's whole group, as Playwright
    // does, reaches the server at the same moment (not the agent, which has a group of its own),
    // so the agent may find its server already going. The server stops its object server; the
    // database stops when it is dropped.
    let agent_status = real.process.stop();
    let status = server.stop_with_sigterm();
    if cfg!(unix) && !status.success() {
        return Err(format!("ngr-server did not stop cleanly ({status})"));
    }
    if cfg!(unix) && !agent_status.is_some_and(|status| status.success()) {
        return Err(format!(
            "ngr-agent did not stop cleanly ({agent_status:?}):\n{}",
            real.log_tail()
        ));
    }
    Ok(())
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let started = parse(std::env::args_os().skip(1))
        .map_err(|e| format!("{e}\n{USAGE}"))
        .and_then(|arguments| {
            let password = std::env::var(PASSWORD_VARIABLE)
                .map_err(|e| format!("{PASSWORD_VARIABLE}: {e}"))?;
            if password.chars().count() < 12 {
                return Err(format!(
                    "{PASSWORD_VARIABLE} must hold at least 12 characters"
                ));
            }
            Ok((arguments, password))
        });
    let result = match started {
        Ok((arguments, password)) => run(arguments, password).await,
        Err(message) => Err(message),
    };
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("ngr-e2e-server: {message}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The answer of the agent list with one agent.
    fn listing(name: &str, online: bool, vci: &str, loadable: bool) -> String {
        serde_json::json!([{
            "displayName": name,
            "online": online,
            "capabilities": { "vcis": [{ "vciId": vci, "loadable": loadable }] },
        }])
        .to_string()
    }

    #[test]
    fn ready_only_when_the_named_agent_is_online_with_a_loadable_sim_vci() {
        assert!(lists_as_ready(&listing(AGENT_NAME, true, VCI_NAME, true)));
        for body in [
            listing("E2E Workstation", true, VCI_NAME, true),
            listing(AGENT_NAME, false, VCI_NAME, true),
            listing(AGENT_NAME, true, "another-vci", true),
            listing(AGENT_NAME, true, VCI_NAME, false),
            serde_json::json!([{ "displayName": AGENT_NAME, "online": true }]).to_string(),
            "[]".to_owned(),
            "not JSON".to_owned(),
        ] {
            assert!(!lists_as_ready(&body), "{body}");
        }
    }

    const OPTIONS: [(&str, &str); 7] = [
        ("--server-bin", "ngr-server"),
        ("--ui-dir", "dist"),
        ("--port", "18099"),
        ("--agent-bin", "ngr-agent"),
        ("--worker-bin", "j2534-0404-service"),
        ("--sim-vci", "libsim_vci.so"),
        ("--ecu-config", "ecm.toml"),
    ];

    fn parse_options<'a>(
        options: impl IntoIterator<Item = &'a (&'a str, &'a str)>,
    ) -> Result<Arguments, String> {
        parse(
            options
                .into_iter()
                .flat_map(|(name, value)| [OsString::from(name), OsString::from(value)]),
        )
    }

    #[test]
    fn every_option_is_required_once() {
        let arguments = parse_options(&OPTIONS).unwrap();
        assert_eq!(arguments.port, 18099);
        assert!(arguments.agent_bin.is_absolute());

        for (missing, _) in OPTIONS {
            let error =
                parse_options(OPTIONS.iter().filter(|(name, _)| *name != missing)).unwrap_err();
            assert!(error.contains(missing), "{error}");
        }
        for twice in &OPTIONS {
            let error = parse_options(OPTIONS.iter().chain([twice])).unwrap_err();
            assert!(error.contains(twice.0), "{error}");
        }
    }

    #[test]
    fn an_unknown_option_a_missing_value_and_a_bad_port_are_refused() {
        for args in [&["--other", "x"][..], &["--ui-dir"]] {
            let error = parse(args.iter().map(OsString::from)).unwrap_err();
            assert!(error.contains(args[0]), "{error}");
        }
        for port in ["0", "65536", "http"] {
            let options =
                OPTIONS.map(|(name, value)| (name, if name == "--port" { port } else { value }));
            let error = parse_options(&options).unwrap_err();
            assert!(error.contains("--port"), "{error}");
        }
    }
}
