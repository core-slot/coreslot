//! `stop`: SIGTERM to the run of a live hold.

use crate::engine::Engine;
use crate::engine::classify::understood;
use crate::engine::errors::{Refusal, Verb};
use crate::engine::report::{owner_exited, stoppable};
use crate::memsample::{ListingFailed, Sampler};
use crate::spec::{HoldName, Pid, ProcRoot};
use crate::store::side::hold_id;

/// The signal went to `pid`, the run of the hold.
#[derive(Debug, PartialEq, Eq)]
pub struct Stopped {
    pub pid: Pid,
}

impl Engine {
    /// The signal goes only to the process the listing just confirmed. It stops a stale hold,
    /// whose run ended and whose pid another process took, from aiming the signal at that process;
    /// its anchor is the kernel's own process listing read here immediately before the signal,
    /// which a reused pid cannot move because a process that started later than the hold fails the
    /// start-time test. It does not stop a forged hold, whose writer writes the start time too.
    ///
    /// Outside the section, for the live hold with the id of `hold` (its display is not read):
    /// refused unless its body marks it a victim (a do-not-stop hold is none) whose command has
    /// not exited; then, on one fresh listing of `sampler`, refused unless its pid is at least 2
    /// and is the process that started no later than the hold's start plus 1 s; then it sends
    /// SIGTERM to that pid at once. A listing that fails refuses, and so does a signal that fails
    /// (`ESRCH`, `EPERM`). It writes nothing.
    pub fn stop(&self, hold: &HoldName, sampler: &mut Sampler) -> Result<Stopped, Refusal> {
        self.stop_listed(hold, |root| sampler.alive(root))
    }

    /// `stop`, with the one listing as `alive`.
    fn stop_listed(
        &self,
        hold: &HoldName,
        alive: impl FnOnce(ProcRoot) -> Result<bool, ListingFailed>,
    ) -> Result<Stopped, Refusal> {
        understood(self.store().read_format())?;
        let live = self.store().live_holds_unlocked()?;
        let none = || Refusal::NoSuchHold {
            verb: Verb::Stop,
            hold: hold.clone(),
        };
        let id = hold_id(hold).ok_or_else(none)?;
        let h = live.iter().find(|h| hold_id(&h.name) == Some(id));
        let h = h.ok_or_else(none)?;
        let name = || h.name.clone();
        let b = h.body.as_ref().filter(|b| stoppable(b, Some(false)));
        let b = b.ok_or_else(|| Refusal::NotStoppable(name()))?;
        let root = ProcRoot {
            pid: b.pid,
            start: b.start_ns,
        };
        let listed = alive(root).map_err(|ListingFailed| Refusal::ListingFailed(name()))?;
        if !stoppable(b, owner_exited(b.pid, Some(listed))) {
            return Err(Refusal::PidReused(name(), b.pid));
        }
        let sent = coreslot_sys::proc::terminate(b.pid.get());
        sent.map_err(|e| Refusal::SignalFailed(name(), e.raw_os_error().unwrap_or(0)))?;
        Ok(Stopped { pid: b.pid })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::ffi::OsStr;
    use std::time::{Duration, Instant};

    use coreslot_sys::spawn::{Child, Exit, Group, Search, SpawnSpec};

    use super::*;
    use crate::engine::ticket::tests::engine;
    use crate::engine::trim::tests::{held, with};
    use crate::spec::WallNs;
    use crate::store::layout::Entry;
    use crate::store::policy::tests::{Scratch, ok};
    use crate::store::section::tests::{WAIT, entered};
    use crate::wire::files::Format;

    const SIGTERM: i32 = 15;

    /// A `/bin/sleep 60` of this test's own, the only process it signals; dropped, it is killed
    /// and reaped within 10 s.
    struct Sleeper(Child);

    impl Sleeper {
        fn start() -> Sleeper {
            let child = Child::spawn(&SpawnSpec {
                program: OsStr::new("/bin/sleep"),
                args: &["60".into()],
                env: &[],
                pass: &[],
                group: Group::Own,
                close_others: true,
                search: Search::NoRelativeEntries,
            });
            Sleeper(child.unwrap())
        }

        /// How it ended, within 10 s; `None` while it still runs.
        fn ended(&self) -> Option<Exit> {
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                if let Some((exit, _)) = self.0.try_reap().unwrap() {
                    return Some(exit);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            None
        }
    }

    impl Drop for Sleeper {
        fn drop(&mut self) {
            let _ = self.0.signal(9);
            let _ = self.ended();
        }
    }

    /// Each refusal sends nothing, and the test's own sleep, the pid of every hold here but pid 1's,
    /// still runs: no live hold of the id, a hold that is no victim (do-not-stop among them) or
    /// whose command has exited, a pid that started after the hold, pid 1, a listing that fails.
    /// Then the one stoppable hold gets SIGTERM through the kernel, and the sleep is reaped as
    /// killed by it; after that, another format refuses. Mutations: skip the start-time test, and
    /// the reused pid's sleep is signalled; signal when the listing failed, and so is it.
    #[test]
    fn a_stop_signals_only_the_process_the_listing_confirms() {
        let s = Scratch::new();
        let e = engine(&s, "");
        let sleep = Sleeper::start();
        let pid = Pid::new(i64::from(sleep.0.pid())).unwrap();
        let now = coreslot_sys::host::wall_ns();
        let run = |offset: i64, f: fn(&mut crate::wire::bodies::Hold)| {
            with(0, |b| {
                (b.pid, b.start_ns, b.victim) = (pid, WallNs(now + offset), true);
                f(b);
            })
        };
        let (ok_, _a) = held(&e, &run(0, |_| {}));
        let (no_stop, _b) = held(&e, &run(1, |b| b.victim = false));
        let (exited, _c) = held(&e, &run(2, |b| b.child_exited = true));
        let (reused, _d) = held(&e, &run(-3_600_000_000_000, |_| {}));
        let (init, _f) = held(&e, &run(3, |b| b.pid = Pid::new(1).unwrap()));
        ok(entered(e.store().enter(WAIT)).mark(Entry::NoStop, &hold_id(&no_stop).unwrap()));
        // The seq counter is the test process's, so a fixed seq could be the one `ok_` drew.
        let gone = HoldName {
            seq: crate::wire::names::next_seq(ok_.seq),
            ..ok_.clone()
        };
        let stop = |h: &HoldName| {
            let r = e.stop(h, &mut Sampler::new());
            r.map_err(|r| (r.exit(), r.text()))
        };
        let said = |r: Refusal| Err((r.exit(), r.text()));
        let (one, verb, hold) = (Pid::new(1).unwrap(), Verb::Stop, gone.clone());
        let rows = [
            (&gone, said(Refusal::NoSuchHold { verb, hold })),
            (&no_stop, said(Refusal::NotStoppable(no_stop.clone()))),
            (&exited, said(Refusal::NotStoppable(exited.clone()))),
            (&reused, said(Refusal::PidReused(reused.clone(), pid))),
            (&init, said(Refusal::PidReused(init.clone(), one))),
        ];
        for (n, (h, want)) in rows.into_iter().enumerate() {
            assert_eq!(stop(h), want, "row {n}");
        }
        let unlisted = e.stop_listed(&ok_, |_| Err(ListingFailed));
        let unlisted = unlisted.map_err(|r| (r.exit(), r.text()));
        assert_eq!(unlisted, said(Refusal::ListingFailed(ok_.clone())));
        assert!(
            sleep.0.try_reap().unwrap().is_none(),
            "a refused stop ended the sleep"
        );
        assert_eq!(stop(&ok_), Ok(Stopped { pid }));
        assert_eq!(sleep.ended(), Some(Exit::Signal(SIGTERM)));
        std::fs::write(s.state().join("FORMAT"), Format { n: 9 }.encode()).unwrap();
        assert_eq!(stop(&ok_), said(Refusal::OtherFormat(9)));
    }
}
