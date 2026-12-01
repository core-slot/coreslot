//! The process table and one process's usage; each system's half is chosen by `target_os`.

#[cfg(target_os = "macos")]
pub use crate::proc_darwin::*;
#[cfg(target_os = "linux")]
pub use crate::proc_linux::*;

/// One process of the table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcEntry {
    pub pid: i32,
    pub ppid: i32,
    pub uid: u32,
    pub start_ns: i64,
    pub name: [u8; 32],
    pub name_len: u8,
}

/// One process's memory and CPU time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcUsage {
    pub footprint_kib: u64,
    pub shared_kib: u64,
    pub user_ns: u64,
    pub sys_ns: u64,
    pub page_wait_ns: Option<u64>,
}
