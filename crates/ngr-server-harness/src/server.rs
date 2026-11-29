//! The `ngr-server` binary as a child process: its configuration file, its start on a fresh port
//! with a retry when another process takes a port first, and its health answer. The harness runs
//! the binary rather than linking the `server` crate, so a check runs the server as a deployment
//! does (ADR-514).
//!
//! The configuration names an object server binary, which the server starts as its own child
//! (ADR-491): the server's tests give their fake (`ngr-fake-object-server`), a check that stores
//! results gives the pinned RustFS ([`rustfs_bin`]).

use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::ports::{PORT_ATTEMPTS, free_port, log_shows_lost_port};
use crate::postgres::TestPostgres;
use crate::process::log_tail;

/// The server binary and the object server binary its configurations name.
#[derive(Debug, Clone)]
pub struct ServerBinary {
    server: PathBuf,
    object_server: PathBuf,
}

impl ServerBinary {
    /// `server` is the `ngr-server` binary; `object_server` is the binary the configuration's
    /// `[object_server]` table names (each configuration gets a private copy of it).
    pub fn new(server: impl Into<PathBuf>, object_server: impl Into<PathBuf>) -> ServerBinary {
        ServerBinary {
            server: server.into(),
            object_server: object_server.into(),
        }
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
    /// `credentials` (made here) in `dir`, and a free port other than `http_port` (two ports
    /// picked one after the other can be the same, and the server refuses a configuration in
    /// which they are). A literal string, since a Windows path holds backslashes.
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
        std::fs::write(
            &path,
            format!(
                "[http]\nport = {port}\nshutdown_grace_secs = 2\n\
                 [instruction_key]\npath = '{}'\n\
                 {}\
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
        let mut last = String::new();
        for attempt in 0..PORT_ATTEMPTS {
            let port = free_port();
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
                assert!(Instant::now() < deadline, "the server never answered");
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        panic!("a port was lost in all {PORT_ATTEMPTS} attempts; the last: {last}");
    }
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
    /// so the copy is owner-only whatever the source's mode, and the table never gives the
    /// object server the server's own port.
    #[test]
    fn the_object_server_copy_is_private_and_its_port_is_not_the_servers() {
        let source_dir = tempfile::tempdir().unwrap();
        let source = source_dir.path().join("object-server-binary");
        std::fs::write(&source, b"stand-in").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o775)).unwrap();
        }
        let binary = ServerBinary::new("ngr-server", &source);
        let dir = tempfile::tempdir().unwrap();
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
        for _ in 0..20 {
            let port = crate::ports::free_port();
            let table = binary.object_server_table(dir.path(), Some(port));
            assert!(!table.contains(&format!("port = {port}\n")), "{table}");
        }
    }
}
