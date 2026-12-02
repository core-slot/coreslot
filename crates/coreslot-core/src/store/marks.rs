//! A job's marks (PROTOCOL.md section 7.18): the empty files of `quiet/` and `nostop/`, named by
//! the id of the ticket or the hold they mark, published without replacement and removed inside
//! the section, neither with a `gen` bump; read without the section.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;

use crate::errors::StateError;
use crate::spec::{HoldName, TicketId};
use crate::store::Store;
use crate::store::layout::{Entry, LAYOUT, PerJob};
use crate::store::policy::unusable;
use crate::store::section::Section;
use crate::store::side::{hold_id, sound};

/// The directories of marks: those named by the id of a ticket or a hold.
fn mark_dirs() -> impl Iterator<Item = Entry> {
    let rows = LAYOUT
        .iter()
        .filter(|r| r.per_job == Some(PerJob::OfEither));
    rows.map(|r| r.entry)
}

fn a_mark_dir(store: &Store, e: Entry) -> Result<(), StateError> {
    match mark_dirs().any(|m| m == e) {
        true => Ok(()),
        false => Err(unusable(
            &store.path.join(e.row().name),
            "not a directory of marks",
        )),
    }
}

impl Store {
    /// The ids `e` marks, in name order; a stray and a name outside the grammar are not listed.
    pub fn marks(&self, e: Entry) -> Result<Vec<TicketId>, StateError> {
        a_mark_dir(self, e)?;
        let names = self.sound_entries(e)?;
        Ok(names
            .iter()
            .filter_map(|n| TicketId::parse(n.as_bytes()))
            .collect())
    }
}

impl Section<'_> {
    /// Publishes the mark `e` of the ticket or hold `id`: `true` when it was there already.
    pub fn mark(&self, e: Entry, id: &TicketId) -> Result<bool, StateError> {
        a_mark_dir(self.store, e)?;
        Ok(!self.store.publish_request(e, id, b"")?)
    }

    /// Removes the mark `e` of `id`: `true` when one was removed. A missing mark is no error, and a
    /// stray under that name is left alone.
    pub fn unmark(&self, e: Entry, id: &TicketId) -> Result<bool, StateError> {
        a_mark_dir(self.store, e)?;
        let name = OsString::from(id.format());
        let present = self
            .store
            .existing_dir(e)?
            .is_some_and(|d| sound(&d, &name));
        self.remove(e, &name)?;
        Ok(present)
    }

    /// Moves every mark of the ticket `from` to its hold `to`, at admission, in the section that
    /// publishes the hold. A mark already on the hold stays as it was.
    pub fn move_marks(&self, from: &TicketId, to: &HoldName) -> Result<(), StateError> {
        let holds = self.store.path.join(Entry::Holds.row().name);
        let to = hold_id(to).ok_or_else(|| unusable(&holds, "a hold with a negative start"))?;
        for e in mark_dirs() {
            if self.unmark(e, from)? {
                self.mark(e, &to)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::store::policy::tests::{Scratch, ok, open, state_error};
    use crate::store::section::tests::entered;
    use crate::store::side::tests::{hold_name, id};
    use std::time::Duration;

    /// A mark is published once and a second finds it there; a symlink under a mark's name is a
    /// stray, never listed; an unmark removes the mark and a second finds none; the two kinds are
    /// apart. Mutation: list the entries of `quiet/` without the policy's check.
    #[test]
    fn a_mark_is_published_once_listed_and_removed() {
        let s = Scratch::new();
        let store = open(&s);
        let sec = entered(store.enter(Duration::ZERO));
        for e in [Entry::Quiet, Entry::NoStop] {
            assert!(!ok(sec.mark(e, &id(1))));
            assert!(ok(sec.mark(e, &id(1))));
        }
        let quiet = s.state().join("quiet");
        std::os::unix::fs::symlink(quiet.join(id(1).format()), quiet.join(id(9).format())).unwrap();
        assert_eq!(ok(store.marks(Entry::Quiet)), [id(1)]);
        assert!(ok(sec.unmark(Entry::Quiet, &id(1))));
        assert!(!ok(sec.unmark(Entry::Quiet, &id(1))));
        assert!(!ok(sec.unmark(Entry::Quiet, &id(9))));
        assert!(
            quiet.join(id(9).format()).is_symlink(),
            "a stray was removed"
        );
        assert_eq!(ok(store.marks(Entry::NoStop)), [id(1)]);
        state_error(sec.mark(Entry::Cancel, &id(1)));
        state_error(store.marks(Entry::Start));
    }

    /// Admission moves a ticket's marks to its hold: each kind the ticket has, and only those.
    /// Mutation: mark the hold whether or not the ticket was marked.
    #[test]
    fn marks_move_from_the_ticket_to_its_hold() {
        let s = Scratch::new();
        let store = open(&s);
        let sec = entered(store.enter(Duration::ZERO));
        let h = hold_name(0);
        let hid = hold_id(&h).unwrap();
        assert!(!ok(sec.mark(Entry::Quiet, &id(1))));
        assert!(!ok(sec.mark(Entry::NoStop, &id(2))));
        ok(sec.move_marks(&id(1), &h));
        assert_eq!(ok(store.marks(Entry::Quiet)), [hid]);
        assert_eq!(ok(store.marks(Entry::NoStop)), [id(2)]);
    }
}
