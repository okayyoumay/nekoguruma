//! A whole server for the browser tests: a throwaway PostgreSQL, `ngr-server` with the pinned
//! RustFS as its object server and a UI directory, one operator to sign in as, and three agents:
//! rows written straight into the database, with no agent process behind them, so all offline. Two
//! list the operator as an allowed user and one does not (design 6.6).
//!
//! `ngr-e2e-server --server-bin <ngr-server> --ui-dir <dir> --port <port>`, with the operator's
//! password in `NGR_E2E_PASSWORD` and the RustFS binary in `NGR_TEST_RUSTFS_BIN`. Once the server
//! answers, it prints `NGR_E2E_READY <origin>` as the one line of its standard output, and it
//! runs until a stop signal (SIGINT, SIGTERM) or the end of its standard input, then stops
//! everything it started. A process killed outright leaves PostgreSQL running.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use ngr_server_harness::postgres::TestPostgres;
use ngr_server_harness::process::KillOnDrop;
use ngr_server_harness::server::{ServerBinary, rustfs_bin};

const USAGE: &str = "usage: ngr-e2e-server --server-bin <ngr-server> --ui-dir <dir> --port <port>";
const PASSWORD_VARIABLE: &str = "NGR_E2E_PASSWORD";
const USERNAME: &str = "e2e-operator";
const DISPLAY_NAME: &str = "E2E Operator";
/// The role that only views (design 6.8).
const ROLE: &str = "viewer";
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
/// How long after the server's end a stop signal still explains it. A signal sent to the process
/// group reaches the server too, which may end before this program has seen its own.
const SIGNAL_GRACE: Duration = Duration::from_secs(1);

#[derive(Debug)]
struct Arguments {
    server_bin: PathBuf,
    ui_dir: PathBuf,
    port: u16,
}

fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Arguments, String> {
    let mut server_bin = None;
    let mut ui_dir = None;
    let mut port = None;
    while let Some(arg) = args.next() {
        let slot = match arg.to_str() {
            Some("--server-bin") => &mut server_bin,
            Some("--ui-dir") => &mut ui_dir,
            Some("--port") => &mut port,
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
    Ok(Arguments {
        server_bin: server_bin.ok_or("--server-bin is required")?.into(),
        ui_dir: ui_dir.ok_or("--ui-dir is required")?.into(),
        port,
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

async fn run(arguments: Arguments, password: String) -> Result<(), String> {
    let mut signals =
        Signals::install().map_err(|e| format!("cannot install the signal handlers: {e}"))?;
    let ui_dir = std::path::absolute(&arguments.ui_dir)
        .map_err(|e| format!("cannot make {} absolute: {e}", arguments.ui_dir.display()))?;
    // Declared in this order, so that a failure drops the server first, then the database, then
    // the directory both use.
    let dir = tempfile::tempdir().map_err(|e| format!("cannot make a temporary directory: {e}"))?;
    let database = TestPostgres::start();
    let binary = ServerBinary::new(arguments.server_bin, rustfs_bin()).with_ui_dir(ui_dir);
    let mut server =
        KillOnDrop::new(binary.start_on(dir.path(), &database, arguments.port, START_LIMIT));
    let operator = binary.add_user(
        &dir.path().join("ngr-server.toml"),
        USERNAME,
        DISPLAY_NAME,
        &[ROLE],
        &password,
    );
    eprintln!("ngr-e2e-server: the user {USERNAME} has the role {ROLE}");
    add_agents(&database, &operator).await?;
    let origin = ngr_local_guard::pinned_origin(arguments.port);
    let mut out = std::io::stdout().lock();
    writeln!(out, "NGR_E2E_READY {origin}")
        .and_then(|()| out.flush())
        .map_err(|e| format!("cannot write to standard output: {e}"))?;
    drop(out);

    let mut input = input_ended();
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
            }
        }
    }
    // The server stops its object server; the database stops when it is dropped.
    let status = server.stop_with_sigterm();
    if cfg!(unix) && !status.success() {
        return Err(format!("ngr-server did not stop cleanly ({status})"));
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
