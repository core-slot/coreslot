//! An admitted run's grant: its hold, held until the run ends, and its release (PROTOCOL.md
//! section 12.3).

use std::ffi::OsStr;
use std::fs::File;
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::time::Duration;

use crate::engine::Engine;
use crate::engine::decide::How;
use crate::errors::StateError;
use crate::spec::{HoldName, Mib, WallNs};
use crate::store::Store;
use crate::store::layout::Entry;
use crate::store::policy::{bytes_of, unusable};
use crate::store::publish::HoldLock;
use crate::store::section::Busy;
use crate::store::side::Job;

/// How long a release waits to enter the section to remove its hold.
const RELEASE_WAIT: Duration = Duration::from_secs(2);

/// An admitted run's grant: its hold's lock, which keeps the hold live for the run and its
/// descendants, and how it was admitted.
pub struct Grant<'e> {
    pub hold: HoldLock,
    pub name: HoldName,
    pub how: How,
    pub need: Mib,
    pub arrival_ns: WallNs,
    pub(crate) engine: &'e Engine,
}

/// How the run ended. Release reads none of it: the run's log line is its command's.
pub struct RunEnd {}

impl Grant<'_> {
    /// Releases the hold after its run (PROTOCOL.md section 12.3). A hold whose name no longer
    /// names the held file is a state error: its lock is dropped and nothing is written into the
    /// state directory as it now exists. Otherwise the lock is dropped, and in a section entered
    /// within 2 s, after reconciling when that is due, the hold's marks go, the hold goes while no
    /// descendant holds it, and `gen` is bumped; a section held that long leaves them to
    /// reconciliation.
    pub fn release(self, _end: &RunEnd) -> Result<(), StateError> {
        let store = self.engine.store();
        let file = self.hold.name().to_owned();
        held(store, &self.hold, &file)?;
        drop(self.hold);
        let sec = match store.enter(RELEASE_WAIT) {
            Ok(sec) => sec,
            Err(Busy::State(e)) => return Err(e),
            Err(_) => return Ok(()),
        };
        sec.reconcile()?;
        let marks = sec.remove_side_files(Job::Released(&self.name));
        let removed = sec.remove(Entry::Holds, &file);
        marks.and(removed).and(sec.bump_gen())
    }
}

/// Checks that the hold's name `file` still names the held file: the held file is linked, and
/// the path exists with its device and inode. It stops a holder whose state directory, or its
/// hold, was removed or replaced under it from removing another file by that name or writing
/// into a directory it never read; its anchor is `fstat` of the hold's own descriptor, which no
/// change to the directory moves.
fn held(store: &Store, hold: &HoldLock, file: &OsStr) -> Result<(), StateError> {
    let path = store.path().join(Entry::Holds.row().name).join(file);
    let fd = hold.as_fd().try_clone_to_owned();
    let held = fd.and_then(|fd| File::from(fd).metadata());
    let held = held.map_err(|e| unusable(&path, e))?;
    if held.nlink() == 0 {
        let path = bytes_of(&path);
        return Err(StateError::NotLinked { path });
    }
    match std::fs::symlink_metadata(&path) {
        Ok(at) if (at.dev(), at.ino()) == (held.dev(), held.ino()) => Ok(()),
        _ => Err(StateError::OtherInode {
            path: bytes_of(&path),
        }),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::engine::ticket::tests::{admitted, engine, enqueue, step};
    use crate::store::policy::tests::Scratch;

    /// Every path under `dir`, in order.
    fn listing(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                out.extend(listing(&p));
            }
            out.push(p);
        }
        out.sort();
        out
    }

    /// A holder whose state directory was removed, or removed and recreated, under it finds out
    /// at release: its hold is no longer linked, a state error, and nothing is written into the
    /// directory as it now exists. Mutation: release without the identity check.
    #[test]
    fn release_after_the_state_directory_was_replaced_writes_nothing() {
        for recreate in [false, true] {
            let s = Scratch::new();
            let e = engine(&s, "");
            let mut t = enqueue(&e, 384, 0);
            let g = admitted(step(&mut t, 0));
            std::fs::remove_dir_all(s.state()).unwrap();
            if recreate {
                std::fs::create_dir(s.state()).unwrap();
            }
            let before = listing(&s.0);
            let got = g.release(&RunEnd {});
            assert!(
                matches!(got, Err(StateError::NotLinked { .. })),
                "{recreate}"
            );
            assert_eq!(listing(&s.0), before, "recreated {recreate}");
        }
    }

    /// A hold whose file was replaced under its holder, still linked elsewhere, is a state error,
    /// and the file at its name is left for reconciliation:
    /// release never removes a hold by a path that names another file. Mutation: release without
    /// the identity check, and the file is removed.
    #[test]
    fn release_after_the_hold_was_replaced_leaves_it() {
        let s = Scratch::new();
        let e = engine(&s, "");
        let mut t = enqueue(&e, 256, 0);
        let g = admitted(step(&mut t, 0));
        let path = e.store().path().join("holds").join(g.hold.name());
        // The held file stays linked under another name, so its path names another file.
        std::fs::hard_link(&path, path.with_extension("old")).unwrap();
        let new = path.with_extension("new");
        std::fs::write(&new, b"").unwrap();
        std::fs::rename(&new, &path).unwrap();
        let got = g.release(&RunEnd {});
        assert!(matches!(got, Err(StateError::OtherInode { .. })));
        assert!(path.exists(), "the replaced hold was removed");
    }
}
