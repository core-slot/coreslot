#![allow(unused_variables)]

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::fd::{BorrowedFd, OwnedFd};

pub enum Group {
    Own,
    Callers,
}

pub enum Search {
    NoRelativeEntries,
    Fixed(&'static [&'static str]),
}

pub struct SpawnSpec<'a> {
    pub program: &'a OsStr,
    pub args: &'a [OsString],
    pub env: &'a [(OsString, OsString)],
    pub pass: &'a [(i32, BorrowedFd<'a>)],
    pub group: Group,
    pub close_others: bool,
    pub search: Search,
}

pub enum SpawnError {
    NotFound,
    NotExecutable,
    RelativePathEntry,
    Other(io::Error),
}

pub fn shield_inherited_hold() -> Option<OwnedFd> {
    todo!()
}
pub fn stdin_is_foreground_terminal() -> bool {
    todo!()
}

pub struct Child {}

impl Child {
    pub fn spawn(spec: &SpawnSpec<'_>) -> Result<Child, SpawnError> {
        todo!()
    }
    pub fn pid(&self) -> i32 {
        todo!()
    }
    pub fn signal(&self, sig: i32) -> io::Result<bool> {
        todo!()
    }
    pub fn signal_group(&self, sig: i32) -> io::Result<bool> {
        todo!()
    }
    pub fn try_reap(&self) -> io::Result<Option<Exit>> {
        todo!()
    }
}

pub enum Exit {
    Code(i32),
    Signal(i32),
}
