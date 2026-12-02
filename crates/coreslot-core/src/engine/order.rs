//! A move (PROTOCOL.md section 13.3): a waiting ticket's order override.

use std::time::Duration;

use crate::engine::Engine;
use crate::engine::cancel::{TicketRef, matched};
use crate::engine::decide::Clock;
use crate::engine::errors::Refusal;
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
    /// ticket or a reference that is not in the queue is refused, and nothing is written.
    pub fn move_ticket(
        &self,
        ticket: TicketRef,
        place: Place,
        now: Clock,
        bound: Duration,
    ) -> Result<Moved, Refusal> {
        let (sec, queue) = self.enter_verb(now, bound)?;
        let id = matched(&queue, &ticket)?;
        let key = |of: TicketId| queue.iter().find(|t| t.name.id == of).map(|t| t.order_key);
        let others = queue
            .iter()
            .filter(|t| t.name.id != id)
            .map(|t| t.order_key);
        let (first, last) = (others.clone().min(), others.max());
        let none = |r| Refusal::NoSuchTicket(TicketRef::Id(r));
        let own = key(id).ok_or(none(id))?;
        let after = |k: u64| k.min(MAX_KEY - 1) + 1;
        let to = match place {
            Place::First => first.map_or(own, |k| k.saturating_sub(1)),
            Place::Last => last.map_or(own, after),
            Place::Before(r) | Place::After(r) if r == id => return Err(none(r)),
            Place::Before(r) => key(r).ok_or(none(r))?.saturating_sub(1),
            Place::After(r) => after(key(r).ok_or(none(r))?),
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
    /// included, and the ticket as its own reference are refused with nothing written. Mutation:
    /// give `Before` the reference's own key, and C ties B and stays behind it by its seq.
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
        for (t, place) in [(gone, First), (a, Before(gone)), (a, After(a))] {
            let r = moved(&e, t, place);
            assert!(
                matches!(r, Err(Refusal::NoSuchTicket(TicketRef::Id(g))) if g == gone || g == a)
            );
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
