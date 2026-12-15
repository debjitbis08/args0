//! Library surface of `args0-server` shared by the `args0` binary and integration tests.
//!
//! Only self-contained HTTP security building blocks live here (no `AppState` coupling), so the
//! SEC-7 preview proxy can be exercised directly by `tests/security_preview.rs`.

pub mod auth;
pub mod http_security;
pub mod preview;
