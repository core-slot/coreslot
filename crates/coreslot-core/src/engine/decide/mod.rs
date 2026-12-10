//! The decision of one waiter (PROTOCOL.md sections 9, 10.3, 12.1 and 13.4): whether the state
//! directory as one snapshot saw it admits this ticket now, and how, or why it waits. It is pure:
//! it reads no file, no clock and no process, and publishes nothing. What it must not read itself
//! arrives as a value: the confirmation of the room, the level gate's answer, the kernel's
//! pressure and the calm a restart still needs.

mod history;

#[cfg(test)]
mod tests;

use std::time::Duration;

use crate::engine::confirm::Confirm;
use crate::engine::gate::Gate;
use crate::engine::report::{Snapshot, TicketView, WaitReason};
use crate::engine::reserve::expected_wait;
use crate::spec::{HostNs, MonoNs, Request, TicketId, WallNs};
use crate::watch::Level;

use history::key;
pub use history::{History, STALL_AFTER_NS};

/// How many tickets at the front of the queue every election watches besides those it examines,
/// so that every waiter's timer on a stopped head runs while a live ticket nearer to it ends its
/// examination.
pub const FRONT_WINDOW: usize = 4;

/// The clocks of one decision, read once by its caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Clock {
    pub wall: WallNs,
    pub mono: MonoNs,
    pub host: HostNs,
}

/// The waiter that decides, and what its caller read for it.
pub struct Observer {
    pub me: TicketId,
    /// Its request; `typical_s` 0 never passes.
    pub request: Request,
    /// A start request names it (section 13.4).
    pub forced: bool,
    /// The confirmation of the room (step 6a), taken where the attempt reaches it.
    pub confirm: Confirm,
    /// The level gate's answer for this request's path (section 12.4).
    pub gate: Gate,
    /// Whether the kernel's memory pressure level is normal; `None` where it cannot be read or
    /// does not exist (Linux), which going out of turn reads as not normal.
    pub pressure_normal: Option<bool>,
    /// The calm a restart still needs at the clock's wall time (`gate::calm_left`): the floor of a
    /// restart head's expected wait.
    pub calm_left: Duration,
    /// The snapshot was read inside the admission section: the call is the attempt.
    pub in_section: bool,
}

/// How a ticket is admitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum How {
    /// The head, with a hold live.
    Turn,
    /// Ahead of the head, ending within the head's expected wait.
    Duration,
    /// Ahead of the head, out of turn.
    OutOfTurn,
    /// The head with no hold live: the idle rule.
    Idle,
    /// On a start request.
    Forced,
    /// A container request with a hold live.
    Container,
}

/// What one decision found. An admission and a wait carry the head's expected wait `W` when the
/// passing rule computed it, for the run's record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Admit(How, Option<Duration>),
    Wait(WaitReason, Option<Duration>),
    Cancelled,
}

/// Decides for the waiter `me` on `snap`, from what `history` holds of its earlier decisions,
/// and returns the history to pass to the next one. In order:
///
/// - step 1: a cancel request naming the ticket cancels it; then a start request admits it as
///   forced, which takes step 7 alone (section 13.4);
/// - outside the section, the election (section 10.3): a pass over the tickets ahead from the
///   nearest, up to the first live one that is not STALLED, and the front window. A waiter behind
///   a live ticket without a typical run time, and no container request, waits behind it. Any
///   other waiter enters the section and decides again there; what this call returns for it is
///   the attempt on this snapshot, and changes nothing of the history beyond the election;
/// - inside the section, the attempt, which starts no pass: an absence since the election counts
///   as time watched, as the reference client counts it;
/// - step 1c: a quiet hold holds every request back;
/// - steps 2 to 4: with a hold live and the headroom known, a request over the room waits; a
///   container request's room leaves the holds out; with none, a headroom known and below the
///   reserve holds the idle start back (step 7);
/// - step 5, unless a container request with a hold live: the re-election, from the front of the
///   queue, to the first ticket ahead that is neither dead nor STALLED, one never observed
///   counting as live; the waiter waits behind it unless it may pass it (section 10.3);
/// - step 6: with a hold live, the level gate's answer; step 6a: the confirmation, for a request
///   that counts footprints with a hold live.
///
/// The caller treats a snapshot without its memory reading as its state error before deciding;
/// read here, it is a headroom unknown.
pub fn decide(snap: &Snapshot, me: &Observer, mut history: History) -> (Decision, History) {
    if snap.cancel_requests.contains(&me.me) {
        return (Decision::Cancelled, history);
    }
    if me.forced {
        return (Decision::Admit(How::Forced, None), history);
    }
    let ahead = ahead(snap, me.me);
    if me.in_section {
        let d = attempt(snap, me, ahead, &mut history);
        return (d, history);
    }
    let head = elect(snap, ahead, &mut history, &mut |_, _| {});
    if !head && me.request.typical_s == 0 && !me.request.real_memory {
        return (Decision::Wait(WaitReason::BehindTicket, None), history);
    }
    let d = attempt(snap, me, ahead, &mut history.clone());
    (d, history)
}

/// What the decision for `me` on `snap` after `history` reads of the tickets beyond their names:
/// the election's reads outside the section, the re-election's inside, each as its index in
/// `snap.tickets` and whether its liveness is read besides its mtime. A caller that keeps the
/// queue between listings reads these afresh before it decides.
pub(crate) fn reads(
    snap: &Snapshot,
    me: TicketId,
    history: &History,
    in_section: bool,
) -> Vec<(usize, bool)> {
    let (ahead, mut h, mut out) = (ahead(snap, me), history.clone(), Vec::new());
    let mut read = |i, live| out.push((i, live));
    match in_section {
        true => _ = reelect(ahead, &mut h, snap.now.mono, &mut read),
        false => _ = elect(snap, ahead, &mut h, &mut read),
    }
    out
}

/// The tickets ahead of `me` in effective order (section 9), the front of the queue first. A
/// ticket whose own entry is gone orders by its name.
fn ahead(snap: &Snapshot, me: TicketId) -> &[TicketView] {
    let mine = snap.tickets.iter().find(|t| t.name.id == me);
    let mine = (mine.map_or(me.order_key, |t| t.order_key), me.pid, me.seq);
    let n = (snap.tickets.iter())
        .take_while(|t| (t.order_key, t.name.id.pid, t.name.id.seq) < mine)
        .count();
    snap.tickets.get(..n).unwrap_or_default()
}

/// The election: starts a pass, examines the tickets `ahead` from the nearest, observing each
/// live one, up to the first that is neither dead nor STALLED, then observes the front window's
/// tickets the examination did not reach. It forgets the tickets no longer listed, records the
/// position, and says whether the waiter is the head. `read` hears of each ticket it reads.
fn elect(
    snap: &Snapshot,
    ahead: &[TicketView],
    h: &mut History,
    read: &mut dyn FnMut(usize, bool),
) -> bool {
    let now = snap.now.mono;
    h.forget_unless(|k| snap.tickets.iter().any(|t| key(t.name.id) == k));
    h.pass(now);
    let (mut head, mut passed, mut stop) = (true, 0, 0);
    for (i, t) in ahead.iter().enumerate().rev() {
        let (k, dead) = (key(t.name.id), t.position == 0);
        stop = i;
        read(i, true);
        if !dead {
            h.observe(k, t.refreshed_ns, now);
        }
        if !h.passed_over(k, dead, now) {
            head = false;
            break;
        }
        passed += 1;
    }
    for (i, t) in ahead.iter().enumerate().take(stop.min(FRONT_WINDOW)) {
        read(i, false);
        h.observe(key(t.name.id), t.refreshed_ns, now);
    }
    let position = if head { 1 } else { 1 + ahead.len() - passed };
    h.set_position(u32::try_from(position).unwrap_or(u32::MAX));
    head
}

/// Steps 1c to 4 and step 7's wait of an attempt, which read neither the tickets nor the watch
/// state: why a quiet hold, a room known and too short with a hold live, or with none a known
/// headroom below the reserve, holds `req` back.
pub fn held_back(snap: &Snapshot, req: &Request) -> Option<WaitReason> {
    let mem = snap.mem.as_ref();
    let room = mem.and_then(|m| if req.real_memory { m.real_room } else { m.room });
    if snap.holds.iter().any(|v| v.quiet) {
        return Some(WaitReason::Quiet);
    }
    let short = match snap.live.is_empty() {
        true => mem.and_then(|m| m.real_room).is_some_and(|r| r < 0),
        false => room.is_some_and(|room| over(req.need.0, room)),
    };
    short.then_some(WaitReason::RoomShort)
}

/// The largest need a request arriving now, not a container request, would be admitted with on
/// `snap`: the room, never below 0, and 0 while a live ticket waits ahead of it (a peer's proxy
/// too), a quiet hold is live (step 1c), or a hold is live and a fresh sample's level holds every
/// start (`gate::machine_gate`). `None` with the room unknown. With no hold live the idle rule
/// starts the head whatever its need, so this may be less than an admission takes.
pub fn admits(snap: &Snapshot) -> Option<i64> {
    let room = snap.mem.as_ref()?.room?;
    let w = &snap.watch;
    let level = w.fresh && matches!(w.level, Level::Yellow | Level::Red | Level::Floor);
    let held = (snap.tickets.iter().any(|t| t.position != 0))
        || snap.holds.iter().any(|v| v.quiet)
        || (level && !snap.live.is_empty());
    Some(if held { 0 } else { room.max(0) })
}

/// Steps 1c to 6a of an admission attempt on `snap`.
fn attempt(snap: &Snapshot, me: &Observer, ahead: &[TicketView], h: &mut History) -> Decision {
    let (req, idle) = (&me.request, snap.live.is_empty());
    let mem = snap.mem.as_ref();
    let room = mem.and_then(|m| if req.real_memory { m.real_room } else { m.room });
    if let Some(why) = held_back(snap, req) {
        return Decision::Wait(why, None);
    }
    let mut how = match (idle, req.real_memory) {
        (true, _) => How::Idle,
        (false, true) => How::Container,
        (false, false) => How::Turn,
    };
    let mut w = None;
    if (idle || !req.real_memory)
        && let Some(head) = reelect(ahead, h, snap.now.mono, &mut |_, _| {})
    {
        let pass;
        (pass, w) = passes(snap, me, head, room, h);
        match pass {
            Some(pass) => how = pass,
            None => return Decision::Wait(WaitReason::BehindHead, w),
        }
    }
    if let (false, Gate::Hold(why)) = (idle, me.gate) {
        return Decision::Wait(why.into(), w);
    }
    if let (false, false, Confirm::Short { .. }) = (idle, req.real_memory, me.confirm) {
        return Decision::Wait(WaitReason::RoomShort, w);
    }
    Decision::Admit(how, w)
}

/// Whether `need` MiB is over `room`.
fn over(need: u64, room: i64) -> bool {
    i128::from(need) > i128::from(room)
}

/// The re-election: the first ticket `ahead`, from the front, that is neither dead nor STALLED
/// for this observer at `now`, observing each live one it has seen before; one it has never
/// observed, such as one published after its election, counts as live. `read` hears of each
/// ticket it reads.
fn reelect<'a>(
    ahead: &'a [TicketView],
    h: &mut History,
    now: MonoNs,
    read: &mut dyn FnMut(usize, bool),
) -> Option<&'a TicketView> {
    let mut i = 0;
    ahead.iter().find(|t| {
        let (k, dead) = (key(t.name.id), t.position == 0);
        read(i, true);
        i += 1;
        if !dead && h.seen(k) {
            h.observe(k, t.refreshed_ns, now);
        }
        !h.passed_over(k, dead, now)
    })
}

/// Whether the waiter may start ahead of `head` (section 10.3), and how: by duration, when its
/// typical run time ends within the head's expected wait `W`, a restart head's at least the calm
/// it still needs; or out of turn, whatever `W` is. `W` comes with the answer when it is known.
/// With the headroom unknown nobody passes.
fn passes(
    snap: &Snapshot,
    me: &Observer,
    head: &TicketView,
    room: Option<i64>,
    h: &History,
) -> (Option<How>, Option<Duration>) {
    let typical = me.request.typical_s;
    let Some(room) = room.filter(|_| typical > 0 && !snap.live.is_empty()) else {
        return (None, None);
    };
    let calm = me.calm_left * u32::from(head.restart);
    let w = expected_wait(&snap.live, head.need, room, snap.now.wall, calm);
    let (w, calm) = (w.map(|w| w.as_secs()), calm.as_secs());
    let pass = match w {
        Some(w) if typical <= w => Some(How::Duration),
        _ if out_of_turn(snap, me, head, room, if w.is_none() { calm } else { 0 }, h) => {
            Some(How::OutOfTurn)
        }
        _ => None,
    };
    (pass, w.map(Duration::from_secs))
}

/// Whether the waiter may go out of turn ahead of `head`: the head does not fit `room`; the
/// kernel's pressure is normal; every live hold's body parses and none arrived at or after the
/// head's effective order key, so no other run is out of turn; and the waiter's typical run time
/// is at most the time it has watched the head, its absences before its last pass excluded, or
/// `calm`, the calm a restart head still needs when its expected wait is unknown, if longer.
fn out_of_turn(
    snap: &Snapshot,
    me: &Observer,
    head: &TicketView,
    room: i64,
    calm: u64,
    h: &History,
) -> bool {
    let after_head = |a: WallNs| u64::try_from(a.0).map_or(true, |a| a >= head.order_key);
    let watched = h.watched_for(key(head.name.id), snap.now.mono) / 1_000_000_000;
    over(head.need.0, room)
        && me.pressure_normal == Some(true)
        && snap.live.iter().all(|l| l.body.is_some())
        && !(snap.live.iter().flat_map(|l| &l.body)).any(|b| after_head(b.arrival_ns))
        && me.request.typical_s <= watched.max(calm)
}
