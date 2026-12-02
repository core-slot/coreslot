//! `coreslot start`.

use std::time::Duration;

use coreslot_core::engine::cancel::TicketRef;
use coreslot_core::memsample::Sampler;
use coreslot_core::spec::format_mib;

use crate::cmd::cancel::{request, said};
use crate::exit::{ExitStatus, Io};
use crate::support::{RealClock, await_ticket_gone};
use crate::text::label_text;

/// How long `start` waits for the ticket's run to start.
const ANSWER_WAIT: Duration = Duration::from_secs(8);

/// Publishes a start request for the waiting ticket `target` (PROTOCOL.md section 7.16), then
/// waits outside the section, up to 8 s, for the ticket's own run to admit itself with a forced
/// hold. The refusals are cancel's; a run that does not answer in time is no refusal, exit 0.
pub fn run(target: TicketRef, io: &mut Io) -> ExitStatus {
    let TicketRef::Id(id) = target else {
        // The parser names a ticket to start by its id only.
        let said = io.err("coreslot: start takes a ticket id");
        return said.err().unwrap_or(ExitStatus::Usage);
    };
    let engine = match request(io, "start", |e, now, bound| e.start_now(&id, now, bound)) {
        Ok((engine, _)) => engine,
        Err(status) => return status,
    };
    let ticket = id.format();
    if !await_ticket_gone(&engine, &id, ANSWER_WAIT) {
        return said(
            io,
            &format!(
                "coreslot: ticket {ticket}: asked; the run has not answered yet. A run started by \
                 an older coreslot never will; see coreslot status"
            ),
        );
    }
    // The run publishes its hold before its ticket goes, so a snapshot read now shows it.
    let snap = engine.snapshot(Some(&mut Sampler::new()), || RealClock.now());
    let mut holds = snap.map(|s| s.holds).unwrap_or_default().into_iter();
    let line = match holds.find(|h| h.forced && h.pid == id.pid) {
        Some(h) => format!(
            "coreslot: {} started now, out of turn; its full need ({}) still counts",
            label_text(&h.label),
            format_mib(h.asked)
        ),
        None => format!(
            "coreslot: ticket {ticket} left the queue and no forced hold of its run is live \
             (cancelled, withdrawn, or already finished)"
        ),
    };
    said(io, &line)
}
