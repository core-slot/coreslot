//! Files and locks under the state directory. Every descriptor is opened relative to a directory
//! descriptor, never through a symlink in its last component, and close-on-exec from its creation.
//! A lock is released only by closing its descriptor: there is no unlock call.

use std::ffi::{CStr, OsStr, OsString};
use std::fs::File;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use rustix::fs::{self as rfs, AtFlags, FileType, FlockOperation, Mode, OFlags, RenameFlags};
use rustix::io::Errno;

/// An open directory; every name below is resolved relative to it.
pub struct Dir(OwnedFd);

pub struct Stat {
    pub uid: u32,
    pub mode: u32,
    pub ino: u64,
    pub nlink: u64,
    pub kind: Kind,
    pub mtime_ns: i64,
    pub size: u64,
}

pub enum Kind {
    File,
    Dir,
    Symlink,
    Other,
}

/// The kind of filesystem a directory is on; `Refused` names a network, FUSE or VM-shared one.
pub enum FsKind {
    Local,
    Refused(&'static str),
}

pub struct OpenHow {
    pub write: bool,
    pub create_excl: bool,
    pub append: bool,
    pub mode: u32,
}

const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

impl Dir {
    /// Opens the directory at `path`; a symlink as its last component is refused.
    pub fn open(path: &Path) -> io::Result<Dir> {
        Ok(Dir(rfs::open(path, DIR_FLAGS, Mode::empty())?))
    }

    pub fn subdir(&self, name: &OsStr) -> io::Result<Dir> {
        Ok(Dir(rfs::openat(&self.0, name, DIR_FLAGS, Mode::empty())?))
    }

    pub fn mkdir(&self, name: &OsStr, mode: u32) -> io::Result<()> {
        Ok(rfs::mkdirat(&self.0, name, raw_mode(mode)?)?)
    }

    pub fn stat(&self) -> io::Result<Stat> {
        stat_of(&rfs::fstat(&self.0)?)
    }

    /// The entry `name` itself: a symlink is reported as one, never followed.
    pub fn stat_at(&self, name: &OsStr) -> io::Result<Stat> {
        stat_of(&rfs::statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW)?)
    }

    /// Opens `name` without following a symlink, close-on-exec, and non-blocking so that a FIFO
    /// planted at the name cannot block the open. Blocking mode is restored once `fstat` shows a
    /// regular file; anything else is returned still non-blocking, for the caller's own check
    /// to refuse.
    pub fn open_at(&self, name: &OsStr, how: OpenHow) -> io::Result<File> {
        self.open_stat_at(name, how, true).map(|(file, _)| file)
    }

    /// `open_at` with its `fstat`, restoring blocking mode only when `blocking`: on the local
    /// filesystems `fs_kind` admits, `O_NONBLOCK` changes no `read`, `write` or `flock` of a
    /// regular file, so a descriptor used once and closed may keep it.
    pub fn open_stat_at(
        &self,
        name: &OsStr,
        how: OpenHow,
        blocking: bool,
    ) -> io::Result<(File, io::Result<Stat>)> {
        let access = if how.write {
            OFlags::RDWR
        } else {
            OFlags::RDONLY
        };
        let mut flags = access | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        flags.set(OFlags::CREATE | OFlags::EXCL, how.create_excl);
        flags.set(OFlags::APPEND, how.append);
        let fd = rfs::openat(&self.0, name, flags, raw_mode(how.mode)?)?;
        let st = rfs::fstat(&fd)?;
        if blocking && FileType::from_raw_mode(st.st_mode) == FileType::RegularFile {
            rfs::fcntl_setfl(&fd, rfs::fcntl_getfl(&fd)? - OFlags::NONBLOCK)?;
        }
        Ok((File::from(fd), stat_of(&st)))
    }

    /// Moves `from` to `to`, failing with `EEXIST` when `to` exists: `renameatx_np(RENAME_EXCL)`
    /// on macOS, `renameat2(RENAME_NOREPLACE)` on Linux. Where the call is missing or the
    /// filesystem does not support it, `link` then `unlink`; once linked the entry is published,
    /// so a failed unlink leaves a second name for reconciliation and is not an error.
    pub fn rename_noreplace(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
        let fd = &self.0;
        match rfs::renameat_with(fd, from, fd, to, RenameFlags::NOREPLACE) {
            Ok(()) => Ok(()),
            Err(e)
                if [Errno::NOSYS, Errno::INVAL, Errno::NOTSUP, Errno::OPNOTSUPP].contains(&e) =>
            {
                rfs::linkat(fd, from, fd, to, AtFlags::empty())?;
                let _ = rfs::unlinkat(fd, from, AtFlags::empty());
                Ok(())
            }
            Err(e) => Err(e.into()),
        }
    }

    pub fn rename(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
        Ok(rfs::renameat(&self.0, from, &self.0, to)?)
    }

    pub fn unlink(&self, name: &OsStr) -> io::Result<()> {
        Ok(rfs::unlinkat(&self.0, name, AtFlags::empty())?)
    }

    pub fn rmdir(&self, name: &OsStr) -> io::Result<()> {
        Ok(rfs::unlinkat(&self.0, name, AtFlags::REMOVEDIR)?)
    }

    /// The directory's names without `.` and `..`, reading at most `max + 1` of them, so that a
    /// caller sees a directory over its limit without reading all of it.
    ///
    /// It reads a duplicate of the descriptor from its start, not a reopen of `.`: no other call
    /// moves the shared offset, and no two threads list one `Dir` at once.
    pub fn names(&self, max: usize) -> io::Result<Vec<OsString>> {
        let fd = rustix::io::fcntl_dupfd_cloexec(&self.0, 0)?;
        rfs::seek(&fd, rfs::SeekFrom::Start(0))?;
        let mut dir = rfs::Dir::new(fd)?;
        let mut names = Vec::new();
        while names.len() <= max {
            let Some(entry) = dir.read() else { break };
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            if name != b"." && name != b".." {
                names.push(OsStr::from_bytes(name).to_os_string());
            }
        }
        Ok(names)
    }

    /// The filesystem the directory is on, refusing the network, FUSE and VM-shared filesystems
    /// PROTOCOL.md section 4.3 lists.
    pub fn fs_kind(&self) -> io::Result<FsKind> {
        let st = rfs::fstatfs(&self.0)?;
        #[cfg(target_os = "macos")]
        let refused = {
            let name: Vec<u8> = (st.f_fstypename.iter())
                .map(|&c| u8::from_ne_bytes(c.to_ne_bytes()))
                .take_while(|&b| b != 0)
                .collect();
            refused_type(&name)
        };
        // f_type is a signed long on some architectures; every magic number is 32 bits.
        #[cfg(target_os = "linux")]
        #[allow(clippy::useless_conversion)]
        let refused = refused_magic(i64::from(st.f_type) & 0xFFFF_FFFF);
        Ok(refused.map_or(FsKind::Local, FsKind::Refused))
    }
}

/// A macOS filesystem type name (`f_fstypename`) that coreslot refuses.
#[cfg(target_os = "macos")]
fn refused_type(name: &[u8]) -> Option<&'static str> {
    match name {
        b"nfs" => Some("nfs"),
        b"smbfs" => Some("smbfs"),
        b"afpfs" => Some("afpfs"),
        b"webdav" => Some("webdav"),
        _ if name.starts_with(b"macfuse") => Some("macfuse"),
        _ if name.starts_with(b"osxfuse") => Some("osxfuse"),
        _ => None,
    }
}

/// A Linux filesystem magic number (`f_type`, low 32 bits) that coreslot refuses.
#[cfg(target_os = "linux")]
fn refused_magic(magic: i64) -> Option<&'static str> {
    Some(match magic {
        0x6969 => "NFS",
        0xFF53_4D42 => "CIFS",
        0xFE53_4D42 => "SMB2",
        0x517B => "SMB",
        0x6573_5546 => "FUSE",
        0x0102_1997 => "9p",
        0x786F_4256 => "vboxsf",
        0x00C3_6400 => "Ceph",
        0x5346_414F => "AFS",
        0x6B41_4653 => "kAFS",
        _ => return None,
    })
}

// The field types of `struct stat` and `mode_t` differ by system and architecture, so a
// conversion that is the identity on one is needed on another.
#[allow(clippy::useless_conversion, clippy::unnecessary_fallible_conversions)]
fn stat_of(st: &rfs::Stat) -> io::Result<Stat> {
    let kind = match FileType::from_raw_mode(st.st_mode) {
        FileType::RegularFile => Kind::File,
        FileType::Directory => Kind::Dir,
        FileType::Symlink => Kind::Symlink,
        _ => Kind::Other,
    };
    let nsec = i64::try_from(st.st_mtime_nsec).ok();
    let mtime_ns = i64::from(st.st_mtime).checked_mul(1_000_000_000);
    Ok(Stat {
        uid: st.st_uid,
        mode: u32::from(st.st_mode),
        ino: u64::from(st.st_ino),
        nlink: u64::from(st.st_nlink),
        kind,
        mtime_ns: mtime_ns
            .and_then(|s| s.checked_add(nsec?))
            .ok_or(io::ErrorKind::InvalidData)?,
        size: u64::try_from(st.st_size).map_err(|_| io::ErrorKind::InvalidData)?,
    })
}

#[allow(clippy::useless_conversion, clippy::unnecessary_fallible_conversions)]
fn raw_mode(mode: u32) -> io::Result<Mode> {
    let raw = rfs::RawMode::try_from(mode).map_err(|_| io::ErrorKind::InvalidInput)?;
    Ok(Mode::from_raw_mode(raw))
}

/// The `fstat` of `fd`, and its device as `MetadataExt::dev` gives it, with no duplicate of `fd`.
#[allow(clippy::unnecessary_cast)]
pub fn stat_fd(fd: BorrowedFd<'_>) -> io::Result<(Stat, u64)> {
    let st = rfs::fstat(fd)?;
    Ok((stat_of(&st)?, st.st_dev as u64))
}

/// `flock(LOCK_EX|LOCK_NB)` on the descriptor's open file description: `true` when it now holds
/// the lock, `false` when another description holds it. `EINTR` is retried.
pub fn try_lock_exclusive(fd: BorrowedFd<'_>) -> io::Result<bool> {
    loop {
        match rfs::flock(fd, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Ok(true),
            Err(Errno::WOULDBLOCK) => return Ok(false),
            Err(Errno::INTR) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

/// Sets the file's access and modification times to `at_ns`, nanoseconds since the epoch,
/// through its descriptor (`futimens`).
pub fn touch(fd: BorrowedFd<'_>, at_ns: i64) -> io::Result<()> {
    const NS: i64 = 1_000_000_000;
    let now = rfs::Timespec {
        tv_sec: at_ns.div_euclid(NS),
        tv_nsec: at_ns.rem_euclid(NS),
    };
    let times = rfs::Timestamps {
        last_access: now,
        last_modification: now,
    };
    Ok(rfs::futimens(fd, &times)?)
}

/// Exactly one `write(2)` of `line`, repeated only when a signal interrupted it before anything
/// was written, so that an `O_APPEND` line is never split across two writes. `false` when the
/// kernel took only part of it.
pub fn write_once(fd: BorrowedFd<'_>, line: &[u8]) -> io::Result<bool> {
    loop {
        match rustix::io::write(fd, line) {
            Ok(n) => return Ok(n == line.len()),
            Err(Errno::INTR) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

/// The real user's home directory from the password database (`getpwuid_r`), never `$HOME`;
/// `None` when the database has no entry for the user (or, on musl, no `/etc/passwd`).
pub fn home_of_real_user() -> io::Result<Option<OsString>> {
    const MAX_BUF: usize = 1 << 20;
    let uid = real_uid();
    let mut buf = vec![0u8; 1024];
    loop {
        let mut pwd = MaybeUninit::<libc::passwd>::uninit();
        let mut found: *mut libc::passwd = std::ptr::null_mut();
        let (p, b, n) = (pwd.as_mut_ptr(), buf.as_mut_ptr().cast(), buf.len());
        // SAFETY: `pwd` and `found` are valid for writes and `buf` for `buf.len()` bytes;
        // getpwuid_r writes only inside them.
        let rc = unsafe { libc::getpwuid_r(uid, p, b, n, &mut found) };
        if rc == libc::ERANGE && buf.len() < MAX_BUF {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        if rc == libc::ENOENT || (rc == 0 && found.is_null()) {
            return Ok(None);
        }
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc));
        }
        // SAFETY: getpwuid_r returned 0 with a non-null result, so `pwd` is initialised.
        let dir = unsafe { pwd.assume_init() }.pw_dir;
        if dir.is_null() {
            return Ok(Some(OsString::new()));
        }
        // SAFETY: a non-null pw_dir points to a NUL-terminated string inside `buf`, which lives
        // until the end of this function.
        let dir = unsafe { CStr::from_ptr(dir) };
        return Ok(Some(OsStr::from_bytes(dir.to_bytes()).to_os_string()));
    }
}

/// The process's real user id (`getuid`), the user that owns the state directory, read once:
/// coreslot never changes its user ids.
pub fn real_uid() -> u32 {
    static UID: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *UID.get_or_init(|| rustix::process::getuid().as_raw())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsFd;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A fresh directory under the system's temporary directory, removed when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Scratch {
            static N: AtomicU32 = AtomicU32::new(0);
            let n = N.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("coreslot-fs-{}-{n}", std::process::id()));
            std::fs::create_dir(&path).unwrap();
            Scratch(path)
        }
        fn dir(&self) -> Dir {
            Dir::open(&self.0).unwrap()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const READ: u8 = 0;
    const WRITE: u8 = 1;
    const CREATE: u8 = 3;
    const APPEND: u8 = 5;

    fn open(d: &Dir, name: &str, how: u8) -> io::Result<File> {
        let (write, create_excl, append) = (how & 1 != 0, how & 2 != 0, how & 4 != 0);
        d.open_at(
            OsStr::new(name),
            OpenHow {
                write,
                create_excl,
                append,
                mode: 0o600,
            },
        )
    }

    #[test]
    fn open_refuses_a_symlink() {
        let s = Scratch::new();
        std::fs::create_dir(s.0.join("real")).unwrap();
        std::fs::write(s.0.join("file"), b"x").unwrap();
        std::os::unix::fs::symlink(s.0.join("real"), s.0.join("dirlink")).unwrap();
        std::os::unix::fs::symlink(s.0.join("file"), s.0.join("filelink")).unwrap();
        assert!(Dir::open(&s.0.join("real")).is_ok());
        assert!(open(&s.dir(), "file", READ).is_ok());
        assert!(Dir::open(&s.0.join("dirlink")).is_err());
        assert!(s.dir().subdir(OsStr::new("dirlink")).is_err());
        assert!(open(&s.dir(), "filelink", READ).is_err());
    }

    #[test]
    fn open_at_creates_with_the_mode_and_blocks_again() {
        let s = Scratch::new();
        let d = s.dir();
        let f = open(&d, "new", CREATE).unwrap();
        assert!(open(&d, "new", CREATE).is_err(), "O_EXCL did not refuse");
        let st = d.stat_at(OsStr::new("new")).unwrap();
        assert!(matches!(st.kind, Kind::File));
        assert_eq!((st.mode & 0o777, st.uid, st.nlink), (0o600, real_uid(), 1));
        let flags = rfs::fcntl_getfl(f.as_fd()).unwrap();
        assert!(!flags.contains(OFlags::NONBLOCK));
        let fdflags = rustix::io::fcntl_getfd(f.as_fd()).unwrap();
        assert!(fdflags.contains(rustix::io::FdFlags::CLOEXEC));
    }

    #[test]
    fn stat_and_names_and_removal() {
        let s = Scratch::new();
        let d = s.dir();
        d.mkdir(OsStr::new("sub"), 0o700).unwrap();
        drop(open(&d, "a", CREATE).unwrap());
        std::os::unix::fs::symlink("a", s.0.join("l")).unwrap();
        let kind = |name| d.stat_at(OsStr::new(name)).unwrap().kind;
        assert!(matches!(d.stat().unwrap().kind, Kind::Dir));
        assert!(matches!(
            (kind("sub"), kind("l")),
            (Kind::Dir, Kind::Symlink)
        ));
        let mut names = d.names(10).unwrap();
        names.sort();
        assert_eq!(names, ["a", "l", "sub"]);
        assert_eq!(d.names(1).unwrap().len(), 2, "names reads at most max + 1");
        d.rename(OsStr::new("a"), OsStr::new("b")).unwrap();
        d.unlink(OsStr::new("b")).unwrap();
        d.unlink(OsStr::new("l")).unwrap();
        d.rmdir(OsStr::new("sub")).unwrap();
        assert!(d.names(10).unwrap().is_empty());
    }

    /// A listing reads the descriptor it is given and opens nothing: a directory that can no
    /// longer be opened to read is still listed, twice. Skipped as root, who opens it anyway.
    /// Mutation: list through a reopen of `.`.
    #[test]
    fn a_listing_opens_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let s = Scratch::new();
        drop(open(&s.dir(), "a", CREATE).unwrap());
        let (d, mode) = (s.dir(), std::fs::Permissions::from_mode);
        std::fs::set_permissions(&s.0, mode(0o000)).unwrap();
        let listed = [d.names(10).ok(), d.names(10).ok()];
        std::fs::set_permissions(&s.0, mode(0o700)).unwrap();
        let a = Some(vec![OsString::from("a")]);
        assert!(real_uid() == 0 || listed == [a.clone(), a], "{listed:?}");
    }

    #[test]
    fn rename_noreplace_onto_an_existing_name_fails_and_leaves_both() {
        let s = Scratch::new();
        std::fs::write(s.0.join("from"), b"new").unwrap();
        std::fs::write(s.0.join("to"), b"old").unwrap();
        let d = s.dir();
        let err = d
            .rename_noreplace(OsStr::new("from"), OsStr::new("to"))
            .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EEXIST));
        assert_eq!(std::fs::read(s.0.join("from")).unwrap(), b"new");
        assert_eq!(std::fs::read(s.0.join("to")).unwrap(), b"old");
        d.rename_noreplace(OsStr::new("from"), OsStr::new("free"))
            .unwrap();
        assert_eq!(std::fs::read(s.0.join("free")).unwrap(), b"new");
        assert!(!s.0.join("from").exists());
    }

    #[test]
    fn a_second_description_cannot_lock_until_the_first_is_dropped() {
        let s = Scratch::new();
        let first = open(&s.dir(), "lock", CREATE).unwrap();
        let second = open(&s.dir(), "lock", WRITE).unwrap();
        assert!(try_lock_exclusive(first.as_fd()).unwrap());
        assert!(!try_lock_exclusive(second.as_fd()).unwrap());
        drop(first);
        // A test beside this one that forks shares the description until its child's exec
        // closes it, so the lock may come free a moment later.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !try_lock_exclusive(second.as_fd()).unwrap() {
            assert!(std::time::Instant::now() < deadline, "the lock stayed");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    #[test]
    fn eight_appenders_never_split_a_line() {
        const LINES: usize = 1000;
        let pad = |t: usize, i: usize| 200 + (i * 7 + t) % 300;
        let s = Scratch::new();
        drop(open(&s.dir(), "log", CREATE).unwrap());
        std::thread::scope(|scope| {
            for t in 0..8 {
                let f = open(&s.dir(), "log", APPEND).unwrap();
                scope.spawn(move || {
                    for i in 0..LINES {
                        let line = format!("{t} {i} {}\n", "x".repeat(pad(t, i)));
                        assert!(
                            write_once(f.as_fd(), line.as_bytes()).unwrap(),
                            "short write"
                        );
                    }
                });
            }
        });
        let mut seen = vec![[false; LINES]; 8];
        for line in std::fs::read_to_string(s.0.join("log")).unwrap().lines() {
            let f: Vec<&str> = line.split(' ').collect();
            let [t, i, x] = f.as_slice() else {
                panic!("torn line {line:?}")
            };
            let (t, i): (usize, usize) = (t.parse().unwrap(), i.parse().unwrap());
            assert!(
                x.len() == pad(t, i) && x.bytes().all(|b| b == b'x'),
                "torn line {line:?}"
            );
            assert!(
                !std::mem::replace(&mut seen[t][i], true),
                "line {t} {i} twice"
            );
        }
        assert!(seen.iter().flatten().all(|&b| b), "a line is missing");
    }

    #[test]
    fn touch_sets_the_mtime_it_is_given() {
        let s = Scratch::new();
        let f = open(&s.dir(), "t", CREATE).unwrap();
        for at in [1_791_720_600_123_456_789, 1_000_000_000] {
            touch(f.as_fd(), at).unwrap();
            assert_eq!(s.dir().stat_at(OsStr::new("t")).unwrap().mtime_ns, at);
        }
    }

    #[test]
    fn the_temporary_directory_is_a_local_filesystem() {
        assert!(matches!(
            Scratch::new().dir().fs_kind().unwrap(),
            FsKind::Local
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_refused_macos_types() {
        for name in ["nfs", "smbfs", "afpfs", "webdav", "macfuse", "osxfuse"] {
            assert_eq!(refused_type(name.as_bytes()), Some(name));
        }
        assert_eq!(refused_type(b"macfuse_nfs"), Some("macfuse"));
        assert_eq!((refused_type(b"apfs"), refused_type(b"nfsx")), (None, None));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_refused_linux_magics() {
        let refused = [
            0x6969,
            0xFF53_4D42,
            0xFE53_4D42,
            0x517B,
            0x6573_5546,
            0x0102_1997,
            0x786F_4256,
            0x00C3_6400,
            0x5346_414F,
            0x6B41_4653,
        ];
        for magic in refused {
            assert!(refused_magic(magic).is_some(), "{magic:#x}");
        }
        assert_eq!(
            (refused_magic(0xEF53), refused_magic(0x0102_1994)),
            (None, None)
        ); // ext4, tmpfs
    }

    #[test]
    fn the_real_user_has_a_home() {
        let home = home_of_real_user()
            .unwrap()
            .expect("no password entry for the test's user");
        assert!(Path::new(&home).is_absolute(), "{home:?}");
    }

    /// Release is by closing the descriptor, never by an unlock call: a hold must not be given up
    /// while its descriptor is still open somewhere.
    #[test]
    fn no_unlock_call_in_the_workspace() {
        let needles = [["LOCK", "_UN"].concat(), ["Un", "lock"].concat()];
        let mut stack = vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("..")];
        let mut scanned = 0;
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() && !path.ends_with("target") {
                    stack.push(path);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    for n in &needles {
                        assert!(
                            !text.contains(n.as_str()),
                            "{} mentions {n}",
                            path.display()
                        );
                    }
                    scanned += 1;
                }
            }
        }
        assert!(scanned > 10, "only {scanned} sources scanned");
    }
}
