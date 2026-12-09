//! `coreslot memory`.

use coreslot_core::config;
use coreslot_core::engine::Engine;
use coreslot_core::engine::errors::{Open, Refusal};
use coreslot_core::engine::report::{MemView, format_size, mem_view};

use crate::cli::MemoryOpts;
use crate::cmd::cancel::said;
use crate::exit::{ExitStatus, Io};
use crate::support::{CANCEL_WAIT, RealClock, open_engine, refusal};

/// Sets this machine's reserve, a whole percent of its memory, in its settings (PROTOCOL.md
/// section 7.15), which holds until set again or a reset. Then, or with nothing to set, prints it
/// and what everything outside coreslot uses. A setting creates the state directory, as a run
/// does; a print creates nothing. A section held past its bound and a state directory that cannot
/// be used are refusals, 75.
pub fn run(opts: MemoryOpts, io: &mut Io) -> ExitStatus {
    let engine = match opts.reserve_pct {
        None => match open_engine(io, "memory", true) {
            Ok(engine) => engine,
            Err(status) => return status,
        },
        Some(pct) => {
            let engine = match Engine::open() {
                Ok(engine) => engine,
                Err(Open::State(e)) => return refusal(io, "memory", &Refusal::Strict(e), None),
                Err(Open::OtherFormat(n)) => {
                    return refusal(io, "memory", &Refusal::OtherFormat(n), None);
                }
            };
            if let Err(r) = engine.update_settings(|s| s.reserve_pct = pct, CANCEL_WAIT) {
                return refusal(io, "memory", &r, Some(&engine));
            }
            Some(engine)
        }
    };
    let cfg = match &engine {
        Some(e) => e.config(),
        None => config::paths().and_then(|p| config::read(&p)),
    };
    let live = engine.as_ref().map(|e| e.store().live_holds_unlocked());
    let read = cfg.and_then(|c| Ok((c, config::machine()?, live.transpose()?)));
    match read {
        Ok((c, m, live)) => {
            let v = mem_view(&c, &m, &live.unwrap_or_default(), RealClock.now().wall);
            said(io, &memory_text(&v))
        }
        Err(e) => refusal(io, "memory", &Refusal::Strict(e), engine.as_ref()),
    }
}

/// The line of the reserve `v` keeps, and of what everything outside coreslot uses when the
/// headroom can be read.
fn memory_text(v: &MemView) -> String {
    let (total, kept) = (format_size(v.total), format_size(v.reserve));
    let mut line = format!(
        "coreslot: memory reserve {} % of {total} ({kept}) kept free",
        v.reserve_pct
    );
    if let (Some(mib), Some(pct)) = (v.outside, v.outside_pct()) {
        line += &format!(
            "; everything outside coreslot uses {pct} % ({})",
            format_size(mib)
        );
    }
    line
}
