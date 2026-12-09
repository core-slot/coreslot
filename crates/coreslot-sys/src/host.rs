#[cfg(target_os = "macos")]
pub use crate::host_darwin::*;
#[cfg(target_os = "linux")]
pub use crate::host_linux::*;

/// The local time of day of the wall-clock second `s` since the epoch, as its hour, minute and
/// second, in the zone `TZ` names or the system's own; `None` when the system cannot convert it.
pub fn local_time_of_day(s: i64) -> Option<(i64, i64, i64)> {
    let t: libc::time_t = s;
    // SAFETY: a zeroed `tm` is a valid value: integers and a null zone name.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the call; it writes only `tm`, and is thread-safe.
    let got = unsafe { libc::localtime_r(&t, &mut tm) };
    let hms = (tm.tm_hour.into(), tm.tm_min.into(), tm.tm_sec.into());
    (!got.is_null()).then_some(hms)
}

/// This machine's host name; `None` when it cannot be read or is no UTF-8.
pub fn hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is valid for writes of its length, which the call never passes.
    let got = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    let name = buf.split(|&b| b == 0).next().unwrap_or_default();
    (got == 0).then(|| String::from_utf8(name.to_vec()).ok())?
}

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
