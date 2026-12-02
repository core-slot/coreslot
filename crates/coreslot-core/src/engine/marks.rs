//! A job's marks, quiet and no-stop (PROTOCOL.md section 7.18), set and removed by the user.

use std::time::Duration;

use crate::engine::Engine;
use crate::engine::decide::Clock;
use crate::engine::errors::Refusal;
use crate::spec::TicketId;
use crate::store::layout::Entry;
use crate::store::side::hold_id;

/// The job a mark names: the id `status` shows on a ticket's line or on a hold's, the first
/// three fields of its name.
pub struct Target(pub TicketId);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkKind {
    Quiet,
    NoStop,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Marked {
    /// The mark is set; `already` when it was there before.
    Set { already: bool },
    /// The marks removed, at least one.
    Removed(usize),
}

impl Engine {
    /// Sets (`on`) or removes the mark `kind` of `target` in the section, entered within `bound`.
    /// A mark is set only on a live ticket or a live hold. A removal takes the target's own mark
    /// and, when the target names no live ticket or hold (a ticket admitted meanwhile), the mark
    /// of every live hold of its run: the same pid, and the ticket's order key as its arrival.
    /// Nothing live to mark, and nothing to remove, are refused.
    pub fn mark(
        &self,
        target: Target,
        kind: MarkKind,
        on: bool,
        now: Clock,
        bound: Duration,
    ) -> Result<Marked, Refusal> {
        let e = match kind {
            MarkKind::Quiet => Entry::Quiet,
            MarkKind::NoStop => Entry::NoStop,
        };
        let id = target.0;
        let (sec, queue) = self.enter_verb(now, bound)?;
        let (holds, _) = sec.live_holds().map_err(Refusal::Strict)?;
        let live = holds.iter().any(|h| hold_id(&h.name) == Some(id))
            || queue.iter().any(|t| t.position > 0 && t.name.id == id);
        if on {
            if !live {
                return Err(Refusal::NoSuchTicket);
            }
            let already = sec.mark(e, &id).map_err(Refusal::Strict)?;
            return Ok(Marked::Set { already });
        }
        let run = holds.iter().filter(|_| !live).filter_map(|h| {
            let b = h.body.as_ref()?;
            let arrival = u64::try_from(b.arrival_ns.0).ok();
            (b.pid == id.pid && arrival == Some(id.order_key)).then(|| hold_id(&h.name))?
        });
        let mut removed = 0;
        for id in std::iter::once(id).chain(run) {
            removed += usize::from(sec.unmark(e, &id).map_err(Refusal::Strict)?);
        }
        match removed {
            0 => Err(Refusal::NoSuchTicket),
            n => Ok(Marked::Removed(n)),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::engine::cancel::tests::{go, labelled, queue};
    use crate::engine::ticket::tests::{admitted, at, engine, step};
    use crate::spec::Pid;
    use crate::store::policy::tests::{Scratch, ok};
    use crate::store::section::tests::{WAIT, alone, entered, hold};

    fn mark(e: &Engine, id: TicketId, kind: MarkKind, on: bool) -> Result<Marked, String> {
        e.mark(Target(id), kind, on, at(0), WAIT)
            .map_err(|r| r.text())
    }

    /// A mark is set only on a live ticket or a live hold, and a second finds it there; a dead
    /// hold and an id of nothing live, one of the ticket's pid included, are refused with nothing
    /// published. Mutation: skip the liveness test, and the dead hold is marked.
    #[test]
    fn a_mark_is_set_on_a_live_ticket_or_hold_only() {
        if !alone("engine::marks::tests::a_mark_is_set_on_a_live_ticket_or_hold_only") {
            return;
        }
        let s = Scratch::new();
        let e = engine(&s, "");
        let _t = labelled(&e, "a", 0);
        let t = queue(&e)[0].1;
        let sec = entered(e.store().enter(WAIT));
        let (live, _lock) = ok(sec.publish_hold(&hold(0, 1)));
        let (dead, lock) = ok(sec.publish_hold(&hold(1, 1)));
        drop((lock, sec));
        let (live, dead) = (hold_id(&live).unwrap(), hold_id(&dead).unwrap());
        let set = |already| Ok(Marked::Set { already });
        use MarkKind::*;
        assert_eq!(mark(&e, t, Quiet, true), set(false));
        assert_eq!(mark(&e, t, Quiet, true), set(true));
        assert_eq!(mark(&e, live, NoStop, true), set(false));
        let nothing = TicketId {
            seq: t.seq ^ 1,
            ..t
        };
        for id in [dead, nothing] {
            assert_eq!(mark(&e, id, Quiet, true), Err(Refusal::NoSuchTicket.text()));
        }
        assert_eq!(ok(e.store().marks(Entry::Quiet)), [t]);
        assert_eq!(ok(e.store().marks(Entry::NoStop)), [live]);
    }

    /// A removal takes the target's own mark and, once its ticket was admitted, the mark of every
    /// live hold of its run, its pid with its order key as the arrival, and no other; with nothing
    /// to remove it is refused. Mutation: match the run's holds by pid alone, and the other
    /// attempt's mark goes too.
    #[test]
    fn an_unmark_follows_an_admitted_ticket_to_its_runs_holds() {
        let s = Scratch::new();
        let e = engine(&s, "");
        let mut t = labelled(&e, "a", 0);
        let id = queue(&e)[0].1;
        go(e.mark(Target(id), MarkKind::Quiet, true, at(0), WAIT));
        let _g = admitted(step(&mut t, 0));
        let mut other = hold(5, 1);
        other.pid = Pid::new(i64::from(std::process::id())).unwrap();
        let sec = entered(e.store().enter(WAIT));
        let (other, _lock) = ok(sec.publish_hold(&other));
        let other = hold_id(&other).unwrap();
        ok(sec.mark(Entry::Quiet, &other));
        drop(sec);
        assert_eq!(mark(&e, id, MarkKind::Quiet, false), Ok(Marked::Removed(1)));
        let none = Err(Refusal::NoSuchTicket.text());
        assert_eq!(mark(&e, id, MarkKind::Quiet, false), none);
        assert_eq!(ok(e.store().marks(Entry::Quiet)), [other]);
    }
}
