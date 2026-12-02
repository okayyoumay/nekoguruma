#![expect(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    reason = "staged adoption, ADR-502"
)]
pub mod config;
pub mod error;
pub mod preload;
pub mod service;
#[cfg(all(test, debug_assertions))]
mod test_support;
