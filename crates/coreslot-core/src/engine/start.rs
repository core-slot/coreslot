//! A start request (PROTOCOL.md sections 7.16 and 13.4).

use std::time::Duration;

use crate::engine::Engine;
use crate::engine::cancel::TicketRef;
use crate::engine::decide::Clock;
use crate::engine::errors::Refusal;
use crate::store::layout::Entry;

/// A start request published, or found already published.
pub struct StartRequested {}

impl Engine {
    /// Publishes a start request for the ticket `target`, by its id or its label, as `cancel`
    /// publishes a cancel request and with its refusals: a body the ticket's own run reads as
    /// well-formed, which on its next step admits itself at once with a forced hold, unless a
    /// cancel request is found first.
    pub fn start_now(
        &self,
        target: TicketRef,
        now: Clock,
        bound: Duration,
    ) -> Result<StartRequested, Refusal> {
        self.request(Entry::Start, &target, now, bound)?;
        Ok(StartRequested {})
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::engine::cancel::tests::{go, labelled, queue};
    use crate::engine::decide::How;
    use crate::engine::ticket::Step;
    use crate::engine::ticket::tests::{admitted, at, engine, step};
    use crate::spec::TicketId;
    use crate::store::policy::tests::{Scratch, ok};
    use crate::store::section::tests::WAIT;

    /// A start request, by the ticket's label or its id, reaches a waiter behind the head, which
    /// never attempts admission: its next step admits it with a forced hold, and the request goes
    /// with its ticket. A ticket that is not in the queue, one of its pid included, is refused
    /// with nothing published. Mutations: publish `{}` as the body, which the waiter ignores as
    /// malformed; match a label without comparing it, and the start by label is ambiguous.
    #[test]
    fn a_start_request_admits_a_waiter_behind_the_head() {
        let s = Scratch::new();
        let e = engine(&s, "");
        let _head = labelled(&e, "a", 0);
        let mut w = labelled(&e, "b", 1000);
        let id = queue(&e)[1].1;
        assert!(matches!(step(&mut w, 1000), Ok(Step::Waiting(_))));
        let gone = TicketId {
            seq: id.seq ^ 1,
            ..id
        };
        assert!(matches!(
            e.start_now(TicketRef::Id(gone), at(1000), WAIT),
            Err(Refusal::NoSuchTicket(TicketRef::Id(g))) if g == gone
        ));
        assert_eq!(ok(e.store().names(Entry::Start)).len(), 0);
        let b = crate::spec::Label::new(b"b".to_vec()).unwrap();
        go(e.start_now(TicketRef::Label(b), at(1000), WAIT));
        assert_eq!(ok(e.store().names(Entry::Start)), [id.format().as_str()]);
        go(e.start_now(TicketRef::Id(id), at(1000), WAIT));
        assert_eq!(admitted(step(&mut w, 1010)).how, How::Forced);
        assert_eq!(ok(e.store().names(Entry::Start)).len(), 0);
    }
}
