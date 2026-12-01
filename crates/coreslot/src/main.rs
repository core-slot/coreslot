//! The `coreslot` command.

#![forbid(unsafe_code)]

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
compile_error!("coreslot does not support this system: it runs on macOS and Linux only");

mod cli;
mod cmd;
mod exit;
mod support;
mod text;

use std::process::ExitCode;

fn main() -> ExitCode {
    eprintln!("usage: coreslot <command> [options]");
    ExitCode::from(64)
}
