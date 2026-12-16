//! Ports for the child processes a test starts, and how a child's log shows that a port it was
//! given went to another process before it bound it.

/// How many ports a start that binds a picked port in a child process tries.
pub const PORT_ATTEMPTS: usize = 5;

/// The status with which the server's fake object server (`ngr-fake-object-server`) ends when its
/// bind finds the address in use, which it refuses as a status of its own modes: a lost port,
/// told from a child that ends on purpose.
pub const LOST_PORT_EXIT: u8 = 98;

/// A port that was free a moment ago and that no other test process of this account was handed.
/// Another process may still take it before it is used, so a caller that hands it to a child
/// process or to PostgreSQL retries with a new one ([`crate::postgres::TestPostgres::start`],
/// [`crate::server::ServerBinary::start_with`]); a server started in the test's own process binds
/// port 0 instead. A caller that needs a port nothing listens on uses it only where no one binds
/// it.
///
/// The port is reserved by a lock on a file named after it in a directory this account's test
/// processes share ([`reserve`], in `nekoguruma-test-ports`, [`crate::postgres::account_temp_dir`]); a
/// port another holder has locked is skipped. Without the reservation two tests running at once
/// can be handed the same port, since the operating system may give out a port again once the
/// probe that found it is closed. A child that then finds the port in use ends and is retried, but
/// the pinned object server (RustFS) binds its listener with `SO_REUSEPORT`, so a second one on
/// the same port starts without an error and the kernel spreads the connections over both: a
/// request reaches the other test's server and fails. (`SO_REUSEPORT` groups only sockets of one
/// user, so another account's server is refused the port, and retried, as before.)
///
/// A process keeps its latest [`HELD_MAX`] reservations, until it ends: nextest runs each test in
/// a process of its own, which hands out a few ports; under `cargo test` one process runs a whole
/// test binary, and the bound keeps its open lock files well below a file-descriptor limit of 1024.
/// A port whose reservation was dropped is still not handed out while something listens on it.
pub fn free_port() -> u16 {
    static DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    let dir = DIR.get_or_init(|| crate::postgres::account_temp_dir("nekoguruma-test-ports"));
    free_port_in(dir, || {
        std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .expect("bind a free port")
            .local_addr()
            .expect("the bound address")
            .port()
    })
}

/// How many reservations a process keeps (see [`free_port`]).
const HELD_MAX: usize = 256;

/// [`free_port`] with the reservations in `dir` and the ports from `probe`.
fn free_port_in(dir: &std::path::Path, mut probe: impl FnMut() -> u16) -> u16 {
    for _ in 0..1000 {
        let port = probe();
        if let Some(lock) = reserve(dir, port) {
            let mut held = HELD
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if held.len() == HELD_MAX {
                held.pop_front();
            }
            held.push_back(lock);
            return port;
        }
    }
    panic!(
        "1000 free ports in a row were reserved by other holders (in {})",
        dir.display()
    );
}

/// The reservations this process holds, oldest first.
static HELD: std::sync::Mutex<std::collections::VecDeque<std::fs::File>> =
    std::sync::Mutex::new(std::collections::VecDeque::new());

/// Reserves `port` in `dir`: the locked file `<port>.lock`, which the caller keeps for as long as
/// the reservation lasts, or `None` when another holder has it locked (another process, or another
/// reservation in this one). The operating system drops the lock when its holder ends, so a killed
/// test leaves no reservation behind, only the empty file. `dir` exists.
pub(crate) fn reserve(dir: &std::path::Path, port: u16) -> Option<std::fs::File> {
    let path = dir.join(format!("{port}.lock"));
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .unwrap_or_else(|error| {
            panic!("the port reservation {} must open: {error}", path.display())
        });
    match file.try_lock() {
        Ok(()) => Some(file),
        Err(std::fs::TryLockError::WouldBlock) => None,
        Err(std::fs::TryLockError::Error(error)) => {
            panic!("the port reservation {} must lock: {error}", path.display())
        }
    }
}

/// Whether the log of an `ngr-server` process shows that a port it needed was lost: its own
/// port in use, the object server's port in use, the fake object server ending with
/// [`LOST_PORT_EXIT`], or the real one's forwarded "Address in use" line.
pub fn log_shows_lost_port(log: &str) -> bool {
    log.contains("cannot listen on")
        || log.contains("object_server.port) is in use")
        || log.lines().any(|line| {
            (line.contains("ended before it was ready")
                && (line.contains(&format!("status: {LOST_PORT_EXIT}"))
                    || line.contains(&format!("code: {LOST_PORT_EXIT}"))))
                || (line.contains("object server output") && line.contains("Address in use"))
        })
}

#[cfg(test)]
mod tests {
    use super::{free_port, free_port_in, log_shows_lost_port, reserve};

    #[test]
    fn a_reserved_port_is_refused_until_its_holder_lets_it_go() {
        let dir = tempfile::tempdir().unwrap();
        let held = reserve(dir.path(), 40000).expect("a port nobody holds is reserved");
        assert!(
            reserve(dir.path(), 40000).is_none(),
            "a held port is refused"
        );
        assert!(
            reserve(dir.path(), 40001).is_some(),
            "another port is not affected"
        );
        drop(held);
        assert!(
            reserve(dir.path(), 40000).is_some(),
            "a port whose holder ended is reserved again"
        );
    }

    #[test]
    fn a_port_handed_out_stays_reserved() {
        let port = free_port();
        let dir = crate::postgres::account_temp_dir("nekoguruma-test-ports");
        assert!(
            reserve(&dir, port).is_none(),
            "port {port} was handed out but another holder could reserve it"
        );
    }

    #[test]
    fn a_port_another_holder_has_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let _other = reserve(dir.path(), 40010).unwrap();
        let mut probes = [40010, 40010, 40011].into_iter();
        assert_eq!(free_port_in(dir.path(), || probes.next().unwrap()), 40011);
        assert!(
            reserve(dir.path(), 40011).is_none(),
            "the port handed out is reserved"
        );
    }

    #[test]
    fn a_lost_port_in_the_log_is_told_from_other_ends() {
        assert!(log_shows_lost_port(
            "ERROR cannot listen on 127.0.0.1:1: in use"
        ));
        assert!(log_shows_lost_port(
            "127.0.0.1:2 (object_server.port) is in use; if"
        ));
        assert!(log_shows_lost_port(
            "2026-11-20T09:59:58Z the object server ended before it was ready: exited with exit status: 98"
        ));
        assert!(log_shows_lost_port(
            "the object server ended before it was ready: exited with exit code: 98"
        ));
        assert!(log_shows_lost_port(
            "INFO object server output stream=\"stderr\" line=Server runtime failed: Address in use (os error 98)"
        ));
        assert!(!log_shows_lost_port(
            "2026-11-20T09:59:98Z the object server ended before it was ready: exited with exit status: 7"
        ));
        assert!(!log_shows_lost_port("the object server refused the bucket"));
    }
}
