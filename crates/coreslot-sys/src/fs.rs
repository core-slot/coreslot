#![allow(dead_code, unused_variables)]

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::path::Path;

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

impl Dir {
    pub fn open(path: &Path) -> io::Result<Dir> {
        todo!()
    }
    pub fn subdir(&self, name: &OsStr) -> io::Result<Dir> {
        todo!()
    }
    pub fn mkdir(&self, name: &OsStr, mode: u32) -> io::Result<()> {
        todo!()
    }
    pub fn stat(&self) -> io::Result<Stat> {
        todo!()
    }
    pub fn stat_at(&self, name: &OsStr) -> io::Result<Stat> {
        todo!()
    }
    pub fn open_at(&self, name: &OsStr, how: OpenHow) -> io::Result<File> {
        todo!()
    }
    pub fn rename_noreplace(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
        todo!()
    }
    pub fn rename(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
        todo!()
    }
    pub fn unlink(&self, name: &OsStr) -> io::Result<()> {
        todo!()
    }
    pub fn rmdir(&self, name: &OsStr) -> io::Result<()> {
        todo!()
    }
    pub fn names(&self, max: usize) -> io::Result<Vec<OsString>> {
        todo!()
    }
    pub fn fs_kind(&self) -> io::Result<FsKind> {
        todo!()
    }
}

pub fn try_lock_exclusive(fd: BorrowedFd<'_>) -> io::Result<bool> {
    todo!()
}
pub fn touch(fd: BorrowedFd<'_>) -> io::Result<()> {
    todo!()
}
pub fn write_once(fd: BorrowedFd<'_>, line: &[u8]) -> io::Result<bool> {
    todo!()
}
pub fn home_of_real_user() -> io::Result<Option<OsString>> {
    todo!()
}
pub fn real_uid() -> u32 {
    todo!()
}
