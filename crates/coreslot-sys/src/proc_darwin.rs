//! The macOS process table and per-process usage: `sysctl kern.proc.all` and libproc.

use std::ffi::c_int;
use std::io;
use std::mem::offset_of;
use std::ptr;
use std::sync::OnceLock;

use crate::host_darwin::{Plain, invalid, sysctl, timebase};
use crate::proc::{ProcEntry, ProcUsage};

/// The part of `struct kinfo_proc` (sys/sysctl.h) a listing reads: `kp_proc`'s start time, pid and
/// name, and `kp_eproc`'s effective uid and parent. The rest is padding.
#[repr(C)]
#[derive(Clone, Copy)]
struct KinfoProc {
    p_starttime: libc::timeval,
    _a: [u8; 24],
    p_pid: i32,
    _b: [u8; 199],
    p_comm: [u8; 17],
    _c: [u8; 160],
    cr_uid: u32,
    _d: [u8; 136],
    e_ppid: i32,
    _e: [u8; 84],
}
const _: () = assert!(size_of::<KinfoProc>() == 648);
const _: () = assert!(offset_of!(KinfoProc, p_pid) == 40 && offset_of!(KinfoProc, p_comm) == 243);
const _: () = assert!(offset_of!(KinfoProc, cr_uid) == 420 && offset_of!(KinfoProc, e_ppid) == 560);

const KINFO_ZERO: KinfoProc = KinfoProc {
    p_starttime: libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    },
    _a: [0; 24],
    p_pid: 0,
    _b: [0; 199],
    p_comm: [0; 17],
    _c: [0; 160],
    cr_uid: 0,
    _d: [0; 136],
    e_ppid: 0,
    _e: [0; 84],
};

/// The process table, read into a buffer it keeps.
#[derive(Default)]
pub struct ProcTable {
    raw: Vec<KinfoProc>,
    entries: Vec<ProcEntry>,
}

impl ProcTable {
    pub fn new() -> Self {
        Self::default()
    }

    /// Lists every process with one `sysctl kern.proc.all` into the table's own buffer. The buffer
    /// grows when the kernel says it is too small and never shrinks, so a steady table allocates
    /// nothing.
    pub fn refresh(&mut self) -> io::Result<&[ProcEntry]> {
        let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_ALL];
        if self.raw.is_empty() {
            self.grow(&mut mib)?;
        }
        let mut tries = 0;
        let n = loop {
            let mut len = size_of_val(self.raw.as_slice());
            // SAFETY: mib holds the 3 names passed; raw is live and exclusively borrowed for len
            // bytes, the most the kernel writes, and KinfoProc is integers and bytes only.
            let r = unsafe {
                libc::sysctl(
                    mib.as_mut_ptr(),
                    3,
                    self.raw.as_mut_ptr().cast(),
                    &mut len,
                    ptr::null_mut(),
                    0,
                )
            };
            if r == 0 {
                break len / size_of::<KinfoProc>();
            }
            let err = io::Error::last_os_error();
            tries += 1;
            if err.raw_os_error() != Some(libc::ENOMEM) || tries > 8 {
                return Err(err);
            }
            self.grow(&mut mib)?;
        };
        self.entries.clear();
        self.entries
            .extend(self.raw.get(..n).unwrap_or_default().iter().map(entry));
        Ok(&self.entries)
    }

    /// Grows the buffer past the kernel's estimate of the table, by an eighth and 16 more.
    fn grow(&mut self, mib: &mut [c_int; 3]) -> io::Result<()> {
        let mut len = 0;
        // SAFETY: mib holds the 3 names passed; a null buffer asks only for the size, written to len.
        let r = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                ptr::null_mut(),
                &mut len,
                ptr::null_mut(),
                0,
            )
        };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
        let estimate = len / size_of::<KinfoProc>();
        let want = estimate
            .max(self.raw.len())
            .saturating_add(estimate / 8 + 16);
        self.raw.resize(want, KINFO_ZERO);
        Ok(())
    }
}

fn entry(p: &KinfoProc) -> ProcEntry {
    let mut name = [0; 32];
    let mut name_len = 0;
    for (to, &b) in name
        .iter_mut()
        .zip(p.p_comm.iter().take_while(|&&b| b != 0))
    {
        *to = b;
        name_len += 1;
    }
    let start = &p.p_starttime;
    let start_ns = start
        .tv_sec
        .saturating_mul(1_000_000_000)
        .saturating_add(i64::from(start.tv_usec) * 1000);
    ProcEntry {
        pid: p.p_pid,
        ppid: p.e_ppid,
        uid: p.cr_uid,
        start_ns,
        name,
        name_len,
    }
}

/// `struct rusage_info_v6` (sys/resource.h) as 64-bit words; the 16-byte `ri_uuid` is words 0
/// and 1. Flavor 4 is its first 37 words.
#[repr(C)]
struct RusageInfoV6([u64; 58]);
const _: () = assert!(size_of::<RusageInfoV6>() == 464);

/// What `proc_pid_rusage` writes into. libproc passes the kernel no length, so the kernel writes
/// its whole flavor whatever the buffer is: a flavor larger than the declared one lands in the
/// slack, not past the buffer.
#[repr(C)]
struct RusageBuf {
    info: RusageInfoV6,
    slack: [u64; 64],
}
const _: () = assert!(size_of::<RusageBuf>() == 464 + 512);

const RUSAGE_INFO_V4: c_int = 4;
const RUSAGE_INFO_V6: c_int = 6;
const USER_AT: usize = 2; // ri_user_time, in Mach ticks
const SYS_AT: usize = 3; // ri_system_time, in Mach ticks
const RESIDENT_AT: usize = 8; // ri_resident_size, in bytes
const FOOTPRINT_AT: usize = 9; // ri_phys_footprint, in bytes
const PAGE_WAIT_AT: usize = 50; // ri_page_wait_time_mach, flavor 6 from Darwin 27 on

/// Runs a libproc call. libproc answers 0 both for an empty answer and for a failure, and -1 for
/// some failures: errno, cleared before the call, tells them apart.
fn libproc(call: impl FnOnce() -> c_int) -> io::Result<usize> {
    // SAFETY: __error returns this thread's errno slot, valid for the thread's life.
    unsafe { *libc::__error() = 0 };
    let n = call();
    let err = io::Error::last_os_error();
    match usize::try_from(n) {
        Ok(n) if n > 0 || err.raw_os_error() == Some(0) => Ok(n),
        _ => Err(err),
    }
}

/// `proc_pidinfo` of `flavor` into `buf`; an empty `buf` is passed as a null pointer, which asks
/// for the size the answer needs.
fn pidinfo<T: Plain>(pid: i32, flavor: c_int, buf: &mut [T]) -> io::Result<usize> {
    let size = c_int::try_from(size_of_val(buf)).map_err(|_| invalid("proc_pidinfo buffer"))?;
    let p = if buf.is_empty() {
        ptr::null_mut()
    } else {
        buf.as_mut_ptr().cast()
    };
    // SAFETY: p is null (a size query) or buf's live, exclusively borrowed memory of size bytes,
    // the most the kernel writes, and every bit pattern is a valid T (Plain).
    libproc(|| unsafe { libc::proc_pidinfo(pid, flavor, 0, p, size) })
}

/// `proc_pid_rusage` of flavor 4 or 6 into `buf`.
fn rusage(pid: i32, flavor: c_int, buf: &mut RusageBuf) -> io::Result<()> {
    // SAFETY: buf is live and exclusively borrowed, 976 bytes of integers; flavor 6, the largest
    // asked for, writes 464 of them.
    libproc(|| unsafe { libc::proc_pid_rusage(pid, flavor, ptr::from_mut(buf).cast()) })?;
    Ok(())
}

/// Whether the running kernel's flavor 6 carries `ri_page_wait_time_mach`: Darwin 27 and later.
/// Earlier kernels that know flavor 6 leave that word reserved. Read once.
fn page_wait() -> bool {
    static HAS: OnceLock<bool> = OnceLock::new();
    *HAS.get_or_init(|| {
        let mut release = [0u8; 32];
        let n = sysctl(c"kern.osrelease", &mut release).unwrap_or(0);
        let major = release
            .get(..n)
            .unwrap_or_default()
            .split(|&b| b == b'.')
            .next()
            .unwrap_or_default();
        std::str::from_utf8(major)
            .ok()
            .and_then(|m| m.parse::<u32>().ok())
            .is_some_and(|m| m >= 27)
    })
}

/// Reads pid's footprint and CPU times with one libproc `proc_pid_rusage`: flavor 6 where the
/// running system's carries page wait, 4 elsewhere. A pid that is gone (ESRCH) or not this user's
/// (EPERM) is an error, never zeros. macOS's footprint has no shared part.
pub fn proc_usage(pid: i32) -> io::Result<ProcUsage> {
    proc_usage_and_resident(pid).map(|(usage, _)| usage)
}

/// `proc_usage` and pid's resident size in KiB (`ri_resident_size`), from the same one call.
pub fn proc_usage_and_resident(pid: i32) -> io::Result<(ProcUsage, u64)> {
    let (numer, denom) = timebase()?;
    let ns = |ticks: u64| {
        let ns = u128::from(ticks) * u128::from(numer) / u128::from(denom);
        u64::try_from(ns).unwrap_or(u64::MAX)
    };
    let has = page_wait();
    let mut buf = RusageBuf {
        info: RusageInfoV6([0; 58]),
        slack: [0; 64],
    };
    rusage(
        pid,
        if has { RUSAGE_INFO_V6 } else { RUSAGE_INFO_V4 },
        &mut buf,
    )?;
    let w = &buf.info.0;
    let usage = ProcUsage {
        footprint_kib: w[FOOTPRINT_AT] >> 10,
        shared_kib: 0,
        user_ns: ns(w[USER_AT]),
        sys_ns: ns(w[SYS_AT]),
        page_wait_ns: has.then(|| ns(w[PAGE_WAIT_AT])),
    };
    Ok((usage, w[RESIDENT_AT] >> 10))
}

/// `struct proc_bsdinfo` (sys/proc_info.h), the answer of `PROC_PIDTBSDINFO`, with MAXCOMLEN 16.
#[repr(C)]
#[derive(Clone, Copy, Default)]
#[allow(
    dead_code,
    reason = "the kernel's whole answer is declared; a reader reads its part"
)]
struct ProcBsdinfo {
    pbi_flags: u32,
    pbi_status: u32,
    pbi_xstatus: u32,
    pbi_pid: u32,
    pbi_ppid: u32,
    pbi_uid: u32,
    pbi_gid: u32,
    pbi_ruid: u32,
    pbi_rgid: u32,
    pbi_svuid: u32,
    pbi_svgid: u32,
    rfu_1: u32,
    pbi_comm: [u8; 16],
    /// Empty when the process registered no name.
    pbi_name: [u8; 32],
    pbi_nfiles: u32,
    pbi_pgid: u32,
    pbi_pjobc: u32,
    e_tdev: u32,
    e_tpgid: u32,
    pbi_nice: i32,
    pbi_start_tvsec: u64,
    pbi_start_tvusec: u64,
}
const _: () = assert!(size_of::<ProcBsdinfo>() == 136);
const _: () =
    assert!(offset_of!(ProcBsdinfo, pbi_comm) == 48 && offset_of!(ProcBsdinfo, pbi_name) == 64);
// SAFETY: a #[repr(C)] struct of integers and byte arrays only.
unsafe impl Plain for ProcBsdinfo {}

/// What `proc_bsd_info` reads of a process.
pub struct BsdInfo {
    name: [u8; 32],
}

impl BsdInfo {
    /// The process's registered name (`pbi_name`, up to 32 bytes), or its command name
    /// (`pbi_comm`, which the kernel cuts at 16) when it registered none.
    pub fn name(&self) -> &[u8] {
        cut(&self.name)
    }
}

/// pid's `struct proc_bsdinfo`, read whole through `proc_pidinfo(PROC_PIDTBSDINFO)`; a shorter
/// answer is an error.
pub fn proc_bsd_info(pid: i32) -> io::Result<BsdInfo> {
    const PROC_PIDTBSDINFO: c_int = 3;
    let mut info = [ProcBsdinfo::default()];
    if pidinfo(pid, PROC_PIDTBSDINFO, &mut info)? != size_of::<ProcBsdinfo>() {
        return Err(invalid("short BSD info answer"));
    }
    let [info] = info;
    Ok(bsd_info(&info))
}

fn bsd_info(raw: &ProcBsdinfo) -> BsdInfo {
    let mut name = raw.pbi_name;
    if cut(&name).is_empty() {
        name = [0; 32];
        name.iter_mut()
            .zip(raw.pbi_comm)
            .for_each(|(to, b)| *to = b);
    }
    BsdInfo { name }
}

/// `b` up to its first NUL.
fn cut(b: &[u8]) -> &[u8] {
    b.split(|&c| c == 0).next().unwrap_or_default()
}

/// Writes pid's executable path into `buf` with libproc's `proc_pidpath` and returns its length.
/// libproc refuses a buffer shorter than 1,024 bytes and uses no more than 4,096 of it; an empty
/// path is an error.
pub fn proc_path(pid: i32, buf: &mut [u8]) -> io::Result<Option<usize>> {
    let len = buf.len().min(4096);
    let buf = buf.get_mut(..len).unwrap_or_default();
    let size = u32::try_from(buf.len()).map_err(|_| invalid("path buffer"))?;
    // SAFETY: buf is live and exclusively borrowed for size bytes, the most libproc writes.
    let n = libproc(|| unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), size) })?;
    if n == 0 {
        return Err(invalid("no executable path"));
    }
    Ok(Some(n.min(buf.len())))
}

/// `PROC_PIDCOALITIONINFO`'s answer, absent from the public SDK headers: `uint64_t
/// coalition_id[2]` (resource, jetsam) and three reserved words.
#[repr(C)]
#[derive(Clone, Copy)]
struct CoalitionInfo {
    coalition_id: [u64; 2],
    _reserved: [u64; 3],
}
const _: () = assert!(size_of::<CoalitionInfo>() == 40);
// SAFETY: #[repr(C)] structs of integers only.
unsafe impl Plain for CoalitionInfo {}
unsafe impl Plain for libc::proc_fdinfo {}

/// pid's resource coalition. An answer shorter than the full 40 bytes is an error: it leaves the
/// ids 0, which would put every process in coalition 0.
pub fn proc_coalition(pid: i32) -> io::Result<Option<u64>> {
    const PROC_PIDCOALITIONINFO: c_int = 20;
    let mut info = [CoalitionInfo {
        coalition_id: [0; 2],
        _reserved: [0; 3],
    }];
    if pidinfo(pid, PROC_PIDCOALITIONINFO, &mut info)? != size_of::<CoalitionInfo>() {
        return Err(invalid("short coalition answer"));
    }
    let [
        CoalitionInfo {
            coalition_id: [resource, _],
            ..
        },
    ] = info;
    Ok(Some(resource))
}

/// The part of `struct socket_fdinfo` (sys/proc_info.h) read: `psi.soi_kind` and
/// `psi.soi_proto.pri_un.unsi_caddr`, the `struct sockaddr_un` a unix socket is connected to.
#[repr(C)]
struct SocketFdInfo {
    _a: [u8; 256],
    soi_kind: i32,
    _b: [u8; 275],
    unsi_caddr: [u8; 106],
    _c: [u8; 151],
}
const _: () = assert!(size_of::<SocketFdInfo>() == 792);
const _: () = assert!(
    offset_of!(SocketFdInfo, soi_kind) == 256 && offset_of!(SocketFdInfo, unsi_caddr) == 535
);

/// The last element of the path in a `struct sockaddr_un`: `sun_len`, `sun_family`, then
/// `sun_path`, NUL-terminated.
fn peer_base(sun: &[u8; 106]) -> &[u8] {
    let path = sun
        .get(2..)
        .unwrap_or_default()
        .split(|&b| b == 0)
        .next()
        .unwrap_or_default();
    path.rsplit(|&b| b == b'/').next().unwrap_or_default()
}

/// Reports whether pid holds a unix socket connected to a path whose last element is `basename`.
/// A descriptor opened or closed between the listing and its read may be missed: the caller's
/// next scan sees it.
pub fn holds_unix_socket_to(pid: i32, basename: &[u8]) -> io::Result<bool> {
    const PROC_PIDLISTFDS: c_int = 1;
    const PROX_FDTYPE_SOCKET: u32 = 2;
    const PROC_PIDFDSOCKETINFO: c_int = 3;
    const SOCKINFO_UN: i32 = 3;
    const FDINFO_SIZE: usize = size_of::<libc::proc_fdinfo>();
    let need = pidinfo::<libc::proc_fdinfo>(pid, PROC_PIDLISTFDS, &mut [])?;
    let mut fds = vec![
        libc::proc_fdinfo {
            proc_fd: 0,
            proc_fdtype: 0
        };
        need / FDINFO_SIZE
    ];
    let got = pidinfo(pid, PROC_PIDLISTFDS, &mut fds)? / FDINFO_SIZE;
    let mut s = SocketFdInfo {
        _a: [0; 256],
        soi_kind: 0,
        _b: [0; 275],
        unsi_caddr: [0; 106],
        _c: [0; 151],
    };
    for fd in fds
        .iter()
        .take(got)
        .filter(|fd| fd.proc_fdtype == PROX_FDTYPE_SOCKET)
    {
        // SAFETY: s is live and exclusively borrowed, 792 bytes of integers, the size passed and
        // the most the kernel writes.
        let n = libproc(|| unsafe {
            libc::proc_pidfdinfo(
                pid,
                fd.proc_fd,
                PROC_PIDFDSOCKETINFO,
                ptr::from_mut(&mut s).cast(),
                792,
            )
        });
        if n.is_ok_and(|n| n >= 792)
            && s.soi_kind == SOCKINFO_UN
            && peer_base(&s.unsi_caddr) == basename
        {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::process::{Command, Stdio};

    use super::*;
    use crate::host::wall_ns;

    fn pid(child: &std::process::Child) -> i32 {
        i32::try_from(child.id()).expect("a pid fits i32")
    }

    #[test]
    fn the_table_holds_this_process_and_a_child_started_now() {
        let me = i32::try_from(std::process::id()).expect("a pid fits i32");
        let before = wall_ns();
        let mut child = Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        let mut table = ProcTable::new();
        let entries = table.refresh().expect("listing");
        let this = entries
            .iter()
            .find(|e| e.pid == me)
            .expect("this process is listed");
        let parent = i32::try_from(std::os::unix::process::parent_id()).expect("a pid fits i32");
        assert_eq!(this.ppid, parent);
        assert_eq!(this.uid, rustix::process::getuid().as_raw());
        let kid = entries
            .iter()
            .find(|e| e.pid == pid(&child))
            .expect("the child is listed");
        assert_eq!(kid.ppid, me);
        assert!(
            (kid.start_ns - before).abs() < 1_000_000_000,
            "start {} vs {before}",
            kid.start_ns
        );
        assert_eq!(&kid.name[..usize::from(kid.name_len)], b"sleep");
        let cap = table.raw.capacity();
        table.refresh().expect("second listing");
        assert_eq!(table.raw.capacity(), cap, "a steady table reallocated");
        child.kill().expect("kill");
        child.wait().expect("wait");
    }

    const CHILD_ENV: &str = "CORESLOT_SYS_TEST_TOUCH_64_MIB";
    const TOUCHED: &str = "coreslot-sys-touched-64-mib";

    /// The child of `a_child_that_touches_64_mib_has_that_footprint`; a no-op in the suite.
    #[test]
    fn touch_64_mib_child() {
        if std::env::var_os(CHILD_ENV).is_none() {
            return;
        }
        let held = vec![1u8; 64 << 20];
        println!("{TOUCHED}");
        let _ = std::io::stdin().read(&mut [0u8; 1]);
        std::hint::black_box(&held);
    }

    /// Runs `exe`, a copy of this test binary, as `touch_64_mib_child`, and returns what `read`
    /// reads of its pid once it has touched its memory. The child ends when its stdin closes.
    fn with_touching_child<T>(exe: &std::path::Path, read: impl FnOnce(i32) -> T) -> T {
        let mut child = Command::new(exe)
            .args([
                "--exact",
                "proc_darwin::tests::touch_64_mib_child",
                "--nocapture",
            ])
            .args(["--test-threads=1"])
            .env(CHILD_ENV, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn the child");
        let mut out = BufReader::new(child.stdout.take().expect("stdout"));
        let touched = out
            .by_ref()
            .lines()
            .map_while(Result::ok)
            .any(|l| l.contains(TOUCHED));
        let got = read(pid(&child));
        drop(child.stdin.take());
        let _ = out.read_to_end(&mut Vec::new());
        child.wait().expect("wait");
        assert!(touched, "the child did not touch its memory");
        got
    }

    // Mutation: read the footprint from the next word (ri_proc_start_abstime): far above 1 GiB.
    #[test]
    fn a_child_that_touches_64_mib_has_that_footprint() {
        let exe = std::env::current_exe().expect("test binary");
        let usage = with_touching_child(&exe, proc_usage);
        let usage = usage.expect("usage of a live child");
        assert!(
            usage.footprint_kib >= 64 << 10,
            "footprint {} KiB",
            usage.footprint_kib
        );
        assert!(
            usage.footprint_kib < 1 << 20,
            "footprint {} KiB",
            usage.footprint_kib
        );
        assert!(usage.user_ns > 0);
        eprintln!(
            "64 MiB child: page wait {:?} ns, sys {} ns",
            usage.page_wait_ns, usage.sys_ns
        );
    }

    // Mutations: read the name from pbi_comm whatever pbi_name holds: it is cut at 15 bytes.
    // Read the resident size from the word before (ri_wired_size): it reads
    // far below the 64 MiB the child touched.
    #[test]
    fn a_child_named_past_16_bytes_has_its_whole_name_and_its_resident_size() {
        const LONG: &str = "coreslot-sys-a-long-name";
        let dir = std::env::temp_dir().join(format!("coreslot-sys-name-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).expect("temp dir");
        let copy = dir.join(LONG);
        let exe = std::env::current_exe().expect("test binary");
        // Copied by a child: this process holds no write descriptor to what it then runs.
        let cp = Command::new("/bin/cp").arg(&exe).arg(&copy).status();
        assert!(cp.expect("cp").success(), "copy the test binary");
        let read = |pid| (proc_bsd_info(pid), proc_usage_and_resident(pid));
        let (info, usage) = with_touching_child(&copy, read);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(info.expect("BSD info").name(), LONG.as_bytes());
        let (usage, resident_kib) = usage.expect("usage of a live child");
        assert!(resident_kib >= 64 << 10, "resident {resident_kib} KiB");
        assert!(resident_kib < 1 << 20, "resident {resident_kib} KiB");
        assert!(usage.footprint_kib >= 64 << 10);
    }

    // Mutation: drop the fallback to pbi_comm: a process that registered no name reads as empty.
    #[test]
    fn a_process_that_registered_no_name_is_named_by_its_command() {
        let mut raw = ProcBsdinfo::default();
        raw.pbi_comm[..5].copy_from_slice(b"sleep");
        assert_eq!(bsd_info(&raw).name(), b"sleep");
        raw.pbi_name[..7].copy_from_slice(b"sleeper");
        assert_eq!(bsd_info(&raw).name(), b"sleeper");
    }

    // Mutation: answer zeros for a pid that is gone.
    #[test]
    fn the_usage_of_a_reaped_pid_or_another_users_is_an_error() {
        let mut child = Command::new("/usr/bin/true").spawn().expect("spawn true");
        let gone = pid(&child);
        child.wait().expect("wait");
        let err = proc_usage(gone).err().expect("a reaped pid is an error");
        assert_eq!(err.raw_os_error(), Some(libc::ESRCH));
        let err = proc_usage(1).err().expect("launchd's usage is an error");
        assert_eq!(err.raw_os_error(), Some(libc::EPERM));
    }

    // Mutation: declare flavor 6 one word shorter (57 words, 456 bytes): its last word lands in the
    // slack.
    #[test]
    fn the_kernel_writes_flavor_6_to_its_declared_end_and_no_further() {
        const SENTINEL: u64 = 0xa5a5_a5a5_a5a5_a5a5;
        let mut buf = RusageBuf {
            info: RusageInfoV6([SENTINEL; 58]),
            slack: [SENTINEL; 64],
        };
        let me = i32::try_from(std::process::id()).expect("a pid fits i32");
        rusage(me, 6, &mut buf).expect("rusage of this process");
        assert!(
            buf.info.0.iter().all(|&w| w != SENTINEL),
            "the kernel wrote less than flavor 6"
        );
        assert!(
            buf.slack.iter().all(|&w| w == SENTINEL),
            "the kernel wrote past flavor 6"
        );
    }

    #[test]
    fn this_process_has_a_path_and_a_coalition() {
        let me = i32::try_from(std::process::id()).expect("a pid fits i32");
        let mut buf = [0u8; 4096];
        let n = proc_path(me, &mut buf)
            .expect("path")
            .expect("macOS has the call");
        let exe = std::env::current_exe().expect("test binary");
        assert_eq!(&buf[..n], exe.as_os_str().as_encoded_bytes());
        assert!(
            proc_coalition(me)
                .expect("coalition")
                .is_some_and(|id| id > 0)
        );
        assert!(
            proc_path(me, &mut [0u8; 64]).is_err(),
            "libproc refuses a short buffer"
        );
    }

    // Mutation: read the socket's own address (unsi_addr) instead of its peer's: the listener alone
    // then counts.
    #[test]
    fn a_socket_connected_to_the_path_is_found_and_a_listener_is_not() {
        let me = i32::try_from(std::process::id()).expect("a pid fits i32");
        let dir = std::env::temp_dir().join(format!("coreslot-sys-sock-{me}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).expect("temp dir");
        let path = dir.join("peer-test.sock");
        let listener = UnixListener::bind(&path).expect("bind");
        let alone = holds_unix_socket_to(me, b"peer-test.sock").expect("scan");
        let stream = UnixStream::connect(&path).expect("connect");
        let connected = holds_unix_socket_to(me, b"peer-test.sock").expect("scan");
        let other = holds_unix_socket_to(me, b"docker.sock").expect("scan");
        drop((stream, listener));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!alone, "a listener is no connection");
        assert!(connected, "the connected socket is not found");
        assert!(!other);
    }
}
