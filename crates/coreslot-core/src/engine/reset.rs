//! `doctor --reset` (PROTOCOL.md section 4.4): the state directory recreated as this format.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;

use crate::engine::Engine;
use crate::engine::decide::Clock;
use crate::engine::errors::{LiveJob, Refusal};
use crate::spec::{HostNs, MonoNs, Untrusted, WallNs};
use crate::store::reset::{ResetOutcome, ResetRefused};
use crate::wire::names::TicketName;

impl Engine {
    /// Recreates the state directory as this format, whatever format it named, when nothing in
    /// it is live (`Store::reset`). Live tickets and holds refuse, named by their pids and
    /// labels; so does another client inside the section, and a state error is a problem doctor
    /// found. A refusal removes nothing.
    pub fn reset(&self) -> Result<ResetOutcome, Refusal> {
        match self.store().reset() {
            Ok(done) => Ok(done),
            Err(ResetRefused::Live(names)) => Err(self.live(&names)),
            Err(ResetRefused::SectionHeld) => Err(Refusal::SectionHeld),
            Err(ResetRefused::State(e)) => Err(Refusal::DoctorState(e)),
        }
    }

    /// The refusal of the live tickets and holds `names`: each by its pid and its body's label,
    /// else its name's display, read now outside the section, for a person only.
    fn live(&self, names: &[OsString]) -> Refusal {
        let holds = self.store().live_holds_unlocked().unwrap_or_default();
        let zero = Clock {
            wall: WallNs(0),
            mono: MonoNs(0),
            host: HostNs(0),
        };
        let queue = self.snapshot(None, || zero).map(|s| s.tickets);
        let queue = queue.unwrap_or_default();
        let (mut h, mut t) = (Vec::new(), Vec::new());
        for n in names.iter().map(|n| n.as_bytes()) {
            let Some(name) = TicketName::parse(n) else {
                continue;
            };
            let job = |label: Option<&[u8]>| LiveJob {
                pid: name.id.pid,
                label: Untrusted::new(
                    label
                        .filter(|l| !l.is_empty())
                        .unwrap_or(&name.display)
                        .to_vec(),
                ),
            };
            let hold = holds
                .iter()
                .find(|x| x.name.format().as_deref().map(str::as_bytes) == Some(n));
            match hold {
                Some(x) => h.push(job(x.body.as_ref().map(|b| b.label.as_bytes()))),
                None => t.push(job(queue
                    .iter()
                    .find(|x| x.name == name)
                    .map(|x| x.label.as_bytes()))),
            }
        }
        Refusal::Live {
            holds: h,
            tickets: t,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::engine::cancel::tests::labelled;
    use crate::engine::errors::ExitClass;
    use crate::engine::ticket::tests::engine;
    use crate::engine::trim::tests::{held, with};
    use crate::spec::Label;
    use crate::store::policy::tests::{Scratch, ok};
    use crate::store::section::tests::{WAIT, alone, entered};

    /// A reset with a live hold and a live ticket refuses, naming each by its pid and its body's
    /// label, escaped, and removes nothing; another client inside the section refuses; a state
    /// error is a problem doctor found; with nothing live it empties the directory, which a
    /// ticket can use again. Mutations: name a job by its name's display, and the hold reads
    /// `hold_three`; refuse a state error as a verb does, and its class is a refusal.
    #[test]
    fn a_reset_refuses_what_is_live_and_empties_the_rest() {
        if !alone("engine::reset::tests::a_reset_refuses_what_is_live_and_empties_the_rest") {
            return;
        }
        let s = Scratch::new();
        let e = engine(&s, "");
        let label = Label::new(b"hold:three".to_vec()).unwrap();
        let (_, lock) = held(&e, &with(0, |b| b.label = label));
        let ticket = labelled(&e, "ci:o-r\x1b[2J", 0);
        let pid = std::process::id();
        let want = format!(
            "1 live hold (pid 4711, hold:three); 1 live ticket (pid {pid}, ci:o-r\\x1b[2J)"
        );
        assert_eq!(e.reset().map(|_| ()).map_err(|r| r.text()), Err(want));
        assert_eq!(ok(e.store().live_holds_unlocked()).len(), 1);
        drop((lock, ticket));
        let sec = entered(e.store().enter(WAIT));
        assert!(matches!(e.reset(), Err(Refusal::SectionHeld)));
        drop(sec);
        let queue = s.state().join("queue");
        let mode = |m| std::fs::set_permissions(&queue, PermissionsExt::from_mode(m)).unwrap();
        mode(0o000);
        let unreadable = e.reset().map(drop).map_err(|r| r.exit());
        mode(0o700);
        if coreslot_sys::fs::real_uid() != 0 {
            assert_eq!(unreadable, Err(ExitClass::Problem));
        }
        let done = e.reset().map_err(|r| r.text()).unwrap();
        assert!(
            done.removed >= 2 && done.left.is_empty(),
            "{}",
            done.removed
        );
        assert_eq!(ok(e.store().live_holds_unlocked()).len(), 0);
        drop(labelled(&e, "again", 0));
    }
}
