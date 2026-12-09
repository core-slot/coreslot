//! The wait for a grant: the ticket published, then stepped whenever it next has work due, with
//! the waiting line at the start and every 30 s, until it is admitted, refused, out of time,
//! interrupted or taken by a peer. Between steps the process sleeps in its event loop, which also
//! watches the signals that end a wait.

use std::time::Duration;

use coreslot_core::engine::Engine;
use coreslot_core::engine::errors::Refusal;
use coreslot_core::engine::grant::Grant;
use coreslot_core::engine::report::Snapshot;
use coreslot_core::engine::ticket::{Step, Ticket, Waiting};
use coreslot_core::memsample::Sampler;
use coreslot_core::spec::{MonoNs, Request, WallNs};
use coreslot_core::wire::names::TicketName;
use coreslot_sys::event::{Event, EventLoop};

use super::line::WaitingLine;
use super::signals;
use crate::cli::RunOpts;
use crate::cmd::pool::caller::Session;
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
    /// A peer took it, its ticket here withdrawn.
    Sent(Box<Taken>),
}

/// A run a peer took: what `go` needs once the pool is gone.
#[allow(dead_code)] // `go` reads it.
pub struct Taken {
    pub host: String,
    /// Moved out of the pool, which closes every other session.
    pub session: Session,
    pub first_arrival: WallNs,
    /// The commit a stage shipped to `host`, once its child ended with 0.
    pub staged: Option<String>,
}

/// What a run does around the steps of its wait, such as a restart's own tick; each does nothing
/// unless it is given.
pub trait Around {
    /// Once the ticket named `_name` is published.
    fn enqueued(&mut self, _name: &TicketName) {}
    /// Just before each step.
    fn before_step(&mut self) {}
    /// After each step, with what left the ticket waiting; `None` when it did not wait.
    fn stepped(&mut self, _w: Option<&Waiting>) {}
    /// With each waiting line a person reads, and the snapshot it was read from.
    fn line(&mut self, _w: &Waiting, _snap: Option<&Snapshot>) {}
    /// After each step and each line, with the loop the wait sleeps in: the only way a hook
    /// reaches it, since `wait` holds it while the hooks run.
    fn register(&mut self, _events: &mut EventLoop) {}
    /// After each step that left the ticket waiting: the peer that took the run, which ends the
    /// wait.
    fn taken(&mut self) -> Option<Taken> {
        None
    }
}

/// Waits for `req`'s grant on `engine` until `end`, the run's `--timeout`, with `opts`'s
/// `--no-wait`, and the signals `events` watches ending it; `around` is told of each step. A
/// ticket that leaves the wait without a grant is withdrawn first. `--no-wait` makes one attempt
/// once its ticket is published, within 1 s.
pub fn wait<'e>(
    engine: &'e Engine,
    (req, end): (&Request, Option<MonoNs>),
    opts: &RunOpts,
    events: &mut EventLoop,
    io: &mut Io,
    around: &mut dyn Around,
) -> Waited<'e> {
    let start = RealClock.now().mono;
    let not_at_once = Waited::Refused(Refusal::NotAdmittedAtOnce {
        container: req.real_memory,
        restart: None,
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
    around.enqueued(ticket.name());
    let mut sampler = Sampler::new();
    if opts.no_wait {
        return match step(&mut ticket, around, &mut sampler).0 {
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
        let (w, read) = match step(&mut ticket, around, &mut sampler) {
            (Ok(Step::Admitted(g)), _) => return Waited::Granted(g),
            (Ok(Step::Waiting(w)), read) => (w, read),
            (Err(r), _) => return leave(ticket, Waited::Refused(r)),
        };
        if let Some(t) = around.taken() {
            return leave(ticket, Waited::Sent(Box::new(t)));
        }
        around.register(events);
        let now = RealClock.now().mono;
        if now >= next_line {
            let snap = engine.snapshot(Some(&mut sampler), || RealClock.now()).ok();
            let text = line.render(req, &w, gap(now, waiting), snap.as_ref());
            let _ = io.err(&text);
            around.line(&w, snap.as_ref());
            around.register(events);
            next_line = after(now, LINE_EVERY);
        }
        // `due` counts from the clock the step last read, before it waited for the section.
        let due = ticket.due().saturating_sub(gap(RealClock.now().mono, read));
        let pause = left.map_or(due, |l| l.min(due));
        if let Some(sig) = signal(events, pause) {
            return leave(ticket, Waited::Interrupted(sig));
        }
    }
}

/// One step of `ticket`, `around` told before and after, and the monotonic clock it last read.
fn step<'e>(
    ticket: &mut Ticket<'e>,
    around: &mut dyn Around,
    sampler: &mut Sampler,
) -> (Result<Step<'e>, Refusal>, MonoNs) {
    around.before_step();
    let mut read = MonoNs(0);
    let clock = &mut || {
        let now = RealClock.now();
        read = now.mono;
        now
    };
    let step = ticket.step(clock, sampler);
    around.stepped(match &step {
        Ok(Step::Waiting(w)) => Some(w),
        _ => None,
    });
    (step, read)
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

pub fn after(t: MonoNs, d: Duration) -> MonoNs {
    MonoNs(t.0.saturating_add(u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)))
}

/// The time from `earlier` to `later`, never below 0.
fn gap(later: MonoNs, earlier: MonoNs) -> Duration {
    Duration::from_nanos(later.0.saturating_sub(earlier.0))
}
