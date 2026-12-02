//! The election (PROTOCOL.md sections 10.2 and 10.3): the scan from the nearest ticket ahead up to
//! the first live one that is not STALLED, the front window, and what counts as watched.

use super::*;

const OUTSIDE: Decision = Decision::Wait(WaitReason::BehindTicket, None);

/// The election alone of the waiter `n`, 128 MiB without a typical run time, on `s`: what it
/// answers and the position it found.
fn election(s: &Snapshot, n: u32, h: &mut History) -> (Decision, u32) {
    let mut me = observer(n, 128, 0);
    me.in_section = false;
    let (d, next) = decide(s, &me, std::mem::take(h));
    *h = next;
    (d, h.position())
}

// Behind 19 live tickets the election examines the nearest alone and watches the front window:
// position 20, and only tickets 1 to 4 and 19 observed. Mutation: drop the scan's stop at the
// first live ticket, and it observes them all.
#[test]
fn the_election_stops_at_the_first_live_ticket() {
    let mut h = History::default();
    for t in 0..5 {
        let s = snap(
            None,
            (1..=20).map(|n| ticket(n, 128, t)).collect(),
            Vec::new(),
            t.unsigned_abs(),
        );
        assert_eq!(election(&s, 20, &mut h), (OUTSIDE, 20), "pass {t}");
        let seen: Vec<u32> = (1..20).filter(|&n| h.seen(key(id(n)))).collect();
        assert_eq!(seen, [1, 2, 3, 4, 19], "pass {t}");
    }
}

/// `stopped` tickets of 1024 MiB that never refresh lead the queue; behind them wait `waiters`
/// tickets of 128 MiB without a typical run time, refreshing every second. Steps the waiters once
/// a second in queue order, each admission becoming a hold, and returns the seconds of the
/// admissions.
fn admitted_at(stopped: u32, waiters: u32) -> Vec<u64> {
    let mut hs: Vec<History> = (0..waiters).map(|_| History::default()).collect();
    let mut at: Vec<(u32, u64)> = Vec::new();
    for t in 0..=25 {
        for (n, h) in (stopped + 1..).zip(&mut hs) {
            let gone = |m: u32| at.iter().any(|&(a, _)| a == m);
            if gone(n) {
                continue;
            }
            let tickets = (1..=stopped + waiters).filter(|&m| !gone(m)).map(|m| {
                let (need, mtime) = if m <= stopped { (1024, 1) } else { (128, t) };
                ticket(m, need, mtime)
            });
            let live = at.iter().map(|&(a, _)| hold_of(a, 128, 0)).collect();
            let s = snap(capped(4096), tickets.collect(), live, t.unsigned_abs());
            let (d, next) = step(&s, &mut observer(n, 128, 0), std::mem::take(h));
            *h = next;
            if let Decision::Admit(..) = d {
                at.push((n, t.unsigned_abs()));
            }
        }
    }
    at.into_iter().map(|(_, t)| t).collect()
}

// Progress past stopped tickets at the front: a waiter passes two consecutive ones 10 s after
// they stopped; three waiters behind a stopped head all start in the same second, and so do two
// behind four stopped tickets, because every waiter's front window watches them from the start.
// Mutation (progress): drop the front window, and those beyond the nearest are first watched
// once the nearer stall.
#[test]
fn stopped_tickets_at_the_front_stop_blocking_within_the_bound() {
    assert_eq!(admitted_at(2, 1), [10], "two stopped");
    assert_eq!(
        admitted_at(1, 3),
        [10, 10, 10],
        "a stopped head, three waiters"
    );
    assert_eq!(admitted_at(4, 2), [10, 10], "four stopped, two waiters");
}

// A ticket beyond the front window that the scan stopped short of is not watched: x (5) is
// watched from 10 s to 14 s while y (6), refreshed at 15 s, is STALLED, not while y is live, and
// again from 25 s, so it is passed over at 31 s, after 10 s of watching. Mutation: count the
// interval between examinations that are not in consecutive passes, and x goes at 25 s.
#[test]
fn an_unwatched_interval_is_not_a_stall() {
    let mut h = History::default();
    for t in 0..=31 {
        let mut tickets: Vec<_> = (1..=4).map(|n| ticket(n, 128, t)).collect();
        let y = if t < 15 { 0 } else { 15 };
        tickets.extend([ticket(5, 128, 0), ticket(6, 128, y), ticket(7, 128, 0)]);
        let want = match t {
            0..=9 | 15..=24 => 7,
            10..=14 | 25..=30 => 6,
            _ => 5,
        };
        let s = snap(None, tickets, Vec::new(), t.unsigned_abs());
        assert_eq!(election(&s, 7, &mut h), (OUTSIDE, want), "{t} s");
    }
}

// The scan passes over a dead ticket and a STALLED one up to the first live ticket, and a waiter
// behind never blocks: position 4, never entering the section, until the nearest stalls at 10 s,
// then 2; once the live ticket dies, the waiter is the head and starts. Mutation: pass over dead
// tickets only, and it stays at 4.
#[test]
fn the_election_passes_dead_and_stalled_tickets_up_to_the_first_live() {
    let at = |t: i64, live: bool| {
        let mut far = ticket(1, 1024, t);
        far.position = u32::from(live);
        let mut dead = ticket(2, 128, 1);
        dead.position = 0;
        let near = [ticket(3, 128, 1), ticket(4, 128, 1), ticket(5, 128, t)];
        let tickets = [far, dead].into_iter().chain(near).collect();
        snap(None, tickets, Vec::new(), t.unsigned_abs())
    };
    let (me, mut h) = (&mut observer(4, 128, 0), History::default());
    for t in 0..=10 {
        let (d, next) = step(&at(t, true), me, h);
        h = next;
        let want = if t < 10 { 4 } else { 2 };
        assert_eq!((d, h.position()), (OUTSIDE, want), "{t} s");
    }
    assert_eq!(
        step(&at(11, false), me, h).0,
        Decision::Admit(How::Idle, None)
    );
}

// Pinned on purpose, a known defect: a waiter stopped for 30 s between its election and its
// section counts the stop as watched time, as the reference client does. A holds 1024 MiB with no
// typical run time; the head B needs the whole room; C (30 s) elects at 0 s and enters the
// section at 30 s. With B's file unchanged, B is STALLED and C starts in its turn, no pass
// checked; with it changed, C goes out of turn on 30 s of watching. A step at 30 s, whose
// election finds the absence, waits. Mutation (the fix): start a pass before the section's
// re-election, and both rows wait.
#[test]
fn known_defect_a_stop_between_election_and_section_counts_as_watched() {
    let at = |t, mtime| {
        let tickets = vec![ticket(1, 2048, mtime), ticket(2, 256, 1)];
        snap(capped(2048), tickets, vec![holding(1024, 0, 0)], t)
    };
    let behind = Decision::Wait(WaitReason::BehindHead, None);
    for (mtime, how) in [(0, How::Turn), (30, How::OutOfTurn)] {
        let me = &mut observer(2, 256, 30);
        me.in_section = false;
        let (d, h) = decide(&at(0, 0), me, History::default());
        assert_eq!(d, behind, "the election");
        me.in_section = true;
        let (d, _) = decide(&at(30, mtime), me, h.clone());
        assert_eq!(d, Decision::Admit(how, None), "the section 30 s later");
        assert_eq!(step(&at(30, mtime), me, h).0, behind, "a step at 30 s");
    }
}
