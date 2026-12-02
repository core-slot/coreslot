//! Reconciliation (PROTOCOL.md section 10.4): the removal of dead files, at most once per 30 s for
//! the whole machine.

use std::ffi::OsStr;
use std::io::ErrorKind::NotFound;
use std::os::unix::ffi::OsStrExt;

use coreslot_sys::fs::Dir;

use crate::errors::{Op, StateError};
use crate::store::r#gen::{GEN_MAX, Gen};
use crate::store::layout::{LAYOUT, read_names};
use crate::store::policy::{ENTRY_CLOSED, Stray, check, is_tmp_name, name_matches};
use crate::store::section::Section;
use crate::store::side::{LiveIds, Step, removed_at};
use crate::wire::names::TicketName;

/// How long a reconciliation stands for every client, and how old a temporary must be before
/// reconciliation removes it, in nanoseconds.
pub const RECONCILE_EVERY_NS: i64 = 30_000_000_000;
pub const TMP_MAX_AGE_NS: i64 = 30_000_000_000;

/// What a call of [`Section::reconcile`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reconciled {
    /// The last reconciliation was more than 30 s away, so this one ran.
    pub ran: bool,
    /// The entries it removed.
    pub removed: usize,
}

impl Section<'_> {
    /// Reconciles when `reconciled_ns` in `gen` is more than 30 s older than the wall clock, or
    /// more than 30 s in its future; otherwise does nothing. `gen` is the machine's one record of
    /// the last reconciliation, so it runs at most once per 30 s whichever client enters. The
    /// caller is inside the section for anything but admission and reconciles before its own
    /// change.
    ///
    /// It unlinks every dead ticket and hold while holding its probe lock; removes the side files
    /// reconciliation removes whose job step 1 did not leave live; removes temporaries older than
    /// 30 s; and writes `gen` stamped now, one higher when it removed anything. A stray of a
    /// directory of jobs is never removed and protects nothing; a stray temporary in the state
    /// directory itself is a state error.
    pub fn reconcile(&self) -> Result<Reconciled, StateError> {
        let store = self.store;
        let now = store.now_ns();
        let g = store.r#gen()?;
        let age = i128::from(now.0) - i128::from(g.reconciled_ns.0);
        if age.abs() <= i128::from(RECONCILE_EVERY_NS) {
            return Ok(Reconciled {
                ran: false,
                removed: 0,
            });
        }
        let mut removed = 0;

        // 1. Dead tickets and holds.
        let mut live = LiveIds::default();
        for row in LAYOUT.iter().filter(|r| r.lock_carrying) {
            let e = row.entry;
            let Some(d) = store.existing_dir(e)? else {
                continue;
            };
            let mut names = read_names(&d, &store.path.join(row.name))?;
            names.sort();
            for name in names.iter().filter(|n| name_matches(e, n.as_bytes())) {
                match store.remove_if_dead_in(&d, e, name, 1) {
                    Ok(true) => removed += 1,
                    Ok(false) => {
                        let ids = match row.per_job {
                            Some(crate::store::layout::PerJob::OfHold) => &mut live.holds,
                            _ => &mut live.tickets,
                        };
                        let id = TicketName::parse(name.as_bytes()).map(|t| t.id.format());
                        ids.extend(id.map(String::into_bytes));
                    }
                    Err(Stray::State(err)) => return Err(err),
                    Err(_) => {} // gone since the listing, or a stray
                }
            }
        }

        // 2. The side files whose job is gone.
        let walked = LAYOUT.iter().filter(|r| {
            r.dir && !r.lock_carrying && removed_at(r.entry).contains(&Step::Reconciliation)
        });
        for row in walked {
            for name in store.sound_entries(row.entry)? {
                if !live.keep(row.entry, name.as_bytes()) {
                    self.remove(row.entry, &name)?;
                    removed += 1;
                }
            }
        }

        // 3. Temporaries older than 30 s, in the state directory and every directory of jobs.
        removed += old_temporaries(&store.root, &store.path, now.0, true)?;
        for row in LAYOUT.iter().filter(|r| r.dir && r.per_job.is_some()) {
            if let Some(d) = store.existing_dir(row.entry)? {
                removed += old_temporaries(&d, &store.path.join(row.name), now.0, false)?;
            }
        }

        // 4. gen.
        let n = match (removed, g.n) {
            (0, n) => n,
            (_, n) if n >= GEN_MAX => 0,
            (_, n) => n + 1,
        };
        store.write_gen(Gen {
            n,
            reconciled_ns: now,
        })?;
        Ok(Reconciled { ran: true, removed })
    }
}

/// Removes the temporaries of `d`, at `path`, older than 30 s at `now`. One that fails the policy
/// is skipped, or in the state directory itself (`top`) a state error.
fn old_temporaries(
    d: &Dir,
    path: &std::path::Path,
    now: i64,
    top: bool,
) -> Result<usize, StateError> {
    let mut removed = 0;
    for name in read_names(d, path)? {
        if !is_tmp_name(name.as_bytes()) {
            continue;
        }
        let p = path.join(&name);
        let st = match d.stat_at(&name) {
            Err(err) if err.kind() == NotFound => continue,
            Err(err) => return Err(Op::Lstat.at(&p, err)),
            Ok(st) => st,
        };
        match check(&p, &st, false, ENTRY_CLOSED) {
            Err(err) if top => return Err(err),
            Err(_) => continue,
            Ok(()) => {}
        }
        if i128::from(now) - i128::from(st.mtime_ns) <= i128::from(TMP_MAX_AGE_NS) {
            continue;
        }
        match d.unlink(OsStr::new(&name)) {
            Err(err) if err.kind() != NotFound => return Err(Op::Remove.at(&p, err)),
            _ => removed += 1,
        }
    }
    Ok(removed)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::spec::WallNs;
    use crate::store::Store;
    use crate::store::layout::Entry;
    use crate::store::policy::tests::{Scratch, ok, open, state_error};
    use crate::store::publish::tests::{names, ticket};
    use crate::store::section::tests::{entered, hold};
    use crate::store::side::hold_id;
    use crate::store::side::tests::{hold_name, id, left};
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::time::{Duration, SystemTime};

    const S: i64 = 1_000_000_000;

    fn stamp(store: &Store, n: u64, reconciled_ns: i64) {
        ok(store.write_gen(Gen {
            n,
            reconciled_ns: WallNs(reconciled_ns),
        }));
    }

    /// A temporary at `p`, last modified `age` ago.
    fn temporary(p: &Path, age: Duration) {
        std::fs::write(p, b"").unwrap();
        let f = std::fs::File::options().write(true).open(p).unwrap();
        f.set_modified(SystemTime::now() - age).unwrap();
    }

    /// A dead ticket or hold: a file under the name that no description ever locked.
    fn dead(store: &Store, e: Entry, name: &str) {
        let d = store.path().join(e.row().name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(name), b"{}").unwrap();
    }

    /// Reconciliation unlinks the dead ticket and hold and keeps the live ones; removes the
    /// requests and overrides whose ticket is gone, a hold's id protecting none, and the marks
    /// whose ticket and hold are both gone; keeps the trim request of a hold gone, a stray and a
    /// young temporary; removes the old temporaries; and writes `gen` one higher, stamped now.
    /// Mutations: skip the `start/` row in the walk; protect a mark by its ticket only.
    #[test]
    fn reconciliation_removes_the_dead_and_what_they_leave() {
        let s = Scratch::new();
        let store = open(&s);
        let sec = entered(store.enter(Duration::ZERO));
        let (tn, _t) = ok(store.publish_ticket(&ticket(1), 7));
        let (hn, _h) = ok(sec.publish_hold(&hold(0, 64)));
        let gone_hold = hold_name(5);
        dead(&store, Entry::Queue, &id(9).format());
        dead(&store, Entry::Holds, &gone_hold.format().unwrap());
        ok(sec.write_trim(&gone_hold, None));
        let (t, h, orphan) = (tn.id, hold_id(&hn).unwrap(), id(3));
        for i in [&t, &h, &orphan] {
            assert!(ok(store.publish_request(Entry::Cancel, i, b"{}")));
            assert!(ok(store.publish_request(Entry::Start, i, b"{}")));
            ok(sec.write_order(i, 5));
            assert!(!ok(sec.mark(Entry::Quiet, i)));
            assert!(!ok(sec.mark(Entry::NoStop, i)));
        }
        let stray = s.state().join("cancel").join(id(4).format());
        std::fs::write(&stray, b"{}").unwrap();
        std::fs::set_permissions(&stray, std::fs::Permissions::from_mode(0o666)).unwrap();
        let minute = Duration::from_secs(60);
        temporary(&s.state().join("quiet/.tmp-0000004711-000007"), minute);
        temporary(&s.state().join(".tmp-0000004711-000008"), minute);
        temporary(
            &s.state().join("cancel/.tmp-0000004711-000009"),
            Duration::ZERO,
        );
        let before = store.now_ns().0;
        stamp(&store, 5, before - 31 * S);

        let done = ok(sec.reconcile());
        assert_eq!(
            done,
            Reconciled {
                ran: true,
                removed: 12
            }
        );
        assert_eq!(names(&s.state().join("queue")), [tn.format()]);
        assert_eq!(names(&s.state().join("holds")), [hn.format().unwrap()]);
        let (t, h) = (t.format(), h.format());
        let mut want = vec![
            format!("cancel/{t}"),
            format!("cancel/{}", id(4).format()),
            "cancel/.tmp-0000004711-000009".into(),
            format!("start/{t}"),
            format!("order/{t}"),
            format!("quiet/{t}"),
            format!("quiet/{h}"),
            format!("nostop/{t}"),
            format!("nostop/{h}"),
            format!("trim.json/{}", hold_id(&gone_hold).unwrap().format()),
        ];
        want.sort();
        let mut got = left(&s, &store, &[&gone_hold]);
        got.sort();
        assert_eq!(got, want);
        assert!(!s.state().join(".tmp-0000004711-000008").exists());
        let g = ok(store.r#gen());
        assert_eq!(g.n, 6);
        assert!((before..=store.now_ns().0).contains(&g.reconciled_ns.0));
        assert_eq!(
            ok(sec.reconcile()),
            Reconciled {
                ran: false,
                removed: 0
            }
        );
    }

    /// `gen` is the machine's clock of reconciliation: one stamped within 30 s either side of
    /// now stops it, one further away in the past or the future lets it run, and a run that
    /// removed nothing stamps `gen` without raising it. Mutation: drop the absolute value of the
    /// age, so that a stamp far in the future stops it.
    #[test]
    fn reconciliation_runs_at_most_once_per_30_s() {
        let s = Scratch::new();
        let store = open(&s);
        let sec = entered(store.enter(Duration::ZERO));
        assert!(ok(store.publish_request(Entry::Cancel, &id(1), b"{}")));
        let now = store.now_ns().0;
        for (stamped, ran) in [
            (now - 10 * S, false),
            (now + 10 * S, false),
            (now + 40 * S, true),
        ] {
            stamp(&store, 2, stamped);
            let removed = usize::from(ran);
            assert_eq!(
                ok(sec.reconcile()),
                Reconciled { ran, removed },
                "{stamped}"
            );
        }
        assert_eq!(ok(store.r#gen()).n, 3);
        stamp(&store, 3, now - 40 * S);
        assert!(ok(sec.reconcile()).ran);
        assert_eq!(
            ok(store.r#gen()).n,
            3,
            "a run that removed nothing raised gen"
        );
    }

    /// Reconciliation opens `queue/` once for its walk, not once more per ticket. Mutation: probe
    /// each ticket through `remove_if_dead`, which reopens `queue/`.
    #[test]
    fn reconciliation_opens_the_queue_once() {
        let s = Scratch::new();
        let store = open(&s);
        let sec = entered(store.enter(Duration::ZERO));
        let run = |ids: std::ops::Range<u32>| {
            ids.for_each(|i| dead(&store, Entry::Queue, &id(i).format()));
            stamp(&store, 1, store.now_ns().0 - 31 * S);
            crate::store::DIRS.with(|n| n.set(0));
            assert!(ok(sec.reconcile()).ran);
            crate::store::DIRS.with(|n| n.get())
        };
        assert_eq!(run(1..2), run(2..5));
    }

    /// A stray temporary in a directory of jobs is skipped and kept; one in the state directory
    /// itself is a state error. Mutation: skip it in the state directory too.
    #[test]
    fn a_stray_temporary_in_the_state_directory_is_a_state_error() {
        let s = Scratch::new();
        let store = open(&s);
        let sec = entered(store.enter(Duration::ZERO));
        assert!(!ok(sec.mark(Entry::Quiet, &id(1))));
        for p in ["quiet/.tmp-0000004711-000001", ".tmp-0000004711-000002"] {
            let p = s.state().join(p);
            temporary(&p, Duration::from_secs(60));
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o666)).unwrap();
        }
        state_error(sec.reconcile());
        std::fs::remove_file(s.state().join(".tmp-0000004711-000002")).unwrap();
        assert!(ok(sec.reconcile()).ran);
        assert!(s.state().join("quiet/.tmp-0000004711-000001").exists());
    }

    const HELPER: &str = "CORESLOT_STORE_RECONCILE_HELPER";

    /// The body of the pause-point test's helper process; without `HELPER` it does nothing.
    #[test]
    fn helper() {
        let Some(dir) = std::env::var_os(HELPER) else {
            return;
        };
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_secs(30));
            eprintln!("helper: still paused after 30 s");
            std::process::exit(2);
        });
        let store = ok(Store::open(Path::new(&dir)));
        let sec = entered(store.enter(Duration::from_secs(5)));
        assert!(ok(sec.reconcile()).ran);
    }

    /// A dead ticket is unlinked while reconciliation holds its probe lock: at
    /// `remove.before-unlink` the ticket is still there and locked. Mutation: release the probe
    /// lock before the pause and the unlink.
    #[cfg(feature = "testhooks")]
    #[test]
    fn a_dead_ticket_is_unlinked_under_its_probe_lock() {
        use crate::store::publish::tests::locked;
        use crate::store::section::tests::Killed;
        use std::time::Instant;
        let s = Scratch::new();
        let store = open(&s);
        let name = id(1).format();
        dead(&store, Entry::Queue, &name);
        let p = s.state().join("queue").join(&name);
        let hooks = s.0.join("hooks");
        std::fs::create_dir(&hooks).unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "store::reconcile::tests::helper", "--nocapture"])
            .env(HELPER, s.state())
            .env("CORESLOT_TESTHOOK_DIR", &hooks)
            .env("CORESLOT_TESTHOOK_PAUSE", "remove.before-unlink")
            .spawn()
            .unwrap();
        let mut child = Killed(child);
        let pid = child.0.id();
        let at = |x: &str| hooks.join(format!("{pid}.remove.before-unlink.{x}"));
        let deadline = Instant::now() + Duration::from_secs(10);
        while !at("reached").exists() {
            assert!(
                Instant::now() < deadline,
                "remove.before-unlink not reached"
            );
            assert!(child.0.try_wait().unwrap().is_none(), "the helper exited");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            p.exists() && locked(&p),
            "unlinked or unlocked before the unlink"
        );
        std::fs::write(at("go"), b"").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while child.0.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "the helper did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(child.0.wait().unwrap().success());
        assert!(!p.exists());
    }
}
