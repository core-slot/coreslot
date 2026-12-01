#![allow(unused_variables, clippy::new_without_default)]

use std::io;

use crate::proc::{ProcEntry, ProcUsage};

pub struct ProcTable {}

impl ProcTable {
    pub fn new() -> Self {
        todo!()
    }
    pub fn refresh(&mut self) -> io::Result<&[ProcEntry]> {
        todo!()
    }
}

pub fn proc_usage(pid: i32) -> io::Result<ProcUsage> {
    todo!()
}
pub fn proc_path(pid: i32, buf: &mut [u8]) -> io::Result<Option<usize>> {
    todo!()
}
pub fn proc_coalition(pid: i32) -> io::Result<Option<u64>> {
    todo!()
}
pub fn holds_unix_socket_to(pid: i32, basename: &[u8]) -> io::Result<bool> {
    todo!()
}
pub fn raise_oom_score_adj(to: i32) -> io::Result<()> {
    todo!()
}
