//! A cancel request (PROTOCOL.md section 13.1), and what every verb that names a waiting ticket
//! shares: the section it enters and the ticket it matches there.

use std::time::Duration;

use crate::engine::Engine;
use crate::engine::decide::Clock;
use crate::engine::errors::{Refusal, Verb};
use crate::engine::report::TicketView;
use crate::errors::Op;
use crate::spec::{Label, TicketId, WallNs};
use crate::store::layout::Entry;
use crate::store::section::Section;
use crate::wire::files::Cancel;

/// How a verb names a ticket: by its id, or by the label of the one waiting ticket that has it.
#[derive(Clone)]
pub enum TicketRef {
    Id(TicketId),
    Label(Label),
}

/// A cancel request published, or found already published, for the ticket `id`.
pub struct Cancelled {
    pub id: TicketId,
}

impl Engine {
    /// Publishes a cancel request for the ticket `target` in the section, entered within
    /// `bound`, stamped with `now`'s wall clock. A request already there is no error, and
    /// publishing it bumps no `gen`; the ticket's own run finds it and leaves the queue. A ticket
    /// that is not in the queue is refused, and nothing is published.
    pub fn cancel(
        &self,
        target: TicketRef,
        now: Clock,
        bound: Duration,
    ) -> Result<Cancelled, Refusal> {
        let id = self.request(Entry::Cancel, &target, now, bound)?;
        Ok(Cancelled { id })
    }

    /// Publishes the request `e` (a cancel or a start request) for the ticket `target`, as
    /// `cancel` says, and returns the ticket's id. A refusal names the verb of `e`.
    ///
    /// A label is looked for first outside the section, as the reference client did, reading
    /// `holds/` as its snapshot did: one that names no waiting ticket, or several, is refused
    /// without entering, so that a state directory with nothing to cancel gains no file.
    pub(crate) fn request(
        &self,
        e: Entry,
        target: &TicketRef,
        now: Clock,
        bound: Duration,
    ) -> Result<TicketId, Refusal> {
        let verb = match e {
            Entry::Cancel => Verb::Cancel,
            _ => Verb::Start,
        };
        if let TicketRef::Label(_) = target {
            let seen = self.snapshot(None, || now).map_err(Refusal::Strict)?;
            self.store().names(Entry::Holds).map_err(Refusal::Strict)?;
            matched(&seen.tickets, target, verb)?;
        }
        let (_sec, queue) = self.enter_verb(now, bound)?;
        let id = matched(&queue, target, verb)?;
        let body = Cancel {
            requested_ns: WallNs(now.wall.0.max(0)),
            requester_pid: i64::from(std::process::id()),
        };
        let body = body.encode().map_err(|m| {
            let path = self.store().path().join(e.row().name);
            Refusal::Strict(Op::Write.at(&path, m.0))
        })?;
        let published = self.store().publish_request(e, &id, &body);
        published.map_err(Refusal::Strict)?;
        Ok(id)
    }

    /// Enters the section within `bound` for a verb, reconciles when that is due, and reads the
    /// queue there as a waiter reads it at `now`, with each ticket's effective order key. A
    /// section held for the whole bound, and another format, refuse having written nothing.
    pub(crate) fn enter_verb(
        &self,
        now: Clock,
        bound: Duration,
    ) -> Result<(Section<'_>, Vec<TicketView>), Refusal> {
        let sec = self.store().enter(bound)?;
        sec.reconcile().map_err(Refusal::Strict)?;
        let snap = self.snapshot(None, || now).map_err(Refusal::Strict)?;
        Ok((sec, snap.tickets))
    }
}

/// The id of the ticket of `queue` that `target` names for `verb`: an id names the ticket with
/// that very id, never one that shares its pid alone; a label names the one waiting ticket that
/// carries it, and several are refused with the label and their ids.
pub(crate) fn matched(
    queue: &[TicketView],
    target: &TicketRef,
    verb: Verb,
) -> Result<TicketId, Refusal> {
    let mut ids: Vec<TicketId> = match target {
        TicketRef::Id(id) => queue
            .iter()
            .map(|t| t.name.id)
            .filter(|t| t == id)
            .collect(),
        TicketRef::Label(l) => queue
            .iter()
            .filter(|t| t.position > 0 && t.label.as_bytes() == l.as_bytes())
            .map(|t| t.name.id)
            .collect(),
    };
    ids.sort_by_key(TicketId::format);
    match (ids.first(), target.clone()) {
        (None, target) => Err(Refusal::NoSuchTicket { verb, target }),
        // An id names one ticket, however many names list it.
        (Some(id), TicketRef::Id(_)) => Ok(*id),
        (Some(id), _) if ids.len() == 1 => Ok(*id),
        (_, TicketRef::Label(label)) => Err(Refusal::Ambiguous { verb, label, ids }),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
pub(crate) mod tests {
    use super::*;
    use crate::engine::marks::{MarkKind, Target};
    use crate::engine::order::Place;
    use crate::engine::ticket::Ticket;
    use crate::engine::ticket::tests::{at, engine, step};
    use crate::spec::{Mib, Request};
    use crate::store::policy::tests::{Scratch, ok};
    use crate::store::section::tests::{WAIT, alone, entered};
    use crate::wire::files::Format;

    /// A ticket of 1 MiB labelled `label`, arriving `ms` into the test.
    pub(crate) fn labelled<'e>(e: &'e Engine, label: &str, ms: u64) -> Ticket<'e> {
        let label = Label::new(label.as_bytes().to_vec()).unwrap();
        let req = Request {
            need: Mib(1),
            label,
            restart: false,
            real_memory: false,
            typical_s: 0,
            arrival: None,
            pool_from: None,
        };
        go(e.enqueue(&req, &mut || at(ms), WAIT))
    }

    /// The queue as the election reads it: each ticket's label and id, in effective order.
    pub(crate) fn queue(e: &Engine) -> Vec<(String, TicketId)> {
        let label = |t: &TicketView| String::from_utf8(t.label.as_bytes().to_vec()).unwrap();
        let snap = ok(e.snapshot(None, || at(0)));
        snap.tickets.iter().map(|t| (label(t), t.name.id)).collect()
    }

    pub(crate) fn go<T>(r: Result<T, Refusal>) -> T {
        r.unwrap_or_else(|r| panic!("{}", r.text()))
    }

    /// A cancel names a ticket by its id, never by another of its pid, or by the label of the one
    /// waiting ticket that has it: a label of several is refused with their ids, a dead ticket's
    /// label names nothing, and a refusal publishes nothing. The request's body is one the
    /// ticket's run acts on; it bumps no `gen`, and a second finds it there. Mutation: match an id
    /// by its pid alone, and the row of another seq publishes.
    #[test]
    fn a_cancel_names_one_ticket_by_its_id_or_its_label() {
        if !alone("engine::cancel::tests::a_cancel_names_one_ticket_by_its_id_or_its_label") {
            return;
        }
        let s = Scratch::new();
        let e = engine(&s, "");
        let mut a = labelled(&e, "a", 0);
        let _b = [labelled(&e, "b", 1), labelled(&e, "b", 2)];
        let dead = labelled(&e, "c", 3);
        let sec = entered(e.store().enter(WAIT));
        drop(dead); // its lock goes, and its ticket stays behind for reconciliation
        drop(sec);
        let q = queue(&e);
        let id = |n: usize| q[n].1;
        let (generation, other) = (
            ok(e.store().r#gen()),
            TicketId {
                seq: id(0).seq ^ 1,
                ..id(0)
            },
        );
        let label = |l: &str| TicketRef::Label(Label::new(l.as_bytes().to_vec()).unwrap());
        let (verb, b, ids) = (Verb::Cancel, Label::new(b"b".to_vec()), vec![id(1), id(2)]);
        let label_b = b.unwrap();
        let ambiguous = Refusal::Ambiguous {
            verb,
            label: label_b,
            ids,
        };
        let none = |target: TicketRef| Refusal::NoSuchTicket { verb, target }.text();
        let rows = [
            (TicketRef::Id(id(0)), Ok(id(0))),
            (TicketRef::Id(id(0)), Ok(id(0))),
            (TicketRef::Id(other), Err(none(TicketRef::Id(other)))),
            (label("b"), Err(ambiguous.text())),
            (label("c"), Err(none(label("c")))),
            (label("a"), Ok(id(0))),
        ];
        for (n, (target, want)) in rows.into_iter().enumerate() {
            let got = e.cancel(target, at(9), WAIT).map(|c| c.id);
            assert_eq!(got.map_err(|r| r.text()), want, "row {n}");
        }
        assert_eq!(
            ok(e.store().names(Entry::Cancel)),
            [id(0).format().as_str()]
        );
        let body = std::fs::read(s.state().join("cancel").join(id(0).format())).unwrap();
        let body = Cancel::decode(&body).unwrap();
        let pid = i64::from(std::process::id());
        assert_eq!((body.requested_ns, body.requester_pid), (at(9).wall, pid));
        assert_eq!(ok(e.store().r#gen()), generation, "a request bumped gen");
        assert!(matches!(step(&mut a, 10), Err(t) if t == Refusal::Cancelled.text()));
    }

    /// A cancel by label looks for the label read only before it enters the section: on an
    /// existing empty state directory it finds none and creates nothing, as the reference client
    /// did. Mutation: enter the section before looking, and `FORMAT`, `admit.lock` and `gen`
    /// appear.
    #[test]
    fn a_cancel_by_label_that_finds_none_creates_nothing() {
        use std::os::unix::fs::DirBuilderExt;
        let s = Scratch::new();
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(s.state())
            .unwrap();
        let store = ok(crate::store::Store::open_read_only(&s.state())).unwrap();
        let paths = crate::engine::tests::paths_in(&s);
        let e = Engine { store, paths };
        let x = TicketRef::Label(Label::new(b"x".to_vec()).unwrap());
        let r = e.cancel(x, at(0), WAIT).err().map(|r| r.text());
        assert_eq!(r.as_deref(), Some("no waiting ticket has the label x"));
        let made: Vec<_> = std::fs::read_dir(s.state()).unwrap().collect();
        assert!(made.is_empty(), "{made:?}");
    }

    /// A cancel by label reads `holds/`, as the reference client's snapshot did: an unreadable
    /// one refuses with the system's error on it, though reconciliation is not due. Skipped as
    /// root, who reads a mode-000 directory. Mutation: look without reading `holds/`.
    #[test]
    fn a_cancel_by_label_reads_the_holds() {
        use std::os::unix::fs::PermissionsExt;
        if coreslot_sys::fs::real_uid() == 0 {
            return;
        }
        let s = Scratch::new();
        let e = engine(&s, "");
        drop(ok(e.store().dir(Entry::Holds)));
        let x = || TicketRef::Label(Label::new(b"x".to_vec()).unwrap());
        assert!(e.cancel(x(), at(0), WAIT).is_err(), "reconciled");
        let holds = s.state().join("holds");
        let mode = |m| std::fs::set_permissions(&holds, PermissionsExt::from_mode(m)).unwrap();
        mode(0);
        let r = e.cancel(x(), at(1), WAIT).err().map(|r| r.text());
        mode(0o700);
        let want = format!("open {}: permission denied", holds.display());
        assert_eq!(r, Some(want));
    }

    /// Every verb refuses a section held for its whole bound, and a state directory of another
    /// format, having written nothing. Mutation: read a held section as a state error.
    #[test]
    fn every_verb_refuses_a_held_section_and_another_format() {
        if !alone("engine::cancel::tests::every_verb_refuses_a_held_section_and_another_format") {
            return;
        }
        let s = Scratch::new();
        let e = engine(&s, "");
        let _t = labelled(&e, "a", 0);
        let id = queue(&e)[0].1;
        let zero = std::time::Duration::ZERO;
        let verbs: [&dyn Fn() -> Result<(), Refusal>; 4] = [
            &|| e.cancel(TicketRef::Id(id), at(0), zero).map(drop),
            &|| {
                e.move_ticket(TicketRef::Id(id), Place::First, at(0), zero)
                    .map(drop)
            },
            &|| e.start_now(&id, at(0), zero).map(drop),
            &|| {
                e.mark(Target(id), MarkKind::Quiet, true, at(0), zero)
                    .map(drop)
            },
        ];
        let sec = entered(e.store().enter(WAIT));
        for verb in verbs {
            assert!(matches!(verb(), Err(Refusal::SectionHeld)));
        }
        drop(sec);
        std::fs::write(s.state().join("FORMAT"), Format { n: 9 }.encode()).unwrap();
        for verb in verbs {
            assert!(matches!(verb(), Err(Refusal::OtherFormat(9))));
        }
        for d in [Entry::Cancel, Entry::Start, Entry::Order, Entry::Quiet] {
            assert_eq!(ok(e.store().names(d)), [] as [std::ffi::OsString; 0]);
        }
    }
}
