//! A move (PROTOCOL.md section 13.3): a waiting ticket's order override.

use std::time::Duration;

use crate::engine::Engine;
use crate::engine::cancel::{TicketRef, matched};
use crate::engine::decide::Clock;
use crate::engine::errors::{Misuse, Refusal, Verb};
use crate::spec::TicketId;

/// Where a move puts its ticket.
pub enum Place {
    /// Ahead of every other ticket in the queue.
    First,
    /// Behind every other ticket in the queue.
    Last,
    /// Just ahead of the named ticket.
    Before(TicketId),
    /// Just behind the named ticket.
    After(TicketId),
}

/// The ticket moved, and the effective order key its override now carries.
pub struct Moved {
    pub id: TicketId,
    pub order_key: u64,
}

/// The largest key a body carries.
const MAX_KEY: u64 = u64::MAX >> 1;

impl Engine {
    /// Moves the ticket `ticket` to `place` in the section, entered within `bound` (PROTOCOL.md
    /// section 13.3): from the effective order keys of the tickets in the queue, the ones the
    /// election reads, it computes the key that puts the ticket there, renames the override over
    /// any earlier one, and then bumps `gen`, in that order, as the reference client does. A
    /// ticket or a reference that is not in the queue is refused, and a ticket placed next to
    /// itself, by its id or once a label names it, is a usage error; nothing is written.
    pub fn move_ticket(
        &self,
        ticket: TicketRef,
        place: Place,
        now: Clock,
        bound: Duration,
    ) -> Result<Moved, Refusal> {
        let next_to = |id| matches!(place, Place::Before(r) | Place::After(r) if r == id);
        let itself = Refusal::Usage(Misuse::NextToItself);
        if matches!(ticket, TicketRef::Id(id) if next_to(id)) {
            return Err(itself);
        }
        let (sec, queue) = self.enter_verb(now, bound)?;
        let id = matched(&queue, &ticket, Verb::Move)?;
        if next_to(id) {
            return Err(itself);
        }
        let key = |of: TicketId| queue.iter().find(|t| t.name.id == of).map(|t| t.order_key);
        let others = queue
            .iter()
            .filter(|t| t.name.id != id)
            .map(|t| t.order_key);
        let (first, last) = (others.clone().min(), others.max());
        let none = || Refusal::NoSuchTicket {
            verb: Verb::Move,
            target: TicketRef::Id(id),
        };
        let own = key(id).ok_or_else(none)?;
        let after = |k: u64| k.min(MAX_KEY - 1) + 1;
        let to = match place {
            Place::First => first.map_or(own, |k| k.saturating_sub(1)),
            Place::Last => last.map_or(own, after),
            Place::Before(r) => key(r).ok_or_else(none)?.saturating_sub(1),
            Place::After(r) => after(key(r).ok_or_else(none)?),
        };
        let order_key = to.min(MAX_KEY);
        sec.write_order(&id, order_key).map_err(Refusal::Strict)?;
        sec.bump_gen().map_err(Refusal::Strict)?;
        Ok(Moved { id, order_key })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::engine::cancel::tests::{go, labelled, queue};
    use crate::engine::ticket::tests::{at, engine};
    use crate::spec::Label;
    use crate::store::layout::Entry;
    use crate::store::policy::tests::{Scratch, ok};
    use crate::store::section::tests::WAIT;

    fn order(e: &Engine) -> String {
        queue(e).into_iter().map(|q| q.0).collect()
    }

    fn moved(e: &Engine, t: TicketId, place: Place) -> Result<Moved, Refusal> {
        e.move_ticket(TicketRef::Id(t), place, at(0), WAIT)
    }

    /// The keys a move writes put the ticket where it says, in the queue the election reads, and
    /// each move bumps `gen`. A ticket or a reference that is not in the queue, one of its pid
    /// included, is refused naming the moved ticket, and the ticket as its own reference, by its
    /// id (waiting or not) or by its label, is a usage error, with nothing written. Mutations:
    /// give `Before` the reference's own key, and C ties B and stays behind it by its seq; check
    /// the reference only before a label names the ticket, and the label row is refused.
    #[test]
    fn a_move_puts_its_ticket_where_it_says() {
        let s = Scratch::new();
        let e = engine(&s, "");
        let _t = [("a", 0), ("b", 1000), ("c", 2000)].map(|(l, ms)| labelled(&e, l, ms));
        let q = queue(&e);
        let (a, b, c) = (q[0].1, q[1].1, q[2].1);
        use Place::*;
        for (t, place, want) in [
            (c, Before(b), "acb"),
            (a, Last, "cba"),
            (a, First, "acb"),
            (a, After(b), "cba"),
            (c, After(a), "bac"),
        ] {
            let generation = ok(e.store().r#gen()).n;
            go(moved(&e, t, place));
            assert_eq!(order(&e), want);
            assert_eq!(ok(e.store().r#gen()).n, generation + 1, "gen after {want}");
        }
        let (generation, overrides) = (ok(e.store().r#gen()), ok(e.store().orders()));
        let gone = TicketId {
            seq: a.seq ^ 1,
            ..a
        };
        let (verb, id) = (Verb::Move, TicketRef::Id);
        let none = |target| Refusal::NoSuchTicket { verb, target };
        let itself = || Refusal::Usage(Misuse::NextToItself);
        let by_label = TicketRef::Label(Label::new(b"a".to_vec()).unwrap());
        let rows = [
            (id(gone), First, none(id(gone))),
            (id(a), Before(gone), none(id(a))),
            (id(a), After(a), itself()),
            (id(gone), Before(gone), itself()),
            (by_label, After(a), itself()),
        ];
        for (n, (t, place, want)) in rows.into_iter().enumerate() {
            let got = e.move_ticket(t, place, at(0), WAIT).map(drop);
            let got = got.map_err(|r| (r.exit(), r.text()));
            assert_eq!(got, Err((want.exit(), want.text())), "row {n}");
        }
        assert_eq!(order(&e), "bac");
        assert_eq!(
            (ok(e.store().r#gen()), ok(e.store().orders())),
            (generation, overrides)
        );
    }

    /// Known defect, ported as the reference client behaves: a move renames its override before
    /// it bumps `gen`, so a bump that fails leaves the new order in place for waiters to find only
    /// at their next rescan. Mutation: bump `gen` before the rename, and the override is not
    /// written.
    #[test]
    fn known_defect_a_move_renames_its_override_before_it_bumps_gen() {
        if coreslot_sys::fs::real_uid() == 0 {
            return; // the superuser writes through the mode that fails the bump
        }
        let s = Scratch::new();
        let e = engine(&s, "");
        let _t = [labelled(&e, "a", 0), labelled(&e, "b", 1000)];
        let q = queue(&e);
        go(moved(&e, q[1].1, Place::First));
        let mode = |m| std::fs::set_permissions(s.state(), std::fs::Permissions::from_mode(m));
        mode(0o500).unwrap();
        let r = moved(&e, q[0].1, Place::First);
        mode(0o700).unwrap();
        assert!(
            matches!(r, Err(Refusal::Strict(_))),
            "the bump did not fail"
        );
        assert_eq!(order(&e), "ab");
        assert_eq!(ok(e.store().names(Entry::Order)).len(), 2);
    }
}
