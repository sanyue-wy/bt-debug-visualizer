//! bt-debugd — standalone backend process (R8, R34).
//!
//! Owns the COM port, serves the frontend static files and the WebSocket on 127.0.0.1 only,
//! and exposes a CLI for status/stop/selftest. The frontend is a separate process: killing it
//! neither stops the backend nor releases the transport (V7, AC-36).

pub mod cli;
pub mod configmap;
pub mod host;
pub mod metrics;
pub mod paths;
pub mod pipeline;
pub mod runtime;
pub mod security;
pub mod selftest;
pub mod server;
pub mod session;
pub mod settings;
pub mod single_instance;
pub mod soak;
pub mod v13;

pub fn main_entry() -> i32 {
    cli::dispatch()
}