//! What one waiter has observed of the tickets ahead of it (PROTOCOL.md section 10.2): freshness
//! judged by watching each ticket's mtime change on the waiter's own monotonic clock, never by
//! comparing an mtime with a clock.

use std::collections::BTreeMap;

use crate::spec::{MonoNs, TicketId};

/// How long a ticket's mtime may stay unchanged, in watched time, before its observer calls it
/// STALLED.
pub const STALL_AFTER_NS: u64 = 10_000_000_000;

/// The longest interval between two consecutive elections of one observer that counts as
/// watched: 1.5 times the 2 s at which a waiter must elect at the least, so that electing at that
/// interval with scheduling jitter on top is still watched, while a longer one means the observer
/// itself was stopped, suspended or starved, and observed nothing meanwhile.
pub const MAX_PASS_GAP_NS: u64 = 3_000_000_000;

/// A ticket's identity for its observer: its name's order key, pid and seq. An override does not
/// change it.
pub(crate) type Key = (u64, i32, u32);

pub(crate) fn key(id: TicketId) -> Key {
    (id.order_key, id.pid.get(), id.seq)
}

/// What an observer remembers of one ticket: the last mtime it read, the watched time of its
/// first sighting (a changed mtime keeps it), the watched time from which its unchanged time is
/// counted, and when (in watched time) and in which pass it was last examined.
#[derive(Clone, Copy, Debug)]
struct Sighting {
    mtime: i64,
    first: u64,
    since: u64,
    at: u64,
    pass: u64,
}

/// What one waiter carries from one decision to the next: what it has observed of each ticket,
/// its passes, the absences it does not count as watched, and the position its last election
/// found. A new waiter starts from `History::default()`.
///
/// An observer that examines only some tickets each time calls `pass` before each election. Then
/// only the time between examinations in consecutive passes counts towards a stall: a ticket left
/// out of a pass is not watched until its next examination, though a value that changed meanwhile
/// still restarts its timer. Nor does the observer's own absence count: more than
/// `MAX_PASS_GAP_NS` between its last examination and its next pass adds no watched time to any
/// ticket. An absence after the pass, before the section's re-election, is counted as watched,
/// as the protocol's reference client counts it.
#[derive(Clone, Debug, Default)]
pub struct History {
    seen: BTreeMap<Key, Sighting>,
    pass: u64,
    last: u64,
    unwatched: u64,
    position: u32,
}

impl History {
    /// The position the last election found: 1 for the head, else 1 plus the tickets ahead it did
    /// not pass over, an upper bound.
    pub fn position(&self) -> u32 {
        self.position.max(1)
    }

    pub(crate) fn set_position(&mut self, position: u32) {
        self.position = position;
    }

    /// Starts an examination pass at observer time `now`.
    pub(crate) fn pass(&mut self, now: MonoNs) {
        let gap = now.0.saturating_sub(self.last);
        if self.pass > 0 && gap > MAX_PASS_GAP_NS {
            self.unwatched += gap;
        }
        self.pass += 1;
        self.last = self.last.max(now.0);
    }

    fn watched(&self, now: MonoNs) -> u64 {
        now.0.saturating_sub(self.unwatched)
    }

    /// Records that the ticket `k` carries `mtime`, read at observer time `now`. A first sighting
    /// or a changed value restarts its timer; the same value leaves it running, except that time
    /// since an examination before the previous pass is not counted.
    pub(crate) fn observe(&mut self, k: Key, mtime: i64, now: MonoNs) {
        self.last = self.last.max(now.0);
        let (w, pass) = (self.watched(now), self.pass);
        match self.seen.get_mut(&k) {
            Some(s) if s.mtime == mtime => {
                if pass > s.pass + 1 {
                    s.since += w.saturating_sub(s.at);
                }
                (s.at, s.pass) = (w, pass);
            }
            prev => {
                let first = prev.map_or(w, |s| s.first);
                let s = Sighting {
                    mtime,
                    first,
                    since: w,
                    at: w,
                    pass,
                };
                self.seen.insert(k, s);
            }
        }
    }

    /// Whether no change to `k` has been observed for `STALL_AFTER_NS` of watched time at `now`. A
    /// ticket never observed is not stalled: its timer has not started.
    pub(crate) fn stalled(&self, k: Key, now: MonoNs) -> bool {
        let s = self.seen.get(&k);
        s.is_some_and(|s| self.watched(now).saturating_sub(s.since) >= STALL_AFTER_NS)
    }

    /// Whether the election skips the ticket `k`: it is dead, or STALLED for this observer at `now`.
    pub(crate) fn passed_over(&self, k: Key, dead: bool, now: MonoNs) -> bool {
        dead || self.stalled(k, now)
    }

    /// How long, in watched time at `now`, this observer has watched `k` since it first saw it:
    /// the passing rule's bound for going out of turn. 0 for a ticket never observed.
    pub(crate) fn watched_for(&self, k: Key, now: MonoNs) -> u64 {
        let s = self.seen.get(&k);
        s.map_or(0, |s| self.watched(now).saturating_sub(s.first))
    }

    pub(crate) fn seen(&self, k: Key) -> bool {
        self.seen.contains_key(&k)
    }

    /// Drops every ticket but those `keep` says are still listed.
    pub(crate) fn forget_unless(&mut self, keep: impl Fn(Key) -> bool) {
        self.seen.retain(|&k, _| keep(k));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: u64 = 1_000_000_000;
    const MS: u64 = 1_000_000;

    fn k(order: u64, pid: i32, seq: u32) -> Key {
        (order, pid, seq)
    }

    fn sec(s: u64) -> MonoNs {
        MonoNs(s * S)
    }

    // The order of the keys: the order key, then pid, then seq. Mutation: put seq before pid in
    // the key, and the third row turns red.
    #[test]
    fn key_orders_by_key_then_pid_then_seq() {
        let k = |order, pid: i64, seq| {
            let pid = crate::spec::Pid::new(pid).unwrap_or_else(|| panic!("pid {pid}"));
            key(TicketId {
                order_key: order,
                pid,
                seq,
            })
        };
        for (a, b, want) in [
            (k(1, 9, 9), k(2, 1, 1), true),
            (k(2, 1, 1), k(1, 9, 9), false),
            (k(5, 1, 9), k(5, 2, 1), true),
            (k(5, 2, 1), k(5, 1, 9), false),
            (k(5, 2, 1), k(5, 2, 2), true),
            (k(5, 2, 2), k(5, 2, 1), false),
            (k(5, 2, 2), k(5, 2, 2), false),
        ] {
            assert_eq!(a < b, want, "{a:?} < {b:?}");
        }
    }

    // A dead ticket and one unchanged for 10 s are passed over; a changed one and one just under
    // 10 s are not. Mutation: stall at more than 10 s, and the second check turns red.
    #[test]
    fn passed_over_skips_dead_and_stalled() {
        let (dead, stalled, live) = (k(10, 1, 1), k(20, 2, 1), k(30, 3, 1));
        let mut h = History::default();
        h.observe(stalled, 7, MonoNs(0));
        h.observe(live, 7, MonoNs(0));
        let now = sec(10);
        h.observe(live, 8, now);
        assert!(h.passed_over(dead, true, now), "dead");
        assert!(h.passed_over(stalled, false, now), "10 s without a change");
        assert!(!h.passed_over(live, false, now), "a change observed");
        assert!(
            !h.passed_over(stalled, false, MonoNs(now.0 - 1)),
            "just under 10 s"
        );
    }

    // The mtime is a token: a value far in the future or the past stalls after 10 s like any
    // other, and one that changes every 2 s never stalls, even going back. Mutation: count only a
    // larger value as a change, and the last loop stalls.
    #[test]
    fn the_mtime_is_never_compared_with_a_clock() {
        for mtime in [1_i64 << 62, 1] {
            let mut h = History::default();
            let key = k(1, 1, 1);
            for s in 100..110 {
                h.observe(key, mtime, sec(s));
                assert!(
                    !h.stalled(key, sec(s)),
                    "{mtime} stalled after {} s",
                    s - 100
                );
            }
            h.observe(key, mtime, sec(110));
            assert!(h.stalled(key, sec(110)), "{mtime} unchanged for 10 s");
        }
        let (mut h, key, mut mtime) = (History::default(), k(1, 1, 1), 1_i64 << 62);
        for s in 0..=120 {
            mtime -= i64::from(s % 2 == 0);
            h.observe(key, mtime, sec(s));
            assert!(
                !h.stalled(key, sec(s)),
                "refreshed every 2 s, stalled at {s} s"
            );
        }
    }

    // Seeing the same value again does not restart the timer; a first sighting starts it, far from
    // 0 too; a ticket never seen, or forgotten, is not stalled, and seen again starts afresh.
    // Mutation: restart the timer on every sighting, and the first check turns red.
    #[test]
    fn the_timer_starts_at_the_first_sighting_and_only_a_change_restarts_it() {
        let (mut h, key) = (History::default(), k(1, 1, 1));
        for s in 0..=9 {
            h.observe(key, 42, sec(s));
        }
        assert!(
            h.stalled(key, sec(10)),
            "repeated sightings restarted the timer"
        );
        assert!(
            !h.stalled(key, MonoNs(10 * S - 1)),
            "9.999 s is not stalled"
        );

        let mut h = History::default();
        assert!(!h.stalled(key, sec(3600)), "never observed");
        h.observe(key, 99, sec(500));
        assert!(!h.stalled(key, sec(500)) && !h.stalled(key, sec(509)));
        assert!(h.stalled(key, sec(510)), "10 s after the first sighting");

        let mut h = History::default();
        h.observe(key, 1, MonoNs(0));
        h.forget_unless(|_| false);
        assert!(
            !h.stalled(key, sec(3600)) && !h.seen(key),
            "forgotten is unknown"
        );
        h.observe(key, 1, sec(100));
        assert!(
            !h.stalled(key, sec(105)),
            "seen again after a forget restarts the timer"
        );
    }

    // Only the time between examinations in consecutive passes counts: 4 s watched, a 26 s gap
    // nobody watched, then 6 s more make 10; a value that changed in a gap restarts the timer.
    // Mutation: count the unwatched interval, and the first check turns red.
    #[test]
    fn only_consecutive_examinations_count() {
        let (mut h, key) = (History::default(), k(1, 1, 1));
        for s in 0..=4 {
            h.pass(sec(s));
            h.observe(key, 42, sec(s));
        }
        for s in 5..30 {
            h.pass(sec(s));
        }
        h.pass(sec(30));
        h.observe(key, 42, sec(30));
        assert!(!h.stalled(key, sec(30)), "4 s watched and a 26 s gap");
        for s in 31..=35 {
            h.pass(sec(s));
            h.observe(key, 42, sec(s));
            assert!(!h.stalled(key, sec(s)), "stalled at {s} s");
        }
        h.pass(sec(36));
        h.observe(key, 42, sec(36));
        assert!(h.stalled(key, sec(36)), "10 s watched across the gap");

        let other = k(2, 2, 2);
        h.pass(sec(100));
        h.observe(other, 1, sec(100));
        for s in 101..140 {
            h.pass(sec(s));
        }
        h.pass(sec(140));
        h.observe(other, 2, sec(140));
        for s in 141..=149 {
            h.pass(sec(s));
            h.observe(other, 2, sec(s));
        }
        assert!(!h.stalled(other, sec(149)), "9 s after an observed change");
    }

    // The observer's own absence of more than 3 s between passes is not watched; a gap of 2 s is.
    // Mutation: count the absence, and the first check turns red.
    #[test]
    fn the_observers_own_absence_is_not_watched() {
        let mut h = History::default();
        let (same, changed) = (k(1, 1, 1), k(2, 2, 2));
        let pass = |h: &mut History, s: u64, value: i64| {
            h.pass(sec(s));
            h.observe(same, 42, sec(s));
            h.observe(changed, value, sec(s));
        };
        for s in 0..=4 {
            pass(&mut h, s, 1);
        }
        pass(&mut h, 6, 1);
        pass(&mut h, 21, 2);
        assert!(!h.stalled(same, sec(21)), "the 15 s absence was counted");
        for s in 22..=24 {
            pass(&mut h, s, 2);
            assert!(!h.stalled(same, sec(s)), "same STALLED at {s} s");
        }
        pass(&mut h, 25, 2);
        assert!(
            h.stalled(same, sec(25)),
            "6 s before the absence and 4 after"
        );
        for s in 26..=30 {
            pass(&mut h, s, 2);
            assert!(!h.stalled(changed, sec(s)), "changed STALLED at {s} s");
        }
        pass(&mut h, 31, 2);
        assert!(h.stalled(changed, sec(31)), "10 s after its change");
    }

    // Passes 2.0 to 2.4 s apart keep watching, and passes exactly 3 s apart do too; 3 s and 1 ms
    // apart do not. Mutation: a gap of 2 s, and the 2.2 s gaps stop counting.
    #[test]
    fn the_pass_gap_boundary() {
        let (mut h, key, mut now) = (History::default(), k(1, 1, 1), 0);
        h.pass(MonoNs(0));
        h.observe(key, 42, MonoNs(0));
        for gap in [2200, 2400, 2000, 2300, 2100, 2200] {
            now += gap * MS;
            h.pass(MonoNs(now));
            h.observe(key, 42, MonoNs(now));
            assert_eq!(
                h.stalled(key, MonoNs(now)),
                now >= STALL_AFTER_NS,
                "at {now}"
            );
        }
        for (gap, watched) in [(2900, true), (3000, true), (3001, false)] {
            let (mut h, mut now) = (History::default(), 0);
            h.pass(MonoNs(0));
            h.observe(key, 42, MonoNs(0));
            for _ in 0..4 {
                now += gap * MS;
                h.pass(MonoNs(now));
                h.observe(key, 42, MonoNs(now));
            }
            assert_eq!(h.stalled(key, MonoNs(now)), watched, "gaps of {gap} ms");
        }
    }

    // Watched-for counts from the first sighting across refreshes and leaves the observer's own
    // absences out; never seen is 0. Mutation: restart it at a changed mtime, and the 6 s check
    // turns red.
    #[test]
    fn watched_for_counts_from_the_first_sighting() {
        let (mut h, head) = (History::default(), k(1, 1, 1));
        assert_eq!(h.watched_for(head, MonoNs(0)), 0);
        for s in 0..=6 {
            h.pass(sec(s));
            h.observe(head, i64::try_from(s / 2).unwrap_or(0), sec(s));
        }
        assert_eq!(h.watched_for(head, sec(6)), 6 * S);
        h.pass(sec(100));
        h.observe(head, 50, sec(100));
        assert_eq!(h.watched_for(head, sec(101)), 7 * S, "after a 94 s absence");
    }
}
