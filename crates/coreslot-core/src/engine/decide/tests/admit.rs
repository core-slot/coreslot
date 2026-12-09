//! Admission (PROTOCOL.md sections 10.3 and 12.1): the room, the idle rule, the passes by
//! duration, the container request, a cancel, and the re-election inside the section.

use super::*;
use crate::engine::gate::GateReason;

const SHORT: Decision = Decision::Wait(WaitReason::RoomShort, None);
const BEHIND: Decision = Decision::Wait(WaitReason::BehindHead, None);
const OUTSIDE: Decision = Decision::Wait(WaitReason::BehindTicket, None);
const GO: Gate = Gate::Go { record_admit: None };

fn admit(how: How) -> Decision {
    Decision::Admit(how, None)
}

fn real(mut me: Observer) -> Observer {
    me.request.real_memory = true;
    me
}

// A live hold reserves its need, and a request over the room it leaves waits beside it, then
// starts once no hold is live, whatever its need: 128 beside a hold of the whole room of 1024,
// 2048 beside 128 of a room of 1280, 40960 on a headroom of 20000. Mutations (soft room): skip
// the room test of steps 2 to 4, and the waits admit; test the room with no hold live, and the
// starts wait.
#[test]
fn a_request_over_the_room_waits_until_no_hold_is_live() {
    for (room, held, need) in [(1024, 1024, 128), (1280, 128, 2048), (18976, 1, 40960)] {
        let me = &mut observer(1, need, 0);
        let at = |live, t| snap(capped(room), vec![ticket(1, need, 1)], live, t);
        let (d, h) = step(&at(vec![holding(held, 0, 0)], 0), me, History::default());
        assert_eq!(d, SHORT, "{need} beside {held}");
        assert_eq!(
            step(&at(Vec::new(), 1), me, h).0,
            admit(How::Idle),
            "{need}"
        );
    }
}

// With no hold live the head waits while the headroom is below the reserve, whatever its need,
// and starts once it is not, or once it cannot be read. Mutation: drop the idle rule's clause, and
// the head starts at 1000.
#[test]
fn idle_rule_waits_for_the_reserve() {
    for (headroom, want) in [
        (Some(1000), SHORT),
        (Some(1024), admit(How::Idle)),
        (None, admit(How::Idle)),
    ] {
        let s = snap(headroom, vec![ticket(1, 1, 1)], Vec::new(), 0);
        assert_eq!(
            step(&s, &mut observer(1, 1, 0), History::default()).0,
            want,
            "{headroom:?}"
        );
    }
}

// With the headroom unknown nothing gates the head by room, a restart included. Mutation: read
// an unknown headroom as no room, and both wait.
#[test]
fn nothing_gates_the_head_by_room_when_the_headroom_is_unknown() {
    for need in [128, 1 << 20] {
        let s = snap(None, vec![ticket(1, need, 1)], vec![holding(128, 0, 0)], 0);
        let mut me = observer(1, need, 0);
        me.request.restart = true;
        assert_eq!(step(&s, &mut me, History::default()).0, admit(How::Turn));
    }
}

// A restart short of room waits for room, whatever the level gate would say: the gate is not
// consulted, so it records no admission. Mutation: take the gate's answer before the room test,
// and it waits for the calm.
#[test]
fn the_room_is_tested_before_the_gate() {
    let s = snap(
        capped(1024),
        vec![ticket(1, 2048, 1)],
        vec![holding(128, 0, 0)],
        0,
    );
    let left = Duration::from_secs(10);
    let mut me = Observer {
        gate: Gate::Hold(GateReason::RestartCalm { left }),
        ..observer(1, 2048, 0)
    };
    me.request.restart = true;
    assert_eq!(step(&s, &mut me, History::default()).0, SHORT);
}

// Order: a waiter without a typical run time behind a head that does not fit (1024 of 896) takes
// nothing, round after round, and never enters the section; in the section it would wait behind
// the head. Mutations: drop the election's wait outside the section, and the first check sees it
// enter; the re-election finds no head (order), and the second admits.
#[test]
fn only_the_head_takes_the_budget() {
    let (mut head, mut behind) = (observer(1, 1024, 0), observer(2, 128, 0));
    let (mut hh, mut hb) = (History::default(), History::default());
    for round in 0..6 {
        let tickets = vec![ticket(1, 1024, round), ticket(2, 128, 1)];
        let s = snap(
            capped(1024),
            tickets,
            vec![holding(128, 0, 0)],
            round.unsigned_abs(),
        );
        let (d, h) = step(&s, &mut head, hh);
        assert_eq!(d, SHORT, "round {round}: the head");
        hh = h;
        let (d, h) = step(&s, &mut behind, hb);
        assert_eq!(
            d, OUTSIDE,
            "round {round}: the waiter behind entered the section"
        );
        let (d, _) = decide(&s, &observer(2, 128, 0), h.clone());
        assert_eq!(d, BEHIND, "round {round}: in the section");
        hb = h;
    }
}

/// A holds 6144 MiB and E 512, both 120 s into their run, leaving 3072 of a room of 9728; E's
/// typical run time is 600 s, A's `a_typical`. The head B needs `b_need`; C (400 MiB) and D (300
/// MiB, 8 s) wait behind it. Steps C, D and B in that order, each start becoming a hold, and
/// says who started. A restart B has 10 s of calm left, and the gate holds it for it.
fn backfill(a_typical: u64, b_need: u64, c_typical: u64, restart: bool) -> String {
    let calm_left = Duration::from_secs(10);
    let mut started: Vec<(u32, u64, u64)> = Vec::new();
    let at = |started: &[(u32, u64, u64)]| {
        let listed = |n: &u32| !started.iter().any(|s| s.0 == *n);
        let tickets = [(1, b_need), (2, 400), (3, 300)]
            .into_iter()
            .filter(|(n, _)| listed(n));
        let tickets = tickets.map(|(n, need)| TicketView {
            restart: n == 1 && restart,
            ..ticket(n, need, 1)
        });
        let mut live = vec![holding(6144, a_typical, 120), holding(512, 600, 120)];
        live.extend(
            started
                .iter()
                .map(|&(n, need, typical)| hold_of(n, need, typical)),
        );
        snap(capped(9728), tickets.collect(), live, 0)
    };
    let mut got = String::new();
    for (n, who, need, typical) in [
        (2, 'C', 400, c_typical),
        (3, 'D', 300, 8),
        (1, 'B', b_need, 0),
    ] {
        let mut me = Observer {
            calm_left: if restart { calm_left } else { Duration::ZERO },
            ..observer(n, need, typical)
        };
        if n == 1 && restart {
            me.request.restart = true;
            me.gate = Gate::Hold(GateReason::RestartCalm { left: calm_left });
        }
        if let Decision::Admit(..) = step(&at(&started), &mut me, History::default()).0 {
            got.push(who);
            started.push((n, need, typical));
        }
    }
    got
}

// A waiter whose typical run time ends within the head's expected wait starts ahead of it: B
// needing 5120 expects to wait 480 s, until A and E end. Mutations: drop the pass by duration,
// and "the owner's case" starts nobody; pass without a typical run time, and "C has no history"
// starts C; ignore that the wait is unknown, and "A has no history" starts C and D; drop the calm
// a restart still needs from the wait, and "B is a restart" starts nobody.
#[test]
fn a_waiter_that_ends_within_the_heads_wait_passes_it() {
    for (name, a_typical, b_need, c_typical, restart, want) in [
        ("the owner's case", 600, 5120, 40, false, "CD"),
        ("C runs longer than B waits", 600, 5120, 500, false, "D"),
        ("C has no history", 600, 5120, 0, false, "D"),
        ("A has no history", 0, 5120, 40, false, ""),
        ("B fits", 600, 2048, 40, false, "B"),
        (
            "B is a restart with 10 s of calm left",
            600,
            1024,
            40,
            true,
            "D",
        ),
    ] {
        assert_eq!(
            backfill(a_typical, b_need, c_typical, restart),
            want,
            "{name}"
        );
    }
}

/// A holds 1024 MiB with `footprint`, 20 s into its typical 100; with a footprint, E holds 512
/// more, 20 s into its typical 600. The head B needs `b_need` of the room of 2048, and the waiter
/// C, 256 MiB, has `c_typical`.
fn passer(footprint: u64, b_need: u64, c_typical: u64) -> Decision {
    let a = hold(|b| {
        (b.need, b.typical_s, b.footprint) = (Mib(1024), 100, Mib(footprint));
        b.start_ns = WallNs(NOW.0 - 20 * S);
    });
    let mut live = vec![a];
    if footprint > 0 {
        live.push(holding(512, 600, 20));
    }
    let s = snap(
        capped(2048),
        vec![ticket(1, b_need, 1), ticket(2, 256, 1)],
        live,
        0,
    );
    step(&s, &mut observer(2, 256, c_typical), History::default()).0
}

// A typical run time equal to the head's expected wait passes; a second more does not, and is
// told the wait: A ends in 80 s and frees B's 2048. Mutation: `<=` to `<`, and 80 waits.
#[test]
fn a_waiter_passes_at_exactly_the_heads_wait() {
    let w = Some(Duration::from_secs(80));
    assert_eq!(passer(0, 2048, 80), Decision::Admit(How::Duration, w));
    assert_eq!(
        passer(0, 2048, 81),
        Decision::Wait(WaitReason::BehindHead, w)
    );
}

// A job that ends frees the larger of its need and its footprint: B (2816 of 1536) needs only A,
// at its footprint of 3072, to end in 80 s, so C of 300 s waits and C of 60 s passes. Mutation:
// count A's need alone, so the wait is E's 580 s, and C of 300 s passes.
#[test]
fn the_heads_wait_counts_a_job_at_its_footprint() {
    let w = Some(Duration::from_secs(80));
    assert_eq!(
        passer(3072, 2816, 300),
        Decision::Wait(WaitReason::BehindHead, w)
    );
    assert_eq!(passer(3072, 2816, 60), Decision::Admit(How::Duration, w));
}

// With no hold live the head starts by the idle rule, so it expects no wait and nothing passes
// it, though it is a restart with 30 s of calm left, whatever the passer's need. Mutation: drop
// the live-hold test of the passing rule, and C (20 s) passes within the calm.
#[test]
fn nothing_passes_a_head_that_starts_by_the_idle_rule() {
    for c_need in [512, 4096] {
        let mut b = ticket(1, 1024, 1);
        b.restart = true;
        let s = snap(capped(2048), vec![b, ticket(2, c_need, 1)], Vec::new(), 0);
        let c = &mut Observer {
            calm_left: Duration::from_secs(30),
            ..observer(2, c_need, 20)
        };
        let (d, _) = step(&s, c, History::default());
        assert_eq!(d, BEHIND, "C of {c_need}");
        let mut me = observer(1, 1024, 0);
        me.request.restart = true;
        assert_eq!(step(&s, &mut me, History::default()).0, admit(How::Idle));
    }
}

// With a hold live a container request needs no pass: it starts ahead of a head that does not
// fit, which stays the head. Mutation: re-elect for it, and it waits behind the head.
#[test]
fn a_container_request_starts_ahead_of_a_head_that_does_not_fit() {
    let tickets = |n| {
        [ticket(1, 2048, 1), ticket(2, 1, 1)]
            .into_iter()
            .take(n)
            .collect()
    };
    let s = snap(capped(2048), tickets(2), vec![holding(1024, 0, 0)], 0);
    let (d, hh) = step(&s, &mut observer(1, 2048, 0), History::default());
    assert_eq!(d, SHORT, "the head fits: the test shows nothing");
    let me = &mut real(observer(2, 1, 0));
    assert_eq!(step(&s, me, History::default()).0, admit(How::Container));
    let s = snap(
        capped(2048),
        tickets(1),
        vec![holding(1024, 0, 0), hold_of(2, 1, 0)],
        1,
    );
    let (d, hh) = step(&s, &mut observer(1, 2048, 0), hh);
    assert_eq!((d, hh.position()), (SHORT, 1));
}

// With no hold live a container request is an ordinary ticket: the idle start is the head's, even
// one that fits no room; once the head holds, the request starts beside it. Mutation: skip the
// re-election for a container request with no hold live, and it starts ahead of the head.
#[test]
fn a_container_request_leaves_the_idle_start_to_the_head() {
    let tickets = |n| {
        [ticket(1, 4096, 1), ticket(2, 1, 1)]
            .into_iter()
            .skip(n)
            .collect()
    };
    let s = snap(capped(2048), tickets(0), Vec::new(), 0);
    let me = &mut real(observer(2, 1, 0));
    assert_eq!(step(&s, me, History::default()).0, BEHIND);
    let head = &mut observer(1, 4096, 0);
    assert_eq!(step(&s, head, History::default()).0, admit(How::Idle));
    let s = snap(capped(2048), tickets(1), vec![hold_of(1, 4096, 0)], 1);
    assert_eq!(step(&s, me, History::default()).0, admit(How::Container));
}

// Room that appears while the head stays reaches a container request, and not an ordinary waiter
// without a typical run time, which never enters the section. Mutation: keep a container request
// out of the section behind a live ticket, and it never starts.
#[test]
fn room_reaches_a_container_request_and_not_a_waiter_behind_the_head() {
    let at = |headroom, mono_s| {
        let tickets = vec![ticket(1, 1 << 20, 1), ticket(2, 1, 1), ticket(3, 1, 1)];
        snap(Some(headroom), tickets, vec![holding(1, 0, 0)], mono_s)
    };
    let (head, c, o) = (
        observer(1, 1 << 20, 0),
        real(observer(2, 1, 0)),
        observer(3, 1, 0),
    );
    let mut all = [head, c, o];
    let below: Vec<_> = (all.iter_mut())
        .map(|me| step(&at(1000, 0), me, History::default()).0)
        .collect();
    assert_eq!(below, [SHORT, SHORT, OUTSIDE], "below the reserve");
    let [_, c, o] = &mut all;
    assert_eq!(step(&at(8000, 1), o, History::default()).0, OUTSIDE);
    assert_eq!(
        step(&at(8000, 1), c, History::default()).0,
        admit(How::Container)
    );
}

// A cancel published between the election and the section wins over the admission the election
// found; a cancel wins over a start request too. Mutations: test the cancel outside the section
// only, and the first admits; test the start request first, and the second starts.
#[test]
fn a_cancel_published_before_the_section_wins() {
    let mut s = snap(capped(1024), vec![ticket(1, 256, 1)], Vec::new(), 0);
    let mut me = Observer {
        in_section: false,
        ..observer(1, 256, 0)
    };
    let (d, h) = decide(&s, &me, History::default());
    assert_eq!(d, admit(How::Idle));
    s.cancel_requests.push(id(1));
    me.in_section = true;
    assert_eq!(decide(&s, &me, h).0, Decision::Cancelled);
    me.forced = true;
    assert_eq!(decide(&s, &me, History::default()).0, Decision::Cancelled);
}

// A ticket published ahead of the head between its election and its section wins: the section
// re-elects over its own listing, where a ticket never watched counts as live; the next election
// puts the head second, and the new ticket starts. Mutation (order): the re-election finds no
// head, and the head starts.
#[test]
fn a_ticket_published_ahead_before_the_section_wins() {
    let alone = snap(capped(128), vec![ticket(2, 128, 1)], Vec::new(), 0);
    let both = |mono_s| {
        snap(
            capped(128),
            vec![ticket(1, 128, 1), ticket(2, 128, 1)],
            Vec::new(),
            mono_s,
        )
    };
    let mut me = Observer {
        in_section: false,
        ..observer(2, 128, 0)
    };
    let (d, h) = decide(&alone, &me, History::default());
    assert_eq!(d, admit(How::Idle), "elected the head");
    me.in_section = true;
    let (d, h) = decide(&both(0), &me, h);
    assert_eq!(d, BEHIND);
    let (d, h) = step(&both(1), &mut me, h);
    assert_eq!((d, h.position()), (OUTSIDE, 2));
    let p = &mut observer(1, 128, 0);
    assert_eq!(step(&both(1), p, History::default()).0, admit(How::Idle));
}

// A live ticket that appears ahead of the head and is never refreshed keeps it out until it is
// STALLED, 10 s after it was first seen, and not for ever. Mutation: pass over only dead
// tickets, and the head never starts.
#[test]
fn a_ticket_never_refreshed_ahead_of_the_head_is_passed_over_once_stalled() {
    let me = &mut observer(2, 128, 0);
    let s = snap(
        capped(128),
        vec![ticket(2, 128, 1)],
        vec![holding(128, 0, 0)],
        0,
    );
    let (d, h) = step(&s, me, History::default());
    assert_eq!((d, h.position()), (SHORT, 1));
    let at = |t| {
        snap(
            capped(128),
            vec![ticket(1, 128, 7), ticket(2, 128, 1)],
            Vec::new(),
            t,
        )
    };
    assert_eq!(first_admit(me, 1, 15, at, h).0, Some((11, How::Idle)));
}

// The idle wait is off (its bound is 0): with no hold live the head starts at once, a head over
// the room on a calm machine, and a head that waited beside a hold while the headroom fell from
// 8000 to 6000 within 30 s, whether it fits the room left (5000) or not (6000). Mutation: test
// the need against the room with no hold live, and the heads over it wait.
#[test]
fn the_head_with_no_hold_live_starts_whatever_the_headroom_did() {
    let s = snap(Some(2000), vec![ticket(1, 6000, 1)], Vec::new(), 0);
    assert_eq!(
        step(&s, &mut observer(1, 6000, 0), History::default()).0,
        admit(How::Idle)
    );
    for (need, headroom) in [(5000, 6500), (6000, 6000)] {
        let me = &mut observer(1, need, 0);
        let mut h = History::default();
        for (i, mib) in [8000, 7000, 6000].into_iter().enumerate() {
            let s = snap(
                Some(mib),
                vec![ticket(1, need, 1)],
                vec![holding(3000, 0, 0)],
                15 * i as u64,
            );
            let (d, next) = step(&s, me, h);
            assert_eq!(d, SHORT, "beside the hold at {mib}");
            h = next;
        }
        let s = snap(Some(headroom), vec![ticket(1, need, 1)], Vec::new(), 45);
        assert_eq!(step(&s, me, h).0, admit(How::Idle), "need {need}");
    }
}

// The head's expected wait W, once the passing rule computed it, stays on the decision that
// follows: C passing B by duration (W 480 s) waits with it when the level gate or the
// confirmation holds it back, and is admitted with it. Mutation: drop W once a pass is found,
// and every row reads no W.
#[test]
fn the_heads_wait_stays_on_the_decision_after_a_pass() {
    let live = vec![holding(6144, 600, 120), holding(512, 600, 120)];
    let tickets = vec![ticket(1, 5120, 1), ticket(2, 400, 1)];
    let s = snap(capped(9728), tickets, live, 0);
    let (w, go) = (Some(Duration::from_secs(480)), GO);
    let (held, wait) = (Gate::Hold(GateReason::WatchLevel), |r| Decision::Wait(r, w));
    let short = Confirm::Short { room: 0 };
    for (gate, confirm, want) in [
        (held, Confirm::NotChecked, wait(WaitReason::WatchLevel)),
        (go, short, wait(WaitReason::RoomShort)),
        (go, Confirm::NotChecked, Decision::Admit(How::Duration, w)),
    ] {
        let me = &mut Observer {
            gate,
            confirm,
            ..observer(2, 400, 40)
        };
        assert_eq!(step(&s, me, History::default()).0, want);
    }
}
