#[cfg(target_os = "macos")]
pub use crate::host_darwin::*;
#[cfg(target_os = "linux")]
pub use crate::host_linux::*;

pub struct HostCounters {
    pub decompressions: u64,
    pub swapins: u64,
    pub swap_used_kib: u64,
    pub swap_free_kib: u64,
    pub vm_volume_free_kib: Option<u64>,
    pub mem_available_kib: Option<u64>,
    pub psi_some_us: Option<u64>,
}
