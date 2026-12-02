//! The forced start (PROTOCOL.md section 13.4): a start request admits its ticket ahead of every
//! rule but a cancel.

use super::*;
use crate::engine::gate::GateReason;

// Pinned on purpose: a forced start is the same typed admission as any other, and it reads
// nothing. Behind a live head, beside a quiet hold that leaves no room, with the level gate
// holding and the confirmation short, the memory reading present or absent, both halves start
// it, and its history holds no sighting and no election. Its hold then leaves the room below 0:
// the head waits for room, and a container request starts on its own room. Mutations: test the
// quiet holds before the start request, and it waits; elect before it, and the head is observed.
#[test]
fn pinned_a_forced_start_admits_like_any_other_and_reads_nothing() {
    let mut me = observer(2, 512, 0);
    (me.forced, me.gate) = (true, Gate::Hold(GateReason::WatchSpacing));
    me.confirm = Confirm::Short { room: 0 };
    for (read, in_section) in [(true, false), (true, true), (false, false), (false, true)] {
        let tickets = vec![ticket(1, 2048, 1), ticket(2, 512, 1)];
        let mut s = snap(capped(128), tickets, vec![holding(128, 0, 0)], 0);
        s.holds[0].quiet = true;
        s.mem = s.mem.filter(|_| read);
        me.in_section = in_section;
        let (d, h) = decide(&s, &me, History::default());
        let why = format!("read {read}, in the section {in_section}");
        assert_eq!(d, Decision::Admit(How::Forced, None), "{why}");
        assert!(!h.seen(key(id(1))) && h.position() == 1, "{why}");
    }
    let tickets = vec![ticket(1, 2048, 1), ticket(3, 64, 1)];
    let s = snap(
        capped(128),
        tickets,
        vec![holding(128, 0, 0), hold_of(2, 512, 0)],
        1,
    );
    assert!(s.mem.as_ref().and_then(|m| m.room).is_some_and(|r| r < 0));
    let short = Decision::Wait(WaitReason::RoomShort, None);
    assert_eq!(
        step(&s, &mut observer(1, 2048, 0), History::default()).0,
        short
    );
    let mut u = observer(3, 64, 0);
    u.request.real_memory = true;
    assert_eq!(
        step(&s, &mut u, History::default()).0,
        Decision::Admit(How::Container, None)
    );
}
