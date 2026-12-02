//! Going out of turn (PROTOCOL.md section 10.3): a waiter that fits starts ahead of a head that
//! does not, once it has watched the head for its own typical run time, one such run at a time.

use super::*;

const BEHIND: Decision = Decision::Wait(WaitReason::BehindHead, None);

/// The head B (ticket 1) needs the whole room of 2048 MiB beside A, a hold of 1024 MiB with
/// `a_typical` that has run `a_ran_s` and arrived before B, so B waits for memory: with no typical
/// run time its wait is unknown. B refreshes its ticket every 2 s; `behind` (ticket, need) wait
/// behind it, and `more` holds are live beside A, at the second `t`.
fn scene(t: u64, a: LiveHold, behind: &[(u32, u64)], more: Vec<LiveHold>) -> Snapshot {
    let b = ticket(1, 2048, i64::try_from(t / 2).unwrap());
    let behind = behind.iter().map(|&(n, need)| ticket(n, need, 1));
    let mut live = vec![a];
    live.extend(more);
    snap(
        capped(2048),
        std::iter::once(b).chain(behind).collect(),
        live,
        t,
    )
}

fn unknown(t: u64, behind: &[(u32, u64)], more: Vec<LiveHold>) -> Snapshot {
    scene(t, holding(1024, 0, 0), behind, more)
}

// A waiter that fits goes out of turn past a head whose wait is unknown once it has watched the
// head for its typical run time, 5 s, and the head keeps its place. Mutation: drop the
// out-of-turn branch of the passing rule, and C never starts.
#[test]
fn a_waiter_goes_out_of_turn_past_a_head_whose_wait_is_unknown() {
    let c = &mut observer(2, 256, 5);
    let (d, h) = step(&unknown(0, &[(2, 256)], Vec::new()), c, History::default());
    assert_eq!(d, BEHIND);
    let at = |t| unknown(t, &[(2, 256)], Vec::new());
    assert_eq!(first_admit(c, 1, 10, at, h).0, Some((5, How::OutOfTurn)));
    let s = unknown(5, &[], vec![hold_of(2, 256, 5)]);
    let (d, h) = step(&s, &mut observer(1, 2048, 0), History::default());
    assert_eq!(
        (d, h.position()),
        (Decision::Wait(WaitReason::RoomShort, None), 1)
    );
}

// B's wait is known and short (A ends in 10 s), and C (12 s) is a little longer, so C does not
// pass by duration while D (10 s) does; C goes out of turn once D has ended and C has watched B
// for 12 s. Mutation: report a pass by duration as out of turn, and D's start reddens.
#[test]
fn a_waiter_goes_out_of_turn_past_a_short_known_wait() {
    let a = || holding(1024, 30, 20);
    let s = scene(0, a(), &[(2, 128), (3, 256)], Vec::new());
    assert_eq!(
        step(&s, &mut observer(2, 128, 10), History::default()).0,
        Decision::Admit(How::Duration, Some(Duration::from_secs(10)))
    );
    let c = &mut observer(3, 256, 12);
    let ten = Some(Duration::from_secs(10));
    let mut h = History::default();
    for t in 0..=5 {
        let (d, next) = step(&scene(t, a(), &[(3, 256)], vec![hold_of(2, 128, 10)]), c, h);
        assert_eq!(
            d,
            Decision::Wait(WaitReason::BehindHead, ten),
            "D live at {t} s"
        );
        h = next;
    }
    let at = |t| scene(t, a(), &[(3, 256)], Vec::new());
    assert_eq!(first_admit(c, 6, 20, at, h).0, Some((12, How::OutOfTurn)));
}

// One run out of turn at a time: while C, which went out of turn, holds, D waits, however long it
// has watched B; once C ends, D goes. Mutation: drop the test that no live hold arrived at or
// after the head, and D starts beside C.
#[test]
fn one_run_out_of_turn_at_a_time() {
    let (c, d) = (&mut observer(2, 256, 3), &mut observer(3, 256, 3));
    let at = |t| unknown(t, &[(2, 256), (3, 256)], Vec::new());
    let (got, hd) = first_admit(d, 0, 2, at, History::default());
    assert_eq!(got, None, "D before C started");
    assert_eq!(
        first_admit(c, 0, 10, at, History::default()).0,
        Some((3, How::OutOfTurn))
    );
    let beside_c = |t| unknown(t, &[(3, 256)], vec![hold_of(2, 256, 3)]);
    let (got, hd) = first_admit(d, 3, 7, beside_c, hd);
    assert_eq!(got, None, "D started beside C");
    let alone = |t| unknown(t, &[(3, 256)], Vec::new());
    assert_eq!(first_admit(d, 8, 8, alone, hd).0, Some((8, How::OutOfTurn)));
}

// A hold whose body does not parse hides whether it went out of turn, so nobody goes out of turn
// while one is live; with A's body readable C goes at 6 s. Mutation: drop the parsed-bodies test,
// and C starts beside the torn hold.
#[test]
fn nobody_goes_out_of_turn_beside_a_torn_hold() {
    let at = |t| unknown(t, &[(2, 64)], Vec::new());
    let c = &mut observer(2, 64, 6);
    assert_eq!(
        first_admit(c, 0, 10, at, History::default()).0,
        Some((6, How::OutOfTurn))
    );
    let c = &mut observer(2, 64, 6);
    let (got, h) = first_admit(c, 0, 3, at, History::default());
    assert_eq!(got, None);
    let torn = |t| {
        scene(
            t,
            crate::engine::reserve::tests::torn(),
            &[(2, 64)],
            Vec::new(),
        )
    };
    assert_eq!(first_admit(c, 4, 12, torn, h).0, None);
}

// A head that fits is never passed out of turn, though it waits (here it has not stepped): its
// start is its own. Mutation: drop the head-over-the-room test, and C starts ahead of B.
#[test]
fn a_head_that_fits_is_never_passed_out_of_turn() {
    let at = |t| {
        let tickets = vec![
            ticket(1, 1024, i64::try_from(t).unwrap()),
            ticket(2, 256, 1),
        ];
        snap(capped(2048), tickets, vec![holding(512, 0, 0)], t)
    };
    let c = &mut observer(2, 256, 2);
    assert_eq!(first_admit(c, 0, 4, at, History::default()).0, None);
    let b = &mut observer(1, 1024, 0);
    assert_eq!(
        step(&at(5), b, History::default()).0,
        Decision::Admit(How::Turn, None)
    );
}

// The bound is the time the waiter has watched the head, so an absence of its own (a sleeping
// machine, a stopped process) does not count: after an hour away C watches 5 s more. Mutation:
// count the time since the first sighting on the clock, absences included, and C starts right
// after the gap.
#[test]
fn only_watched_time_counts_towards_going_out_of_turn() {
    let at = |t| unknown(t, &[(2, 256)], Vec::new());
    let c = &mut observer(2, 256, 5);
    let (d, h) = step(&at(0), c, History::default());
    assert_eq!(d, BEHIND);
    assert_eq!(
        first_admit(c, 3600, 3610, at, h).0,
        Some((3605, How::OutOfTurn))
    );
}

// A restart head waits at least for the calm it still needs, so a waiter that ends within it goes
// out of turn before watching the head that long. Mutation: drop the restart floor from the
// out-of-turn bound, and C waits.
#[test]
fn a_restart_head_keeps_its_calm() {
    let mut s = unknown(0, &[(2, 256)], Vec::new());
    s.tickets
        .iter_mut()
        .for_each(|t| t.restart = t.name.id == id(1));
    let c = &mut Observer {
        calm_left: Duration::from_secs(10),
        ..observer(2, 256, 8)
    };
    assert_eq!(
        step(&s, c, History::default()).0,
        Decision::Admit(How::OutOfTurn, None)
    );
}

// Going out of turn needs the kernel's memory pressure to be normal: at warning or critical, or
// unread (Linux has none), nobody goes out of turn, while the head's own admission is unchanged.
// Mutation: drop the pressure test, and C goes at warning.
#[test]
fn only_at_normal_pressure() {
    for (name, pressure_normal, goes) in [
        ("normal", Some(true), true),
        ("warning or critical", Some(false), false),
        ("unread", None, false),
    ] {
        let c = &mut Observer {
            pressure_normal,
            ..observer(2, 256, 2)
        };
        let at = |t| unknown(t, &[(2, 256)], Vec::new());
        let got = first_admit(c, 0, 5, at, History::default()).0;
        assert_eq!(got.is_some(), goes, "{name}");
        let s = snap(
            capped(2048),
            vec![ticket(1, 512, 1)],
            vec![holding(1024, 0, 0)],
            0,
        );
        let b = &mut Observer {
            pressure_normal,
            ..observer(1, 512, 0)
        };
        assert_eq!(
            step(&s, b, History::default()).0,
            Decision::Admit(How::Turn, None),
            "{name}"
        );
    }
}
