//! Quiet holds (PROTOCOL.md section 12.1, step 1c): while one is live no ordinary admission
//! happens; a quiet mark on a waiting ticket holds nothing back.

use super::*;

const QUIET: Decision = Decision::Wait(WaitReason::Quiet, None);

/// The second `t` of a head whose wait is unknown: A, a hold of 1024 MiB without a typical run
/// time, quiet when `a_quiet`, beside the head B (ticket 1, quiet when `b_quiet`), which needs
/// the whole room of 2048 and refreshes every 2 s; C (2) and U (3), 256 MiB each, wait behind.
fn scene(t: u64, a_quiet: bool, b_quiet: bool) -> Snapshot {
    let mut b = ticket(1, 2048, i64::try_from(t / 2).unwrap());
    b.quiet = b_quiet;
    let tickets = vec![b, ticket(2, 256, 1), ticket(3, 256, 1)];
    let mut s = snap(capped(2048), tickets, vec![holding(1024, 0, 0)], t);
    s.holds[0].quiet = a_quiet;
    s
}

// A quiet live hold holds back every path: C, which would go out of turn at 5 s, never starts;
// the head, C and the container request U each wait, the reason quiet; once the mark goes, U
// starts. Mutations: test the quiet holds only for the head, and C goes out of turn; skip them
// for a container request, and U starts.
#[test]
fn a_quiet_hold_holds_back_every_path() {
    let c = &mut observer(2, 256, 5);
    let (got, h) = first_admit(c, 0, 10, |t| scene(t, true, false), History::default());
    assert_eq!(got, None);
    let mut u = observer(3, 256, 0);
    u.request.real_memory = true;
    let s = scene(10, true, false);
    assert_eq!(
        step(&s, &mut observer(1, 2048, 0), History::default()).0,
        QUIET
    );
    assert_eq!(step(&s, c, h).0, QUIET);
    assert_eq!(step(&s, &mut u, History::default()).0, QUIET);
    let s = scene(11, false, false);
    let (d, _) = step(&s, &mut u, History::default());
    assert_eq!(d, Decision::Admit(How::Container, None));
}

// A quiet mark on a waiting ticket holds nothing back: C goes out of turn past the marked head B
// at 5 s, as past an unmarked one, and B keeps its place. Mutation: test the tickets' quiet marks
// too, and C waits.
#[test]
fn a_quiet_waiting_ticket_holds_nothing_back() {
    let at = |t| scene(t, false, true);
    let (got, _) = first_admit(&mut observer(2, 256, 5), 0, 10, at, History::default());
    assert_eq!(got, Some((5, How::OutOfTurn)));
    let (_, h) = step(&at(5), &mut observer(1, 2048, 0), History::default());
    assert_eq!(h.position(), 1);
}

// Two quiet waiting jobs start one after the other: the first starts, then holds the second back
// while it runs. Two quiet runs hold the queue until the last of them ends. Mutation: exempt a
// waiter whose own ticket is quiet, and the second starts beside the first.
#[test]
fn several_quiet_jobs_run_one_at_a_time() {
    let quiet = |n| TicketView {
        quiet: true,
        ..ticket(n, 256, 1)
    };
    let first = snap(capped(2048), vec![quiet(1), quiet(2)], Vec::new(), 0);
    let (d, _) = step(&first, &mut observer(1, 256, 0), History::default());
    assert_eq!(d, Decision::Admit(How::Idle, None));
    let mut s = snap(capped(2048), vec![quiet(2)], vec![hold_of(1, 256, 0)], 1);
    s.holds[0].quiet = true;
    assert_eq!(
        step(&s, &mut observer(2, 256, 0), History::default()).0,
        QUIET
    );
    for (runs, want) in [
        (2, QUIET),
        (1, QUIET),
        (0, Decision::Admit(How::Idle, None)),
    ] {
        let live = (0..runs).map(|i| hold_of(10 + i, 256, 0)).collect();
        let mut s = snap(capped(2048), vec![ticket(3, 256, 1)], live, 2);
        s.holds.iter_mut().for_each(|h| h.quiet = true);
        let (d, _) = step(&s, &mut observer(3, 256, 0), History::default());
        assert_eq!(d, want, "{runs} quiet runs");
    }
}
