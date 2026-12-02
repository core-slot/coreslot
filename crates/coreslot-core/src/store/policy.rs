//! The filesystem policy (PROTOCOL.md section 4.2): what an entry of the state directory must be
//! before it is trusted, and the stray, an entry of a directory named for jobs that fails it.

use std::ffi::OsStr;
use std::fs::{File, Metadata};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use coreslot_sys::fs::{Dir, Kind, Stat, real_uid};

use crate::errors::StateError;
use crate::spec::{HoldName, TicketId};
use crate::store::layout::Entry;
use crate::wire::names::TicketName;

/// The state directory itself has no permission bit for group or others.
pub const STATE_DIR_CLOSED: u32 = 0o077;
/// Every entry below it is not writable by group or others.
pub const ENTRY_CLOSED: u32 = 0o022;
/// The mode of every directory a client creates.
pub const DIR_MODE: u32 = 0o700;
/// The mode of every file a client creates.
pub const FILE_MODE: u32 = 0o600;

/// An entry that passed the checks, opened, with what `fstat` said of the open file.
pub struct Opened {
    pub file: File,
    pub stat: Stat,
}

/// Why an entry was not opened.
pub enum Stray {
    /// No entry has the name.
    Absent,
    /// Asked to create it, and one exists.
    Exists,
    /// An entry of a directory named for jobs that fails the checks: ignored and counted, never
    /// opened, never removed.
    Stray,
    /// Anything else: the directory, a file of the layout, or the system.
    State(StateError),
}

/// The policy's checks on `st`, which describes `path`: the expected type and not a symlink,
/// the real user's, and no permission bit of `closed`.
///
/// On the state directory it is the control [`Store::open`](crate::store::Store::open) states.
/// On an entry below it, which no other user can reach, it stops no one: the type and the owner
/// are correctness (a file of the superuser's, left by a `sudo` run, is one this user cannot lock
/// or rewrite), and the group and world write bits are refused as PROTOCOL.md section 4.2 has it.
pub(crate) fn check(path: &Path, st: &Stat, want_dir: bool, closed: u32) -> Result<(), StateError> {
    let (path, uid, want) = (bytes_of(path), st.uid, real_uid());
    let mode = st.mode & 0o7777;
    Err(match (&st.kind, want_dir) {
        (Kind::Symlink, _) => StateError::Symlink { path },
        (Kind::Dir, true) | (Kind::File, false) if uid != want => {
            StateError::WrongOwner { path, uid, want }
        }
        (Kind::Dir, true) | (Kind::File, false) if mode & closed != 0 => {
            StateError::Mode { path, mode }
        }
        (Kind::Dir, true) | (Kind::File, false) => return Ok(()),
        _ => StateError::WrongType { path, want_dir },
    })
}

/// What the checks find wrong with the entry `st` describes; `None` when it passes them or could
/// not be examined.
pub(crate) fn fault(p: &Path, st: io::Result<Stat>, dir: bool, closed: u32) -> Option<StateError> {
    check(p, &st.ok()?, dir, closed).err()
}

pub(crate) fn bytes_of(path: &Path) -> Vec<u8> {
    path.as_os_str().as_bytes().to_vec()
}

/// The operation `op` on `path` that failed with `err`, said as the reference client's system
/// error: `open <path>: permission denied`.
pub(crate) fn io_error(op: &'static str, path: &Path, err: &io::Error) -> StateError {
    let text = err.to_string();
    let os = err.raw_os_error().map(|n| format!(" (os error {n})"));
    let reason = os.and_then(|os| text.strip_suffix(&os)).unwrap_or(&text);
    let mut chars = reason.chars();
    let first = chars.next().map(|c| c.to_lowercase().to_string());
    let detail = first.unwrap_or_default() + chars.as_str();
    StateError::Io {
        op,
        path: bytes_of(path),
        detail,
    }
}

pub(crate) fn unusable(path: &Path, detail: impl std::fmt::Display) -> StateError {
    let (path, detail) = (bytes_of(path), detail.to_string());
    StateError::Unusable { path, detail }
}

/// `fstat` of an open file, or `lstat` of a path, as the policy reads it.
pub(crate) fn stat_of(m: &Metadata) -> io::Result<Stat> {
    let t = m.file_type();
    let kind = match (t.is_file(), t.is_dir(), t.is_symlink()) {
        (true, ..) => Kind::File,
        (_, true, _) => Kind::Dir,
        (.., true) => Kind::Symlink,
        _ => Kind::Other,
    };
    let mtime_ns = m.mtime().checked_mul(1_000_000_000);
    let mtime_ns = mtime_ns.and_then(|s| s.checked_add(m.mtime_nsec()));
    Ok(Stat {
        uid: m.uid(),
        mode: m.mode(),
        ino: m.ino(),
        nlink: m.nlink(),
        kind,
        mtime_ns: mtime_ns.ok_or(io::ErrorKind::InvalidData)?,
        size: m.size(),
    })
}

pub(crate) fn stat_of_file(f: &File) -> io::Result<Stat> {
    stat_of(&f.metadata()?)
}

/// One component of a path: not empty, no `/`, not `.` or `..`.
pub(crate) fn is_entry_name(name: &OsStr) -> bool {
    let b = name.as_bytes();
    !b.is_empty() && !b.contains(&b'/') && b != b"." && b != b".."
}

/// `.tmp-` pid `-` seq, ten and six digits (PROTOCOL.md section 7.1).
pub(crate) fn is_tmp_name(name: &[u8]) -> bool {
    let digits = |b: &[u8], n: usize| b.len() == n && b.iter().all(u8::is_ascii_digit);
    let rest = name
        .strip_prefix(b".tmp-")
        .and_then(|r| r.split_at_checked(10));
    rest.is_some_and(|(pid, seq)| {
        digits(pid, 10) && seq.strip_prefix(b"-").is_some_and(|s| digits(s, 6))
    })
}

/// Whether `name` matches the grammar of the directory `e` names for jobs.
pub(crate) fn name_matches(e: Entry, name: &[u8]) -> bool {
    match e {
        Entry::Queue => TicketName::parse(name).is_some(),
        Entry::Holds => HoldName::parse(name).is_some(),
        _ => TicketId::parse(name).is_some(),
    }
}

/// Whether the entry `name` of `d`, the directory of `e`, is ignored: a name outside the
/// directory's grammar, or a stray. A sound temporary is not, nor an entry removed meanwhile.
pub(crate) fn is_ignored(d: &Dir, e: Entry, name: &OsStr) -> bool {
    let b = name.as_bytes();
    if !name_matches(e, b) && !is_tmp_name(b) {
        return true;
    }
    match d.stat_at(name) {
        Ok(st) => check(Path::new(name), &st, false, ENTRY_CLOSED).is_err(),
        Err(err) => err.kind() != io::ErrorKind::NotFound,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
pub(crate) mod tests {
    use super::*;
    use crate::store::{Ignored, Store};
    use coreslot_sys::fs::OpenHow;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A fresh directory under the system's temporary directory, removed when dropped. The state
    /// directory is `state dir` inside it, with a space as in `Application Support`.
    pub(crate) struct Scratch(pub(crate) PathBuf);

    impl Scratch {
        pub(crate) fn new() -> Scratch {
            static N: AtomicU32 = AtomicU32::new(0);
            let n = N.fetch_add(1, Ordering::Relaxed);
            let name = format!("coreslot-store-{}-{n}", std::process::id());
            let path = std::env::temp_dir().join(name);
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir(&path).unwrap();
            Scratch(path)
        }
        pub(crate) fn state(&self) -> PathBuf {
            self.0.join("state dir")
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub(crate) fn ok<T>(r: Result<T, StateError>) -> T {
        r.unwrap_or_else(|e| panic!("{}", e.text()))
    }

    pub(crate) fn open(s: &Scratch) -> Store {
        ok(Store::open(&s.state()))
    }

    /// Why opening `p` is refused.
    fn refused(p: &Path) -> &'static str {
        use StateError::*;
        match state_error(Store::open(p)) {
            Symlink { .. } => "symlink",
            WrongType { .. } => "type",
            Mode { .. } => "mode",
            NotAbsolute { .. } => "relative",
            _ => "other",
        }
    }

    pub(crate) fn state_error<T>(r: Result<T, StateError>) -> StateError {
        r.err().expect("no state error")
    }

    /// Places `kind` at `p`: "dir" or "file" with `mode`, "link" to the system's temporary
    /// directory, or "fifo".
    fn put(p: &Path, kind: &str, mode: u32) {
        match kind {
            "dir" => std::fs::create_dir(p).unwrap(),
            "file" => std::fs::write(p, b"{}").unwrap(),
            "link" => return symlink(std::env::temp_dir(), p).unwrap(),
            _ => {
                let made = std::process::Command::new("mkfifo").arg(p).status();
                return assert!(made.unwrap().success());
            }
        }
        chmod(p, mode);
    }

    fn chmod(p: &Path, mode: u32) {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn mode_of(p: &Path) -> u32 {
        std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o7777
    }

    fn how(create_excl: bool) -> OpenHow {
        OpenHow {
            write: create_excl,
            create_excl,
            append: false,
            mode: 0o666,
        }
    }

    fn opened(r: Result<Opened, Stray>) -> Opened {
        match r {
            Ok(o) => o,
            Err(Stray::State(e)) => panic!("{}", e.text()),
            Err(_) => panic!("not opened"),
        }
    }

    /// The control on the state directory, and the gentler rule below it. Mutation: check
    /// `0o022` on the state directory, so that 0750 opens.
    #[test]
    fn a_state_directory_open_to_group_or_others_is_refused() {
        let s = Scratch::new();
        drop(open(&s));
        for mode in [0o750, 0o705, 0o720, 0o701] {
            chmod(&s.state(), mode);
            let err = state_error(Store::open(&s.state()));
            assert!(matches!(err, StateError::Mode { mode: m, .. } if m == mode));
        }
        chmod(&s.state(), 0o700);
        put(&s.state().join("gen"), "file", 0o644);
        put(&s.state().join("queue"), "dir", 0o755);
        drop(open(&s));
    }

    /// Every way an entry of the layout, or the state directory, fails the checks is a state
    /// error when the directory is opened; a fifo does not block it.
    #[test]
    fn entries_that_fail_the_checks_are_state_errors() {
        for (name, kind, mode, want) in [
            ("queue", "link", 0, "symlink"),
            ("order", "link", 0, "symlink"),
            ("gen", "link", 0, "symlink"),
            ("config.toml", "link", 0, "symlink"),
            ("holds", "dir", 0o720, "mode"),
            ("admit.lock", "file", 0o620, "mode"),
            ("config.toml", "file", 0o602, "mode"),
            ("FORMAT", "dir", 0o700, "type"),
            ("cancel", "file", 0o600, "type"),
            ("gen", "fifo", 0, "type"),
        ] {
            let s = Scratch::new();
            drop(open(&s));
            if name == "admit.lock" {
                std::fs::remove_file(s.state().join(name)).unwrap();
            }
            put(&s.state().join(name), kind, mode);
            assert_eq!(refused(&s.state()), want, "{name} {kind}");
        }
        let s = Scratch::new();
        drop(open(&s));
        symlink(s.state(), s.0.join("link")).unwrap();
        assert_eq!(refused(&s.0.join("link")), "symlink");
        assert_eq!(refused(Path::new("relative/state")), "relative");
    }

    #[test]
    fn open_creates_the_directory_and_admit_lock_and_nothing_else() {
        let s = Scratch::new();
        let deep = s.0.join("a/b/state");
        drop(ok(Store::open(&deep)));
        for d in [s.0.join("a"), s.0.join("a/b"), deep.clone()] {
            assert_eq!(mode_of(&d), 0o700, "{}", d.display());
        }
        assert_eq!(std::fs::read_dir(&deep).unwrap().count(), 1);
        assert_eq!(mode_of(&deep.join("admit.lock")), 0o600);
        // A second open accepts what the first made and keeps admit.lock's inode.
        let ino = || std::fs::metadata(deep.join("admit.lock")).unwrap().ino();
        let before = ino();
        let store = ok(Store::open(&deep));
        assert_eq!((ino(), store.path()), (before, deep.as_path()));
        // A directory of the layout appears, mode 0700, when an operation first needs it.
        drop(ok(store.dir(Entry::Queue)));
        assert_eq!(mode_of(&deep.join("queue")), 0o700);
    }

    #[test]
    fn open_checks_the_filesystem_before_creating() {
        let s = Scratch::new();
        let mut checked = Vec::new();
        let mut refuse = |_: &Dir, p: &Path| {
            checked.push(p.to_path_buf());
            Err(StateError::RefusedFilesystem {
                path: bytes_of(p),
                kind: "test",
            })
        };
        let err = state_error(crate::store::open_with(
            &s.0.join("a/b/state"),
            true,
            &mut refuse,
        ));
        assert!(matches!(err, StateError::RefusedFilesystem { .. }));
        assert_eq!(checked, vec![s.0.clone()]);
        assert!(!s.0.join("a").exists(), "created on a refused filesystem");
    }

    /// A read-only open of a machine where nothing has run creates nothing and says so; of a
    /// directory that exists it checks what `open` checks and still creates nothing. Mutation:
    /// create the directory in the read-only path.
    #[test]
    fn a_read_only_open_creates_nothing() {
        let s = Scratch::new();
        assert!(ok(Store::open_read_only(&s.0.join("a/state"))).is_none());
        assert!(ok(Store::open_read_only(&s.state())).is_none());
        assert_eq!(
            std::fs::read_dir(&s.0).unwrap().count(),
            0,
            "created something"
        );
        put(&s.state(), "dir", 0o700);
        let store = ok(Store::open_read_only(&s.state())).expect("an existing directory");
        assert_eq!(
            (store.path(), store.count_ignored()),
            (s.state().as_path(), Ignored::default())
        );
        assert_eq!(
            std::fs::read_dir(s.state()).unwrap().count(),
            0,
            "created admit.lock"
        );
        chmod(&s.state(), 0o750);
        let err = state_error(Store::open_read_only(&s.state()));
        assert!(matches!(err, StateError::Mode { mode: 0o750, .. }));
        chmod(&s.state(), 0o700);
        put(&s.state().join("queue"), "link", 0);
        let err = state_error(Store::open_read_only(&s.state()));
        assert!(matches!(err, StateError::Symlink { .. }));
        assert!(matches!(
            state_error(Store::open_read_only(Path::new("rel"))),
            StateError::NotAbsolute { .. }
        ));
    }

    /// A name outside the table is no entry of this format, whatever it is; `needs.toml` is
    /// never checked, and `telemetry/` only by whoever records into it. Mutation: check every
    /// row when the directory is opened, `telemetry/` and `needs.toml` included.
    #[test]
    fn a_name_outside_the_table_is_ignored() {
        let s = Scratch::new();
        drop(open(&s));
        for (name, kind) in [("vmwait", "link"), ("telemetry", "link"), ("res", "dir")] {
            put(&s.state().join(name), kind, 0o777);
        }
        for name in ["yield.json", "notes.txt", "needs.toml"] {
            put(&s.state().join(name), "file", 0o666);
        }
        drop(open(&s));
    }

    /// Before FORMAT is read a client creates nothing: opening a directory a client of another
    /// format wrote, and reading it, leaves it as it was.
    #[test]
    fn open_and_reading_under_another_format_add_nothing() {
        let s = Scratch::new();
        put(&s.state(), "dir", 0o700);
        put(&s.state().join("admit.lock"), "file", 0o600);
        std::fs::write(s.state().join("FORMAT"), b"coreslot-protocol 9\n").unwrap();
        let store = open(&s);
        assert!(store.names(Entry::Queue).ok().unwrap().is_empty());
        assert_eq!(store.count_ignored(), Ignored::default());
        let r = store.open_entry(Entry::Cancel, OsStr::new("x"), how(false));
        assert!(matches!(r, Err(Stray::Absent)));
        assert_eq!(std::fs::read_dir(s.state()).unwrap().count(), 2);
    }

    #[test]
    fn open_entry_creates_private_files_and_reads_them_back() {
        let s = Scratch::new();
        let store = open(&s);
        let id = OsStr::new("01791720000000000000-0000004712-000001");
        let o = opened(store.open_entry(Entry::Cancel, id, how(true)));
        assert_eq!(
            o.stat.mode & 0o777,
            0o600,
            "the policy's mode, not the caller's"
        );
        let again = store.open_entry(Entry::Cancel, id, how(true));
        assert!(matches!(again, Err(Stray::Exists)));
        assert_eq!(
            opened(store.open_entry(Entry::Cancel, id, how(false)))
                .stat
                .ino,
            o.stat.ino
        );
        assert_eq!(mode_of(&s.state().join("cancel")), 0o700);
        // A file of the layout is opened by its row, with no entry name.
        drop(opened(store.open_entry(
            Entry::Gen,
            OsStr::new(""),
            how(true),
        )));
        drop(opened(store.open_entry(
            Entry::Gen,
            OsStr::new(""),
            how(false),
        )));
        for (e, name) in [
            (Entry::Gen, "gen"),
            (Entry::Queue, "../gen"),
            (Entry::Queue, ""),
        ] {
            let r = store.open_entry(e, OsStr::new(name), how(false));
            assert!(matches!(r, Err(Stray::State(_))), "{name:?}");
        }
        let r = store.open_entry(Entry::Holds, OsStr::new("x"), how(false));
        assert!(matches!(r, Err(Stray::Absent)));
        assert!(!s.state().join("holds").exists(), "a read created holds/");
        // A fifo at a file of the layout is a state error, and opening it does not block.
        put(&s.state().join("degraded"), "fifo", 0);
        let r = store.open_entry(Entry::Degraded, OsStr::new(""), how(false));
        assert!(matches!(r, Err(Stray::State(StateError::WrongType { .. }))));
    }

    /// A stray is ignored and counted like a malformed body, never opened and never removed.
    /// In each directory named for jobs: one good entry, and one stray per way the checks can
    /// fail under a name of the directory's grammar, and one under a temporary's name. Mutation:
    /// count only the names outside the grammar, skipping the checks.
    #[test]
    fn strays_are_counted_never_opened_never_removed() {
        let s = Scratch::new();
        let store = open(&s);
        let mut strays = Vec::new();
        for (dir, e, display) in [
            ("queue", Entry::Queue, "-label"),
            ("holds", Entry::Holds, "-stray"),
            ("cancel", Entry::Cancel, ""),
            ("quiet", Entry::Quiet, ""),
        ] {
            let d = s.state().join(dir);
            put(&d, "dir", 0o700);
            let name = |seq| format!("01791720600000000000-0000004800-{seq:06}{display}");
            put(&d.join(name(1)), "file", 0o600);
            drop(opened(store.open_entry(
                e,
                OsStr::new(&name(1)),
                how(false),
            )));
            for (n, kind, mode) in [
                (name(901), "link", 0),
                (name(902), "dir", 0o700),
                (name(903), "file", 0o620),
                (".tmp-0000004800-000904".into(), "link", 0),
            ] {
                put(&d.join(&n), kind, mode);
                for create in [false, true] {
                    let r = store.open_entry(e, OsStr::new(&n), how(create));
                    assert!(matches!(r, Err(Stray::Stray)), "{dir}/{n}");
                }
                strays.push(d.join(n));
            }
        }
        // A sound temporary is neither listed nor counted; a name outside the grammar is counted.
        put(
            &s.state().join("queue/.tmp-0000004800-000905"),
            "file",
            0o600,
        );
        put(&s.state().join("cancel/notes.txt"), "file", 0o600);
        let want = Ignored {
            queue: 4,
            holds: 4,
            cancel: 5,
            start: 0,
            order: 0,
        };
        assert_eq!(store.count_ignored(), want, "a stray mark is not counted");
        assert!(
            strays.iter().all(|p| std::fs::symlink_metadata(p).is_ok()),
            "one went"
        );
        drop(open(&s));
    }

    /// The directories themselves keep the state-error rule.
    #[test]
    fn a_stray_directory_is_a_state_error() {
        let s = Scratch::new();
        let store = open(&s);
        put(&s.state().join("queue"), "link", 0);
        let symlink = |e| matches!(e, StateError::Symlink { .. });
        assert!(symlink(state_error(store.names(Entry::Queue))));
        assert!(symlink(state_error(store.dir(Entry::Queue))));
        let name = OsStr::new("01791720000000000000-0000004800-000001");
        let r = store.open_entry(Entry::Queue, name, how(false));
        assert!(matches!(r, Err(Stray::State(StateError::Symlink { .. }))));
    }

    /// A directory or a file of the layout that cannot be opened is the system's error on it, as
    /// the reference client printed it. Skipped as root, who opens a mode-000 entry. Mutation:
    /// build it with `unusable` again, and both rows redden.
    #[test]
    fn an_entry_that_cannot_be_opened_is_the_systems_error() {
        if real_uid() == 0 {
            return;
        }
        let (s, mode) = (Scratch::new(), |m| std::fs::Permissions::from_mode(m));
        let store = open(&s);
        ok(store.dir(Entry::Queue));
        let (queue, r#gen) = (s.state().join("queue"), s.state().join("gen"));
        std::fs::write(&r#gen, "1\n").unwrap();
        for p in [&queue, &r#gen] {
            std::fs::set_permissions(p, mode(0)).unwrap();
        }
        let got = [
            state_error(store.names(Entry::Queue)).text(),
            state_error(store.r#gen()).text(),
        ];
        std::fs::set_permissions(&queue, mode(0o700)).unwrap();
        let want = [&queue, &r#gen].map(|p| format!("open {}: permission denied", p.display()));
        assert_eq!(got, want);
    }

    #[test]
    fn the_temporary_grammar() {
        assert!(is_tmp_name(b".tmp-0000004800-000904"));
        for bad in [
            ".tmp-4800-904",
            ".tmp-0000004800-0009040",
            ".tmp-00000048x0-000904",
        ] {
            assert!(!is_tmp_name(bad.as_bytes()), "{bad}");
        }
    }
}
