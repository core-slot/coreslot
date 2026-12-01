//! Every kernel call coreslot makes, and the only crate of the workspace with `unsafe` code.

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
compile_error!("coreslot does not support this system: it runs on macOS and Linux only");

pub mod event;
pub mod fs;
pub mod host;
pub mod proc;
pub mod signal;
pub mod spawn;
pub mod testhook;

#[cfg(target_os = "macos")]
mod host_darwin;
#[cfg(target_os = "linux")]
mod host_linux;
#[cfg(target_os = "macos")]
mod proc_darwin;
#[cfg(target_os = "linux")]
mod proc_linux;
