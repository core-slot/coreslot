//! coreslot's protocol: units, bodies, the state directory, the machine's readings and admission.

#![forbid(unsafe_code)]

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
compile_error!("coreslot does not support this system: it runs on macOS and Linux only");

pub mod config;
pub mod docker;
pub mod engine;
pub mod errors;
pub mod hooks;
pub mod memsample;
pub mod needs;
pub mod runstats;
pub mod spec;
pub mod state;
pub mod store;
pub mod telemetry;
pub mod watch;
pub mod wire;
