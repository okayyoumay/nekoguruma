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
        let t_find = std::time::Instant::now();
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
        measure_phase("find", t_find);
        let t_copy = std::time::Instant::now();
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
        measure_phase("copy", t_copy);
        let t_start = std::time::Instant::now();
        // A free port is only known to be free for a moment; try again when another process
        // takes it before the server binds.
        let mut last = String::new();
        for _attempt in 0..5 {
            pg.port = free_port();
            pg.write_settings();
            match pg.pg_ctl(&["start", "-w", "-t", "60", "-l"], Some(&pg.log_path())) {
                Ok(()) => {
                    pg.running = true;
                    measure_phase("start", t_start);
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

    fn log_tail(&self) -> String {
        let text = std::fs::read_to_string(self.log_path()).unwrap_or_default();
        let lines: Vec<&str> = text.lines().collect();
        let from = lines.len().saturating_sub(30);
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
    pub async fn pool_connected(&self) -> sqlx::PgPool {
        PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_secs(5))
            .connect_with(self.options())
            .await
            .expect("connect to the test database")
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

/// Settings go into the file and not into `pg_ctl -o`, which is quoted differently on
/// Windows. The listener is TCP on 127.0.0.1 only: an empty `unix_socket_directories` (the
/// default directory is not writable by an ordinary user).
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
         max_connections = 30\n"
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
/// directory, which is the account's own on Windows. On Unix the temporary directory is usually
/// shared, so the name carries the user id, and a directory that another account owns or can
/// write to is refused: a template planted there would run as this account (or as `postgres`).
fn templates_dir() -> PathBuf {
    #[cfg(not(unix))]
    {
        let dir = std::env::temp_dir().join("ngr-test-pg-templates");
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
        let dir = std::env::temp_dir().join(format!("ngr-test-pg-templates-{uid}"));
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

/// MEASUREMENT ONLY (reverted before merge): appends a phase's time to a file of this process's
/// own in `NGR_TEST_PG_PHASES`, when set.
fn measure_phase(phase: &str, since: std::time::Instant) {
    let Some(dir) = std::env::var_os("NGR_TEST_PG_PHASES") else {
        return;
    };
    use std::io::Write as _;
    let path = Path::new(&dir).join(format!("{}.txt", std::process::id()));
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("open the phase file");
    writeln!(f, "{phase} {:.6}", since.elapsed().as_secs_f64()).expect("write the phase file");
}
