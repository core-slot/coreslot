//! The machine's memory readings and clocks; each system's half is chosen by `target_os`.

#[cfg(target_os = "macos")]
pub use crate::host_darwin::*;
#[cfg(target_os = "linux")]
pub use crate::host_linux::*;

/// The machine's counters, as one sample reads them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostCounters {
    pub decompressions: u64,
    pub swapins: u64,
    pub swap_used_kib: u64,
    pub swap_free_kib: u64,
    pub vm_volume_free_kib: Option<u64>,
    pub mem_available_kib: Option<u64>,
    pub psi_some_us: Option<u64>,
}
