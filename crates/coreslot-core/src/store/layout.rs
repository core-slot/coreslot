//! The state directory's layout (PROTOCOL.md section 4.4): one table of every name a client of
//! this format reads or writes. A top-level name outside it is ignored.

use std::ffi::OsString;
use std::path::Path;

use coreslot_sys::fs::Dir;

use crate::errors::StateError;
use crate::store::policy::{bytes_of, unusable};

/// The most entries one directory of the layout may hold.
pub const MAX_ENTRIES: usize = 65_536;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry {
    Format,
    AdmitLock,
    Gen,
    WatchJson,
    TrimJson,
    WatchMode,
    Degraded,
    Queue,
    Holds,
    Cancel,
    Start,
    Order,
    Quiet,
    NoStop,
    Log,
    Telemetry,
    Config,
    Needs,
}

/// One entry of the layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Row {
    pub entry: Entry,
    /// The name in the state directory.
    pub name: &'static str,
    pub dir: bool,
    /// Whose the entry's items are: a directory's entries named for a ticket or a hold, or, for
    /// `trim.json`, its keys. An item of a directory with this column is a stray when it fails
    /// the policy's checks, never a state error.
    pub per_job: Option<PerJob>,
    /// The entries are live while their lock is held, so liveness is decided by probing it.
    pub lock_carrying: bool,
    /// `doctor --reset` keeps it.
    pub reset_keeps: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PerJob {
    OfTicket,
    OfHold,
    /// Named by the id of a ticket or of a hold.
    OfEither,
}

impl Entry {
    /// The entry's row: the table itself, so that every entry has exactly one.
    pub const fn row(self) -> Row {
        use Entry::*;
        use PerJob::*;
        const T: bool = true;
        const F: bool = false;
        // (name, dir, per_job, lock_carrying, reset_keeps)
        let (name, dir, per_job, lock_carrying, reset_keeps) = match self {
            Format => ("FORMAT", F, None, F, F),
            AdmitLock => ("admit.lock", F, None, F, T),
            Gen => ("gen", F, None, F, F),
            WatchJson => ("watch.json", F, None, F, F),
            TrimJson => ("trim.json", F, Some(OfHold), F, F),
            WatchMode => ("watch-mode", F, None, F, F),
            Degraded => ("degraded", F, None, F, F),
            Queue => ("queue", T, Some(OfTicket), T, F),
            Holds => ("holds", T, Some(OfHold), T, F),
            Cancel => ("cancel", T, Some(OfTicket), F, F),
            Start => ("start", T, Some(OfTicket), F, F),
            Order => ("order", T, Some(OfTicket), F, F),
            Quiet => ("quiet", T, Some(OfEither), F, F),
            NoStop => ("nostop", T, Some(OfEither), F, F),
            Log => ("log", T, None, F, T),
            Telemetry => ("telemetry", T, None, F, T),
            Config => ("config.toml", F, None, F, T),
            Needs => ("needs.toml", F, None, F, T),
        };
        Row {
            entry: self,
            name,
            dir,
            per_job,
            lock_carrying,
            reset_keeps,
        }
    }

    /// A directory whose entries are named for a job: one that fails the checks is a stray.
    pub(crate) fn holds_strays(self) -> bool {
        let row = self.row();
        row.dir && row.per_job.is_some()
    }
}

/// Every entry of the layout, in the order of PROTOCOL.md section 4.4.
pub const LAYOUT: &[Row] = &[
    Entry::Format.row(),
    Entry::AdmitLock.row(),
    Entry::Gen.row(),
    Entry::WatchJson.row(),
    Entry::TrimJson.row(),
    Entry::WatchMode.row(),
    Entry::Queue.row(),
    Entry::Holds.row(),
    Entry::Cancel.row(),
    Entry::Start.row(),
    Entry::Order.row(),
    Entry::Quiet.row(),
    Entry::NoStop.row(),
    Entry::Degraded.row(),
    Entry::Log.row(),
    Entry::Telemetry.row(),
    Entry::Config.row(),
    Entry::Needs.row(),
];

/// The names of the directory `d` (at `path`), reading at most one more than `MAX_ENTRIES`; a
/// directory holding more than that is a state error.
pub(crate) fn read_names(d: &Dir, path: &Path) -> Result<Vec<OsString>, StateError> {
    let names = d.names(MAX_ENTRIES).map_err(|e| unusable(path, e))?;
    if names.len() > MAX_ENTRIES {
        let (path, entries) = (bytes_of(path), names.len());
        return Err(StateError::Full { path, entries });
    }
    Ok(names)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::store::policy::tests::{Scratch, open, state_error};

    #[test]
    fn every_entry_has_one_row_and_one_name() {
        assert_eq!(LAYOUT.len(), 18);
        for (i, a) in LAYOUT.iter().enumerate() {
            assert_eq!(a.entry.row(), *a);
            for b in &LAYOUT[i + 1..] {
                assert!(a.entry != b.entry && a.name != b.name, "{a:?} and {b:?}");
            }
        }
        // What format 8 no longer has is not in the table: such a name is ignored.
        for gone in ["vmwait", "yield.json", "res"] {
            assert!(LAYOUT.iter().all(|r| r.name != gone), "{gone}");
        }
    }

    /// Only the job's own entries carry locks, and a reset keeps the format-stable file, the
    /// configuration and the logs. Mutation: mark admit.lock lock-carrying, which would make a
    /// reset inside the section probe its own lock.
    #[test]
    fn the_columns() {
        let pick = |f: fn(&Row) -> bool| -> String {
            let names: Vec<&str> = LAYOUT.iter().filter(|r| f(r)).map(|r| r.name).collect();
            names.join(" ")
        };
        assert_eq!(pick(|r| r.lock_carrying), "queue holds");
        let kept = "admit.lock log telemetry config.toml needs.toml";
        assert_eq!(pick(|r| r.reset_keeps), kept);
        let strays = "queue holds cancel start order quiet nostop";
        assert_eq!(pick(|r| r.dir && r.per_job.is_some()), strays);
        assert_eq!(
            pick(|r| r.per_job == Some(PerJob::OfHold)),
            "trim.json holds"
        );
    }

    /// A directory holds at most 65,536 entries; a reader sees the 65,537th and refuses.
    /// Mutation: refuse only above `MAX_ENTRIES + 1`, or at `MAX_ENTRIES`.
    #[test]
    fn a_65537th_entry_is_a_state_error() {
        let s = Scratch::new();
        let store = open(&s);
        let queue = s.state().join("queue");
        std::fs::create_dir(&queue).unwrap();
        for i in 0..MAX_ENTRIES {
            std::fs::File::create(queue.join(i.to_string())).unwrap();
        }
        assert_eq!(store.names(Entry::Queue).ok().unwrap().len(), MAX_ENTRIES);
        std::fs::File::create(queue.join("one more")).unwrap();
        let err = state_error(store.names(Entry::Queue));
        assert!(matches!(err, StateError::Full { entries, .. } if entries == MAX_ENTRIES + 1));
        // A directory over the limit counts nothing: its listing reports the state error.
        assert_eq!(store.count_ignored().queue, 0);
    }
}
