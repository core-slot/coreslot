//! One admission per way a ticket is admitted, and one wait. A hold of 1024 MiB is live where one
//! is: 4096 MiB of headroom less the reserve and the hold leave a room of 2048 MiB.

use super::*;

/// A hold of 1024 MiB that started `ran_s` ago with the typical run time `typical_s`.
fn running(ran_s: i64, typical_s: u64) -> LiveHold {
    hold(|b| {
        (b.need, b.typical_s) = (Mib(1024), typical_s);
        b.start_ns = WallNs(NOW.0 - ran_s * S);
    })
}

fn admit(how: How) -> Decision {
    Decision::Admit(how, None)
}

// With no hold live the head starts whatever its need. Mutation: test the room without a hold
// live, and it waits.
#[test]
fn the_head_with_no_hold_live_starts_by_the_idle_rule() {
    let s = snap(Some(4096), vec![ticket(2, 8192, 1)], Vec::new(), 0);
    let (d, _) = decide(&s, &observer(2, 8192, 0), History::default());
    assert_eq!(d, admit(How::Idle));
}

// The head that fits the room with a hold live starts in its turn; the gate holding it back, or
// the confirmation finding it short, keeps it waiting. Mutation: skip the confirmation, and the
// last check admits.
#[test]
fn the_head_that_fits_starts_in_its_turn() {
    let s = snap(Some(4096), vec![ticket(2, 512, 1)], vec![running(0, 0)], 0);
    let me = observer(2, 512, 0);
    assert_eq!(decide(&s, &me, History::default()).0, admit(How::Turn));
    let held = Observer {
        gate: Gate::Hold(crate::engine::gate::GateReason::WatchSpacing),
        ..observer(2, 512, 0)
    };
    let held = decide(&s, &held, History::default()).0;
    assert_eq!(held, Decision::Wait(WaitReason::WatchSpacing, None));
    let short = Observer {
        confirm: Confirm::Short { room: 100 },
        ..me
    };
    let short = decide(&s, &short, History::default()).0;
    assert_eq!(short, Decision::Wait(WaitReason::RoomShort, None));
}

// A waiter that ends within the head's expected wait passes it: the head needs 3000 of a room of
// 2048, and the hold frees 1024 in 30 s; a 40 s waiter waits, told the 30 s. Mutation: drop the
// pass by duration, and the first check waits.
#[test]
fn a_waiter_that_ends_in_time_passes_by_duration() {
    let tickets = vec![ticket(1, 3000, 1), ticket(2, 512, 1)];
    let s = snap(Some(4096), tickets, vec![running(30, 60)], 0);
    let (d, _) = decide(&s, &observer(2, 512, 20), History::default());
    assert_eq!(
        d,
        Decision::Admit(How::Duration, Some(Duration::from_secs(30)))
    );
    let (d, _) = decide(&s, &observer(2, 512, 40), History::default());
    let w = Some(Duration::from_secs(30));
    assert_eq!(d, Decision::Wait(WaitReason::BehindHead, w), "too long");
}

// A waiter that has watched the head for 6 s, electing every second while the head refreshes
// every 2 s, goes out of turn with a run of 5 s while the head does not fit and no hold is
// expected to end; after 4 s of watching, or with the pressure unread, it waits. Mutation:
// count the watched time from the head's last change, and it waits.
#[test]
fn a_waiter_that_watched_the_head_long_enough_goes_out_of_turn() {
    let at = |mono_s: u64| {
        let mtime = i64::try_from(mono_s / 2).unwrap();
        let tickets = vec![ticket(1, 3000, mtime), ticket(2, 512, 1)];
        snap(Some(4096), tickets, vec![running(0, 0)], mono_s)
    };
    let watch = |until_s| {
        let outside = Observer {
            in_section: false,
            ..observer(2, 512, 5)
        };
        let mut h = History::default();
        for s in 0..=until_s {
            h = decide(&at(s), &outside, h).1;
        }
        h
    };
    let wait = Decision::Wait(WaitReason::BehindHead, None);
    let (d, _) = decide(&at(6), &observer(2, 512, 5), watch(6));
    assert_eq!(d, admit(How::OutOfTurn));
    let (d, _) = decide(&at(4), &observer(2, 512, 5), watch(4));
    assert_eq!(d, wait, "watched 4 s");
    let unread = Observer {
        pressure_normal: None,
        ..observer(2, 512, 5)
    };
    assert_eq!(decide(&at(6), &unread, watch(6)).0, wait, "pressure unread");
}

// A container request with a hold live waits only on real memory: it starts ahead of a live
// ticket, its room leaving the holds out. Mutation: re-elect for it, and it waits.
#[test]
fn a_container_request_starts_ahead_of_the_queue() {
    let tickets = vec![ticket(1, 512, 1), ticket(2, 2500, 1)];
    let s = snap(Some(4096), tickets, vec![running(0, 0)], 0);
    let mut me = observer(2, 2500, 0);
    me.request.real_memory = true;
    assert_eq!(decide(&s, &me, History::default()).0, admit(How::Container));
}

// A waiter without a typical run time behind a live ticket waits behind it without entering the
// section, and in the section waits behind the head. Mutation: admit a waiter while a live ticket
// is ahead (the re-election finds no head), and the second check admits.
#[test]
fn a_waiter_behind_a_live_ticket_waits() {
    let tickets = vec![ticket(1, 512, 1), ticket(2, 512, 1)];
    let s = snap(Some(4096), tickets, vec![running(0, 0)], 0);
    let outside = Observer {
        in_section: false,
        ..observer(2, 512, 0)
    };
    let (d, h) = decide(&s, &outside, History::default());
    assert_eq!(d, Decision::Wait(WaitReason::BehindTicket, None));
    assert_eq!(h.position(), 2);
    let (d, _) = decide(&s, &observer(2, 512, 0), h);
    assert_eq!(d, Decision::Wait(WaitReason::BehindHead, None));
}
