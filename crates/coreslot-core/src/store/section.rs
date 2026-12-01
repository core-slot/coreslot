//! The admission section (PROTOCOL.md section 8): `flock(LOCK_EX)` on `admit.lock` through this
//! process's own open file description, held until the [`Section`] is dropped.

use std::ffi::OsStr;
use std::fs::File;
use std::io::ErrorKind::NotFound;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::time::{Duration, Instant};

use coreslot_sys::fs::{OpenHow, try_lock_exclusive};

use crate::errors::StateError;
use crate::hooks::point;
use crate::spec::{HoldName, WallNs};
use crate::store::Store;
use crate::store::format::FormatState;
use crate::store::holds::OWN_TRIES;
use crate::store::layout::Entry;
use crate::store::policy::{ENTRY_CLOSED, FILE_MODE, Stray, check, name_matches, unusable};
use crate::store::publish::HoldLock;
use crate::wire::admitlock::AdmitLock;
use crate::wire::bodies::Hold;
use crate::wire::names::TicketName;

/// An entry's first pause between busy tries, doubled up to the second.
const FIRST_BACKOFF: Duration = Duration::from_millis(10);
const MAX_BACKOFF: Duration = Duration::from_millis(250);

/// Why no section was entered.
pub enum Busy {
    /// Another description held `admit.lock` for the whole bound.
    Held,
    /// `FORMAT` names a format this client does not implement; nothing was written.
    OtherFormat(u32),
    State(StateError),
}

/// The admission section, held until it is dropped, which closes the description that holds the
/// lock. Within one process a second entry through another description is refused like any
/// other process's.
pub struct Section<'a> {
    pub(crate) store: &'a Store,
    lock: File,
}

/// A name in `queue/` that matches the ticket grammar.
pub struct QueuedTicket {
    pub name: TicketName,
}

impl Store {
    /// Enters the admission section: `LOCK_EX|LOCK_NB` on `admit.lock`, retried with a pause
    /// from 10 ms doubling up to 250 ms until `bound` has passed, never sleeping inside `flock`;
    /// a zero bound tries once. `Busy::Held` when another description held it throughout.
    ///
    /// Then it reads `FORMAT`, which every entry does before it changes anything: an absent one
    /// is written naming this format; another format leaves the section having written nothing
    /// (`Busy::OtherFormat`); a malformed one is `Busy::State`. In this format, `admit.lock`'s
    /// informational body is rewritten to name this process.
    pub fn enter(&self, bound: Duration) -> Result<Section<'_>, Busy> {
        let lock = self.lock_section(bound)?;
        point("section.entered");
        let sec = Section { store: self, lock };
        match self.read_format() {
            FormatState::Ours => {}
            FormatState::Absent => self.write_format().map_err(Busy::State)?,
            FormatState::Other(n) => return Err(Busy::OtherFormat(n)),
            FormatState::Malformed(e) => return Err(Busy::State(e)),
        }
        sec.mark_holder().map_err(Busy::State)?;
        Ok(sec)
    }

    /// Reset's alone: the section entered as [`Store::enter`] enters it, but with `FORMAT`
    /// unread and nothing written, since a reset recreates the directory whatever format it
    /// names. The reset records itself as the holder only once it is about to remove.
    pub(crate) fn enter_to_reset(&self, bound: Duration) -> Result<Section<'_>, Busy> {
        let lock = self.lock_section(bound)?;
        point("section.entered");
        Ok(Section { store: self, lock })
    }

    /// [`Store::enter`] for an admission attempt, which a test may pause just before it.
    pub fn enter_to_admit(&self, bound: Duration) -> Result<Section<'_>, Busy> {
        point("admit.before-enter");
        self.enter(bound)
    }

    /// `admit.lock` locked through a description of its own, opened read-write and created
    /// when it was removed.
    fn lock_section(&self, bound: Duration) -> Result<File, Busy> {
        let path = self.path.join(Entry::AdmitLock.row().name);
        let mut opened = Err(Stray::Absent);
        for create_excl in [false, true, false] {
            let how = OpenHow {
                write: true,
                create_excl,
                append: false,
                mode: FILE_MODE,
            };
            opened = self.open_entry(Entry::AdmitLock, OsStr::new(""), how);
            if !matches!(opened, Err(Stray::Absent | Stray::Exists)) {
                break;
            }
        }
        let lock = match opened {
            Ok(o) => o.file,
            Err(Stray::State(e)) => return Err(Busy::State(e)),
            Err(_) => return Err(Busy::State(unusable(&path, "cannot be opened"))),
        };
        let deadline = Instant::now().checked_add(bound);
        let (mut backoff, mut busy) = (FIRST_BACKOFF, false);
        loop {
            let taken = try_lock_exclusive(lock.as_fd());
            if taken.map_err(|e| Busy::State(unusable(&path, e)))? {
                return Ok(lock);
            }
            let left = deadline.map_or(backoff, |d| d.saturating_duration_since(Instant::now()));
            if left.is_zero() {
                return Err(Busy::Held);
            }
            if !busy {
                // Once per entry, at its first busy try, so that a test knows it waits.
                busy = true;
                point("section.busy");
            }
            std::thread::sleep(backoff.min(left));
            backoff = backoff.saturating_mul(2).min(MAX_BACKOFF);
        }
    }
}

impl Section<'_> {
    /// Rewrites `admit.lock`'s informational body in place, through the locked description
    /// (PROTOCOL.md section 7.7).
    pub(crate) fn mark_holder(&self) -> Result<(), StateError> {
        let path = self.store.path.join(Entry::AdmitLock.row().name);
        let entered_ns = WallNs(self.store.now_ns().0.max(0));
        let pid = i64::from(std::process::id());
        let body = AdmitLock { pid, entered_ns }.encode();
        let body = body.map_err(|m| unusable(&path, m.0))?;
        let written = self
            .lock
            .set_len(0)
            .and_then(|()| self.lock.write_all_at(&body, 0));
        written.map_err(|e| unusable(&path, e))
    }

    /// The tickets in `queue/` in name order, which is (order key, pid, seq) order: the names
    /// that match the ticket grammar, from the listing alone, so an entry that fails the
    /// filesystem policy is found out when it is opened or probed.
    pub fn tickets(&self) -> Result<Vec<QueuedTicket>, StateError> {
        let mut names = self.store.names(Entry::Queue)?;
        names.sort();
        let parsed = names.iter().filter_map(|n| TicketName::parse(n.as_bytes()));
        Ok(parsed.map(|name| QueuedTicket { name }).collect())
    }

    /// Publishes `h` in `holds/` under its start, pid and label, taking this process's next seq
    /// while the name exists, and keeps its lock. A hold the encoder refuses publishes nothing.
    pub fn publish_hold(&self, h: &Hold) -> Result<(HoldName, HoldLock), StateError> {
        let holds = self.store.path.join(Entry::Holds.row().name);
        let refused = |m: crate::wire::strict::Malformed| {
            unusable(&holds, format!("the hold's body is refused: {}", m.0))
        };
        let body = h.encode_padded(0).map_err(refused)?;
        let name_of = |seq| {
            let name = HoldName::new(h.start_ns, h.pid, seq, &h.label);
            name.and_then(|n| n.format()).unwrap_or_default()
        };
        let (name, fd) = self.store.publish_locked(Entry::Holds, name_of, &body)?;
        let parsed = HoldName::parse(name.as_bytes());
        let parsed = parsed.ok_or_else(|| unusable(&holds, "a hold name that does not parse"))?;
        Ok((parsed, HoldLock { fd, name }))
    }

    /// Removes the entry `name` of a directory named for jobs. A missing entry and a stray are
    /// left alone and are no error. A ticket or a hold is unlinked only while this process holds
    /// its probe lock: one another description still locks is kept, after a few tries a moment
    /// apart that outlast another client's probe.
    pub fn remove(&self, e: Entry, name: &OsStr) -> Result<(), StateError> {
        let path = self.store.path.join(e.row().name).join(name);
        if !e.holds_strays() || !name_matches(e, name.as_bytes()) {
            return Err(unusable(
                &path,
                "not an entry of a directory named for jobs",
            ));
        }
        if e.row().lock_carrying {
            return match self.store.remove_if_dead(e, name, OWN_TRIES) {
                Err(Stray::State(err)) => Err(err),
                _ => Ok(()),
            };
        }
        let Some(d) = self.store.existing_dir(e)? else {
            return Ok(());
        };
        match d.stat_at(name) {
            Err(err) if err.kind() == NotFound => return Ok(()),
            Err(err) => return Err(unusable(&path, err)),
            Ok(st) if check(&path, &st, false, ENTRY_CLOSED).is_err() => return Ok(()),
            Ok(_) => {}
        }
        match d.unlink(name) {
            Err(err) if err.kind() != NotFound => Err(unusable(&path, err)),
            _ => Ok(()),
        }
    }

    pub fn bump_gen(&self) -> Result<(), StateError> {
        self.store.bump_gen()
    }

    pub fn write_degraded(&self, reason: &[u8]) -> Result<(), StateError> {
        self.store.record_degraded(reason)
    }

    pub fn clear_degraded(&self) -> Result<(), StateError> {
        self.store.clear_degraded_record()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
pub(crate) mod tests {
    use super::*;
    use crate::spec::{Label, Pid, TicketId, WallNs};
    use crate::store::policy::tests::{Scratch, ok, open, state_error};
    use crate::store::publish::tests::{locked, names, ticket};
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::time::Instant;

    pub(crate) const START: i64 = 1_791_720_600_000_000_000;

    /// The bound of an entry that must not find the section busy.
    pub(crate) const WAIT: Duration = Duration::from_secs(5);

    /// A child process, killed when a failing test leaves it running.
    pub(crate) struct Killed(pub(crate) std::process::Child);

    impl Drop for Killed {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    const ALONE: &str = "CORESLOT_STORE_ALONE";

    /// Whether to run the test `name` here. In the process this starts for it, yes; elsewhere it
    /// starts that process, which runs `name` with no other test beside it, waits for it with a
    /// deadline, and says no. A concurrent test's spawn copies every open description into its
    /// child until the child execs, so beside other tests a lock just closed can look held.
    pub(crate) fn alone(name: &str) -> bool {
        if std::env::var_os(ALONE).is_some() {
            return true;
        }
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .env(ALONE, "1")
            .spawn()
            .unwrap();
        let mut child = Killed(child);
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                assert!(status.success(), "{name} failed in a process of its own");
                return false;
            }
            assert!(Instant::now() < deadline, "{name} still runs after 60 s");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub(crate) fn entered(r: Result<Section<'_>, Busy>) -> Section<'_> {
        match r {
            Ok(s) => s,
            Err(Busy::Held) => panic!("the section is held"),
            Err(Busy::OtherFormat(n)) => panic!("format {n}"),
            Err(Busy::State(e)) => panic!("{}", e.text()),
        }
    }

    /// A hold of 4711 started at `START + offset`, needing `need`.
    pub(crate) fn hold(offset: i64, need: u64) -> Hold {
        let label = Label::new(b"build x/y".to_vec()).unwrap();
        let start = WallNs(START + offset);
        let name = HoldName::new(start, Pid::new(4711).unwrap(), 0, &label).unwrap();
        let body = format!(
            r#"{{"label":"build x/y","pid":4711,"start_ns":{},"arrival_ns":1791720000000000000,
            "need_mib":{need},"stops":0,"footprint_mib":0,"d_user_ns":0,"d_sys_ns":0,
            "d_page_wait_ns":0,"normal_share":0,"sampled_ns":0,"victim":false,"learned":false,
            "child_exited":false}}"#,
            start.0
        );
        Hold::decode(body.as_bytes(), &name).unwrap()
    }

    fn chmod(p: &Path, mode: u32) {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// One description excludes every other, in this process as in another; an entry waits out
    /// its bound and no longer, a zero bound tries once, and a section left while another waits
    /// is entered at that waiter's next try. Mutation: return `Held` at the first busy try.
    #[test]
    fn an_entry_waits_out_its_bound_and_no_longer() {
        let s = Scratch::new();
        let store = open(&s);
        let sec = entered(store.enter(Duration::ZERO));
        let t = Instant::now();
        assert!(matches!(store.enter(Duration::ZERO), Err(Busy::Held)));
        assert!(
            t.elapsed() < Duration::from_millis(250),
            "{:?}",
            t.elapsed()
        );
        let t = Instant::now();
        assert!(matches!(
            store.enter(Duration::from_millis(300)),
            Err(Busy::Held)
        ));
        let waited = t.elapsed();
        assert!(
            (Duration::from_millis(300)..Duration::from_secs(1)).contains(&waited),
            "{waited:?}"
        );
        std::thread::scope(|scope| {
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(400));
                drop(sec);
            });
            let t = Instant::now();
            drop(entered(store.enter(Duration::from_secs(10))));
            let waited = t.elapsed();
            let window = Duration::from_millis(350)..Duration::from_millis(1500);
            assert!(window.contains(&waited), "{waited:?}");
        });
        drop(entered(store.enter(WAIT)));
    }

    /// Every entry reads `FORMAT`: an absent one is written naming this format, and the holder is
    /// named in `admit.lock`; another format is refused having written nothing; a malformed one is
    /// a state error; a removed `admit.lock` is created again. Mutation: enter without reading
    /// `FORMAT`.
    #[test]
    fn every_entry_reads_format() {
        if !alone("store::section::tests::every_entry_reads_format") {
            return;
        }
        let s = Scratch::new();
        let store = open(&s);
        let (format, lock) = (s.state().join("FORMAT"), s.state().join("admit.lock"));
        drop(entered(store.enter(WAIT)));
        assert_eq!(std::fs::read(&format).unwrap(), b"coreslot-protocol 8\n");
        let body = String::from_utf8(std::fs::read(&lock).unwrap()).unwrap();
        let want = format!(r#"{{"pid":{},"entered_ns":"#, std::process::id());
        assert!(body.starts_with(&want), "{body}");
        let listing = || {
            let mut all: Vec<(String, Vec<u8>)> = names(&s.state())
                .into_iter()
                .map(|n| (n.clone(), std::fs::read(s.state().join(n)).unwrap()))
                .collect();
            all.sort();
            all
        };
        std::fs::write(&format, "coreslot-protocol 9\n").unwrap();
        std::fs::write(&lock, "").unwrap();
        let before = listing();
        assert!(matches!(store.enter(WAIT), Err(Busy::OtherFormat(9))));
        assert_eq!(listing(), before);
        std::fs::write(&format, "coreslot-protocol x\n").unwrap();
        let malformed = store.enter(WAIT);
        assert!(matches!(
            malformed,
            Err(Busy::State(StateError::MalformedFormat { .. }))
        ));
        std::fs::write(&format, "coreslot-protocol 8").unwrap();
        std::fs::remove_file(&lock).unwrap();
        drop(entered(store.enter(WAIT)));
        assert_eq!(
            std::fs::metadata(&lock).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    /// The tickets are the names of `queue/` that match the grammar, in name order, which is
    /// (order key, pid, seq) order; temporaries and other names are not listed.
    #[test]
    fn tickets_are_listed_in_name_order() {
        let s = Scratch::new();
        let store = open(&s);
        let sec = entered(store.enter(Duration::ZERO));
        assert!(ok(sec.tickets()).is_empty());
        let (late, _l1) = ok(store.publish_ticket(&ticket(1), 9));
        let (early, _l2) = ok(store.publish_ticket(&ticket(1), 7));
        let q = s.state().join("queue");
        for other in ["junk", ".tmp-0000004711-000001", "00000000000000000001-x"] {
            std::fs::write(q.join(other), b"{}").unwrap();
        }
        let listed: Vec<TicketName> = ok(sec.tickets()).into_iter().map(|t| t.name).collect();
        assert_eq!(listed, [early, late]);
    }

    /// A hold is published under its start, pid and label, keeping its lock; a body the encoder
    /// refuses publishes nothing.
    #[test]
    fn a_hold_is_published_locked_and_a_refused_one_not_at_all() {
        let s = Scratch::new();
        let store = open(&s);
        let sec = entered(store.enter(Duration::ZERO));
        let (name, lock) = ok(sec.publish_hold(&hold(0, 512)));
        assert_eq!((name.start_ns, name.pid.get()), (WallNs(START), 4711));
        assert_eq!(name.display, b"build_x_y");
        let p = s.state().join("holds").join(name.format().unwrap());
        assert_eq!(lock.name(), p.file_name().unwrap());
        assert!(locked(&p));
        let body = std::fs::read(&p).unwrap();
        assert_eq!(Hold::decode(&body, &name).ok(), Some(hold(0, 512)));
        let mut bad = hold(1, 512);
        bad.normal_share = 2.0;
        let err = state_error(sec.publish_hold(&bad));
        assert!(err.text().contains("refused"), "{}", err.text());
        assert_eq!(names(&s.state().join("holds")).len(), 1);
    }

    /// A request is removed, and a missing one is no error; a stray is left alone; a ticket some
    /// description still locks is kept, and removed once nothing does; a name outside the
    /// directory's grammar, or an entry that is no directory of jobs, is refused. Mutation:
    /// remove a ticket without probing it.
    #[test]
    fn remove_leaves_strays_and_locked_entries() {
        if !alone("store::section::tests::remove_leaves_strays_and_locked_entries") {
            return;
        }
        let s = Scratch::new();
        let store = open(&s);
        let sec = entered(store.enter(Duration::ZERO));
        let id = TicketId::parse(b"01791720000000000000-0000004711-000001").unwrap();
        let name = std::ffi::OsString::from(id.format());
        assert!(ok(store.publish_request(Entry::Cancel, &id, b"{}")));
        ok(sec.remove(Entry::Cancel, &name));
        assert!(names(&s.state().join("cancel")).is_empty());
        ok(sec.remove(Entry::Cancel, &name));
        ok(sec.remove(Entry::Order, &name));
        let stray = s.state().join("start");
        std::fs::create_dir(&stray).unwrap();
        std::fs::write(stray.join(&name), b"{}").unwrap();
        chmod(&stray.join(&name), 0o666);
        ok(sec.remove(Entry::Start, &name));
        assert!(stray.join(&name).exists(), "a stray was removed");
        let (t, lock) = ok(store.publish_ticket(&ticket(1), 7));
        let t = std::ffi::OsString::from(t.format());
        ok(sec.remove(Entry::Queue, &t));
        assert!(
            s.state().join("queue").join(&t).exists(),
            "a locked ticket was removed"
        );
        drop(lock);
        ok(sec.remove(Entry::Queue, &t));
        assert!(names(&s.state().join("queue")).is_empty());
        state_error(sec.remove(Entry::Cancel, OsStr::new("junk")));
        state_error(sec.remove(Entry::Cancel, OsStr::new("../queue/x")));
        state_error(sec.remove(Entry::Gen, OsStr::new("")));
        state_error(sec.remove(Entry::Log, &name));
    }

    /// The section's writes of `gen` and the degraded record are the store's.
    #[test]
    fn the_section_bumps_gen_and_records_degraded_mode() {
        let s = Scratch::new();
        let store = open(&s);
        let sec = entered(store.enter(Duration::ZERO));
        ok(sec.bump_gen());
        assert_eq!(ok(store.r#gen()).n, 1);
        ok(sec.write_degraded(b"no headroom"));
        assert!(ok(store.degraded()).is_some());
        ok(sec.clear_degraded());
        assert!(ok(store.degraded()).is_none());
    }

    const HELPER: &str = "CORESLOT_STORE_SECTION_HELPER";

    /// The body of the pause-point test's helper process; without `HELPER` it does nothing.
    #[test]
    fn helper() {
        let Some(dir) = std::env::var_os(HELPER) else {
            return;
        };
        // A pause nobody releases fails the helper loudly instead of parking it.
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_secs(30));
            eprintln!("helper: still paused after 30 s");
            std::process::exit(2);
        });
        let store = ok(Store::open(Path::new(&dir)));
        drop(entered(store.enter_to_admit(Duration::from_secs(20))));
    }

    /// Each pause point sits at its step: `admit.before-enter` before the first try, while the
    /// section is still another's; `section.busy` once, after a busy try; `section.entered` with
    /// the lock held and before `admit.lock` names the holder. Mutation: pass `section.entered`
    /// after naming the holder.
    #[cfg(feature = "testhooks")]
    #[test]
    fn the_pause_points_sit_at_their_steps() {
        let s = Scratch::new();
        let store = open(&s);
        let mine = entered(store.enter(Duration::ZERO));
        let hooks = s.0.join("hooks");
        std::fs::create_dir(&hooks).unwrap();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "store::section::tests::helper", "--nocapture"])
            .env(HELPER, s.state())
            .env("CORESLOT_TESTHOOK_DIR", &hooks)
            .env(
                "CORESLOT_TESTHOOK_PAUSE",
                "admit.before-enter,section.busy,section.entered",
            )
            .spawn()
            .unwrap();
        let mut child = Killed(child);
        let pid = child.0.id();
        let lock = s.state().join("admit.lock");
        let names_child = || {
            let body = std::fs::read(&lock).unwrap();
            body.starts_with(format!(r#"{{"pid":{pid},"#).as_bytes())
        };
        let mut mine = Some(mine);
        for point in ["admit.before-enter", "section.busy", "section.entered"] {
            let at = |s: &str| hooks.join(format!("{pid}.{point}.{s}"));
            let deadline = Instant::now() + Duration::from_secs(10);
            while !at("reached").exists() {
                assert!(Instant::now() < deadline, "{point} not reached");
                assert!(child.0.try_wait().unwrap().is_none(), "the helper exited");
                std::thread::sleep(Duration::from_millis(10));
            }
            let held_by_child = mine.is_none();
            assert!(locked(&lock), "at {point}");
            assert!(!names_child(), "at {point}: the holder named early");
            match point {
                "section.busy" => mine = None,
                "section.entered" => assert!(held_by_child),
                _ => assert!(mine.is_some()),
            }
            std::fs::write(at("go"), b"").unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while child.0.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "the helper did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(child.0.wait().unwrap().success());
        assert!(names_child());
        assert!(!locked(&lock));
    }
}
