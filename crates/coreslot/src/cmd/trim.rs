//! `coreslot trim`.

use std::time::Duration;

use coreslot_core::engine::Engine;
use coreslot_core::engine::report::{HoldView, format_pair};
use coreslot_core::engine::trim::TrimRequested;
use coreslot_core::memsample::Sampler;
use coreslot_core::spec::HoldName;
use coreslot_core::store::side::hold_id;

use crate::cli::TrimOpts;
use crate::cmd::cancel::{opened, said};
use crate::exit::{ExitStatus, Io};
use crate::support::{Awaited, CANCEL_WAIT, RealClock, await_hold, refusal};
use crate::text::label_text;

/// How long `trim` waits for the hold's run to answer its request.
const ANSWER_WAIT: Duration = Duration::from_secs(8);

/// Asks the run of the live hold `hold` to lower what the hold reserves to what its command uses
/// and to follow it, or with `to` to keep at least that (PROTOCOL.md section 7.13); the engine
/// writes the request in the section. Then it waits outside the section, up to 8 s, for the run
/// to answer in the hold's body, and says what the hold reserves. A hold that reserves nothing
/// has nothing to lower, exit 0; a run that does not answer in time is no refusal, exit 0. Every
/// refusal is the engine's: 64 for a target above the need asked, 75 for the rest.
pub fn run(TrimOpts { hold, to }: TrimOpts, io: &mut Io) -> ExitStatus {
    let engine = match opened(io, "trim", "so no hold is live") {
        Ok(engine) => engine,
        Err(status) => return status,
    };
    // What the hold is called in a line: its label once a snapshot shows it.
    let before = live(&engine, &hold);
    let name = before.as_ref().map_or_else(
        || hold_id(&hold).map_or_else(|| "?".into(), |id| id.format()),
        |h| label_text(&h.label),
    );
    match engine.trim(&hold, to, CANCEL_WAIT) {
        Ok(TrimRequested::Written) => {}
        Ok(TrimRequested::ReservesNothing) => {
            let line = format!(
                "coreslot: {name} reserves nothing (it runs outside the budget): nothing to lower"
            );
            return said(io, &line);
        }
        Err(r) => return refusal(io, "trim", &r, Some(&engine)),
    }
    if let Some(h) = before.filter(|h| to.is_none() && h.trimmed && h.target.is_none()) {
        let (reserved, asked) = format_pair(h.reserved, h.asked);
        let line = format!(
            "coreslot: {name} already follows what it uses (reserves {reserved}, asked {asked})"
        );
        return answered(io, &line, &h);
    }
    let done = |h: &HoldView| h.trimmed && h.target == to.map(|t| t.min(h.asked));
    let h = match await_hold(&engine, &hold, ANSWER_WAIT, done) {
        Awaited::Done(h) => h,
        Awaited::Gone => {
            let line =
                format!("coreslot: {name}: asked, but the hold ended before its run answered");
            return said(io, &line);
        }
        Awaited::GaveUp => {
            let line = format!(
                "coreslot: {name}: asked; the run has not answered yet. A run started by an \
                 older coreslot never will; see coreslot status"
            );
            return said(io, &line);
        }
    };
    let name = label_text(&h.label);
    let (reserved, asked) = format_pair(h.reserved, h.asked);
    let line = match h.target {
        Some(target) => format!(
            "coreslot: {name} reserves {reserved} now and at least {} from now on, more if it \
             uses more (asked {asked})",
            format_pair(target, h.asked).0
        ),
        None if h.reserved < h.asked => format!(
            "coreslot: {name} reserves {reserved} now (asked {asked}) and follows what it uses"
        ),
        None => format!(
            "coreslot: {name} follows what it uses from now on; nothing is released yet (asked \
             {asked}); coreslot status shows its reservation when it falls"
        ),
    };
    answered(io, &line, &h)
}

/// The live hold `hold` as a snapshot read now shows it, read with a sampler, without which a
/// snapshot lists no hold.
fn live(engine: &Engine, hold: &HoldName) -> Option<HoldView> {
    let snap = engine
        .snapshot(Some(&mut Sampler::new()), || RealClock.now())
        .ok()?;
    let id = hold_id(hold)?;
    snap.holds
        .into_iter()
        .find(|h| hold_id(&h.name) == Some(id))
}

/// Says `line`, and for container work what a trimmed reservation cannot follow: its containers'
/// memory is not measured.
fn answered(io: &mut Io, line: &str, h: &HoldView) -> ExitStatus {
    if !h.container {
        return said(io, line);
    }
    let note = "coreslot: its containers' memory is not measured, so its reservation follows the \
                client's own memory";
    said(io, &format!("{line}\n{note}"))
}
