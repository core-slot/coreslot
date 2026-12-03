//! Holds (PROTOCOL.md sections 7.4 and 12): the live and the dead ones, a hold's rewrite in
//! place, and its release.

use std::ffi::OsStr;
use std::fs::File;
use std::io::ErrorKind::{Interrupted, NotFound};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use coreslot_sys::fs::{Dir, OpenHow, stat_fd, try_lock_exclusive};

use crate::errors::{Op, StateError};
use crate::hooks::point;
use crate::spec::HoldName;
use crate::store::Store;
use crate::store::layout::{Entry, read_names};
use crate::store::policy::{FILE_MODE, Opened, Stray, bytes_of};
use crate::store::publish::HoldLock;
use crate::store::section::Section;
use crate::wire::bodies::Hold;
use crate::wire::strict::MAX_BODY_BYTES;

/// A live hold: its name, and its body, `None` when the body does not parse.
pub struct LiveHold {
    pub name: HoldName,
    pub body: Option<Hold>,
}

/// How many times, and how far apart, an owner tries to remove the entry it has just closed.
/// Another client's momentary probe may hold the lock at that instant and lets go within
/// microseconds; a description that outlives the owner's (a descendant still running) keeps the
/// entry, for reconciliation.
pub(crate) const OWN_TRIES: u32 = 8;
const OWN_PAUSE: Duration = Duration::from_micros(200);

fn how(write: bool) -> OpenHow {
    OpenHow {
        write,
        create_excl: false,
        append: false,
        mode: FILE_MODE,
    }
}

/// Probes the ticket or hold `f`, opened afresh: `true`, dead, when this description takes its
/// lock, so that no other holds it. The lock is released when the caller drops `f`.
pub(crate) fn probe(f: &File, path: &Path) -> Result<bool, StateError> {
    probe_named(f, || path.to_owned())
}

/// `probe`, with the path built only for an error.
pub(crate) fn probe_named(f: &File, path: impl FnOnce() -> PathBuf) -> Result<bool, StateError> {
    let dead = try_lock_exclusive(f.as_fd()).map_err(|e| Op::Flock.at(&path(), e))?;
    if dead {
        // A test pauses here, holding the lock, to stop the process in the middle of a probe.
        point("probe.locked");
    }
    Ok(dead)
}

impl Section<'_> {
    /// The holds in name order: the live ones, each with its body, `None` when it does not parse
    /// (its run rewrites it in place, so a read can be torn), and the names of the dead ones,
    /// which reconciliation removes. A hold is live while its probe fails. A name outside the
    /// grammar and a stray are neither, and a hold removed meanwhile is skipped.
    pub fn live_holds(&self) -> Result<(Vec<LiveHold>, Vec<HoldName>), StateError> {
        self.store.hold_listing()
    }
}

impl Store {
    /// The live holds as [`Section::live_holds`] lists them, read outside the section by a
    /// reader that must not enter it (`status`).
    pub fn live_holds_unlocked(&self) -> Result<Vec<LiveHold>, StateError> {
        Ok(self.hold_listing()?.0)
    }

    fn hold_listing(&self) -> Result<(Vec<LiveHold>, Vec<HoldName>), StateError> {
        let (mut live, mut dead) = (Vec::new(), Vec::new());
        let Some(d) = self.existing_dir(Entry::Holds)? else {
            return Ok((live, dead));
        };
        let dir = self.path.join(Entry::Holds.row().name);
        let mut files = read_names(&d, &dir)?;
        files.sort();
        for file in files {
            let Some(name) = HoldName::parse(file.as_bytes()) else {
                continue;
            };
            let mut o = match self.open_in(&d, Entry::Holds, &file, how(false)) {
                Ok(o) => o,
                Err(Stray::State(e)) => return Err(e),
                Err(_) => continue,
            };
            let body = o.read_body(MAX_BODY_BYTES);
            let body = body.map_err(|e| Op::Read.at(&dir.join(&file), e))?;
            if probe_named(&o.file, || dir.join(&file))? {
                dead.push(name);
                continue;
            }
            let body = Hold::decode(&body, &name).ok();
            live.push(LiveHold { name, body });
        }
        Ok((live, dead))
    }

    /// Unlinks the entry `name` of `e` (`queue/` or `holds/`) while holding its probe lock, only
    /// when the probe takes it, trying up to `tries` times; `false` when another description
    /// kept it locked.
    pub(crate) fn remove_if_dead(&self, e: Entry, name: &OsStr, tries: u32) -> Result<bool, Stray> {
        let d = self.existing_dir(e).map_err(Stray::State)?;
        self.remove_if_dead_in(&d.ok_or(Stray::Absent)?, e, name, tries)
    }

    /// `remove_if_dead` through `d`, the directory `e` as `existing_dir` checked it.
    pub(crate) fn remove_if_dead_in(
        &self,
        d: &Dir,
        e: Entry,
        name: &OsStr,
        tries: u32,
    ) -> Result<bool, Stray> {
        let path = || self.path.join(e.row().name).join(name);
        for t in 1..=tries {
            let o = self.open_in(d, e, name, how(false))?;
            let dead = try_lock_exclusive(o.file.as_fd());
            if dead.map_err(|err| Stray::State(Op::Flock.at(&path(), err)))? {
                point("remove.before-unlink");
                let unlinked = d.unlink(name);
                drop(o); // the probe lock is held across the unlink
                return match unlinked {
                    Err(e) if e.kind() != NotFound => Err(Stray::State(Op::Remove.at(&path(), e))),
                    _ => Ok(true),
                };
            }
            if t < tries {
                std::thread::sleep(OWN_PAUSE);
            }
        }
        Ok(false)
    }
}

impl HoldLock {
    /// Replaces the hold's body with `h` in place: the lock lives on the inode, so the file is
    /// never replaced. The whole body is one write at offset 0, padded with spaces to the length
    /// it replaces so that the file never shrinks; POSIX makes a write and a read of a regular
    /// file atomic with respect to each other. A body the encoder refuses writes nothing, and
    /// the old body stays.
    ///
    /// Before and after the write the hold's name must name the held file, still linked: else
    /// the state directory or the hold was replaced under its holder, a state error.
    pub fn rewrite(&self, store: &Store, h: &Hold) -> Result<(), StateError> {
        let path = store.path.join(Entry::Holds.row().name).join(&self.name);
        let w = self.named(store, &path, true)?;
        let len = usize::try_from(w.stat.size).unwrap_or(usize::MAX);
        let body = h.encode_padded(len.min(MAX_BODY_BYTES.saturating_add(1)));
        let refused = |m: crate::wire::strict::Malformed| {
            Op::Write.at(&path, format!("the hold's body is refused: {}", m.0))
        };
        let body = body.map_err(refused)?;
        loop {
            match w.file.write_at(&body, 0) {
                Ok(n) if n == body.len() => break,
                Ok(_) => return Err(Op::Write.at(&path, "the body was written in part")),
                Err(e) if e.kind() == Interrupted => continue,
                Err(e) => return Err(Op::Write.at(&path, e)),
            }
        }
        self.named(store, &path, false).map(drop)
    }

    /// The hold's name opened afresh, which must be the held file: still linked, and the same
    /// device and inode.
    fn named(&self, store: &Store, path: &Path, write: bool) -> Result<Opened, StateError> {
        let (held, held_dev) = stat_fd(self.fd.as_fd()).map_err(|e| Op::Fstat.at(path, e))?;
        if held.nlink == 0 {
            return Err(StateError::NotLinked {
                path: bytes_of(path),
            });
        }
        let other = || StateError::OtherInode {
            path: bytes_of(path),
        };
        let o = match store.open_entry(Entry::Holds, &self.name, how(write)) {
            Ok(o) => o,
            // The reference client said a hold it could not reopen as its own state error.
            Err(Stray::State(e)) => return Err(StateError::Rewrite(Box::new(e))),
            Err(Stray::Absent) => {
                let gone = Op::Open.at(path, "the held file's name is gone");
                return Err(StateError::Rewrite(Box::new(gone)));
            }
            Err(_) => return Err(other()),
        };
        let (_, dev) = stat_fd(o.file.as_fd()).map_err(|e| Op::Fstat.at(path, e))?;
        if (dev, o.stat.ino) != (held_dev, held.ino) {
            return Err(other());
        }
        Ok(o)
    }

    /// Releases the hold inside the section: closes the description that holds its lock, then
    /// unlinks the hold while holding its probe lock, only when the probe takes it. A hold a
    /// descendant still holds is kept for reconciliation, and one already gone is no error.
    pub fn release(self, s: &Section<'_>) -> Result<(), StateError> {
        let HoldLock { fd, name } = self;
        drop(fd);
        let path = s.store.path.join(Entry::Holds.row().name).join(&name);
        match s.store.remove_if_dead(Entry::Holds, &name, OWN_TRIES) {
            Ok(_) | Err(Stray::Absent) => Ok(()),
            Err(Stray::State(e)) => Err(e),
            Err(_) => Err(StateError::OtherInode {
                path: bytes_of(&path),
            }),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::spec::Mib;
    use crate::store::policy::tests::{Scratch, ok, open, state_error};
    use crate::store::publish::tests::{locked, names};
    use crate::store::section::tests::{alone, entered, hold};
    use std::os::fd::AsFd;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::PathBuf;
    use std::time::Duration;

    fn path_of(s: &Scratch, n: &HoldName) -> PathBuf {
        s.state().join("holds").join(n.format().unwrap())
    }

    /// A hold is live while its probe fails: a live hold whose body does not parse is listed
    /// with no body; one nothing locks is dead; strays and names outside the grammar are
    /// neither. Outside the section the live holds are the same. Mutation: list a hold whose
    /// probe takes the lock as live.
    #[test]
    fn live_and_dead_holds() {
        if !alone("store::holds::tests::live_and_dead_holds") {
            return;
        }
        let s = Scratch::new();
        let store = open(&s);
        let sec = entered(store.enter(Duration::ZERO));
        assert!(ok(sec.live_holds()).0.is_empty());
        let (n1, _l1) = ok(sec.publish_hold(&hold(0, 512)));
        let (n2, _l2) = ok(sec.publish_hold(&hold(1, 64)));
        let (n3, l3) = ok(sec.publish_hold(&hold(2, 64)));
        drop(l3);
        std::fs::write(path_of(&s, &n2), b"{\"torn").unwrap();
        let stray = path_of(&s, &hold_name(3));
        std::fs::write(&stray, b"{}").unwrap();
        std::fs::set_permissions(&stray, std::fs::Permissions::from_mode(0o622)).unwrap();
        std::fs::write(s.state().join("holds").join("junk"), b"{}").unwrap();
        let (live, dead) = ok(sec.live_holds());
        let shown: Vec<(HoldName, Option<Hold>)> =
            live.into_iter().map(|l| (l.name, l.body)).collect();
        assert_eq!(
            shown,
            [(n1.clone(), Some(hold(0, 512))), (n2.clone(), None)]
        );
        assert_eq!(dead, [n3]);
        let unlocked = ok(store.live_holds_unlocked());
        let unlocked: Vec<HoldName> = unlocked.into_iter().map(|l| l.name).collect();
        assert_eq!(unlocked, [n1, n2]);
    }

    /// A listing of N holds opens `holds/` once, not N + 1 times; so do a publication and a
    /// release. Mutation: open each hold through `open_entry`, which reopens `holds/`.
    #[test]
    fn holds_is_opened_once_per_listing() {
        let s = Scratch::new();
        let store = open(&s);
        let sec = entered(store.enter(Duration::ZERO));
        let _locks = [0, 1, 2].map(|i| ok(sec.publish_hold(&hold(i, 64))).1);
        let opened = || crate::store::DIRS.with(|n| n.replace(0));
        opened();
        let (_, lock) = ok(sec.publish_hold(&hold(3, 64)));
        let published = opened();
        assert_eq!(ok(sec.live_holds()).0.len(), 4);
        let listed = opened();
        ok(lock.release(&sec));
        assert_eq!([published, listed, opened()], [1, 1, 1]);
    }

    /// A listing refuses a `holds/` replaced since the last one, and a hold replaced by a
    /// symlink is a stray. Mutation: keep `holds/`'s descriptor from one listing to the next.
    #[test]
    fn a_replaced_holds_or_hold_is_refused() {
        let s = Scratch::new();
        let store = open(&s);
        let sec = entered(store.enter(Duration::ZERO));
        let (name, _lock) = ok(sec.publish_hold(&hold(0, 64)));
        assert_eq!(ok(sec.live_holds()).0.len(), 1);
        let (holds, moved) = (s.state().join("holds"), s.0.join("moved"));
        std::fs::rename(&holds, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &holds).unwrap();
        let err = state_error(sec.live_holds());
        assert!(matches!(err, StateError::Symlink { .. }), "{}", err.text());
        std::fs::remove_file(&holds).unwrap();
        std::fs::rename(&moved, &holds).unwrap();
        std::fs::rename(path_of(&s, &name), s.0.join("body")).unwrap();
        std::os::unix::fs::symlink(s.0.join("body"), path_of(&s, &name)).unwrap();
        assert!(matches!(ok(sec.live_holds()), (l, d) if l.is_empty() && d.is_empty()));
    }

    fn hold_name(offset: i64) -> HoldName {
        let h = hold(offset, 1);
        HoldName::new(h.start_ns, h.pid, 0, &h.label).unwrap()
    }

    /// A rewrite replaces the body in place: the same inode, still locked, padded so that the
    /// file never shrinks, and grown when the body is longer. A body the encoder refuses writes
    /// nothing and the old one stays. Mutation: rewrite by replacing the file.
    #[test]
    fn a_rewrite_is_in_place_and_never_shrinks() {
        let s = Scratch::new();
        let store = open(&s);
        let sec = entered(store.enter(Duration::ZERO));
        let mut long = hold(0, 512);
        long.typical_s = 123_456_789;
        let (name, lock) = ok(sec.publish_hold(&long));
        drop(sec);
        let p = path_of(&s, &name);
        let before = std::fs::metadata(&p).unwrap();
        let short = hold(0, 1);
        ok(lock.rewrite(&store, &short));
        let after = std::fs::metadata(&p).unwrap();
        assert_eq!((after.ino(), after.len()), (before.ino(), before.len()));
        assert!(locked(&p), "the rewrite lost the lock");
        let body = std::fs::read(&p).unwrap();
        assert_eq!(Hold::decode(&body, &name).ok(), Some(short));
        let padding = body.len() - body.trim_ascii_end().len();
        assert!(
            padding > 0 && body.trim_ascii_end().ends_with(b"}"),
            "not padded"
        );
        let mut longer = long.clone();
        longer.asked = Mib(4096);
        ok(lock.rewrite(&store, &longer));
        let body = std::fs::read(&p).unwrap();
        assert!(body.len() as u64 > before.len());
        assert_eq!(Hold::decode(&body, &name).ok(), Some(longer));
        let mut refused = long.clone();
        refused.target = Some(Mib(0));
        state_error(lock.rewrite(&store, &refused));
        assert_eq!(
            std::fs::read(&p).unwrap(),
            body,
            "a refused body was written"
        );
    }

    /// A hold whose name no longer names the held file is a state error and nothing is written:
    /// another file renamed over it, or the hold unlinked. Mutation: drop the check before the
    /// write.
    #[test]
    fn a_rewrite_at_a_changed_inode_is_a_state_error() {
        let s = Scratch::new();
        let store = open(&s);
        let sec = entered(store.enter(Duration::ZERO));
        let (name, lock) = ok(sec.publish_hold(&hold(0, 512)));
        drop(sec);
        let p = path_of(&s, &name);
        // The held file stays linked under another name; its name is another file's.
        std::fs::hard_link(&p, s.0.join("kept")).unwrap();
        let other = s.state().join("holds").join("other");
        std::fs::write(&other, b"other").unwrap();
        std::fs::rename(&other, &p).unwrap();
        let err = state_error(lock.rewrite(&store, &hold(0, 1)));
        assert!(
            matches!(err, StateError::OtherInode { .. }),
            "{}",
            err.text()
        );
        assert_eq!(std::fs::read(&p).unwrap(), b"other");
        assert_eq!(
            Hold::decode(&std::fs::read(s.0.join("kept")).unwrap(), &name).ok(),
            Some(hold(0, 512))
        );
        // Unlinked everywhere.
        std::fs::remove_file(s.0.join("kept")).unwrap();
        let err = state_error(lock.rewrite(&store, &hold(0, 1)));
        assert!(
            matches!(err, StateError::NotLinked { .. }),
            "{}",
            err.text()
        );
        std::fs::remove_file(&p).unwrap();
        state_error(lock.rewrite(&store, &hold(0, 1)));
    }

    /// A hold that cannot be opened for its rewrite is the reference client's own state error
    /// around the system's error. Skipped as root, who opens a mode-000 file. Mutation: return
    /// the open's error alone, and the prefix goes.
    #[test]
    fn a_hold_that_cannot_be_reopened_is_a_state_error() {
        if coreslot_sys::fs::real_uid() == 0 {
            return;
        }
        let s = Scratch::new();
        let store = open(&s);
        let sec = entered(store.enter(Duration::ZERO));
        let (name, lock) = ok(sec.publish_hold(&hold(0, 512)));
        drop(sec);
        let p = path_of(&s, &name);
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o0)).unwrap();
        let err = state_error(lock.rewrite(&store, &hold(0, 1))).error();
        let want = format!(
            "coreslot state error: open {}: permission denied",
            p.display()
        );
        assert_eq!(err, want);
    }

    /// A release closes the hold's lock and removes the hold under its probe lock; a hold
    /// another descriptor of the same description still locks (a descendant's) is kept, and one
    /// already gone is no error. Mutation: unlink without probing.
    #[test]
    fn a_release_removes_only_a_dead_hold() {
        if !alone("store::holds::tests::a_release_removes_only_a_dead_hold") {
            return;
        }
        let s = Scratch::new();
        let store = open(&s);
        let sec = entered(store.enter(Duration::ZERO));
        let (_, lock) = ok(sec.publish_hold(&hold(0, 512)));
        ok(lock.release(&sec));
        assert!(names(&s.state().join("holds")).is_empty());
        let (n2, lock) = ok(sec.publish_hold(&hold(1, 512)));
        let inherited = lock.as_fd().try_clone_to_owned().unwrap();
        ok(lock.release(&sec));
        assert!(path_of(&s, &n2).exists(), "a hold still locked was removed");
        drop(inherited);
        let (n3, lock) = ok(sec.publish_hold(&hold(3, 512)));
        std::fs::remove_file(path_of(&s, &n3)).unwrap();
        ok(lock.release(&sec));
        let (live, dead) = ok(sec.live_holds());
        assert!(live.is_empty());
        assert_eq!(dead, [n2]);
    }
}
