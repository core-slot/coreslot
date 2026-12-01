#![allow(unused_variables, clippy::new_without_default)]

use std::io;
use std::path::Path;

use crate::spec::{Mib, Pid, ProcRoot};

/// The watchdog's sampling period.
pub const PERIOD_NS: i64 = 2_000_000_000;

pub struct TreeTimes {
    pub user_ns: u64,
    pub sys_ns: u64,
    pub page_wait_ns: Option<u64>,
}

pub struct Tree {
    pub footprint: Mib,
    pub times: Vec<(Pid, TreeTimes)>,
}

pub enum Reading<T> {
    Measured(T),
    Failed,
    Exited,
}

pub struct ListingFailed;

pub struct Sampler {}

impl Sampler {
    pub fn new() -> Self {
        todo!()
    }
    pub fn tree(&mut self, root: ProcRoot) -> Reading<Tree> {
        todo!()
    }
    pub fn footprints(&mut self, roots: &[ProcRoot]) -> Result<Vec<Option<Mib>>, ListingFailed> {
        todo!()
    }
    pub fn alive(&mut self, root: ProcRoot) -> Result<bool, ListingFailed> {
        todo!()
    }
    pub fn container_client(&mut self, root: ProcRoot) -> bool {
        todo!()
    }
}

pub struct HostSample {}

pub fn read_host() -> Option<HostSample> {
    todo!()
}
pub fn headroom() -> Option<Mib> {
    todo!()
}
pub fn mem_total() -> Option<Mib> {
    todo!()
}
pub fn cgroup_room(self_cgroup: &[u8], read: impl Fn(&Path) -> io::Result<Vec<u8>>) -> Option<Mib> {
    todo!()
}

pub struct DockerVm {
    pub pid: Pid,
    pub start_ns: i64,
    pub footprint: Mib,
}

pub fn docker_vm(s: &mut Sampler) -> Option<DockerVm> {
    todo!()
}
