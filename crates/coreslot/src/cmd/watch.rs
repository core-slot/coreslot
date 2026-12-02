//! `coreslot watch`.

use coreslot_core::config::{self, Mode};

use crate::cli::WatchTo;
use crate::cmd::cancel::{opened, said};
use crate::exit::{ExitStatus, Io};
use crate::support::{CANCEL_WAIT, mode_text, refusal};

/// Sets this machine's override of the watchdog's mode (PROTOCOL.md section 7.15), which holds
/// until `watch config` removes it or a reset; never the configuration file. A section held past
/// its bound and a state directory that cannot be used are refusals, 75, and change nothing.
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
    if let Err(r) = engine.set_watch_mode(mode, CANCEL_WAIT) {
        return refusal(io, "watch", &r, Some(&engine));
    }
    let Some(m) = mode else {
        return said(
            io,
            "coreslot: the watchdog follows the configuration's mode on this machine",
        );
    };
    let configured = config::read(engine.paths()).map_or(Mode::default(), |c| c.mode);
    let line = mode_text(m, Some(configured));
    said(
        io,
        &format!("coreslot: on this machine the watchdog is in {line}"),
    )
}
