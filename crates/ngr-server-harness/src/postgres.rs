//! A throwaway PostgreSQL per test, started from the machine's own `initdb`, `pg_ctl` and `psql`
//! (ADR-458, ADR-530). A missing PostgreSQL fails the test; it never skips it.
//!
//! The binaries are looked up in this order: the directory `NGR_TEST_PG_BIN`, the first `initdb`
//! on `PATH`, the highest `/usr/lib/postgresql/<version>/bin`, then the directory `PGBIN` (set on
//! the Windows runner image). The cluster lives in a temporary directory, accepts password
//! authentication only, listens on 127.0.0.1 on a free port and no Unix socket, and is stopped
//! when the value is dropped.
//!
//! `initdb` runs once per PostgreSQL installation, not once per test: its output, with 1 MB WAL
//! segments and with the `template0` and `template1` databases dropped (ADR-530), is kept as a
//! template cluster, shut down cleanly, in a directory of the running account's own inside the
//! temporary directory, under a name derived from the binaries' directory, the size and
//! modification time of `initdb` and `postgres` (read without running them, ADR-542) and the
//! account the cluster runs as, and each test starts a copy of it (ADR-529). Processes that find no
//! template make one each in a directory of their own and rename it into place; the first rename
//! wins and the others drop theirs, so the template that is found is always complete. Every copy
//! has the template's superuser password. When the tests run as root, PostgreSQL refuses to start,
//! so the helper runs it as the `postgres` operating-system account (Unix only), with the temporary
//! directory handed to that account; the directory's parents must be searchable by it.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use sqlx::Connection;
use sqlx::postgres::{PgConnectOptions, PgConnection, PgPoolOptions, PgSslMode};

use crate::ports::free_port;

const EXE: &str = std::env::consts::EXE_SUFFIX;

/// A running PostgreSQL cluster that belongs to one test.
pub struct TestPostgres {
    dir: tempfile::TempDir,
    /// A directory for the server's instruction key file, which the server account owns (the
    /// cluster's own directory belongs to the `postgres` account when the tests run as root).
    key_dir: tempfile::TempDir,
    bin: PathBuf,
    port: u16,
    password: String,
    /// The `postgres` account's ids when the tests run as root (Unix only).
    #[cfg(unix)]
    run_as: Option<(u32, u32)>,
    running: bool,
}

impl TestPostgres {
    /// Creates and starts a cluster. Panics, naming what it looked for, when PostgreSQL is
    /// missing or does not start.
    pub fn start() -> TestPostgres {
        let bin = find_bin();
        #[cfg(unix)]
        let run_as = root_identity();
        let dir = tempfile::Builder::new()
            .prefix("ngr-test-pg-")
            .tempdir()
            .expect("a temporary directory");
        #[cfg(unix)]
        if let Some((uid, gid)) = run_as {
            std::os::unix::fs::chown(dir.path(), Some(uid), Some(gid))
                .expect("hand the temporary directory to the postgres account");
        }
        // Owner-only whatever the umask: the server refuses a group-writable key directory.
        let key_dir = tempfile::tempdir().expect("a temporary directory for the key");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(key_dir.path(), std::fs::Permissions::from_mode(0o700))
                .expect("make the key directory owner-only");
        }
        let template = Template::find_or_make(
            &bin,
            #[cfg(unix)]
            run_as,
        );
        copy_tree(
            &template.data(),
            &dir.path().join("data"),
            #[cfg(unix)]
            run_as,
        );
        let mut pg = TestPostgres {
            dir,
            key_dir,
            bin,
            port: 0,
            password: template.password,
            #[cfg(unix)]
            run_as,
            running: false,
        };
        // A free port is only known to be free for a moment; try again when another process
        // takes it before the server binds.
        let mut last = String::new();
        for _attempt in 0..5 {
            pg.port = free_port();
            pg.write_settings();
            match pg.pg_ctl(&["start", "-w", "-t", "60", "-l"], Some(&pg.log_path())) {
                Ok(()) => {
                    pg.running = true;
                    return pg;
                }
                Err(message) => last = message,
            }
        }
        panic!("PostgreSQL did not start: {last}\n{}", pg.log_tail());
    }

    /// The instruction key path of a server started against this cluster: tests that start
    /// several servers on one cluster share it, as a deployment's servers do.
    pub fn key_path(&self) -> PathBuf {
        self.key_dir.path().join("instruction.key")
    }

    fn data(&self) -> PathBuf {
        self.dir.path().join("data")
    }

    fn log_path(&self) -> PathBuf {
        self.dir.path().join("postgres.log")
    }

    /// The cluster's log for a failure's message: the last [`LOG_REPORT_LINES`] of the lines
    /// [`report_lines`] keeps.
    fn log_tail(&self) -> String {
        let text = std::fs::read_to_string(self.log_path()).unwrap_or_default();
        let lines = report_lines(&text);
        let from = lines.len().saturating_sub(LOG_REPORT_LINES);
        format!("postgres.log:\n{}", lines[from..].join("\n"))
    }

    /// A command that runs `tool` from the PostgreSQL directory, as the `postgres` account when
    /// the tests run as root, in the cluster's directory, with its standard streams closed (a
    /// postmaster that inherited the test's pipes would hold them open).
    fn command(&self, tool: &str) -> Command {
        tool_command(
            &self.bin,
            tool,
            self.dir.path(),
            #[cfg(unix)]
            self.run_as,
        )
    }

    fn write_settings(&self) {
        write_settings(&self.data(), self.port);
    }

    /// Runs `pg_ctl` with `args` (and the data directory); `log` is passed after a trailing
    /// `-l`.
    fn pg_ctl(&self, args: &[&str], log: Option<&Path>) -> Result<(), String> {
        let mut c = self.command("pg_ctl");
        // Never a pipe: `pg_ctl start` leaves the postmaster running, and a child that inherited
        // a pipe would hold it open, so waiting for the pipe to end would hang (on Windows it
        // does). What the postmaster says goes to the log file, which the failure reports.
        c.stderr(Stdio::null());
        c.args(args);
        if let Some(log) = log {
            c.arg(log);
        }
        c.arg("-D").arg(self.data());
        let status = c.status().map_err(|e| format!("cannot run pg_ctl: {e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!(
                "pg_ctl {args:?} failed ({status})\n{}",
                self.log_tail()
            ))
        }
    }

    /// Stops the cluster (a database that is down), waiting until it has stopped.
    pub fn stop(&mut self) {
        if self.running {
            self.pg_ctl(&["stop", "-w", "-m", "fast"], None)
                .expect("stop PostgreSQL");
            self.running = false;
        }
    }

    /// The URL of the cluster's `postgres` database as its superuser.
    pub fn url(&self) -> String {
        format!(
            "postgres://postgres:{}@127.0.0.1:{}/postgres",
            self.password, self.port
        )
    }

    /// Connection options as the superuser, with every part set here so that `PG*` variables
    /// and `~/.pgpass` on a developer's machine cannot change them (`PGOPTIONS` aside, which
    /// sqlx offers no way to unset).
    fn options(&self) -> PgConnectOptions {
        PgConnectOptions::new_without_pgpass()
            .host("127.0.0.1")
            .port(self.port)
            .username("postgres")
            .password(&self.password)
            .database("postgres")
            .ssl_mode(PgSslMode::Disable)
    }

    /// A pool of its own on the cluster, as the superuser; each call is a new set of sessions.
    /// The pool waits at most five seconds for a connection and connects only when first used,
    /// as the server's own pool does (`server::db::pool_lazy`).
    pub fn pool(&self) -> sqlx::PgPool {
        PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_secs(5))
            .connect_lazy_with(self.options())
    }

    /// Like [`pool`](Self::pool), with the first connection already open, as the server's own
    /// pool is when it starts (`server::db::connect`). A pool handed to a server that a client
    /// then calls uses this, so the first request does not pay for a new session within the
    /// acquire timeout.
    ///
    /// When the first connection does not come, the message also says what a connection made right
    /// after that does ([`TestPostgres::probe`]).
    pub async fn pool_connected(&self) -> sqlx::PgPool {
        match PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_secs(5))
            .connect_with(self.options())
            .await
        {
            Ok(pool) => pool,
            Err(error) => panic!(
                "connect to the test database: {error}\n{}",
                self.probe().await
            ),
        }
    }

    /// What a TCP connect to the cluster, and then a whole connection, do right after a pool's
    /// first connection failed (a timeout, or any other error), each timed and given at most
    /// [`PROBE_LIMIT`]. The pool reports a connect that hung and connects refused until its
    /// deadline alike, as `PoolTimedOut`; the probe tells them apart while the cause lasts: a
    /// refused TCP connect points at the listener, and a TCP connect that comes at once followed
    /// by a slow connection points at what the postmaster does once the connection is in its
    /// queue (accepting it and starting its backend). Each step's start, in seconds since the Unix
    /// epoch, matches the `%n` time of its lines in the cluster's log (see [`write_settings`]),
    /// and the TCP connect's local port matches the `port=` of its `connection received` line.
    /// The postmaster starts a backend for the TCP connect too, which on Windows is a whole
    /// process: under a slow backend start the whole connection that follows waits for that one
    /// as well.
    async fn probe(&self) -> String {
        let mut text = format!("probe: at {} ", epoch_seconds());
        let began = std::time::Instant::now();
        let tcp = tokio::time::timeout(
            PROBE_LIMIT,
            tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, self.port)),
        )
        .await;
        match tcp {
            Err(_) => text.push_str(&format!("a TCP connect did not finish in {PROBE_LIMIT:?}")),
            Ok(Err(error)) => text.push_str(&format!(
                "a TCP connect failed after {:?}: {:?} ({error})",
                began.elapsed(),
                error.kind()
            )),
            Ok(Ok(stream)) => text.push_str(&format!(
                "a TCP connect from port {} took {:?}",
                stream
                    .local_addr()
                    .map_or_else(|error| error.to_string(), |addr| addr.port().to_string()),
                began.elapsed()
            )),
        }
        text.push_str(&format!("; at {} ", epoch_seconds()));
        let began = std::time::Instant::now();
        let connection =
            tokio::time::timeout(PROBE_LIMIT, PgConnection::connect_with(&self.options())).await;
        match connection {
            Err(_) => text.push_str(&format!("a connection did not open in {PROBE_LIMIT:?}")),
            Ok(Err(error)) => text.push_str(&format!(
                "a connection failed after {:?}: {error}",
                began.elapsed()
            )),
            Ok(Ok(connection)) => {
                text.push_str(&format!("a connection opened in {:?}", began.elapsed()));
                let _ = connection.close().await;
            }
        }
        text
    }

    /// Runs `sql` (a fixed statement without parameters) on a new connection, as the superuser.
    pub async fn execute(&self, sql: &'static str) {
        let options = self.options();
        let mut conn = PgConnection::connect_with(&options)
            .await
            .expect("connect to the test database");
        sqlx::query(sql)
            .execute(&mut conn)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    /// Ends the grace period of the job `job` (ADR-603) by moving the time the delivery queue
    /// holds it until to now, so that a test does not wait it out. Panics unless the job has a
    /// grace period.
    pub async fn end_grace_period(&self, job: &str) {
        let options = self.options();
        let mut conn = PgConnection::connect_with(&options)
            .await
            .expect("connect to the test database");
        let ended = sqlx::query(
            "UPDATE jobs SET deliver_after = now() \
             WHERE id = $1::uuid AND deliver_after IS NOT NULL",
        )
        .bind(job)
        .execute(&mut conn)
        .await
        .unwrap_or_else(|e| panic!("end the grace period of job {job}: {e}"));
        assert_eq!(
            ended.rows_affected(),
            1,
            "job {job} is held for a grace period"
        );
    }

    /// The text of the first column of the first row of `sql`, as the superuser.
    pub async fn scalar(&self, sql: &str) -> String {
        let options = self.options();
        let mut conn = PgConnection::connect_with(&options)
            .await
            .expect("connect to the test database");
        sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
            "SELECT COALESCE(({sql})::text, '')"
        )))
        .fetch_one(&mut conn)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
    }
}

/// Leaves out the superuser's password, so a panic message that shows the value shows no secret.
impl std::fmt::Debug for TestPostgres {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestPostgres")
            .field("dir", &self.dir.path())
            .field("port", &self.port)
            .field("running", &self.running)
            .finish_non_exhaustive()
    }
}

impl Drop for TestPostgres {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("{}", self.log_tail());
        }
        if self.running {
            let _ = self.pg_ctl(&["stop", "-w", "-m", "immediate"], None);
        }
    }
}

/// How long [`TestPostgres::probe`] gives each of its connects.
const PROBE_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

/// How many of the cluster's log lines a failure's message shows at most.
const LOG_REPORT_LINES: usize = 200;

/// The start of the postmaster's `DEBUG2` line for each backend it starts: "forked new backend"
/// up to PostgreSQL 17, "forked new client backend" (the backend's type) from 18.
const FORKED: &str = "] DEBUG:  forked new ";

/// The `DEBUG2` line of a backend that ended (an abnormal end is logged at `LOG` as well).
const EXITED: &str = "] DEBUG:  server process (PID ";

/// The levels of the lines that belong to the entry before them, which has the same prefix.
const ENTRY_PARTS: [&str; 4] = ["] DETAIL:  ", "] HINT:  ", "] CONTEXT:  ", "] STATEMENT:  "];

/// The lines of the cluster's log `text` a failure's message shows: every entry of level `LOG` and
/// above, and of the `DEBUG` entries only those for the backends the postmaster started and
/// ended, so that every line about a connection (see [`write_settings`]) is there without the
/// debug lines of the cluster's own work. An entry goes with its `DETAIL`, `HINT`, `CONTEXT` and
/// `STATEMENT` lines and with its indented continuation lines; a line without the prefix (one the
/// postmaster writes before its log starts) is kept.
fn report_lines(text: &str) -> Vec<&str> {
    let mut kept = true;
    text.lines()
        .filter(|line| {
            let part = line.starts_with(char::is_whitespace)
                || ENTRY_PARTS.iter().any(|level| line.contains(level));
            if !part {
                kept =
                    !line.contains("] DEBUG:  ") || line.contains(FORKED) || line.contains(EXITED);
            }
            kept
        })
        .collect()
}

/// The time now as seconds since the Unix epoch, to the millisecond, as the `%n` of the cluster's
/// log lines gives it.
fn epoch_seconds() -> String {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    format!("{}.{:03}", since.as_secs(), since.subsec_millis())
}

/// Settings go into the file and not into `pg_ctl -o`, which is quoted differently on
/// Windows. The listener is TCP on 127.0.0.1 only: an empty `unix_socket_directories` (the
/// default directory is not writable by an ordinary user). Every connection is logged when it
/// arrives and when it is authorized, and the postmaster logs at `DEBUG2` each backend it starts
/// for one, once the backend's process exists and before the backend writes anything: so the log
/// a failing test prints shows how far a connection that timed out got (no backend process yet,
/// which is a late accept or, on Windows, where a backend is a new process, a slow process
/// creation; a backend slow to start; received but not authorized; or authorized). Each line
/// starts with its time both as a date and as seconds since the Unix epoch (`%n`), which
/// [`TestPostgres::probe`] gives too.
fn write_settings(data: &Path, port: u16) {
    let conf = data.join("postgresql.conf");
    let base = std::fs::read_to_string(&conf).expect("read postgresql.conf");
    let base = base
        .split("\n# ngr-test\n")
        .next()
        .unwrap_or(&base)
        .to_owned();
    let settings = format!(
        "{base}\n# ngr-test\nlisten_addresses = '127.0.0.1'\nport = {port}\n\
         unix_socket_directories = ''\nfsync = off\nshared_buffers = 16MB\n\
         max_connections = 30\nlog_connections = on\nlog_min_messages = debug2\n\
         log_line_prefix = '%m %n [%p] '\n"
    );
    std::fs::write(&conf, settings).expect("write postgresql.conf");
}

/// Drops the `template0` and `template1` databases from the cluster `initdb` made in `dir`, so
/// that a copy holds only the `postgres` database (about a third of the files): nothing the tests
/// run creates a database. The cluster is started once for this, on a free port, and stopped
/// cleanly, so the copies start from a shut-down cluster as before. Panics with the tool's error
/// output, and the server's log, when a step fails.
fn drop_template_databases(
    bin: &Path,
    dir: &Path,
    password: &str,
    #[cfg(unix)] run_as: Option<(u32, u32)>,
) {
    let data = dir.join("data");
    let log = dir.join("trim.log");
    let run = |tool: &str, args: &[&std::ffi::OsStr]| -> Result<(), String> {
        let mut c = tool_command(
            bin,
            tool,
            dir,
            #[cfg(unix)]
            run_as,
        );
        // Never a pipe for `pg_ctl` (see `TestPostgres::pg_ctl`); `psql` ends, so its errors are
        // read.
        if tool == "pg_ctl" {
            c.stderr(Stdio::null());
        }
        let out = c
            .args(args)
            .env("PGPASSWORD", password)
            .output()
            .map_err(|e| format!("cannot run {tool}: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(format!(
                "{tool} failed ({}): {}\n{}",
                out.status,
                String::from_utf8_lossy(&out.stderr),
                std::fs::read_to_string(&log).unwrap_or_default()
            ))
        }
    };
    let os = |s: &'static str| std::ffi::OsStr::new(s);
    // A free port is only known to be free for a moment; try again when another process takes it.
    let mut port = 0;
    let mut last = String::new();
    for _attempt in 0..5 {
        port = free_port();
        write_settings(&data, port);
        match run(
            "pg_ctl",
            &[
                os("start"),
                os("-w"),
                os("-t"),
                os("60"),
                os("-l"),
                log.as_os_str(),
                os("-D"),
                data.as_os_str(),
            ],
        ) {
            Ok(()) => {
                last.clear();
                break;
            }
            Err(message) => last = message,
        }
    }
    assert!(
        last.is_empty(),
        "the template cluster did not start: {last}"
    );
    let port = port.to_string();
    // Each `-c` runs on its own outside a transaction block, which DROP DATABASE needs; a
    // template database must stop being one before it can be dropped.
    let psql = run(
        "psql",
        &[
            os("-X"),
            os("-q"),
            os("-v"),
            os("ON_ERROR_STOP=1"),
            os("-h"),
            os("127.0.0.1"),
            os("-p"),
            std::ffi::OsStr::new(&port),
            os("-U"),
            os("postgres"),
            os("-d"),
            os("postgres"),
            os("-c"),
            os("ALTER DATABASE template0 IS_TEMPLATE false"),
            os("-c"),
            os("DROP DATABASE template0"),
            os("-c"),
            os("ALTER DATABASE template1 IS_TEMPLATE false"),
            os("-c"),
            os("DROP DATABASE template1"),
        ],
    );
    let stop = run(
        "pg_ctl",
        &[
            os("stop"),
            os("-w"),
            os("-m"),
            os("fast"),
            os("-D"),
            data.as_os_str(),
        ],
    );
    if let Err(message) = psql {
        panic!("cannot drop the template databases: {message}");
    }
    if let Err(message) = stop {
        panic!("the template cluster did not stop: {message}");
    }
}

/// `tool` from the PostgreSQL directory `bin`, run in `dir`, as the `postgres` account when the
/// tests run as root, with its standard streams closed (a postmaster that inherited the test's
/// pipes would hold them open).
fn tool_command(
    bin: &Path,
    tool: &str,
    dir: &Path,
    #[cfg(unix)] run_as: Option<(u32, u32)>,
) -> Command {
    let mut c = Command::new(bin.join(format!("{tool}{EXE}")));
    c.current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    if let Some((uid, gid)) = run_as {
        use std::os::unix::process::CommandExt;
        c.uid(uid).gid(gid);
    }
    c
}

/// The size and modification time of `initdb` and `postgres` in `bin`, which a new version or
/// a reinstall of PostgreSQL changes. Read from the file system rather than by running
/// `initdb --version`, so that finding the template starts no process.
fn binaries_stamp(bin: &Path) -> String {
    let mut stamp = String::new();
    for tool in ["initdb", "postgres"] {
        let path = bin.join(format!("{tool}{EXE}"));
        let meta = std::fs::metadata(&path)
            .unwrap_or_else(|e| panic!("cannot read the metadata of {}: {e}", path.display()));
        let modified = meta
            .modified()
            .unwrap_or_else(|e| panic!("no modification time for {}: {e}", path.display()));
        let since_epoch = modified
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_else(|e| {
                panic!(
                    "{} was modified before 1970 ({e}); its time cannot key the template",
                    path.display()
                )
            });
        stamp.push_str(&format!(
            "{tool} {} {};",
            meta.len(),
            since_epoch.as_nanos()
        ));
    }
    stamp
}

/// Bumped when what `initdb` is given, or what is done to its output, changes, so that an older
/// template is not used.
const TEMPLATE_FORMAT: &str = "4";

/// A cluster `initdb` made and nobody started, which each test copies (module documentation).
struct Template {
    dir: PathBuf,
    password: String,
}

impl Template {
    fn data(&self) -> PathBuf {
        self.dir.join("data")
    }

    /// The template for the binaries in `bin`, made first if there is none yet.
    fn find_or_make(bin: &Path, #[cfg(unix)] run_as: Option<(u32, u32)>) -> Template {
        let binaries = binaries_stamp(bin);
        #[cfg(unix)]
        let account = format!("{run_as:?}");
        #[cfg(not(unix))]
        let account = String::new();
        let key = {
            use sha2::{Digest, Sha256};
            let mut hash = Sha256::new();
            for part in [
                TEMPLATE_FORMAT.as_bytes(),
                bin.as_os_str().as_encoded_bytes(),
                binaries.as_bytes(),
                account.as_bytes(),
            ] {
                hash.update((part.len() as u64).to_le_bytes());
                hash.update(part);
            }
            hash.finalize()
                .iter()
                .take(8)
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        };
        let dir = templates_dir().join(key);
        if let Some(found) = Template::read(&dir) {
            return found;
        }
        let staging = tempfile::Builder::new()
            .prefix("ngr-test-pg-template-new-")
            .tempdir()
            .expect("a temporary directory for the template");
        #[cfg(unix)]
        if let Some((uid, gid)) = run_as {
            std::os::unix::fs::chown(staging.path(), Some(uid), Some(gid))
                .expect("hand the template directory to the postgres account");
        }
        let password = random_password();
        let pwfile = staging.path().join("pwfile");
        std::fs::write(&pwfile, &password).expect("write the password file");
        #[cfg(unix)]
        if let Some((uid, gid)) = run_as {
            std::os::unix::fs::chown(&pwfile, Some(uid), Some(gid)).expect("chown the pwfile");
        }
        let out = tool_command(
            bin,
            "initdb",
            staging.path(),
            #[cfg(unix)]
            run_as,
        )
        .arg("-D")
        .arg(staging.path().join("data"))
        .args(["-N", "-U", "postgres", "-A", "scram-sha-256", "-E", "UTF8"])
        .arg("--locale=C")
        .arg("--wal-segsize=1")
        .arg(format!("--pwfile={}", pwfile.display()))
        .output()
        .unwrap_or_else(|e| panic!("cannot run initdb: {e}"));
        assert!(
            out.status.success(),
            "initdb failed ({}); when the tests run as root, the `postgres` account must be able \
             to enter every parent of {} (TMPDIR)\n{}",
            out.status,
            staging.path().display(),
            String::from_utf8_lossy(&out.stderr)
        );
        drop_template_databases(
            bin,
            staging.path(),
            &password,
            #[cfg(unix)]
            run_as,
        );
        // Written last: a directory with this file holds a whole template.
        std::fs::write(staging.path().join("password"), &password)
            .expect("write the template's password");
        let staged = staging.keep();
        // A rename fails when another process put its template in place first, and then that one
        // is used. On Windows it can also fail for a moment while another program holds a file
        // just written (a scanner), so a failure with no template in place is tried again.
        let mut last = None;
        for _attempt in 0..10 {
            match std::fs::rename(&staged, &dir) {
                Ok(()) => return Template { dir, password },
                Err(error) => {
                    if let Some(found) = Template::read(&dir) {
                        let _ = std::fs::remove_dir_all(&staged);
                        return found;
                    }
                    last = Some(error);
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
            }
        }
        let _ = std::fs::remove_dir_all(&staged);
        panic!(
            "cannot put the template cluster at {}: {}; a damaged template there can be removed",
            dir.display(),
            last.map_or_else(String::new, |error| error.to_string())
        )
    }

    /// The template in `dir`, if a whole one is there: its password file, written last, and the
    /// files that say `initdb` finished.
    fn read(dir: &Path) -> Option<Template> {
        let password = std::fs::read_to_string(dir.join("password")).ok()?;
        let data = dir.join("data");
        if !data.join("PG_VERSION").is_file() || !data.join("global").join("pg_control").is_file() {
            return None;
        }
        Some(Template {
            dir: dir.to_owned(),
            password,
        })
    }
}

/// Copies the directory `from` to `to` (which must not exist) with each entry's permissions, and
/// hands every entry to the `postgres` account when the tests run as root.
fn copy_tree(from: &Path, to: &Path, #[cfg(unix)] run_as: Option<(u32, u32)>) {
    let fail = |what: &str, path: &Path, e: std::io::Error| -> ! {
        panic!("cannot {what} {} for the test cluster: {e}", path.display())
    };
    std::fs::create_dir(to).unwrap_or_else(|e| fail("create", to, e));
    let permissions = std::fs::metadata(from)
        .unwrap_or_else(|e| fail("read", from, e))
        .permissions();
    std::fs::set_permissions(to, permissions).unwrap_or_else(|e| fail("set the mode of", to, e));
    #[cfg(unix)]
    if let Some((uid, gid)) = run_as {
        std::os::unix::fs::chown(to, Some(uid), Some(gid)).unwrap_or_else(|e| fail("chown", to, e));
    }
    for entry in std::fs::read_dir(from).unwrap_or_else(|e| fail("list", from, e)) {
        let entry = entry.unwrap_or_else(|e| fail("list", from, e));
        let source = entry.path();
        let target = to.join(entry.file_name());
        let kind = entry
            .file_type()
            .unwrap_or_else(|e| fail("read", &source, e));
        if kind.is_dir() {
            copy_tree(
                &source,
                &target,
                #[cfg(unix)]
                run_as,
            );
        } else {
            // `initdb` writes only directories and plain files; a link or a special file would
            // be followed or block the copy, so it is refused.
            assert!(
                kind.is_file(),
                "the template cluster holds {}, which is neither a directory nor a plain file",
                source.display()
            );
            std::fs::copy(&source, &target).unwrap_or_else(|e| fail("copy", &source, e));
            #[cfg(unix)]
            if let Some((uid, gid)) = run_as {
                std::os::unix::fs::chown(&target, Some(uid), Some(gid))
                    .unwrap_or_else(|e| fail("chown", &target, e));
            }
        }
    }
}

/// The directory that holds this account's templates: `ngr-test-pg-templates` in the temporary
/// directory ([`account_temp_dir`]).
fn templates_dir() -> PathBuf {
    account_temp_dir("ngr-test-pg-templates")
}

/// A directory named `name` in the temporary directory that only this account uses. On Windows
/// the temporary directory is the account's own. On Unix it is usually shared, so the name
/// carries the user id, the directory is made owner-only, and one that another account owns or
/// can enter is refused: what another account planted there (a template, a link where a lock
/// file goes) would be used as this account's.
pub(crate) fn account_temp_dir(name: &str) -> PathBuf {
    #[cfg(not(unix))]
    {
        let dir = std::env::temp_dir().join(name);
        match std::fs::create_dir(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => panic!("cannot create {}: {e}", dir.display()),
        }
        dir
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        let uid = current_uid();
        let dir = std::env::temp_dir().join(format!("{name}-{uid}"));
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => panic!("cannot create {}: {e}", dir.display()),
        }
        let meta = std::fs::symlink_metadata(&dir)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()));
        assert!(
            meta.is_dir() && meta.uid() == uid && meta.mode() & 0o077 == 0,
            "{} must be a directory that only this account owns and can enter; remove it",
            dir.display()
        );
        dir
    }
}

/// The user id the tests run as, from the `id` command (no `unsafe` call).
#[cfg(unix)]
fn current_uid() -> u32 {
    let out = Command::new("id")
        .arg("-u")
        .output()
        .unwrap_or_else(|e| panic!("cannot run id: {e}"));
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .unwrap_or_else(|e| panic!("id -u printed no user id: {e}"))
}

/// 32 random hex digits.
pub fn random_password() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("random bytes");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn has_tools(dir: &Path) -> bool {
    dir.join(format!("initdb{EXE}")).is_file() && dir.join(format!("pg_ctl{EXE}")).is_file()
}

/// The directory with `initdb` and `pg_ctl`, by the lookup order of the module's documentation.
fn find_bin() -> PathBuf {
    if let Some(dir) = std::env::var_os("NGR_TEST_PG_BIN") {
        let dir = PathBuf::from(dir);
        assert!(
            has_tools(&dir),
            "NGR_TEST_PG_BIN is {} but it holds no initdb and pg_ctl",
            dir.display()
        );
        return dir;
    }
    if let Some(path) = std::env::var_os("PATH")
        && let Some(dir) = std::env::split_paths(&path).find(|d| has_tools(d))
    {
        return dir;
    }
    if let Some(dir) = highest_installed() {
        return dir;
    }
    if let Some(dir) = std::env::var_os("PGBIN") {
        let dir = PathBuf::from(dir);
        if has_tools(&dir) {
            return dir;
        }
    }
    panic!(
        "no PostgreSQL found: the server's tests and the hardware checks start a throwaway one \
         and need initdb and pg_ctl (looked in NGR_TEST_PG_BIN, PATH, /usr/lib/postgresql/*/bin \
         and PGBIN); install PostgreSQL or point NGR_TEST_PG_BIN at its bin directory"
    );
}

/// The `bin` directory of the highest major version under `/usr/lib/postgresql` (Debian and
/// Ubuntu).
fn highest_installed() -> Option<PathBuf> {
    let mut versions: Vec<(u32, PathBuf)> = std::fs::read_dir("/usr/lib/postgresql")
        .ok()?
        .filter_map(|e| {
            let e = e.ok()?;
            let major = e.file_name().to_str()?.parse::<u32>().ok()?;
            Some((major, e.path().join("bin")))
        })
        .filter(|(_, bin)| has_tools(bin))
        .collect();
    versions.sort();
    versions.pop().map(|(_, bin)| bin)
}

/// `Some((uid, gid))` of the `postgres` account when the tests run as root, since PostgreSQL
/// refuses to run as root; `None` otherwise. The ids come from the `id` command, so no
/// `unsafe` call is needed to look the account up.
#[cfg(unix)]
fn root_identity() -> Option<(u32, u32)> {
    let id = |args: &[&str]| -> Option<u32> {
        let out = Command::new("id").args(args).output().ok()?;
        String::from_utf8(out.stdout).ok()?.trim().parse().ok()
    };
    if id(&["-u"])? != 0 {
        return None;
    }
    let uid = id(&["-u", "postgres"]);
    let gid = id(&["-g", "postgres"]);
    match (uid, gid) {
        (Some(u), Some(g)) => Some((u, g)),
        _ => panic!(
            "the tests run as root, which PostgreSQL refuses, and there is no `postgres` account \
             to run it as: run the tests as an ordinary user"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::report_lines;

    #[test]
    fn the_report_keeps_the_connection_lines_and_drops_the_other_debug_entries_whole() {
        let log = "\
waiting for server to start
2026-12-20 07:25:45.935 UTC 1797751545.935 [1187] LOG:  starting PostgreSQL
2026-12-20 07:25:46.018 UTC 1797751546.018 [1187] DEBUG:  forked new backend, pid=1194 socket=8
2026-12-20 07:25:46.018 UTC 1797751546.018 [1187] DEBUG:  forked new client backend, pid=1195 socket=9
2026-12-20 07:25:46.019 UTC 1797751546.019 [1194] LOG:  connection received: host=127.0.0.1 port=57084
2026-12-20 07:25:47.000 UTC 1797751547.000 [1201] DEBUG:  index now contains 0 row versions
2026-12-20 07:25:47.000 UTC 1797751547.000 [1201] DETAIL:  0 index row versions were removed.
\t0 index pages were newly deleted.
2026-12-20 07:25:47.000 UTC 1797751547.000 [1201] CONTEXT:  while vacuuming index
2026-12-20 07:25:47.100 UTC 1797751547.100 [1194] LOG:  could not receive data from client
2026-12-20 07:25:47.100 UTC 1797751547.100 [1194] DETAIL:  connection reset
2026-12-20 07:25:47.200 UTC 1797751547.200 [1187] DEBUG:  server process (PID 1194) exited with exit code 0
2026-12-20 07:25:47.300 UTC 1797751547.300 [1187] DEBUG:  checkpoint starting: time
\tmore of the checkpoint
";
        let kept = report_lines(log);
        let has = |text: &str| kept.iter().any(|line| line.contains(text));
        for line in [
            "waiting for server to start",
            "starting PostgreSQL",
            "forked new backend, pid=1194",
            "forked new client backend, pid=1195",
            "connection received",
            "could not receive data from client",
            "DETAIL:  connection reset",
            "server process (PID 1194) exited",
        ] {
            assert!(has(line), "{line:?} is not in {kept:#?}");
        }
        for line in [
            "index now contains",
            "index row versions were removed",
            "newly deleted",
            "while vacuuming index",
            "checkpoint starting",
            "more of the checkpoint",
        ] {
            assert!(!has(line), "{line:?} is in {kept:#?}");
        }
    }
}
