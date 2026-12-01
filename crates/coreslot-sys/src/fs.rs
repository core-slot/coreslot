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
        let access = if how.write {
            OFlags::RDWR
        } else {
            OFlags::RDONLY
        };
        let mut flags = access | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        flags.set(OFlags::CREATE | OFlags::EXCL, how.create_excl);
        flags.set(OFlags::APPEND, how.append);
        let fd = rfs::openat(&self.0, name, flags, raw_mode(how.mode)?)?;
        if FileType::from_raw_mode(rfs::fstat(&fd)?.st_mode) == FileType::RegularFile {
            rfs::fcntl_setfl(&fd, rfs::fcntl_getfl(&fd)? - OFlags::NONBLOCK)?;
        }
        Ok(File::from(fd))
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
    pub fn names(&self, max: usize) -> io::Result<Vec<OsString>> {
        let mut dir = rfs::Dir::read_from(&self.0)?;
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
    let mtime_ns = i64::from(st.st_mtime)
        .checked_mul(1_000_000_000)
        .and_then(|s| s.checked_add(i64::try_from(st.st_mtime_nsec).ok()?));
    Ok(Stat {
        uid: st.st_uid,
        mode: u32::from(st.st_mode),
        ino: u64::from(st.st_ino),
        nlink: u64::from(st.st_nlink),
        kind,
        mtime_ns: mtime_ns.ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))?,
        size: u64::try_from(st.st_size).map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?,
    })
}

#[allow(clippy::useless_conversion, clippy::unnecessary_fallible_conversions)]
fn raw_mode(mode: u32) -> io::Result<Mode> {
    let raw =
        rfs::RawMode::try_from(mode).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    Ok(Mode::from_raw_mode(raw))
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

/// Sets the file's access and modification times to the current time through its descriptor
/// (`futimens` with `UTIME_NOW`, as `futimens(fd, NULL)` does).
pub fn touch(fd: BorrowedFd<'_>) -> io::Result<()> {
    let now = rfs::Timespec {
        tv_sec: 0,
        tv_nsec: rfs::UTIME_NOW,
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
        // SAFETY: `pwd` and `found` are valid for writes and `buf` for `buf.len()` bytes;
        // getpwuid_r writes only inside them.
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                pwd.as_mut_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut found,
            )
        };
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

/// The process's real user id (`getuid`), the user that owns the state directory.
pub fn real_uid() -> u32 {
    rustix::process::getuid().as_raw()
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::fd::AsFd;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A fresh directory under the system's temporary directory, removed when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Scratch {
            static N: AtomicU32 = AtomicU32::new(0);
            let n = N.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("coreslot-sys-fs-{}-{n}", std::process::id()));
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

    fn create() -> OpenHow {
        OpenHow {
            write: true,
            create_excl: true,
            append: false,
            mode: 0o600,
        }
    }

    #[test]
    fn open_refuses_a_symlink_to_a_directory() {
        let s = Scratch::new();
        std::fs::create_dir(s.0.join("real")).unwrap();
        std::os::unix::fs::symlink(s.0.join("real"), s.0.join("link")).unwrap();
        assert!(Dir::open(&s.0.join("real")).is_ok());
        assert!(
            Dir::open(&s.0.join("link")).is_err(),
            "a symlink to a directory was opened"
        );
        assert!(
            s.dir().subdir(OsStr::new("link")).is_err(),
            "subdir followed a symlink"
        );
    }

    #[test]
    fn open_at_refuses_a_symlink_to_a_file() {
        let s = Scratch::new();
        std::fs::write(s.0.join("file"), b"x").unwrap();
        std::os::unix::fs::symlink(s.0.join("file"), s.0.join("link")).unwrap();
        let read = || OpenHow {
            write: false,
            create_excl: false,
            append: false,
            mode: 0,
        };
        assert!(s.dir().open_at(OsStr::new("file"), read()).is_ok());
        assert!(
            s.dir().open_at(OsStr::new("link"), read()).is_err(),
            "open_at followed a symlink"
        );
    }

    #[test]
    fn open_at_creates_with_the_mode_and_blocks_again() {
        let s = Scratch::new();
        let d = s.dir();
        let f = d.open_at(OsStr::new("new"), create()).unwrap();
        assert!(
            d.open_at(OsStr::new("new"), create()).is_err(),
            "O_EXCL did not refuse"
        );
        let st = d.stat_at(OsStr::new("new")).unwrap();
        assert!(matches!(st.kind, Kind::File));
        assert_eq!(st.mode & 0o777, 0o600);
        assert_eq!(st.uid, real_uid());
        assert_eq!(st.nlink, 1);
        let flags = rustix::fs::fcntl_getfl(f.as_fd()).unwrap();
        assert!(
            !flags.contains(rustix::fs::OFlags::NONBLOCK),
            "the file is left non-blocking"
        );
        let fdflags = rustix::io::fcntl_getfd(f.as_fd()).unwrap();
        assert!(
            fdflags.contains(rustix::io::FdFlags::CLOEXEC),
            "the file is not close-on-exec"
        );
    }

    #[test]
    fn stat_and_names_and_removal() {
        let s = Scratch::new();
        let d = s.dir();
        d.mkdir(OsStr::new("sub"), 0o700).unwrap();
        drop(d.open_at(OsStr::new("a"), create()).unwrap());
        assert!(matches!(
            d.stat_at(OsStr::new("sub")).unwrap().kind,
            Kind::Dir
        ));
        assert!(matches!(d.stat().unwrap().kind, Kind::Dir));
        std::os::unix::fs::symlink("a", s.0.join("l")).unwrap();
        assert!(matches!(
            d.stat_at(OsStr::new("l")).unwrap().kind,
            Kind::Symlink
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

    #[test]
    fn rename_noreplace_onto_an_existing_name_fails_and_leaves_both() {
        let s = Scratch::new();
        std::fs::write(s.0.join("from"), b"new").unwrap();
        std::fs::write(s.0.join("to"), b"old").unwrap();
        let err = s
            .dir()
            .rename_noreplace(OsStr::new("from"), OsStr::new("to"))
            .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EEXIST));
        assert_eq!(std::fs::read(s.0.join("from")).unwrap(), b"new");
        assert_eq!(std::fs::read(s.0.join("to")).unwrap(), b"old");
        s.dir()
            .rename_noreplace(OsStr::new("from"), OsStr::new("free"))
            .unwrap();
        assert_eq!(std::fs::read(s.0.join("free")).unwrap(), b"new");
        assert!(!s.0.join("from").exists());
    }

    #[test]
    fn a_second_description_cannot_lock_until_the_first_is_dropped() {
        let s = Scratch::new();
        let d = s.dir();
        let first = d.open_at(OsStr::new("lock"), create()).unwrap();
        let rw = || OpenHow {
            write: true,
            create_excl: false,
            append: false,
            mode: 0,
        };
        let second = d.open_at(OsStr::new("lock"), rw()).unwrap();
        assert!(try_lock_exclusive(first.as_fd()).unwrap());
        assert!(!try_lock_exclusive(second.as_fd()).unwrap());
        drop(first);
        assert!(try_lock_exclusive(second.as_fd()).unwrap());
    }

    #[test]
    fn eight_appenders_never_split_a_line() {
        const THREADS: usize = 8;
        const LINES: usize = 1000;
        let s = Scratch::new();
        drop(s.dir().open_at(OsStr::new("log"), create()).unwrap());
        std::thread::scope(|scope| {
            for t in 0..THREADS {
                let d = s.dir();
                scope.spawn(move || {
                    let how = OpenHow {
                        write: true,
                        create_excl: false,
                        append: true,
                        mode: 0,
                    };
                    let f = d.open_at(OsStr::new("log"), how).unwrap();
                    for i in 0..LINES {
                        let line = format!("{t} {i} {}\n", "x".repeat(200 + (i * 7 + t) % 300));
                        assert!(
                            write_once(f.as_fd(), line.as_bytes()).unwrap(),
                            "a short write"
                        );
                    }
                });
            }
        });
        let mut text = String::new();
        File::open(s.0.join("log"))
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        let mut seen = vec![[false; LINES]; THREADS];
        for line in text.lines() {
            let mut f = line.split(' ');
            let (t, i, pad) = (f.next().unwrap(), f.next().unwrap(), f.next().unwrap());
            let (t, i): (usize, usize) = (t.parse().unwrap(), i.parse().unwrap());
            assert!(
                f.next().is_none() && pad.len() == 200 + (i * 7 + t) % 300,
                "torn line {line:?}"
            );
            assert!(pad.bytes().all(|b| b == b'x'), "torn line {line:?}");
            assert!(
                !std::mem::replace(&mut seen[t][i], true),
                "line {t} {i} twice"
            );
        }
        assert!(seen.iter().flatten().all(|&b| b), "a line is missing");
    }

    #[test]
    fn touch_moves_the_mtime_to_now() {
        let s = Scratch::new();
        let d = s.dir();
        let f = d.open_at(OsStr::new("t"), create()).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        f.set_modified(old).unwrap();
        let before = d.stat_at(OsStr::new("t")).unwrap().mtime_ns;
        touch(f.as_fd()).unwrap();
        let after = d.stat_at(OsStr::new("t")).unwrap().mtime_ns;
        assert!(
            after - before > 3_000_000_000_000,
            "mtime {before} -> {after}"
        );
    }

    #[test]
    fn the_temporary_directory_is_a_local_filesystem() {
        let s = Scratch::new();
        assert!(matches!(s.dir().fs_kind().unwrap(), FsKind::Local));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_refused_macos_types() {
        let refused = ["nfs", "smbfs", "afpfs", "webdav", "macfuse", "osxfuse"];
        for name in refused {
            assert_eq!(refused_type(name.as_bytes()), Some(name));
        }
        assert_eq!(refused_type(b"macfuse_nfs"), Some("macfuse"));
        assert_eq!(refused_type(b"apfs"), None);
        assert_eq!(refused_type(b"nfsx"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_refused_linux_magics() {
        let refused = [
            (0x6969, "NFS"),
            (0xFF53_4D42, "CIFS"),
            (0xFE53_4D42, "SMB2"),
            (0x517B, "SMB"),
            (0x6573_5546, "FUSE"),
            (0x0102_1997, "9p"),
            (0x786F_4256, "vboxsf"),
            (0x00C3_6400, "Ceph"),
            (0x5346_414F, "AFS"),
            (0x6B41_4653, "kAFS"),
        ];
        for (magic, name) in refused {
            assert_eq!(refused_magic(magic), Some(name));
        }
        assert_eq!(refused_magic(0xEF53), None); // ext4
        assert_eq!(refused_magic(0x0102_1994), None); // tmpfs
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
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut stack = vec![root];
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
