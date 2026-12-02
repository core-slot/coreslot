//! Atomic publication (PROTOCOL.md section 11): a temporary created with `O_EXCL`, locked before
//! its name is visible when it carries a lock, written, then moved to its final name. Every
//! publication happens inside the admission section, which the caller holds.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::ErrorKind::AlreadyExists;
use std::io::{Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use coreslot_sys::fs::{Dir, OpenHow, try_lock_exclusive};

use crate::errors::{Op, StateError};
use crate::hooks::point;
use crate::spec::{Pid, TicketId};
use crate::store::Store;
use crate::store::layout::{Entry, MAX_ENTRIES};
use crate::store::policy::{FILE_MODE, Stray, name_matches};
use crate::wire::bodies::Ticket;
use crate::wire::names::{TicketName, next_seq};

/// A queued ticket's lock: the read-only description that holds `flock(LOCK_EX)` on it. It is
/// released by dropping it, which closes the descriptor; there is no other way.
pub struct TicketLock {
    fd: OwnedFd,
}

/// A hold's lock, as [`TicketLock`], and the hold's name in `holds/`.
pub struct HoldLock {
    pub(crate) fd: OwnedFd,
    pub(crate) name: OsString,
}

impl AsFd for TicketLock {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

impl AsFd for HoldLock {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

impl HoldLock {
    pub fn name(&self) -> &OsStr {
        &self.name
    }
}

/// The last seq of this process's counter, shared by every publication of the process.
static SEQ: AtomicU32 = AtomicU32::new(0);

/// The counter's next seq: 1, 2, ... 999999, 0, 1, ...
fn draw(counter: &AtomicU32) -> u32 {
    let last = counter.try_update(Ordering::Relaxed, Ordering::Relaxed, |s| Some(next_seq(s)));
    next_seq(last.unwrap_or_else(|s| s))
}

/// The bound on the temporary names, and on the final names, one publication tries.
const MAX_ATTEMPTS: usize = 1000;

/// How the temporary is moved to its final name.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Move {
    /// Without replacement, and the entry keeps its lock: a ticket or a hold.
    Locked,
    /// Without replacement: a cancel or start request, a mark.
    NoReplace,
    /// A plain rename over whatever is there.
    Replace,
}

enum Published {
    /// The entry's lock when it carries one.
    Done(Option<File>),
    /// A move without replacement found the name taken; the temporary is gone.
    Exists,
}

fn own_pid() -> Result<Pid, StateError> {
    let pid = Pid::new(i64::from(std::process::id()));
    pid.ok_or_else(|| StateError::Machine {
        detail: "the process id is out of range".into(),
    })
}

fn create(write: bool) -> OpenHow {
    OpenHow {
        write,
        create_excl: write,
        append: false,
        mode: FILE_MODE,
    }
}

/// Publishes `body` as `name` in `d`, the directory at `path`. A lock-carrying entry returns the
/// read-only description that holds its lock; the body is written through another one, closed
/// before the name is visible, so the kept descriptor cannot change the body. A failure removes
/// the temporary.
fn publish_in(
    d: &Dir,
    path: &Path,
    name: &OsStr,
    body: &[u8],
    how: Move,
) -> Result<Published, StateError> {
    let pid = own_pid()?.get();
    let mut created = None;
    for _ in 0..MAX_ATTEMPTS {
        let tmp = OsString::from(format!(".tmp-{pid:010}-{:06}", draw(&SEQ)));
        match d.open_at(&tmp, create(true)) {
            // A young leftover of an earlier process with this pid: take the next seq.
            Err(e) if e.kind() == AlreadyExists => continue,
            Err(e) => return Err(Op::Open.at(&path.join(&tmp), e)),
            Ok(w) => {
                created = Some((tmp, w));
                break;
            }
        }
    }
    let Some((tmp, w)) = created else {
        let detail = format!("no free temporary name after {MAX_ATTEMPTS} attempts");
        return Err(Op::Open.at(path, detail));
    };
    let failed = |op: Op, e: std::io::Error| {
        let _ = d.unlink(&tmp);
        op.at(&path.join(&tmp), e)
    };
    point("publish.after-create");
    let mut kept = None;
    if how == Move::Locked {
        let ro = d.open_at(&tmp, create(false));
        let ro = ro.map_err(|e| failed(Op::Open, e))?;
        if !try_lock_exclusive(ro.as_fd()).map_err(|e| failed(Op::Flock, e))? {
            let other = std::io::Error::other("locked by another description");
            return Err(failed(Op::Flock, other));
        }
        kept = Some(ro);
    }
    point("publish.after-lock");
    (&w).write_all(body).map_err(|e| failed(Op::Write, e))?;
    drop(w);
    point("publish.after-write");
    point("publish.before-rename");
    let moved = match how {
        Move::Replace => d.rename(&tmp, name),
        _ => d.rename_noreplace(&tmp, name),
    };
    match moved {
        Ok(()) => Ok(Published::Done(kept)),
        Err(e) if e.kind() == AlreadyExists => {
            let _ = d.unlink(&tmp);
            Ok(Published::Exists)
        }
        Err(e) => Err(failed(Op::Rename, e)),
    }
}

impl Store {
    /// The directory `e`, created when absent, with room for one more entry: one already holding
    /// `MAX_ENTRIES` is a state error.
    fn dir_with_room(&self, e: Entry) -> Result<(Dir, PathBuf), StateError> {
        let (d, path) = (self.dir(e)?, self.path.join(e.row().name));
        let entries = self.names(e)?.len();
        if entries >= MAX_ENTRIES {
            let path = crate::store::policy::bytes_of(&path);
            return Err(StateError::Full { path, entries });
        }
        Ok((d, path))
    }

    /// Publishes the ticket `t` in `queue/` under this process's id and `order_key`, keeping its
    /// lock. A name that exists takes the next seq. A ticket the encoder refuses publishes nothing.
    pub fn publish_ticket(
        &self,
        t: &Ticket,
        order_key: u64,
    ) -> Result<(TicketName, TicketLock), StateError> {
        let body = t.encode().map_err(|m| {
            let queue = self.path.join(Entry::Queue.row().name);
            Op::Write.at(&queue, format!("the ticket's body is refused: {}", m.0))
        })?;
        let pid = own_pid()?;
        let name_of = |seq| {
            TicketName::new(
                TicketId {
                    order_key,
                    pid,
                    seq,
                },
                &t.label,
            )
            .format()
        };
        let (name, fd) = self.publish_locked(Entry::Queue, name_of, &body)?;
        let parsed = TicketName::parse(name.as_bytes());
        let name =
            parsed.ok_or_else(|| Op::Write.at(&self.path, "a ticket name that does not parse"))?;
        Ok((name, TicketLock { fd }))
    }

    /// Publishes a cancel or start request, or a mark (empty `body`), named `id`, without
    /// replacement: `false` when one exists already, which is no error.
    pub fn publish_request(
        &self,
        e: Entry,
        id: &TicketId,
        body: &[u8],
    ) -> Result<bool, StateError> {
        if !matches!(
            e,
            Entry::Cancel | Entry::Start | Entry::Quiet | Entry::NoStop
        ) {
            let detail = "not a directory of requests or marks";
            return Err(Op::Write.at(&self.path.join(e.row().name), detail));
        }
        let (d, path) = self.dir_with_room(e)?;
        let name = OsString::from(id.format());
        let published = publish_in(&d, &path, &name, body, Move::NoReplace)?;
        Ok(matches!(published, Published::Done(_)))
    }

    /// Publishes `body` as a lock-carrying entry of `dir` (`queue/` or `holds/`) named
    /// `name_of(seq)`, taking this process's next seq while the name exists, up to 1000 names.
    /// It returns the name and the descriptor that holds the entry's lock.
    pub(crate) fn publish_locked(
        &self,
        dir: Entry,
        name_of: impl Fn(u32) -> String,
        body: &[u8],
    ) -> Result<(OsString, OwnedFd), StateError> {
        let (d, path) = self.dir_with_room(dir)?;
        for _ in 0..MAX_ATTEMPTS {
            let name = OsString::from(name_of(draw(&SEQ)));
            if !dir.row().lock_carrying || !name_matches(dir, name.as_bytes()) {
                return Err(Op::Write.at(&path.join(&name), "not a name of a lock-carrying entry"));
            }
            if let Published::Done(Some(f)) = publish_in(&d, &path, &name, body, Move::Locked)? {
                return Ok((name, f.into()));
            }
        }
        let detail = format!("no free name after {MAX_ATTEMPTS} attempts");
        Err(Op::Write.at(&path, detail))
    }

    /// Publishes `body` as the file `e` of the state directory (`gen`, `FORMAT`, `degraded` and
    /// the other shared files), or with a `name` as that entry of the directory `e` (an order
    /// override), replacing what is there with a plain rename.
    pub fn replace(&self, e: Entry, name: &OsStr, body: &[u8]) -> Result<(), StateError> {
        let row = e.row();
        let (in_dir, path, name) = match (row.dir, name.is_empty()) {
            (false, true) => (None, self.path.clone(), OsStr::new(row.name)),
            (true, false) => (Some(self.dir(e)?), self.path.join(row.name), name),
            _ => {
                return Err(Op::Write.at(&self.path.join(row.name), "not an entry name"));
            }
        };
        let d = in_dir.as_ref().unwrap_or(&self.root);
        publish_in(d, &path, name, body, Move::Replace).map(|_| ())
    }

    /// The file `e` of the state directory through the filesystem policy, at most `limit + 1`
    /// bytes of it; `None` when it does not exist.
    pub(crate) fn read_small(&self, e: Entry, limit: usize) -> Result<Option<Vec<u8>>, StateError> {
        let path = self.path.join(e.row().name);
        let mut f = match self.open_entry(e, OsStr::new(""), create(false)) {
            Ok(o) => o.file,
            Err(Stray::Absent) => return Ok(None),
            Err(Stray::State(err)) => return Err(err),
            Err(_) => return Err(Op::Open.at(&path, "not a file of the layout")),
        };
        let mut body = Vec::new();
        let limit = u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1);
        let read = (&mut f).take(limit).read_to_end(&mut body);
        read.map_err(|err| Op::Read.at(&path, err))?;
        Ok(Some(body))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
pub(crate) mod tests {
    use super::*;
    use crate::spec::{Label, Mib, WallNs};
    use crate::store::policy::is_tmp_name;
    use crate::store::policy::tests::{Scratch, ok, open, state_error};
    use crate::store::section::tests::alone;
    use std::cell::Cell;
    use std::os::unix::fs::PermissionsExt;

    pub(crate) fn ticket(need: u64) -> Ticket {
        Ticket {
            label: Label::new(b"build x/y".to_vec()).unwrap(),
            need: Mib(need),
            created_ns: WallNs(1_791_720_000_000_000_000),
            restart: false,
        }
    }

    /// Whether another description holds the lock of the file at `p`.
    pub(crate) fn locked(p: &Path) -> bool {
        let f = File::open(p).unwrap();
        !try_lock_exclusive(f.as_fd()).unwrap()
    }

    pub(crate) fn names(p: &Path) -> Vec<String> {
        let mut n: Vec<String> = std::fs::read_dir(p)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        n.sort();
        n
    }

    /// The process's counter wraps from 999999 to 0.
    #[test]
    fn the_counter_wraps() {
        let counter = AtomicU32::new(999_998);
        let drawn: Vec<u32> = (0..3).map(|_| draw(&counter)).collect();
        assert_eq!(drawn, [999_999, 0, 1]);
        assert_eq!(draw(&AtomicU32::new(0)), 1);
    }

    /// A ticket is published under this process's id, locked by a read-only description that
    /// cannot write its body, and released by dropping that lock.
    #[test]
    fn a_ticket_is_published_locked_and_released_by_drop() {
        if !alone("store::publish::tests::a_ticket_is_published_locked_and_released_by_drop") {
            return;
        }
        let s = Scratch::new();
        let store = open(&s);
        let (name, lock) = ok(store.publish_ticket(&ticket(512), 1_791_720_000_000_000_000));
        let id = name.id;
        assert_eq!(
            (id.order_key, i64::from(id.pid.get())),
            (1_791_720_000_000_000_000, i64::from(std::process::id()))
        );
        assert_eq!(name.display, b"build_x_y");
        let q = s.state().join("queue");
        assert_eq!(names(&q), [name.format()]);
        let p = q.join(name.format());
        assert_eq!(
            Ticket::decode(&std::fs::read(&p).unwrap()).ok(),
            Some(ticket(512))
        );
        let mode = std::fs::metadata(&p).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(locked(&p));
        let mut kept = File::from(lock.as_fd().try_clone_to_owned().unwrap());
        assert!(kept.write_all(b"x").is_err(), "the kept descriptor writes");
        drop(kept);
        drop(lock);
        assert!(!locked(&p), "dropping the lock did not release it");
    }

    /// A taken name is never replaced: the publication takes the next seq, the first entry keeps
    /// its body and its lock, and no temporary is left. Mutation: rename with replacement.
    #[test]
    fn a_taken_name_is_never_replaced() {
        let s = Scratch::new();
        let store = open(&s);
        let taken = "01791720000000000000-0000004712-000001";
        let first = ok(store.publish_locked(Entry::Queue, |_| taken.into(), b"{\"first\":1}"));
        let tries = Cell::new(0);
        let name_of = |seq| {
            tries.set(tries.get() + 1);
            match tries.get() {
                1 => taken.into(),
                _ => format!("01791720000000000000-0000004712-{seq:06}-x"),
            }
        };
        let second = ok(store.publish_locked(Entry::Queue, name_of, b"{\"second\":1}"));
        assert_ne!(second.0, first.0);
        let q = s.state().join("queue");
        assert_eq!(std::fs::read(q.join(taken)).unwrap(), b"{\"first\":1}");
        assert!(locked(&q.join(taken)) && locked(&q.join(&second.0)));
        assert_eq!(names(&q).len(), 2, "{:?}", names(&q));
        // A request that exists is not replaced and is no error; a mark has an empty body.
        let id = TicketId::parse(taken.as_bytes()).unwrap();
        assert!(ok(store.publish_request(Entry::Cancel, &id, b"{\"a\":1}")));
        assert!(!ok(store.publish_request(Entry::Cancel, &id, b"{\"b\":2}")));
        let c = s.state().join("cancel");
        assert_eq!(names(&c), [taken]);
        assert_eq!(std::fs::read(c.join(taken)).unwrap(), b"{\"a\":1}");
        assert!(!locked(&c.join(taken)), "a request carries no lock");
        assert!(ok(store.publish_request(Entry::NoStop, &id, b"")));
        assert_eq!(
            std::fs::read(s.state().join("nostop").join(taken)).unwrap(),
            b""
        );
        for e in [Entry::Queue, Entry::Order, Entry::Gen] {
            state_error(store.publish_request(e, &id, b"{}"));
        }
        for bad in ["junk", "../holds/x", ".tmp-0000004712-000001"] {
            state_error(store.publish_locked(Entry::Queue, |_| bad.into(), b"{}"));
        }
        state_error(store.publish_locked(Entry::Cancel, |_| taken.into(), b"{}"));
    }

    /// A ticket the encoder refuses publishes nothing and leaves no temporary.
    #[test]
    fn a_refused_ticket_publishes_nothing() {
        let s = Scratch::new();
        let store = open(&s);
        let err = state_error(store.publish_ticket(&ticket(0), 1));
        assert!(err.text().contains("refused"), "{}", err.text());
        assert!(store.names(Entry::Queue).ok().unwrap().is_empty());
    }

    /// A leftover of an earlier process with this pid under a temporary's name is skipped and
    /// left as it is.
    #[test]
    fn an_existing_temporary_name_is_skipped() {
        let s = Scratch::new();
        let store = open(&s);
        let q = s.state().join("queue");
        std::fs::create_dir(&q).unwrap();
        let mut seq = SEQ.load(Ordering::Relaxed);
        for _ in 0..20 {
            seq = next_seq(seq);
            let tmp = format!(".tmp-{:010}-{seq:06}", std::process::id());
            std::fs::write(q.join(tmp), b"leftover").unwrap();
        }
        let (name, _lock) = ok(store.publish_ticket(&ticket(1), 7));
        let left = names(&q);
        assert_eq!(
            left.iter().filter(|n| is_tmp_name(n.as_bytes())).count(),
            20
        );
        for n in left.iter().filter(|n| is_tmp_name(n.as_bytes())) {
            assert_eq!(std::fs::read(q.join(n)).unwrap(), b"leftover");
        }
        assert!(left.contains(&name.format()));
    }

    /// A directory already holding the most entries takes no more.
    #[test]
    fn publication_into_a_full_directory_is_a_state_error() {
        let s = Scratch::new();
        let store = open(&s);
        let q = s.state().join("queue");
        std::fs::create_dir(&q).unwrap();
        for i in 0..MAX_ENTRIES {
            File::create(q.join(i.to_string())).unwrap();
        }
        let err = state_error(store.publish_ticket(&ticket(1), 7));
        assert!(matches!(err, StateError::Full { entries, .. } if entries == MAX_ENTRIES));
        assert_eq!(names(&q).len(), MAX_ENTRIES, "a temporary was left");
    }

    const HELPER: &str = "CORESLOT_STORE_PUBLISH_HELPER";

    /// The body of the pause-point test's helper process; without `HELPER` it does nothing.
    #[test]
    fn helper() {
        let Some(dir) = std::env::var_os(HELPER) else {
            return;
        };
        // A pause nobody releases fails the helper loudly instead of parking it.
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(30));
            eprintln!("helper: still paused after 30 s");
            std::process::exit(2);
        });
        let store = ok(Store::open(Path::new(&dir)));
        let _held = ok(store.publish_ticket(&ticket(64), 5));
        ok(store.bump_gen());
    }

    /// Each pause point sits at its step: the temporary is created, then locked, then written,
    /// and no final name exists before the rename; `gen` is bumped after it. Mutation: pass
    /// `publish.after-lock` before the lock is taken.
    #[cfg(feature = "testhooks")]
    #[test]
    fn the_pause_points_sit_at_their_steps() {
        use std::time::{Duration, Instant};
        /// The helper, killed when a failing test leaves it paused.
        struct Killed(std::process::Child);
        impl Drop for Killed {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let s = Scratch::new();
        drop(open(&s));
        let hooks = s.0.join("hooks");
        std::fs::create_dir(&hooks).unwrap();
        let points = [
            ("publish.after-create", "1 tmp, 0 final, empty, unlocked"),
            ("publish.after-lock", "1 tmp, 0 final, empty, locked"),
            ("publish.after-write", "1 tmp, 0 final, written, locked"),
            ("publish.before-rename", "1 tmp, 0 final, written, locked"),
            ("gen.before-bump", "0 tmp, 1 final, written, locked"),
        ];
        let pause = points.map(|(p, _)| p).join(",");
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "store::publish::tests::helper", "--nocapture"])
            .env(HELPER, s.state())
            .env("CORESLOT_TESTHOOK_DIR", &hooks)
            .env("CORESLOT_TESTHOOK_PAUSE", pause)
            .spawn()
            .unwrap();
        let mut child = Killed(child);
        let (q, pid) = (s.state().join("queue"), child.0.id());
        for (point, want) in points {
            let at = |s: &str| hooks.join(format!("{pid}.{point}.{s}"));
            let deadline = Instant::now() + Duration::from_secs(10);
            while !at("reached").exists() {
                assert!(Instant::now() < deadline, "{point} not reached");
                assert!(child.0.try_wait().unwrap().is_none(), "the helper exited");
                std::thread::sleep(Duration::from_millis(10));
            }
            let all = if q.exists() { names(&q) } else { Vec::new() };
            let (tmp, fin): (Vec<_>, Vec<_>) = all.iter().partition(|n| is_tmp_name(n.as_bytes()));
            let f = q.join(tmp.first().or(fin.first()).unwrap());
            let written = std::fs::metadata(&f).unwrap().len() > 0;
            let seen = format!(
                "{} tmp, {} final, {}, {}",
                tmp.len(),
                fin.len(),
                if written { "written" } else { "empty" },
                if locked(&f) { "locked" } else { "unlocked" }
            );
            assert_eq!(seen, want, "at {point}");
            if point == "gen.before-bump" {
                assert!(
                    !s.state().join("gen").exists(),
                    "gen bumped before its point"
                );
            }
            std::fs::write(at("go"), b"").unwrap();
        }
        // Replacing gen passes the publication points again, in the state directory.
        let deadline = Instant::now() + Duration::from_secs(10);
        while child.0.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "the helper did not exit");
            for (point, _) in &points[..4] {
                let reached = hooks.join(format!("{pid}.{point}.reached"));
                if reached.exists() {
                    std::fs::write(reached.with_extension("go"), b"").unwrap();
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(child.0.wait().unwrap().success());
        assert_eq!(ok(open(&s).r#gen()).n, 1);
    }
}
