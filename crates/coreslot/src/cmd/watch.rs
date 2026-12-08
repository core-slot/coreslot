//! `coreslot watch`.

use coreslot_core::config::Mode;

use crate::cli::WatchTo;
use crate::cmd::cancel::{opened, said};
use crate::exit::{ExitStatus, Io};
use crate::support::{CANCEL_WAIT, mode_name, refusal};

/// Sets this machine's override of the watchdog's mode in its settings (PROTOCOL.md section
/// 7.15), which holds until `watch config` removes it or a reset; never the configuration file. A
/// section held past its bound and a state directory that cannot be used are refusals, 75, and
/// change nothing.
pub fn run(to: WatchTo, io: &mut Io) -> ExitStatus {
    let mode = match to {
        WatchTo::Observe => Some(Mode::Observe),
        WatchTo::Enforce => Some(Mode::Enforce),
        WatchTo::Config => None,
    };
    let engine = match opened(io, "watch", "so the mode was not changed") {
        Ok(engine) => engine,
        Err(status) => return status,
    };
    if let Err(r) = engine.update_settings(|s| s.watch_mode = mode, CANCEL_WAIT) {
        return refusal(io, "watch", &r, Some(&engine));
    }
    let Some(m) = mode else {
        return said(
            io,
            "coreslot: the watchdog follows the configuration's mode on this machine",
        );
    };
    let line = format!(
        "coreslot: the watchdog is in {} mode on this machine, switched by hand until switched \
         back (`coreslot watch config` returns to the configuration)",
        mode_name(m)
    );
    said(io, &line)
}
