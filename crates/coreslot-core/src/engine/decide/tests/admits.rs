//! What an ordinary request arriving now would be admitted with (`admits`), as the attempt reads
//! the same snapshot.

use super::*;
use crate::config::{Config, Machine};
use crate::engine::report::mem_view;
use crate::spec::PoolName;

// Any live ticket keeps a new request behind it, a peer's proxy too; a dead one does not.
// Mutation: leave the tickets out, and the first two give the room.
#[test]
fn admits_is_zero_while_a_ticket_waits() {
    let mut proxy = ticket(1, 256, 1);
    proxy.pool_from = PoolName::new("peer");
    let mut dead = ticket(1, 256, 1);
    dead.position = 0;
    for (t, want) in [(ticket(1, 256, 1), 0), (proxy, 0), (dead, 4096)] {
        assert_eq!(admits(&snap(capped(4096), vec![t], vec![], 0)), Some(want));
    }
}

// A fresh sample at yellow, red or floor holds a start with a hold live; a stale one, green or
// unknown holds nothing, and with no hold live the idle start does not ask. Mutation: gate the
// idle start too, and the last case gives 0.
#[test]
fn admits_is_zero_at_the_level_gate() {
    let held = |level, fresh, live: Vec<LiveHold>| {
        let mut s = snap(capped(4096), vec![], live, 0);
        (s.watch.level, s.watch.fresh) = (level, fresh);
        admits(&s)
    };
    for level in [Level::Yellow, Level::Red, Level::Floor] {
        assert_eq!(held(level, true, vec![holding(1024, 0, 0)]), Some(0));
        assert_eq!(held(level, false, vec![holding(1024, 0, 0)]), Some(3072));
    }
    for level in [Level::Green, Level::Unknown] {
        assert_eq!(held(level, true, vec![holding(1024, 0, 0)]), Some(3072));
    }
    assert_eq!(held(Level::Yellow, true, vec![]), Some(4096));
}

// A quiet hold holds back every request. Mutation: leave the quiet marks out, and it gives the
// room.
#[test]
fn admits_is_zero_while_a_quiet_hold_is_live() {
    let mut s = snap(capped(4096), vec![], vec![holding(1024, 0, 0)], 0);
    s.holds[0].quiet = true;
    assert_eq!(admits(&s), Some(0));
}

// It is the room the reserve set on this machine leaves: at 25 %, the headroom less a quarter of
// the machine and the hold's unused need.
#[test]
fn admits_follows_the_reserve() {
    let c = Config {
        reserve_pct: 25,
        ..Config::default()
    };
    let (total, headroom) = (Mib(16384), Some(Mib(10000)));
    let live = vec![holding(1024, 0, 0)];
    let mut s = snap(capped(4096), vec![], vec![], 0);
    s.mem = Some(mem_view(&c, &Machine { total, headroom }, &live, NOW));
    s.live = live;
    assert_eq!(admits(&s), Some(10000 - 4096 - 1024));
}

// A room below 0 admits nothing, with a hold live or not; an unread headroom says nothing.
#[test]
fn admits_never_negative() {
    let over = snap(capped(512), vec![], vec![holding(1024, 0, 0)], 0);
    let under = snap(Some(RESERVE.0 - 1), vec![], vec![], 0);
    assert_eq!([admits(&over), admits(&under)], [Some(0), Some(0)]);
    assert_eq!(admits(&snap(None, vec![], vec![], 0)), None);
}
