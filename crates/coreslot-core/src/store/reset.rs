//! `doctor --reset` (PROTOCOL.md section 4.4): the state directory recreated as this format,
//! whatever format it named, when nothing in it is live.

use std::ffi::{OsStr, OsString};
use std::io::ErrorKind::NotFound;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::Duration;

use coreslot_sys::fs::{Dir, Kind, OpenHow};

use crate::errors::{Op, StateError};
use crate::store::Store;
use crate::store::holds::probe_named;
use crate::store::layout::{Entry, LAYOUT, MAX_ENTRIES, read_names};
use crate::store::policy::{FILE_MODE, Stray, name_matches};
use crate::store::section::Busy;

/// How long a reset waits for the section.
const RESET_WAIT: Duration = Duration::from_secs(1);

/// What an older format may have left, which this format never reads and a reset removes.
const LEFTOVERS: [&str; 4] = ["vmwait", "yield.json", "res", "watch-mode"];

/// How deep a leftover directory is removed.
const MAX_DEPTH: u32 = 8;

/// What a reset that went ahead did. The removal is best effort: `left` holds what could not be
/// removed, every other entry having been removed all the same.
pub struct ResetOutcome {
    pub removed: usize,
    pub left: Vec<StateError>,
}

pub enum ResetRefused {
    /// The tickets and holds some description still locks; nothing was removed or written.
    Live(Vec<OsString>),
    /// Another client held the section for the whole wait.
    SectionHeld,
    State(StateError),
}

impl Store {
    /// Inside the section, when no ticket or hold is locked by anyone: removes every entry of
    /// the directories named for jobs, strays and temporaries included, the shared files the
    /// layout does not keep, and the names an older format may have left (`vmwait/`,
    /// `yield.json`, `res/`); then writes `FORMAT` naming this format. It keeps `admit.lock`,
    /// `config.toml`, `needs.toml`, `log/` and `telemetry/` whatever `FORMAT` named, and leaves
    /// the temporaries of the state directory and every name it does not know. A refusal
    /// writes nothing.
    pub fn reset(&self) -> Result<ResetOutcome, ResetRefused> {
        use ResetRefused::State;
        let sec = match self.enter_to_reset(RESET_WAIT) {
            Ok(sec) => sec,
            Err(Busy::Held) => return Err(ResetRefused::SectionHeld),
            Err(Busy::State(e)) => return Err(State(e)),
            Err(Busy::OtherFormat(_)) => {
                return Err(State(Op::Read.at(&self.path, "FORMAT read on entry")));
            }
        };
        let mut listed = Vec::new();
        for row in LAYOUT.iter().filter(|r| r.dir && r.per_job.is_some()) {
            if let Some(d) = self.existing_dir(row.entry).map_err(State)? {
                let path = self.path.join(row.name);
                let names = read_names(&d, &path).map_err(State)?;
                listed.push((row.entry, d, path, names));
            }
        }
        let mut live = Vec::new();
        for (e, d, path, names) in listed.iter().filter(|l| l.0.row().lock_carrying) {
            for name in names.iter().filter(|n| name_matches(*e, n.as_bytes())) {
                let how = OpenHow {
                    write: false,
                    create_excl: false,
                    append: false,
                    mode: FILE_MODE,
                };
                let o = match self.open_in(d, *e, name, how) {
                    Ok(o) => o,
                    Err(Stray::State(err)) => return Err(State(err)),
                    Err(_) => continue, // gone, or a stray no client owns
                };
                if !probe_named(&o.file, || path.join(name)).map_err(State)? {
                    live.push(name.clone());
                }
            }
        }
        if !live.is_empty() {
            return Err(ResetRefused::Live(live));
        }
        sec.mark_holder().map_err(State)?;
        let mut done = ResetOutcome {
            removed: 0,
            left: Vec::new(),
        };
        for (_, d, path, names) in &listed {
            for name in names {
                done.remove(d, path, name, 0);
            }
        }
        let files = LAYOUT.iter().filter(|r| !r.dir && !r.reset_keeps);
        let files = files.filter(|r| r.entry != Entry::Format).map(|r| r.name);
        for name in files.chain(LEFTOVERS) {
            done.remove(&self.root, &self.path, OsStr::new(name), MAX_DEPTH);
        }
        if let Err(e) = self.write_format() {
            done.left.push(e);
        }
        Ok(done)
    }
}

impl ResetOutcome {
    /// Removes the entry `name` of `d`, at `path`, counting it, or keeping why it could not be.
    /// A directory is emptied `depth` levels down; at 0 only an empty one goes.
    fn remove(&mut self, d: &Dir, path: &Path, name: &OsStr, depth: u32) {
        match remove_tree(d, name, depth) {
            Ok(true) => self.removed += 1,
            Ok(false) => {}
            Err(e) => self.left.push(Op::Remove.at(&path.join(name), e)),
        }
    }
}

/// Removes `name` from `d`, a directory with what it holds up to `depth` levels down; `false`
/// when it does not exist.
fn remove_tree(d: &Dir, name: &OsStr, depth: u32) -> std::io::Result<bool> {
    let st = match d.stat_at(name) {
        Err(e) if e.kind() == NotFound => return Ok(false),
        st => st?,
    };
    if !matches!(st.kind, Kind::Dir) {
        d.unlink(name)?;
        return Ok(true);
    }
    if let Some(below) = depth.checked_sub(1) {
        let sub = d.subdir(name)?;
        for n in sub.names(MAX_ENTRIES)? {
            remove_tree(&sub, &n, below)?;
        }
    }
    d.rmdir(name)?;
    Ok(true)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::store::policy::tests::{Scratch, ok, open};
    use crate::store::publish::tests::{names, ticket};
    use crate::store::section::tests::{alone, entered, hold};
    use crate::store::side::tests::{hold_name, id};
    use std::os::unix::fs::MetadataExt;

    /// Every name below `dir`, with its contents, depth first.
    fn tree(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let mut all = Vec::new();
        for n in names(dir) {
            let p = dir.join(&n);
            if p.is_dir() && !p.is_symlink() {
                all.push((format!("{n}/"), Vec::new()));
                let below = tree(&p).into_iter().map(|(m, b)| (format!("{n}/{m}"), b));
                all.extend(below);
            } else {
                all.push((n, std::fs::read(&p).unwrap_or_default()));
            }
        }
        all
    }

    fn write(s: &Scratch, rel: &str) {
        let p = s.state().join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b"{}").unwrap();
    }

    /// A reset of a directory that says format 7 removes the entries of the directories of jobs
    /// (dead ones, a stray, a temporary), the shared files and the leftovers of the older
    /// format, writes format 8, and keeps `admit.lock`'s inode, the configuration, the run log
    /// and telemetry, a temporary of the state directory and a name it does not know. It opens
    /// each of the seven directories of jobs once. Mutations: remove `log/`; probe each ticket and
    /// hold through `open_entry`, which reopens its directory.
    #[test]
    fn a_reset_recreates_format_8_and_keeps_the_logs() {
        let s = Scratch::new();
        let store = open(&s);
        let gone = hold_name(0).format().unwrap();
        let (t, h) = (id(1).format(), id(2).format());
        let removed = [
            format!("queue/{t}"),
            "queue/.tmp-0000004711-000001".into(),
            format!("holds/{gone}"),
            format!("cancel/{t}"),
            format!("start/{t}"),
            format!("order/{t}"),
            format!("quiet/{h}"),
            format!("nostop/{h}"),
            "gen".into(),
            "watch.json".into(),
            "trim.json".into(),
            "watch-mode".into(),
            "settings".into(),
            "degraded".into(),
            "vmwait/x".into(),
            "yield.json".into(),
            "res/a/b".into(),
        ];
        let kept = [
            "config.toml",
            "needs.toml",
            "log/runs.jsonl",
            "telemetry/samples.jsonl",
            ".tmp-1-000001",
            "notes.txt",
        ];
        for rel in removed.iter().map(String::as_str).chain(kept) {
            write(&s, rel);
        }
        let queue = s.state().join("queue");
        std::os::unix::fs::symlink(s.state().join("admit.lock"), queue.join(id(3).format()))
            .unwrap();
        std::fs::write(s.state().join("FORMAT"), "coreslot-protocol 7\n").unwrap();
        let lock = std::fs::metadata(s.state().join("admit.lock"))
            .unwrap()
            .ino();

        crate::store::DIRS.with(|n| n.set(0));
        let done = store.reset().ok().unwrap();
        assert_eq!(crate::store::DIRS.with(|n| n.get()), 7);
        assert!(done.left.is_empty(), "{:?}", done.left.len());
        assert_eq!(done.removed, 18);
        let mut want: Vec<String> = kept.iter().map(|k| k.to_string()).collect();
        want.extend(["FORMAT", "admit.lock", "log/", "telemetry/"].map(String::from));
        let dirs = [
            "queue/", "holds/", "cancel/", "start/", "order/", "quiet/", "nostop/",
        ];
        want.extend(dirs.map(String::from));
        want.sort();
        let got: Vec<String> = tree(&s.state()).into_iter().map(|(n, _)| n).collect();
        assert_eq!(got, want);
        let format = std::fs::read(s.state().join("FORMAT")).unwrap();
        assert_eq!(format, b"coreslot-protocol 8\n");
        let after = std::fs::metadata(s.state().join("admit.lock"))
            .unwrap()
            .ino();
        assert_eq!(after, lock, "admit.lock was replaced");
        let body = std::fs::read(s.state().join("admit.lock")).unwrap();
        let holder = format!(r#"{{"pid":{},"#, std::process::id());
        assert!(
            body.starts_with(holder.as_bytes()),
            "the reset is not named"
        );
    }

    /// A live ticket or hold refuses the reset, which then removes and writes nothing, not even
    /// `admit.lock`'s holder; a section held throughout refuses it too. Mutation: refuse only
    /// for a live hold.
    #[test]
    fn a_reset_with_anything_live_removes_nothing() {
        if !alone("store::reset::tests::a_reset_with_anything_live_removes_nothing") {
            return;
        }
        let s = Scratch::new();
        let store = open(&s);
        let sec = entered(store.enter(Duration::ZERO));
        let (tn, _t) = ok(store.publish_ticket(&ticket(1), 7));
        let (hn, h) = ok(sec.publish_hold(&hold(0, 64)));
        assert!(ok(store.publish_request(Entry::Cancel, &tn.id, b"{}")));
        assert!(matches!(store.reset(), Err(ResetRefused::SectionHeld)));
        drop(sec);
        std::fs::write(s.state().join("admit.lock"), b"").unwrap();
        let before = tree(&s.state());
        let live = |r| match r {
            Err(ResetRefused::Live(names)) => names,
            _ => panic!("not refused as live"),
        };
        let (t, hn) = (
            OsString::from(tn.format()),
            OsString::from(hn.format().unwrap()),
        );
        assert_eq!(live(store.reset()), [t.clone(), hn]);
        drop(h);
        assert_eq!(live(store.reset()), [t]);
        assert_eq!(tree(&s.state()), before);
    }
}
