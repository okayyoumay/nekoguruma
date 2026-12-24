//! Starts the server as a deployment runs it, for tests and hardware checks outside the `server`
//! crate (ADR-514): a throwaway PostgreSQL ([`postgres`]), the `ngr-server` binary as a child
//! process with its bundled object server and its administration commands ([`server`]), and a
//! client for its Web API ([`http`]). The binary `ngr-e2e-server` puts them together into one
//! running server, with a test operator and test agents, for the browser tests (ADR-566).
//!
//! The server's own tests (`crates/server/tests/postgres/`) use it. It links no part of the
//! `server` crate, so a hardware check can share it rather than copy it (ADR-397): the caller
//! names the binaries it runs, and the server's tests give the ones Cargo built for them.
//! Everything here panics on failure, naming what failed, as test helpers do; a missing
//! PostgreSQL or RustFS fails the caller rather than skipping it (ADR-458).

pub mod http;
pub mod ports;
pub mod postgres;
pub mod process;
pub mod server;
