//! `coreslot version`.

use coreslot_core::spec::FORMAT;

use crate::exit::{ExitStatus, Io};

/// Prints the version and the protocol format this coreslot implements: `coreslot 0.18.2
/// (protocol formats: 8)`.
pub fn run(io: &mut Io) -> ExitStatus {
    let line = format!(
        "coreslot {} (protocol formats: {FORMAT})",
        env!("CARGO_PKG_VERSION")
    );
    io.out(&line).map_or_else(|s| s, |()| ExitStatus::Ok)
}
