#[cfg(target_os = "macos")]
pub use crate::proc_darwin::*;
#[cfg(target_os = "linux")]
pub use crate::proc_linux::*;

pub struct ProcEntry {
    pub pid: i32,
    pub ppid: i32,
    pub uid: u32,
    pub start_ns: i64,
    pub name: [u8; 32],
    pub name_len: u8,
}

pub struct ProcUsage {
    pub footprint_kib: u64,
    pub shared_kib: u64,
    pub user_ns: u64,
    pub sys_ns: u64,
    pub page_wait_ns: Option<u64>,
}
