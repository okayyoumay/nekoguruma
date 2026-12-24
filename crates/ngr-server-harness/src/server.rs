//! The `ngr-server` binary as a child process: its configuration file, its start on a fresh port
//! with a retry when another process takes a port first, its health answer, and its
//! administration commands (a local user added, an agent registration code issued). The harness
//! runs the binary rather than linking the `server` crate, so a check runs the server as a
//! deployment does (ADR-514).
//!
//! The configuration names an object server binary, which the server starts as its own child
//! (ADR-491): the server's tests give their fake (`ngr-fake-object-server`), a check that stores
//! results gives the pinned RustFS ([`rustfs_bin`]).

use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use crate::ports::{PORT_ATTEMPTS, free_port, log_shows_lost_port};
use crate::postgres::TestPostgres;
use crate::process::{log_tail, wait_output};

/// The server binary and the object server binary its configurations name.
#[derive(Debug, Clone)]
pub struct ServerBinary {
    server: PathBuf,
    object_server: PathBuf,
    ui_dir: Option<PathBuf>,
}

impl ServerBinary {
    /// `server` is the `ngr-server` binary; `object_server` is the binary the configuration's
    /// `[object_server]` table names (each configuration gets a private copy of it).
    pub fn new(server: impl Into<PathBuf>, object_server: impl Into<PathBuf>) -> ServerBinary {
        ServerBinary {
            server: server.into(),
            object_server: object_server.into(),
            ui_dir: None,
        }
    }

    /// The same binaries, whose configurations also name `dir`, an absolute path, as the UI
    /// directory (`[ui] dir`).
    #[must_use]
    pub fn with_ui_dir(mut self, dir: impl Into<PathBuf>) -> ServerBinary {
        self.ui_dir = Some(dir.into());
        self
    }

    /// A command that runs the server with `args`, its standard streams closed.
    pub fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(&self.server);
        c.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        c
    }

    /// A private copy of the object server binary inside `dir`: the server refuses a binary that
    /// group or others can write, and a build under a umask of 002 leaves the file (and the
    /// directory Cargo builds into) group-writable, so the copy, and `dir` (a temporary directory
    /// of the test, which a umask of 002 also leaves group-writable), are made owner-only.
    pub fn object_server_copy(&self, dir: &Path) -> PathBuf {
        let name = self.object_server.file_name().unwrap_or_else(|| {
            panic!(
                "the object server binary {} names no file",
                self.object_server.display()
            )
        });
        let target = dir.join(name);
        if !target.exists() {
            std::fs::copy(&self.object_server, &target).unwrap_or_else(|e| {
                panic!(
                    "copy the object server {}: {e}",
                    self.object_server.display()
                )
            });
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                for path in [target.as_path(), dir] {
                    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
                        .unwrap_or_else(|e| panic!("make {} owner-only: {e}", path.display()));
                }
            }
        }
        target
    }

    /// The `[object_server]` table of a configuration file in `dir`: a private copy of the
    /// object server binary, a data directory `object-server` and a credentials directory
    /// `credentials` (made here) in `dir`, and a free port other than `http_port` (the server
    /// refuses a configuration in which they are the same; [`free_port`]'s reservations already
    /// keep this process from being handed a port it was handed a moment ago). A literal string, since a Windows path holds backslashes.
    pub fn object_server_table(&self, dir: &Path, http_port: Option<u16>) -> String {
        let credentials = dir.join("credentials");
        std::fs::create_dir_all(&credentials).expect("a credentials directory");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Owner-only whatever the umask: the server refuses a group-writable directory.
            std::fs::set_permissions(&credentials, std::fs::Permissions::from_mode(0o700))
                .expect("make the credentials directory owner-only");
        }
        format!(
            "[object_server]\nbinary = '{}'\ndata_dir = '{}'\ncredentials_dir = '{}'\nport = {}\n",
            self.object_server_copy(dir).display(),
            dir.join("object-server").display(),
            credentials.display(),
            std::iter::repeat_with(free_port)
                .find(|port| Some(*port) != http_port)
                .expect("an endless sequence of free ports holds one other than the server's")
        )
    }

    /// A configuration file `ngr-server.toml` in `dir` for a server on `port` over
    /// `database_url`, whose key file is `instruction.key` in `dir`.
    pub fn write_config(&self, dir: &Path, port: u16, database_url: &str) -> PathBuf {
        self.write_config_with(dir, port, database_url, &dir.join("instruction.key"))
    }

    /// [`ServerBinary::write_config`] with the key file at `key`.
    pub fn write_config_with(
        &self,
        dir: &Path,
        port: u16,
        database_url: &str,
        key: &Path,
    ) -> PathBuf {
        let path = dir.join("ngr-server.toml");
        // A literal string: a Windows path holds backslashes.
        let ui = self
            .ui_dir
            .as_ref()
            .map(|ui| format!("[ui]\ndir = '{}'\n", ui.display()))
            .unwrap_or_default();
        std::fs::write(
            &path,
            format!(
                "[http]\nport = {port}\nshutdown_grace_secs = 2\n\
                 [instruction_key]\npath = '{}'\n\
                 {}\
                 {ui}\
                 [database]\nurl = \"{database_url}\"\nconnect_timeout_secs = 2\n",
                key.display(),
                self.object_server_table(dir, Some(port))
            ),
        )
        .unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
        path
    }

    /// Starts the server on `pg` with its configuration in `dir` and returns the child, its port
    /// and its health answer. The reply must be the server's own, so a stranger on the port
    /// cannot pass for it.
    ///
    /// `edit` changes the configuration file once it is written (it is written again for every
    /// attempt, with new ports), and `limit` bounds how long one attempt waits for the server.
    /// The object server's port in the file is picked the same way as the server's own, so a
    /// server that ends with exit 1 and a log that shows a lost port is tried again, at most
    /// [`PORT_ATTEMPTS`] times in all; any other end panics with the status and the log's tail.
    pub fn start_with(
        &self,
        dir: &Path,
        pg: &TestPostgres,
        limit: Duration,
        edit: impl Fn(&Path),
    ) -> (Child, u16, String) {
        self.start_attempts(dir, pg, None, limit, edit)
    }

    /// [`ServerBinary::start_with`] on the port `port`, which the caller chose, with the
    /// configuration as written. A lost port is still tried again, since the object server's is
    /// picked anew; a server port that another process holds fails every attempt.
    pub fn start_on(&self, dir: &Path, pg: &TestPostgres, port: u16, limit: Duration) -> Child {
        self.start_attempts(dir, pg, Some(port), limit, |_| {}).0
    }

    /// The attempts of [`ServerBinary::start_with`] and [`ServerBinary::start_on`]: a port that
    /// is `None` is picked anew for every attempt.
    fn start_attempts(
        &self,
        dir: &Path,
        pg: &TestPostgres,
        fixed_port: Option<u16>,
        limit: Duration,
        edit: impl Fn(&Path),
    ) -> (Child, u16, String) {
        let mut last = String::new();
        for attempt in 0..PORT_ATTEMPTS {
            let port = fixed_port.unwrap_or_else(free_port);
            let path = self.write_config(dir, port, &pg.url());
            edit(&path);
            // The child's log goes to a file, so that a health answer counts only once this child
            // has logged that it listens on this port: a port that was free a moment before may
            // since belong to another test's server, whose answer would otherwise be taken for
            // this one's.
            let log_path = dir.join(format!("server-{attempt}.log"));
            let log = std::fs::File::create(&log_path)
                .unwrap_or_else(|e| panic!("create {}: {e}", log_path.display()));
            let config = path
                .to_str()
                .unwrap_or_else(|| panic!("the configuration path {} is no UTF-8", path.display()));
            let mut command = self.command(&["--config", config]);
            command.stderr(log);
            let mut child = command
                .spawn()
                .unwrap_or_else(|e| panic!("start {}: {e}", self.server.display()));
            let origin = format!("127.0.0.1:{port}");
            let deadline = Instant::now() + limit;
            loop {
                let ours = std::fs::read_to_string(&log_path)
                    .is_ok_and(|text| text.contains("listening") && text.contains(&origin));
                let reply = get_health(port).filter(|t| t.contains(r#"{"status":"ok"}"#));
                let ended = child.try_wait().expect("ask whether the server has ended");
                if let (true, Some(text), None) = (ours, reply, ended) {
                    return (child, port, text);
                }
                if let Some(status) = child.try_wait().expect("ask whether the server has ended") {
                    let log = std::fs::read_to_string(&log_path).unwrap_or_default();
                    assert!(
                        status.code() == Some(1) && log_shows_lost_port(&log),
                        "the server ended unexpectedly ({status}):\n{}",
                        log_tail(&log)
                    );
                    last = format!("{status}:\n{}", log_tail(&log));
                    break; // a port was lost to another process: try new ports
                }
                if Instant::now() >= deadline {
                    // Ended first, so that the ports' reservations, which end with this process,
                    // do not outlive the test while the child still binds them.
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("the server never answered");
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        panic!("a port was lost in all {PORT_ATTEMPTS} attempts; the last: {last}");
    }
}

impl ServerBinary {
    /// Runs the server binary with `args` and waits up to `limit` for it, its standard output
    /// and error captured. With `stdin` the bytes are written to its standard input, which is
    /// then closed (a command that exits before reading them all is not an error here);
    /// without, its standard input is empty. Panics when it does not end within `limit`.
    pub fn run_command(&self, args: &[&str], stdin: Option<&[u8]>, limit: Duration) -> Output {
        let mut command = Command::new(&self.server);
        command
            .args(args)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .unwrap_or_else(|e| panic!("start {}: {e}", self.server.display()));
        if let Some(bytes) = stdin {
            let mut pipe = child
                .stdin
                .take()
                .expect("the command's standard input is piped");
            // The command may exit before it reads everything (an over-long input).
            let _ = pipe.write_all(bytes);
        }
        wait_output(child, limit)
    }

    /// Adds the local user `username` (display name `name`, `roles`) with `password` through
    /// `ngr-server user add` on the configuration `config`, and returns the operator ID it
    /// printed. The password must meet the server's rules for one (12 characters to 1024 bytes
    /// of UTF-8, no control characters; ADR-469). Panics, with the command's error output, which
    /// names the rule but not the password, unless it succeeds.
    pub fn add_user(
        &self,
        config: &Path,
        username: &str,
        name: &str,
        roles: &[&str],
        password: &str,
    ) -> String {
        let config = utf8(config);
        let mut args = vec![
            "user",
            "add",
            "--config",
            config,
            "--username",
            username,
            "--name",
            name,
        ];
        for role in roles {
            args.extend(["--role", role]);
        }
        let line = succeeded(
            &self.run_command(&args, Some(password.as_bytes()), COMMAND_LIMIT),
            "ngr-server user add",
        );
        text_field(&line, "operator_id")
    }

    /// Issues an agent registration code for the agent key whose fingerprint is `agent_key`
    /// (64 hex digits), owned by the operator `owner` and naming the agent `name`, through
    /// `ngr-server registration-code` on the configuration `config`. Panics, with the
    /// command's error output, unless it succeeds.
    pub fn registration_code(
        &self,
        config: &Path,
        owner: &str,
        name: &str,
        agent_key: &str,
    ) -> IssuedCode {
        let args = [
            "registration-code",
            "--config",
            utf8(config),
            "--owner",
            owner,
            "--name",
            name,
            "--agent-key",
            agent_key,
        ];
        let line = succeeded(
            &self.run_command(&args, None, COMMAND_LIMIT),
            "ngr-server registration-code",
        );
        IssuedCode {
            code: text_field(&line, "code"),
            expires_at: text_field(&line, "expires_at"),
            server_key_id: text_field(&line, "server_key_id"),
        }
    }
}

/// How long [`ServerBinary::add_user`] and [`ServerBinary::registration_code`] wait for the
/// command: it connects to the database and, for a user, hashes the password.
const COMMAND_LIMIT: Duration = Duration::from_secs(60);

/// A registration code as `ngr-server registration-code` prints it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssuedCode {
    /// The code the agent redeems.
    pub code: String,
    /// The expiry, UTC, `YYYY-MM-DDTHH:MM:SSZ`.
    pub expires_at: String,
    /// The ID of the instruction key the code was issued under, which the agent is given to
    /// check the server against (`ngr-agent register --server-key`).
    pub server_key_id: String,
}

fn utf8(path: &Path) -> &str {
    path.to_str()
        .unwrap_or_else(|| panic!("the path {} is no UTF-8", path.display()))
}

/// The JSON line a command printed, or a panic with its status and error output.
fn succeeded(output: &Output, what: &str) -> serde_json::Value {
    assert!(
        output.status.success(),
        "{what} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "{what} printed no JSON line ({e}): {}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

/// The text field `name` of a command's JSON line, or a panic that shows the line.
fn text_field(line: &serde_json::Value, name: &str) -> String {
    line[name]
        .as_str()
        .unwrap_or_else(|| panic!("the line has no text field `{name}`: {line}"))
        .to_owned()
}

/// The whole answer of `GET /api/v1/health` on the loopback `port`, or `None` when nothing
/// answers there within five seconds.
pub fn get_health(port: u16) -> Option<String> {
    let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    write!(
        s,
        "GET /api/v1/health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut text = String::new();
    s.read_to_string(&mut text).ok()?;
    Some(text)
}

/// The pinned RustFS binary that `scripts/fetch-rustfs.sh` fetches, from `NGR_TEST_RUSTFS_BIN`,
/// or a panic that names the script (as a missing PostgreSQL fails, ADR-458).
pub fn rustfs_bin() -> PathBuf {
    let Some(path) = std::env::var_os("NGR_TEST_RUSTFS_BIN") else {
        panic!(
            "NGR_TEST_RUSTFS_BIN is not set: the server's tests and the hardware checks start the \
             pinned RustFS; run scripts/fetch-rustfs.sh and set the variable to the path it prints"
        );
    };
    let path = PathBuf::from(path);
    assert!(
        path.is_file(),
        "NGR_TEST_RUSTFS_BIN is {} but that is no file; run scripts/fetch-rustfs.sh",
        path.display()
    );
    path
}

#[cfg(test)]
mod tests {
    use super::ServerBinary;

    /// The server refuses an object server binary or directory that group or others can write,
    /// so the copy and its directory are owner-only whatever their modes were.
    #[test]
    fn the_object_server_copy_is_private() {
        let source_dir = tempfile::tempdir().unwrap();
        let source = source_dir.path().join("object-server-binary");
        std::fs::write(&source, b"stand-in").unwrap();
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for path in [source.as_path(), dir.path()] {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o775)).unwrap();
            }
        }
        let binary = ServerBinary::new("ngr-server", &source);
        let copy = binary.object_server_copy(dir.path());
        assert_eq!(copy, dir.path().join("object-server-binary"));
        assert_eq!(std::fs::read(&copy).unwrap(), b"stand-in");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for path in [copy.as_path(), dir.path()] {
                let mode = std::fs::metadata(path).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o700, "{}", path.display());
            }
        }
    }
}
