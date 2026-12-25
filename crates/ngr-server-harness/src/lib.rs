//! Starts the server as a deployment runs it, for tests and hardware checks outside the `server`
//! crate (ADR-514): a throwaway PostgreSQL ([`postgres`]), the `ngr-server` binary as a child
//! process with its bundled object server and its administration commands ([`server`]), and a
//! client for its Web API ([`http`]). The binary `ngr-e2e-server` puts them together into one
//! running server, with a test operator, a real agent with the simulators and offline test agents,
//! for the browser tests (ADR-566, ADR-572). [`agent`] runs that agent, and the server's
//! end-to-end tests with it; [`sim_worker`] is the job document they give it.
//!
//! The server's own tests (`crates/server/tests/postgres/`) use it. It links no part of the
//! `server` crate, so a hardware check can share it rather than copy it (ADR-397): the caller
//! names the binaries it runs, and the server's tests give the ones Cargo built for them.
//! Everything here panics on failure, naming what failed, as test helpers do; a missing
//! PostgreSQL or RustFS fails the caller rather than skipping it (ADR-458).

pub mod agent;
pub mod http;
pub mod ports;
pub mod postgres;
pub mod process;
pub mod server;
#[path = "../../j2534-0404-service/tests/common/sim_worker.rs"]
pub mod sim_worker;

/// Makes `path` accessible to its owner alone, whatever the umask: the server and the agent
/// refuse files and directories that others can write. On other systems it changes nothing.
fn make_owner_only(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .unwrap_or_else(|e| panic!("make {} owner-only: {e}", path.display()));
    }
    #[cfg(not(unix))]
    let _ = path;
}
