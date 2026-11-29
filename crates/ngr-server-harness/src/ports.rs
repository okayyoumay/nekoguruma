//! Ports for the child processes a test starts, and how a child's log shows that a port it was
//! given went to another process before it bound it.

/// How many ports a start that binds a picked port in a child process tries.
pub const PORT_ATTEMPTS: usize = 5;

/// The status with which the server's fake object server (`ngr-fake-object-server`) ends when its
/// bind finds the address in use, which it refuses as a status of its own modes: a lost port,
/// told from a child that ends on purpose.
pub const LOST_PORT_EXIT: u8 = 98;

/// A port that was free a moment ago. Another process may take it before it is used, so a caller
/// that hands it to a child process or to PostgreSQL retries with a new one
/// ([`crate::postgres::TestPostgres::start`], [`crate::server::ServerBinary::start_with`]); a
/// server started in the test's own process binds port 0 instead. A caller that needs a port
/// nothing listens on uses it only where no one binds it.
pub fn free_port() -> u16 {
    std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .expect("bind a free port")
        .local_addr()
        .expect("the bound address")
        .port()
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
    use super::log_shows_lost_port;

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
