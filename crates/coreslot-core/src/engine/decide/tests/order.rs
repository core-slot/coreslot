//! The effective order key (PROTOCOL.md section 9): a ticket a move placed elsewhere is elected,
//! re-elected and protected by its new key.

use super::*;

/// Ticket `n` with the effective order key `key`, as a move leaves it.
fn moved(n: u32, need: u64, key: u64, mtime: i64) -> TicketView {
    TicketView {
        order_key: key,
        ..ticket(n, need, mtime)
    }
}

// A ticket moved first is the head for every election: C, moved ahead of B, waits for room as
// the head where neither fits, starts in its turn where it fits, and B waits behind it at
// position 2. Mutation: place the waiter by its name's key, and C waits behind B.
#[test]
fn a_ticket_moved_first_is_the_head() {
    let short = Decision::Wait(WaitReason::RoomShort, None);
    for (need, want) in [(2048, short), (512, Decision::Admit(How::Turn, None))] {
        let tickets = vec![moved(3, need, 1, 1), ticket(2, 2048, 1)];
        let s = snap(capped(2048), tickets, vec![holding(1024, 0, 0)], 0);
        let (d, h) = step(&s, &mut observer(3, need, 0), History::default());
        assert_eq!((d, h.position()), (want, 1), "C needs {need}");
        let (d, h) = step(&s, &mut observer(2, 2048, 0), History::default());
        let behind = Decision::Wait(WaitReason::BehindTicket, None);
        assert_eq!((d, h.position()), (behind, 2), "B, C needing {need}");
    }
}

// The passing rule's "arrived at or after the head" reads the head's effective key: A arrived
// first; C (5), moved first to the key 500, is the head ahead of B; D (3) goes out of turn past
// C at 2 s, and E (4) then waits beside D's run, which arrived after C's new key though before
// C's name. Mutation: compare with the head's name key, and E goes out of turn beside D.
#[test]
fn a_head_moved_first_keeps_out_of_turn_one_at_a_time() {
    let at = |t: u64, d_runs: bool| {
        let r = i64::try_from(t / 2).unwrap();
        let mut tickets = vec![moved(5, 2048, 500, r), ticket(1, 2048, r)];
        tickets.extend([ticket(3, 256, 1), ticket(4, 256, 1)]);
        let mut live = vec![holding(1024, 0, 0)];
        if d_runs {
            tickets.retain(|t| t.name.id != id(3));
            live.push(hold_of(3, 256, 2));
        }
        snap(capped(2048), tickets, live, t)
    };
    let d = &mut observer(3, 256, 2);
    let (got, _) = first_admit(d, 0, 6, |t| at(t, false), History::default());
    assert_eq!(got, Some((2, How::OutOfTurn)));
    let e = &mut observer(4, 256, 2);
    let (got, _) = first_admit(e, 0, 10, |t| at(t, true), History::default());
    assert_eq!(got, None);
}
