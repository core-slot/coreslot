//! The wait for a grant: the ticket published, then stepped whenever it next has work due, with
//! the waiting line at the start and every 30 s, until it is admitted, refused, out of time or
//! interrupted. Between steps the process sleeps in its event loop, which also watches the
//! signals that end a wait.

use std::time::Duration;

use coreslot_core::engine::Engine;
use coreslot_core::engine::errors::Refusal;
use coreslot_core::engine::grant::Grant;
use coreslot_core::engine::ticket::{Step, Ticket};
use coreslot_core::memsample::Sampler;
use coreslot_core::spec::{MonoNs, Request};
use coreslot_sys::event::{Event, EventLoop};

use super::line::WaitingLine;
use super::signals;
use crate::cli::RunOpts;
use crate::exit::Io;
use crate::support::RealClock;

/// How often a waiting run prints its line.
const LINE_EVERY: Duration = Duration::from_secs(30);
/// How long `--no-wait` tries to publish its ticket.
const NO_WAIT_FOR: Duration = Duration::from_secs(1);
/// The longest one try to enter the section to publish waits, so that a signal or the timeout
/// ends a wait for a held section soon.
const ENQUEUE_SLICE: Duration = Duration::from_millis(250);

/// How a wait ended.
pub enum Waited<'e> {
    Granted(Grant<'e>),
    Refused(Refusal),
    /// `--timeout` passed.
    TimedOut,
    /// This signal arrived.
    Interrupted(i32),
}

/// Waits for `req`'s grant on `engine`, with `opts`'s `--timeout` and `--no-wait`, and the
/// signals `events` watches ending it. A ticket that leaves the wait without a grant is withdrawn
/// first. `--no-wait` makes one attempt once its ticket is published, within 1 s.
pub fn wait<'e>(
    engine: &'e Engine,
    req: &Request,
    opts: &RunOpts,
    events: &mut EventLoop,
    io: &mut Io,
) -> Waited<'e> {
    let start = RealClock.now().mono;
    let end = opts.timeout.map(|t| after(start, t));
    let not_at_once = Waited::Refused(Refusal::NotAdmittedAtOnce {
        container: req.real_memory,
    });
    let enqueued_by = match opts.no_wait {
        true => end.into_iter().chain([after(start, NO_WAIT_FOR)]).min(),
        false => end,
    };
    let mut ticket = loop {
        if let Some(sig) = signal(events, Duration::ZERO) {
            return Waited::Interrupted(sig);
        }
        let now = RealClock.now();
        let left = enqueued_by.map(|by| gap(by, now.mono));
        let bound = left.map_or(ENQUEUE_SLICE, |l| l.min(ENQUEUE_SLICE));
        match engine.enqueue(req, &mut || RealClock.now(), bound) {
            Ok(t) => break t,
            Err(Refusal::SectionHeld) if left.is_none_or(|l| l > bound) => {}
            Err(Refusal::SectionHeld) if opts.no_wait => return not_at_once,
            Err(Refusal::SectionHeld) => return Waited::TimedOut,
            Err(r) => return Waited::Refused(r),
        }
    };
    let (mut sampler, mut clock) = (Sampler::new(), || RealClock.now());
    if opts.no_wait {
        return match ticket.step(&mut clock, &mut sampler) {
            Ok(Step::Admitted(g)) => Waited::Granted(g),
            Ok(Step::Waiting(_)) => leave(ticket, not_at_once),
            Err(r) => leave(ticket, Waited::Refused(r)),
        };
    }
    let waiting = RealClock.now().mono;
    let (mut line, mut next_line) = (WaitingLine::new(io), waiting);
    loop {
        let now = RealClock.now().mono;
        let left = end.map(|end| gap(end, now));
        if left == Some(Duration::ZERO) {
            return leave(ticket, Waited::TimedOut);
        }
        let w = match ticket.step(&mut clock, &mut sampler) {
            Ok(Step::Admitted(g)) => return Waited::Granted(g),
            Ok(Step::Waiting(w)) => w,
            Err(r) => return leave(ticket, Waited::Refused(r)),
        };
        let now = RealClock.now().mono;
        if now >= next_line {
            let text = line.render(engine, req, &w, gap(now, waiting), &mut sampler);
            let _ = io.err(&text);
            next_line = after(now, LINE_EVERY);
        }
        let pause = left.map_or(ticket.due(), |l| l.min(ticket.due()));
        if let Some(sig) = signal(events, pause) {
            return leave(ticket, Waited::Interrupted(sig));
        }
    }
}

/// Withdraws `ticket`, which leaves the wait as `how`.
fn leave<'e>(ticket: Ticket<'e>, how: Waited<'e>) -> Waited<'e> {
    // A ticket that cannot be withdrawn now is dead once its lock is gone, for reconciliation.
    let _ = ticket.withdraw();
    how
}

/// The signal that ends the wait if `events` delivers one within `pause`; a stop signal stops the
/// run, and the wait goes on. A loop that cannot be waited on sleeps out the pause instead.
fn signal(events: &mut EventLoop, pause: Duration) -> Option<i32> {
    match events.wait(Some(pause)) {
        Ok(Some(Event::Signal(sig))) if signals::between_steps(sig) => Some(sig),
        Ok(_) => None,
        Err(_) => {
            RealClock.sleep(pause);
            None
        }
    }
}

fn after(t: MonoNs, d: Duration) -> MonoNs {
    MonoNs(t.0.saturating_add(u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)))
}

/// The time from `earlier` to `later`, never below 0.
fn gap(later: MonoNs, earlier: MonoNs) -> Duration {
    Duration::from_nanos(later.0.saturating_sub(earlier.0))
}
