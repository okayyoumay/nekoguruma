//! Starts the server as a deployment runs it, for tests and hardware checks outside the `server`
//! crate (ADR-514): a throwaway PostgreSQL ([`postgres`]), the `ngr-server` binary as a child
//! process with its bundled object server ([`server`]), and a client for its Web API ([`http`]).
//!
//! The server's own tests (`crates/server/tests/postgres/`) and `ngr-hw-checks` both use it
//! (ADR-397). It links no part of the `server` crate: the caller names the binaries it runs, so
//! the server's tests give the ones Cargo built for them and a hardware check the ones the check
//! host installed. Everything here panics on failure, naming what failed, as test helpers do; a
//! missing PostgreSQL or RustFS fails the caller rather than skipping it (ADR-458).

pub mod http;
pub mod ports;
pub mod postgres;
pub mod process;
pub mod server;
