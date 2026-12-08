//! `coreslot memory`.

use coreslot_core::config::{self, Config, Settings};
use coreslot_core::engine::Engine;
use coreslot_core::engine::errors::{Open, Refusal};
use coreslot_core::engine::report::{SettingsView, format_size};
use coreslot_core::spec::Mib;

use crate::cli::{MemoryOpts, MemoryTo};
use crate::cmd::cancel::said;
use crate::exit::{ExitStatus, Io};
use crate::support::{CANCEL_WAIT, memory_source, open_engine, refusal};

/// Sets this machine's memory level and extra in its settings (PROTOCOL.md section 7.15), which
/// hold until set again, `memory config` or a reset; never the configuration file. Then, or with
/// nothing to set, prints the setting in force. A setting creates the state directory, as a run
/// does, so a level may be set before the first run; a print creates nothing. A section held
/// past its bound and a state directory that cannot be used are refusals, 75.
pub fn run(opts: MemoryOpts, io: &mut Io) -> ExitStatus {
    let engine = match (opts.level, opts.reserve) {
        (None, None) => match open_engine(io, "memory", true) {
            Ok(engine) => engine,
            Err(status) => return status,
        },
        _ => {
            let engine = match Engine::open() {
                Ok(engine) => engine,
                Err(Open::State(e)) => return refusal(io, "memory", &Refusal::Strict(e), None),
                Err(Open::OtherFormat(n)) => {
                    return refusal(io, "memory", &Refusal::OtherFormat(n), None);
                }
            };
            if let Err(r) = set(&engine, opts) {
                return refusal(io, "memory", &r, Some(&engine));
            }
            Some(engine)
        }
    };
    let cfg = match &engine {
        Some(e) => e.config(),
        None => config::paths().and_then(|p| config::read(&p)),
    };
    match cfg.and_then(|c| Ok((c, config::machine()?))) {
        Ok((c, m)) => said(io, &memory_text(&c, m.total)),
        Err(e) => refusal(io, "memory", &Refusal::Strict(e), engine.as_ref()),
    }
}

/// Writes `opts` into the settings of `engine`'s state directory.
fn set(engine: &Engine, opts: MemoryOpts) -> Result<(), Refusal> {
    let change = |s: &mut Settings| {
        match opts.level {
            Some(MemoryTo::Level(l)) => s.level = Some(l),
            Some(MemoryTo::Config) => (s.level, s.reserve) = (None, None),
            None => {}
        }
        s.reserve = opts.reserve.or(s.reserve);
    };
    engine.update_settings(change, CANCEL_WAIT)
}

/// The line of the setting of `c` on a machine of `total`.
fn memory_text(c: &Config, total: Mib) -> String {
    let v = SettingsView::of(c, total);
    format!(
        "coreslot: memory {} ({}): keeps {} % of {} ({}) free, plus {} and the {} margin",
        v.level.name(),
        memory_source(&v),
        v.level.share_pct(),
        format_size(total),
        format_size(v.share),
        format_size(v.extra),
        format_size(config::file::MARGIN),
    )
}
