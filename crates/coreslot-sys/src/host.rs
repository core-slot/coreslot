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

/// The host readings telemetry records beside the counters, each `None` where it was not read.
pub struct TelemetryReadings {
    /// The 5-minute load average, in thousandths.
    pub load5_milli: Option<u32>,
    pub cpu_ticks: Option<CpuTicks>,
    /// Linux: the µs some task waited for a CPU since boot (PSI cpu `some`).
    pub psi_cpu_some_us: Option<u64>,
    /// macOS: the memory by kind of page, from `HOST_VM_INFO64`.
    pub vm_parts: Option<VmParts>,
    /// Linux: the memory by part, `None` when `/proc/meminfo` gives none of the parts.
    pub linux_parts: Option<LinuxParts>,
}

/// The machine's memory by part on Linux, each `None` where the kernel does not report it: parts of
/// `/proc/meminfo` in KiB, the OOM kills since boot and the µs all tasks stalled on memory (PSI
/// `full`).
pub struct LinuxParts {
    pub anon_pages_kib: Option<u64>,
    pub shmem_kib: Option<u64>,
    pub slab_kib: Option<u64>,
    pub sreclaimable_kib: Option<u64>,
    pub page_tables_kib: Option<u64>,
    pub zswap_kib: Option<u64>,
    pub oom_kill: Option<u64>,
    pub psi_full_us: Option<u64>,
}

/// The host's CPU ticks since boot: the busy ones (user, nice and system) and all of them. macOS
/// counts each in 32 bits, which wrap: a total that went back is not comparable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuTicks {
    pub busy: u64,
    pub total: u64,
}

/// The machine's pages by kind, in KiB: wired, held by the compressor, anonymous (`internal`),
/// file-backed (`external`), and free as the host counts them, speculative pages included.
pub struct VmParts {
    pub wired_kib: u64,
    pub compressor_kib: u64,
    pub internal_kib: u64,
    pub free_kib: u64,
    pub speculative_kib: u64,
    pub purgeable_kib: u64,
    pub external_kib: u64,
}
