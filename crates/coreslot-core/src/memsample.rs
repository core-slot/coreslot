//! The machine's memory and a process tree's: the host readings of a machine sample (PROTOCOL.md
//! section 23.2), the footprint and times of a command's tree (sections 20 and 23.1), whether a
//! process is still the one a hold names, container work, and Docker's VM process. A tree is
//! measured from one listing of the process table, and a process counts only with the start time
//! its root carries.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use coreslot_sys::host;
use coreslot_sys::proc::{self, ProcEntry, ProcTable, ProcUsage};

use crate::hooks;
use crate::spec::{HostNs, Mib, MonoNs, Pid, ProcRoot};

/// The watchdog's sampling period: a run ticks every 2 s.
pub const PERIOD_NS: i64 = 2_000_000_000;

/// The age past which a sample is no reading, three periods: two samples further apart are a gap.
const STALE_NS: i64 = 3 * PERIOD_NS;

/// How far the host clock and the awake clock may advance apart before the machine counts as
/// having slept between two samples.
const GAP_SKEW_NS: i64 = 1_000_000_000;

/// How much later than its root's start a process may have started and still be that root: the
/// listing's start time and the clock a hold read differ by the kernel's rounding.
const START_SLACK_NS: i64 = 1_000_000_000;

/// The user, system and page-wait time one process has spent, in ns. Page wait is read where the
/// kernel reports it (macOS 27 and later).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TreeTimes {
    pub user_ns: u64,
    pub sys_ns: u64,
    pub page_wait_ns: Option<u64>,
}

/// A tree's footprint and the times of each process read, by ascending pid. The footprint adds
/// each process's own memory (macOS: its physical footprint; Linux: `RssAnon + VmSwap`) and the
/// largest shared memory among them once (Linux's `RssShmem`, mapped by several but held once;
/// macOS has none).
#[derive(Debug, PartialEq, Eq)]
pub struct Tree {
    pub footprint: Mib,
    /// The footprint in KiB, which a run's peak keeps (section 20).
    pub kib: u64,
    pub times: Vec<(Pid, TreeTimes)>,
}

/// A measure of a root: its value, no reading (a listing that failed, or a live tree none of whose
/// processes could be read), or a root that is gone (not listed, or listed with a later start).
#[derive(Debug, PartialEq, Eq)]
pub enum Reading<T> {
    Measured(T),
    Failed,
    Exited,
}

/// The process table could not be listed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ListingFailed;

/// Lists the process table into a buffer it keeps. In a test build the reading `FailListing`
/// makes the next N listings fail: the sampler counts the listings it failed and fails another
/// while that count is below N.
pub struct Sampler {
    table: ProcTable,
    fail_listing: fn() -> Option<i64>,
    failed: i64,
    /// The tree the last [`Sampler::tree`] listed: its processes by ascending pid, and whether
    /// one of them runs a container program. Empty when that listing failed or its root was gone.
    last: (Vec<i32>, bool),
}

impl Default for Sampler {
    fn default() -> Self {
        Self::new()
    }
}

impl Sampler {
    pub fn new() -> Self {
        Sampler {
            table: ProcTable::new(),
            fail_listing: || hooks::reading("FailListing"),
            failed: 0,
            last: (Vec::new(), false),
        }
    }

    fn list(&mut self) -> Result<&[ProcEntry], ListingFailed> {
        if (self.fail_listing)().is_some_and(|n| self.failed < n) {
            self.failed += 1;
            return Err(ListingFailed);
        }
        crate::store::count(crate::store::Count::ProcTable);
        self.table.refresh().map_err(|_| ListingFailed)
    }

    /// The footprint and times of `root` and every process below it, from one listing and one
    /// read of each process. A process that cannot be read (it exited after the listing) is
    /// skipped. The tree is kept for [`Sampler::container_client`].
    pub fn tree(&mut self, root: ProcRoot) -> Reading<Tree> {
        let (tree, last) = match self.list() {
            Ok(procs) => tree_in(procs, &root, |pid| proc::proc_usage(pid).ok()),
            Err(ListingFailed) => (Reading::Failed, (Vec::new(), false)),
        };
        self.last = last;
        tree
    }

    /// For each root, from one listing, the summed footprint of its descendants, the root itself
    /// excluded, with their largest shared memory once. A live root with nothing below it reads 0;
    /// a root below pid 2, absent or reused has `None`.
    pub fn footprints(&mut self, roots: &[ProcRoot]) -> Result<Vec<Option<Mib>>, ListingFailed> {
        let procs = self.list()?;
        Ok(footprints_in(roots, procs, |pid| {
            proc::proc_usage(pid).ok()
        }))
    }

    /// Whether the process that started as `root` is still listed: its pid is, with a start no
    /// more than 1 s after the root's. A pid that started later was reused by another process.
    pub fn alive(&mut self, root: ProcRoot) -> Result<bool, ListingFailed> {
        Ok(alive_in(self.list()?, &root))
    }

    /// For each root, from one listing, whether it is still listed, as [`Sampler::alive`] says;
    /// with no root, nothing is listed.
    pub fn alive_each(&mut self, roots: &[ProcRoot]) -> Result<Vec<bool>, ListingFailed> {
        if roots.is_empty() {
            return Ok(Vec::new());
        }
        let procs = self.list()?;
        Ok(roots.iter().map(|r| alive_in(procs, r)).collect())
    }

    /// Whether the tree the last [`Sampler::tree`] listed is container work: a program named
    /// `docker`, `docker-compose` or `podman`, or on macOS a process holding a unix socket
    /// connected to a path whose last element is `docker.sock`. A failed listing or a gone root
    /// is none. It lists nothing, so a process born since that listing is seen at the next.
    pub fn container_client(&self) -> bool {
        container_in(&self.last, |pid| {
            proc::holds_unix_socket_to(pid, b"docker.sock").unwrap_or(false)
        })
    }
}

fn name(p: &ProcEntry) -> &[u8] {
    p.name.get(..usize::from(p.name_len)).unwrap_or_default()
}

fn alive_in(procs: &[ProcEntry], root: &ProcRoot) -> bool {
    let latest = root.start.0.saturating_add(START_SLACK_NS);
    procs
        .iter()
        .any(|p| p.pid == root.pid.get() && p.start_ns <= latest)
}

/// Each listed parent's children.
fn children(procs: &[ProcEntry]) -> HashMap<i32, Vec<i32>> {
    let mut out: HashMap<i32, Vec<i32>> = HashMap::new();
    for p in procs.iter().filter(|p| p.pid != p.ppid) {
        out.entry(p.ppid).or_default().push(p.pid);
    }
    out
}

/// `root` and every process below it, sorted.
fn descendants(root: i32, children: &HashMap<i32, Vec<i32>>) -> Vec<i32> {
    let mut out = vec![root];
    let mut seen = HashSet::from([root]);
    let mut i = 0;
    while let Some(&pid) = out.get(i) {
        for &c in children.get(&pid).into_iter().flatten() {
            if seen.insert(c) {
                out.push(c);
            }
        }
        i += 1;
    }
    out.sort_unstable();
    out
}

/// The tree of `root` in `procs`, each process read once by `read`; `Failed` when not one of them
/// could be read, as on macOS for a tree of another user's processes. With it come its processes
/// and whether one runs a container program, found in one pass over the listing that looks each
/// such program's pid up in the sorted processes.
fn tree_in(
    procs: &[ProcEntry],
    root: &ProcRoot,
    read: impl Fn(i32) -> Option<ProcUsage>,
) -> (Reading<Tree>, (Vec<i32>, bool)) {
    if !alive_in(procs, root) {
        return (Reading::Exited, (Vec::new(), false));
    }
    let pids = descendants(root.pid.get(), &children(procs));
    let named = procs
        .iter()
        .any(|p| container_program(name(p)) && pids.binary_search(&p.pid).is_ok());
    let tree = tree_sum(&pids, read).map_or(Reading::Failed, Reading::Measured);
    (tree, (pids, named))
}

/// The tree of `pids`, each read once by `read`; `None` when not one of them could be read.
fn tree_sum(pids: &[i32], read: impl Fn(i32) -> Option<ProcUsage>) -> Option<Tree> {
    let (mut kib, mut shared) = (0u64, 0u64);
    let mut times = Vec::new();
    for &pid in pids {
        let (Some(u), Some(p)) = (read(pid), Pid::new(pid.into())) else {
            continue;
        };
        kib = kib.saturating_add(u.footprint_kib);
        shared = shared.max(u.shared_kib);
        let t = TreeTimes {
            user_ns: u.user_ns,
            sys_ns: u.sys_ns,
            page_wait_ns: u.page_wait_ns,
        };
        times.push((p, t));
    }
    let kib = kib.saturating_add(shared);
    (!times.is_empty()).then_some(Tree {
        footprint: Mib(kib >> 10),
        kib,
        times,
    })
}

fn footprints_in(
    roots: &[ProcRoot],
    procs: &[ProcEntry],
    read: impl Fn(i32) -> Option<ProcUsage>,
) -> Vec<Option<Mib>> {
    let children = children(procs);
    let sum = |root: &ProcRoot| {
        if root.pid.get() < 2 || !alive_in(procs, root) {
            return None;
        }
        let (mut kib, mut shared) = (0u64, 0u64);
        for pid in descendants(root.pid.get(), &children) {
            if pid == root.pid.get() {
                continue;
            }
            if let Some(u) = read(pid) {
                kib = kib.saturating_add(u.footprint_kib);
                shared = shared.max(u.shared_kib);
            }
        }
        Some(Mib(kib.saturating_add(shared) >> 10))
    };
    roots.iter().map(sum).collect()
}

/// A container client's program name, matched exactly.
fn container_program(name: &[u8]) -> bool {
    matches!(name, b"docker" | b"docker-compose" | b"podman")
}

fn container_in((pids, named): &(Vec<i32>, bool), socket: impl Fn(i32) -> bool) -> bool {
    *named || pids.iter().any(|&pid| socket(pid))
}

/// The host readings of a machine sample (PROTOCOL.md section 23.2) and its two clocks. The
/// counters are cumulative since boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostSample {
    /// Pages decompressed; Linux counts none.
    pub decomp: u64,
    /// Pages swapped in.
    pub swap_ins: u64,
    /// Linux: the µs some task stalled on memory (PSI), where the kernel reports it.
    pub psi_some_us: Option<u64>,
    pub swap_used: Mib,
    pub swap_free: Mib,
    /// macOS: the free space of the volume that holds the swap files.
    pub vm_volume_free: Option<Mib>,
    /// Linux: `MemAvailable`, which swap room counts there.
    pub mem_available: Option<Mib>,
    /// The host clock, which counts the time the machine slept.
    pub wall_ns: HostNs,
    /// The clock that does not count sleep.
    pub awake_ns: MonoNs,
}

/// Reads the machine's paging counters, swap room and clocks; `None` when they cannot be read. In
/// a test build the readings hook replaces the readings it names, by the Go field names.
pub fn read_host() -> Option<HostSample> {
    let c = host::host_counters().ok()?;
    let awake = host::awake_clock_ns();
    let wall = host::host_clock_ns();
    if awake == 0 || wall == 0 {
        return None;
    }
    let s = HostSample {
        decomp: c.decompressions,
        swap_ins: c.swapins,
        psi_some_us: c.psi_some_us,
        swap_used: Mib(c.swap_used_kib >> 10),
        swap_free: Mib(c.swap_free_kib >> 10),
        vm_volume_free: c.vm_volume_free_kib.map(|k| Mib(k >> 10)),
        mem_available: c.mem_available_kib.map(|k| Mib(k >> 10)),
        wall_ns: HostNs(wall),
        awake_ns: MonoNs(awake),
    };
    Some(overlay(s, hooks::reading))
}

/// `s` with the readings `reading` names replaced. `HasPSI` 0 or 1 says whether the stall is read;
/// a negative value is ignored.
fn overlay(mut s: HostSample, reading: impl Fn(&str) -> Option<i64>) -> HostSample {
    let num = |name| reading(name).and_then(|n| u64::try_from(n).ok());
    let has_psi = reading("HasPSI").map_or(s.psi_some_us.is_some(), |n| n != 0);
    let psi = num("PSISomeUS").or(s.psi_some_us).unwrap_or(0);
    s.psi_some_us = has_psi.then_some(psi);
    s.decomp = num("Decomp").unwrap_or(s.decomp);
    s.swap_ins = num("SwapIns").unwrap_or(s.swap_ins);
    s.swap_used = num("SwapUsedMiB").map_or(s.swap_used, Mib);
    s.swap_free = num("SwapFreeMiB").map_or(s.swap_free, Mib);
    s.vm_volume_free = num("VMVolumeFreeMiB").map(Mib).or(s.vm_volume_free);
    s.mem_available = num("MemAvailableMiB").map(Mib).or(s.mem_available);
    s.wall_ns = num("WallNS").map_or(s.wall_ns, HostNs);
    s.awake_ns = num("AwakeNS").map_or(s.awake_ns, MonoNs);
    s
}

/// Whether `prev` and `cur` are too far apart to compare: the host clock went back or advanced by
/// more than three periods, the two clocks advanced by amounts more than 1 s apart (the machine
/// slept), or a counter went back (a reboot). The stall counts only when both samples have it.
pub fn gap(prev: &HostSample, cur: &HostSample) -> bool {
    let wall = i128::from(cur.wall_ns.0) - i128::from(prev.wall_ns.0);
    let awake = i128::from(cur.awake_ns.0) - i128::from(prev.awake_ns.0);
    wall < 0
        || wall > i128::from(STALE_NS)
        || (wall - awake).abs() > i128::from(GAP_SKEW_NS)
        || cur.decomp < prev.decomp
        || cur.swap_ins < prev.swap_ins
        || matches!((prev.psi_some_us, cur.psi_some_us), (Some(p), Some(c)) if c < p)
}

/// The memory the kernel can hand out without paging anything anonymous out (macOS), or
/// `MemAvailable` (Linux), and there the room under this process's cgroup limits when that is
/// smaller.
pub fn headroom() -> Option<Mib> {
    let mib = Mib(host::headroom_kib().ok()? >> 10);
    if !cfg!(target_os = "linux") {
        return Some(mib);
    }
    let own = std::fs::read("/proc/self/cgroup").ok();
    let room = own.and_then(|own| cgroup_room(&own, |p| std::fs::read(p)));
    Some(room.map_or(mib, |r| mib.min(r)))
}

/// The machine's physical memory, never a cgroup's limit.
pub fn mem_total() -> Option<Mib> {
    Some(Mib(host::mem_total_kib().ok()? >> 10))
}

/// The room under the tightest `memory.max` of the cgroup v2 that the `0::` line of `self_cgroup`
/// (the text of `/proc/self/cgroup`) names and of its ancestors below `/sys/fs/cgroup`:
/// `memory.max` less `memory.current`, never below 0. A level whose `memory.max` is `max` or that
/// cannot be read is skipped. `None` when no level sets a limit, or with no `0::` line (cgroup v1).
pub fn cgroup_room(self_cgroup: &[u8], read: impl Fn(&Path) -> io::Result<Vec<u8>>) -> Option<Mib> {
    let cg = self_cgroup
        .split(|&b| b == b'\n')
        .find_map(|line| line.trim_ascii().strip_prefix(b"0::"))?;
    let num = |dir: &Path, name: &str| -> Option<i64> {
        let rel = dir.strip_prefix("/").unwrap_or(dir);
        let text = read(&Path::new("/sys/fs/cgroup").join(rel).join(name)).ok()?;
        std::str::from_utf8(&text).ok()?.trim().parse().ok()
    };
    let mut room: Option<u64> = None;
    let mut dir = Path::new(OsStr::from_bytes(cg));
    loop {
        if let (Some(limit), Some(current)) = (num(dir, "memory.max"), num(dir, "memory.current")) {
            let r = u64::try_from(limit.saturating_sub(current)).unwrap_or(0) >> 20;
            room = Some(room.map_or(r, |m| m.min(r)));
        }
        match dir.parent() {
            Some(p) if p != Path::new("/") && !p.as_os_str().is_empty() => dir = p,
            _ => break,
        }
    }
    room.map(Mib)
}

/// Docker Desktop's VM process and its footprint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DockerVm {
    pub pid: Pid,
    pub start_ns: i64,
    pub footprint: Mib,
}

/// The programs `docker_vm` matches, by the last element of their path: Docker's backend and
/// Docker VMM's VM. The kernel keeps 16 bytes of a name, which cuts both, so the path is what is
/// compared.
const DOCKER_BACKEND: &[u8] = b"com.docker.backend";
const DOCKER_VM: &[u8] = b"com.docker.sailor";

/// A process of the table `docker_vm` matches over: one running either program, or one that may
/// be (its kernel name says so) whose path or coalition could not be read.
struct VmProc {
    pid: i32,
    start_ns: i64,
    exe: Vec<u8>,
    coalition: u64,
    unread: bool,
}

/// What `docker_vm_state` found of Docker Desktop's VM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DockerVmState {
    /// No VM process: none in Docker's coalition, the one found gone since the listing, or off
    /// macOS.
    NotRunning,
    Identified(DockerVm),
    /// A VM may run but cannot be told: more than one candidate, a process that may be one could
    /// not be read, or the table could not be listed.
    NotIdentified,
}

/// Docker Desktop's VM when `docker_vm_state` identifies it, else `None`.
pub fn docker_vm(s: &mut Sampler) -> Option<DockerVm> {
    match docker_vm_state(s) {
        DockerVmState::Identified(vm) => Some(vm),
        _ => None,
    }
}

/// Finds Docker Desktop's VM: the one process of this user running `com.docker.sailor` in the
/// resource coalition of a process running `com.docker.backend`, from one listing. In a test build
/// the readings hook replaces its state (`DockerVMState` 1 identified, 2 not identified, any other
/// not running), footprint and pid, the pid standing for the start time too.
pub fn docker_vm_state(s: &mut Sampler) -> DockerVmState {
    let found = if cfg!(target_os = "macos") {
        let footprint = |pid| {
            proc::proc_usage(pid)
                .ok()
                .map(|u| Mib(u.footprint_kib >> 10))
        };
        vm_in(vm_procs(s), footprint)
    } else {
        DockerVmState::NotRunning
    };
    vm_overlay(found, hooks::reading)
}

/// The processes of this user that run either program, with their coalitions, or that may run one
/// and could not be read; `None` when the table cannot be listed.
fn vm_procs(s: &mut Sampler) -> Option<Vec<VmProc>> {
    let procs = s.list().ok()?;
    // Only macOS's listing reads the owner, and only macOS looks for the VM.
    #[cfg(target_os = "macos")]
    let procs = {
        let uid = coreslot_sys::fs::real_uid();
        procs.iter().filter(move |p| p.uid == uid)
    };
    let mut path = vec![0; 4096];
    let mut out = Vec::new();
    for p in procs {
        let exe = match proc::proc_path(p.pid, &mut path) {
            Ok(Some(n)) => path.get(..n).unwrap_or_default().to_vec(),
            _ => {
                if may_be_of_interest(name(p)) {
                    out.push(VmProc {
                        pid: p.pid,
                        start_ns: 0,
                        exe: Vec::new(),
                        coalition: 0,
                        unread: true,
                    });
                }
                continue;
            }
        };
        if !exe_is(&exe, DOCKER_BACKEND) && !exe_is(&exe, DOCKER_VM) {
            continue;
        }
        let coalition = proc::proc_coalition(p.pid).ok().flatten();
        out.push(VmProc {
            pid: p.pid,
            start_ns: p.start_ns,
            exe,
            coalition: coalition.unwrap_or(0),
            unread: coalition.is_none(),
        });
    }
    Some(out)
}

fn vm_in(procs: Option<Vec<VmProc>>, footprint: impl Fn(i32) -> Option<Mib>) -> DockerVmState {
    let Some(procs) = procs.filter(|p| !p.iter().any(|p| p.unread)) else {
        return DockerVmState::NotIdentified;
    };
    let docker: HashSet<u64> = procs
        .iter()
        .filter(|p| exe_is(&p.exe, DOCKER_BACKEND))
        .map(|p| p.coalition)
        .collect();
    let mut found = procs
        .iter()
        .filter(|p| exe_is(&p.exe, DOCKER_VM) && docker.contains(&p.coalition));
    let vm = match (found.next(), found.next()) {
        (None, _) => return DockerVmState::NotRunning,
        (Some(_), Some(_)) => return DockerVmState::NotIdentified,
        (Some(vm), None) => vm,
    };
    // A footprint that cannot be read is a VM gone since the listing.
    let pid = Pid::new(vm.pid.into()).zip(footprint(vm.pid));
    let vm = pid.map(|(pid, footprint)| DockerVm {
        pid,
        start_ns: vm.start_ns,
        footprint,
    });
    vm.map_or(DockerVmState::NotRunning, DockerVmState::Identified)
}

/// `found` as the readings hook says: `DockerVMState` 1 is a VM (pid 1 when neither the hook nor
/// the machine names one), 2 one not identified, any other none; `DockerVMFootprintMiB` its
/// footprint and `DockerVMPID` its pid and start.
fn vm_overlay(found: DockerVmState, reading: impl Fn(&str) -> Option<i64>) -> DockerVmState {
    let one = Pid::new(1).map(|pid| DockerVm {
        pid,
        start_ns: 0,
        footprint: Mib(0),
    });
    let vm = match (reading("DockerVMState"), found) {
        (None | Some(1), DockerVmState::Identified(vm)) => Some(vm),
        (None, found) => return found,
        (Some(1), _) => one,
        (Some(2), _) => return DockerVmState::NotIdentified,
        (Some(_), _) => None,
    };
    let Some(mut vm) = vm else {
        return DockerVmState::NotRunning;
    };
    if let Some(mib) = reading("DockerVMFootprintMiB").and_then(|n| u64::try_from(n).ok()) {
        vm.footprint = Mib(mib);
    }
    if let Some(pid) = reading("DockerVMPID") {
        let Some(p) = Pid::new(pid) else {
            return DockerVmState::NotRunning;
        };
        (vm.pid, vm.start_ns) = (p, pid);
    }
    DockerVmState::Identified(vm)
}

/// Whether `comm`, the kernel's cut name of a process, may be the start of either program: what a
/// process whose path could not be read is judged by.
fn may_be_of_interest(comm: &[u8]) -> bool {
    comm.len() >= 15 && (DOCKER_BACKEND.starts_with(comm) || DOCKER_VM.starts_with(comm))
}

/// Whether the last element of `path` is `name`.
fn exe_is(path: &[u8], name: &[u8]) -> bool {
    path.rsplit(|&b| b == b'/').next() == Some(name)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use super::*;
    use crate::spec::WallNs;

    const S: i64 = 1_000_000_000;
    const MIB: u64 = 1024;

    fn entry(pid: i32, ppid: i32, start_ns: i64, name: &[u8]) -> ProcEntry {
        let mut n = [0; 32];
        n[..name.len()].copy_from_slice(name);
        ProcEntry {
            pid,
            ppid,
            #[cfg(target_os = "macos")]
            uid: 0,
            start_ns,
            name: n,
            name_len: u8::try_from(name.len()).unwrap(),
        }
    }

    fn root(pid: i32, start_ns: i64) -> ProcRoot {
        ProcRoot {
            pid: Pid::new(pid.into()).unwrap(),
            start: WallNs(start_ns),
        }
    }

    fn usage(kib: u64, shared_kib: u64, user_ns: u64) -> ProcUsage {
        ProcUsage {
            footprint_kib: kib,
            shared_kib,
            user_ns,
            sys_ns: 0,
            page_wait_ns: None,
        }
    }

    // The pids come sorted, as the container check's binary search needs, here where the walk
    // meets 7 before 5, a child of 7's lower sibling. Mutations: stop the walk at the root's
    // children (no grandchildren), and 6 is missing; drop the sort, and 5 follows 7.
    #[test]
    fn descendants_walk_the_whole_tree() {
        let procs: Vec<_> = [(2, 1), (3, 2), (4, 2), (5, 3), (6, 3), (7, 2), (8, 1)]
            .map(|(pid, ppid)| entry(pid, ppid, 0, b"x"))
            .into();
        assert_eq!(descendants(2, &children(&procs)), [2, 3, 4, 5, 6, 7]);
    }

    // A process that exited after the listing cannot be read: it is skipped, and the rest still
    // add up. Mutation: give up on the first failed read.
    #[test]
    fn tree_sum_skips_failed_reads() {
        let read = |pid| match pid {
            2 => Some(usage(100 * MIB, 0, 1)),
            4 => Some(usage(50 * MIB, 0, 2)),
            _ => None,
        };
        let tree = tree_sum(&[2, 3, 4], read).unwrap();
        assert_eq!((tree.footprint, tree.kib), (Mib(150), 150 << 10));
        let times: Vec<_> = tree
            .times
            .iter()
            .map(|(p, t)| (p.get(), t.user_ns))
            .collect();
        assert_eq!(times, [(2, 1), (4, 2)]);
    }

    // A tree none of whose processes could be read is no measured zero. Mutation: return a tree
    // for an empty sum.
    #[test]
    fn tree_sum_of_nothing_read_is_none() {
        assert_eq!(tree_sum(&[7], |_| None), None);
    }

    // Shared memory is mapped by several processes but held once: the largest counts. Mutation:
    // add every process's shared memory, and the tree reads 700.
    #[test]
    fn tree_sum_counts_shared_memory_once() {
        let read = |pid| Some(usage(100 * MIB, if pid == 2 { 300 } else { 200 } * MIB, 0));
        assert_eq!(tree_sum(&[2, 3], read).unwrap().footprint, Mib(500));
    }

    fn table() -> Vec<ProcEntry> {
        vec![
            entry(1, 0, 0, b"init"),
            entry(10, 1, 1000 * S, b"sh"),
            entry(11, 10, 1001 * S, b"make"),
            entry(12, 11, 1002 * S, b"cc"),
            entry(13, 1, 1003 * S, b"other"),
            entry(20, 1, 1004 * S, b"sleep"),
        ]
    }

    // pid as MiB of its own, and shared memory of 50 and 40 below the root: a value read from the
    // wrong process shows.
    fn table_usage(pid: i32) -> Option<ProcUsage> {
        let shared = match pid {
            11 => 50,
            12 => 40,
            _ => 0,
        };
        Some(usage(
            u64::try_from(pid).unwrap() * 10 * MIB,
            shared * MIB,
            0,
        ))
    }

    // A root's descendants, itself excluded, with their largest shared memory once; a childless
    // root reads 0; pid 1, an absent pid and a reused one (listed with a start more than 1 s after
    // the root's) have none. Mutations: count the root, and the first reads 260; drop the start
    // test, and the reused root reads 160; drop the pid test, and pid 1 reads a sum.
    #[test]
    fn footprints_sum_descendants_without_the_root() {
        let roots = [
            root(10, 1000 * S),
            root(10, 1000 * S - S / 2),
            root(20, 1004 * S),
            root(10, 1000 * S - 2 * S),
            root(1, 0),
            root(99, 1000 * S),
        ];
        let got = footprints_in(&roots, &table(), table_usage);
        let want = [
            Some(Mib(110 + 120 + 50)),
            Some(Mib(280)),
            Some(Mib(0)),
            None,
            None,
            None,
        ];
        assert_eq!(got, want);
    }

    // A pid listed with a start more than 1 s after the root's was reused. Mutation: drop the
    // slack, and the second row is false; drop the start test, and the third is true.
    #[test]
    fn alive_needs_the_start_time() {
        let procs = [entry(10, 1, 5 * S, b"sh")];
        assert!(alive_in(&procs, &root(10, 5 * S)));
        assert!(alive_in(&procs, &root(10, 5 * S - S / 2)));
        assert!(!alive_in(&procs, &root(10, 3 * S)));
        assert!(!alive_in(&procs, &root(11, 5 * S)));
    }

    // A live root none of whose processes can be read (root's, on macOS) is no reading this
    // tick, not a gone root. Mutation: read it as exited.
    #[test]
    fn an_unreadable_live_tree_is_failed() {
        let (procs, live) = (table(), root(10, 1000 * S));
        assert_eq!(tree_in(&procs, &live, |_| None).0, Reading::Failed);
        assert_eq!(
            tree_in(&procs, &root(99, 0), table_usage).0,
            Reading::Exited
        );
        assert!(matches!(
            tree_in(&procs, &live, table_usage).0,
            Reading::Measured(_)
        ));
    }

    // Names match exactly: no case folding, no prefix. Mutation: fold the case, and "Docker"
    // reddens.
    #[test]
    fn container_program_names() {
        for (name, want) in [
            (&b"docker"[..], true),
            (b"docker-compose", true),
            (b"podman", true),
            (b"dockerd", false),
            (b"docker.sh", false),
            (b"Docker", false),
            (b"", false),
            (b"com.docker.backend", false),
        ] {
            assert_eq!(
                container_program(name),
                want,
                "{:?}",
                String::from_utf8_lossy(name)
            );
        }
    }

    // The walk goes below the root, a process holding Docker's socket counts, and a reused root
    // is none. Mutations: test the root's name alone, and root 10 reddens; ignore the socket, and
    // root 30 does; drop the start test, and the reused root does; match a name anywhere in the
    // listing, not only among the members, and root 20 does.
    #[test]
    fn container_client_walks_the_tree() {
        let procs = [
            entry(10, 1, 10 * S, b"sh"),
            entry(11, 10, 10 * S, b"docker"),
            entry(20, 1, 10 * S, b"sh"),
            entry(21, 20, 10 * S, b"dockerd"),
            entry(30, 1, 10 * S, b"sh"),
            entry(31, 30, 10 * S, b"node"),
        ];
        let socket = |pid| pid == 31;
        for (r, want) in [
            (root(10, 10 * S), true),
            (root(11, 10 * S), true),
            (root(20, 10 * S), false),
            (root(30, 10 * S), true),
            (root(10, 5 * S), false),
        ] {
            assert_eq!(
                container_in(&tree_in(&procs, &r, |_| None).1, socket),
                want,
                "root {}",
                r.pid.get()
            );
        }
    }

    fn files(kv: &[(&str, String)]) -> impl Fn(&Path) -> io::Result<Vec<u8>> {
        let m: HashMap<PathBuf, Vec<u8>> = kv
            .iter()
            .map(|(k, v)| (PathBuf::from(k), format!("{v}\n").into_bytes()))
            .collect();
        move |p: &Path| {
            m.get(p)
                .cloned()
                .ok_or_else(|| io::ErrorKind::NotFound.into())
        }
    }

    // Mutation: read the leaf only (no walk up), and a leaf of max under a 4 GiB parent gives no
    // room instead of 3072.
    #[test]
    fn cgroup_room_takes_the_tightest_level() {
        const GIB: i64 = 1 << 30;
        let g = |n: i64| n.to_string();
        let max = || "max".to_string();
        let leaf = "/sys/fs/cgroup/a/b/memory";
        let up = "/sys/fs/cgroup/a/memory";
        let at = |dir: &str, name: &str| format!("{dir}.{name}");
        let (lm, lc, um, uc) = (
            at(leaf, "max"),
            at(leaf, "current"),
            at(up, "max"),
            at(up, "current"),
        );
        let own = b"0::/a/b\n";
        type Case<'a> = (&'a str, &'a [u8], Vec<(&'a str, String)>, Option<u64>);
        let cases: [Case; 5] = [
            (
                "leaf max, parent 4 GiB with 1 GiB used",
                own,
                vec![
                    (&lm, max()),
                    (&lc, g(GIB)),
                    (&um, g(4 * GIB)),
                    (&uc, g(GIB)),
                ],
                Some(3072),
            ),
            (
                "leaf 2 GiB with 1.5 GiB used under 4 GiB",
                own,
                vec![
                    (&lm, g(2 * GIB)),
                    (&lc, g(3 * GIB / 2)),
                    (&um, g(4 * GIB)),
                    (&uc, g(2 * GIB)),
                ],
                Some(512),
            ),
            (
                "every level max",
                own,
                vec![(&lm, max()), (&lc, g(GIB)), (&um, max()), (&uc, g(GIB))],
                None,
            ),
            (
                "v1 only",
                b"12:memory:/a/b\n1:name=systemd:/a/b\n",
                vec![(&lm, g(GIB)), (&lc, g(0))],
                None,
            ),
            (
                "current above max",
                own,
                vec![(&lm, g(GIB)), (&lc, g(2 * GIB))],
                Some(0),
            ),
        ];
        for (name, own, kv, want) in cases {
            assert_eq!(cgroup_room(own, files(&kv)), want.map(Mib), "{name}");
        }
    }

    fn sample(wall_s: i64, awake_s: i64) -> HostSample {
        HostSample {
            decomp: 100,
            swap_ins: 100,
            psi_some_us: Some(100),
            swap_used: Mib(0),
            swap_free: Mib(0),
            vm_volume_free: None,
            mem_available: None,
            wall_ns: HostNs(u64::try_from(wall_s * S).unwrap()),
            awake_ns: MonoNs(u64::try_from(awake_s * S).unwrap()),
        }
    }

    // A laptop that slept between two samples advanced its host clock more than its awake clock:
    // a gap. Mutation: drop the divergence check, and a 3 s sleep inside one period passes.
    #[test]
    fn gap_detects_sleep_stall_and_reboot() {
        let prev = sample(1000, 900);
        for (name, wall, awake, want) in [
            ("slept 598 s", 600, 2, true),
            ("slept 3 s", 5, 2, true),
            ("one period awake", 2, 2, false),
            ("sampler stalled 7 s", 7, 7, true),
            ("a reading from before a reboot", -990, -890, true),
        ] {
            let cur = sample(1000 + wall, 900 + awake);
            assert_eq!(gap(&prev, &cur), want, "{name}");
        }
    }

    // The counters count from boot, so one that went back is a reboot; the stall counts only when
    // both samples have it. Mutations: dropping any counter's term makes its row comparable;
    // comparing the stall without both makes the last row a gap.
    #[test]
    fn gap_when_a_counter_went_back() {
        let prev = sample(1000, 900);
        type Edit = (&'static str, fn(&mut HostSample), bool);
        let edits: [Edit; 5] = [
            ("all forward", |_| {}, false),
            ("decompressions back", |s| s.decomp = 1, true),
            ("swap-ins back", |s| s.swap_ins = 1, true),
            ("stall back", |s| s.psi_some_us = Some(1), true),
            ("stall missing", |s| s.psi_some_us = None, false),
        ];
        for (name, edit, want) in edits {
            let mut cur = sample(1002, 902);
            (cur.decomp, cur.swap_ins, cur.psi_some_us) = (200, 200, Some(200));
            edit(&mut cur);
            assert_eq!(gap(&prev, &cur), want, "{name}");
        }
    }

    // The readings hook replaces the readings it names, by their Go names, and keeps the others;
    // names of other readers are ignored. Mutation: ignore HasPSI, and the stall stays unread.
    #[test]
    fn readings_replace_named_fields() {
        let nums = |name: &str| match name {
            "Decomp" => Some(5),
            "HasPSI" => Some(1),
            "SwapFreeMiB" => Some(100),
            "MemAvailableMiB" => Some(7),
            "WallNS" => Some(3 * S),
            "AwakeNS" => Some(2 * S),
            "DockerVMState" | "FailListing" => Some(9),
            _ => None,
        };
        let mut base = sample(1, 1);
        (base.psi_some_us, base.swap_ins, base.swap_used) = (None, 7, Mib(9));
        let got = overlay(base, nums);
        let want = HostSample {
            decomp: 5,
            swap_ins: 7,
            psi_some_us: Some(0),
            swap_used: Mib(9),
            swap_free: Mib(100),
            vm_volume_free: None,
            mem_available: Some(Mib(7)),
            wall_ns: HostNs(3_000_000_000),
            awake_ns: MonoNs(2_000_000_000),
        };
        assert_eq!(got, want);
    }

    const BACKEND: &str = "/Applications/Docker.app/Contents/MacOS/com.docker.backend";
    const KRUN: &str = "/Applications/Docker.app/Contents/MacOS/com.docker.krun";
    const SAILOR: &str = "/Applications/Docker.app/Contents/MacOS/com.docker.sailor";

    fn vp(pid: i32, exe: &str, coalition: u64) -> VmProc {
        VmProc {
            pid,
            start_ns: i64::from(pid) * 10,
            exe: exe.as_bytes().to_vec(),
            coalition,
            unread: false,
        }
    }

    const NOT_RUNNING: DockerVmState = DockerVmState::NotRunning;

    fn lost(mut p: VmProc) -> VmProc {
        p.unread = true;
        p
    }

    // footprints are 100 MiB times the pid, so a footprint read from the wrong process shows.
    fn vm(procs: Vec<VmProc>) -> DockerVmState {
        vm_in(Some(procs), |pid| {
            Some(Mib(u64::try_from(pid).unwrap() * 100))
        })
    }

    fn found(pid: i32) -> DockerVmState {
        DockerVmState::Identified(DockerVm {
            pid: Pid::new(pid.into()).unwrap(),
            start_ns: i64::from(pid) * 10,
            footprint: Mib(u64::try_from(pid).unwrap() * 100),
        })
    }

    // The sailor in the coalition of Docker's backend is the VM, with its pid, start and footprint;
    // one outside it is not Docker's; two inside cannot be told apart (not identified); without the
    // backend there is no Docker coalition; krun is no VM. Mutations: match the sailor by name alone
    // (rows 2 and 5), take the first candidate (row 3), read the backend's footprint (row 1), answer
    // two candidates as not running (row 3).
    #[test]
    fn docker_vm_is_the_one_sailor_in_dockers_coalition() {
        let rows = [
            (
                vec![
                    vp(5, "/bin/zsh", 9),
                    vp(6, BACKEND, 1147),
                    vp(7, BACKEND, 1147),
                    vp(8, SAILOR, 1147),
                ],
                found(8),
            ),
            (
                vec![
                    vp(6, BACKEND, 1147),
                    vp(8, SAILOR, 1147),
                    vp(9, SAILOR, 2000),
                ],
                found(8),
            ),
            (
                vec![
                    vp(6, BACKEND, 1147),
                    vp(8, SAILOR, 1147),
                    vp(9, SAILOR, 1147),
                ],
                DockerVmState::NotIdentified,
            ),
            (
                vec![vp(8, SAILOR, 2000), vp(9, "/bin/zsh", 2000)],
                NOT_RUNNING,
            ),
            (vec![vp(6, BACKEND, 1147), vp(9, SAILOR, 2000)], NOT_RUNNING),
            (vec![vp(6, BACKEND, 1147), vp(8, KRUN, 1147)], NOT_RUNNING),
            (vec![], NOT_RUNNING),
        ];
        for (i, (procs, want)) in rows.into_iter().enumerate() {
            assert_eq!(vm(procs), want, "row {}", i + 1);
        }
    }

    // A process of interest that could not be read leaves the answer open, and so does a table that
    // cannot be listed: not identified, never not running; a VM gone since the listing is not
    // running. Mutations: skip an unread process, and the first row finds 8; answer an unlisted
    // table as not running.
    #[test]
    fn docker_vm_unread_or_unlisted_is_not_identified() {
        let rows = [
            vec![
                vp(6, BACKEND, 1147),
                vp(8, SAILOR, 1147),
                lost(vp(9, SAILOR, 0)),
            ],
            vec![lost(vp(6, BACKEND, 0)), vp(8, SAILOR, 1147)],
            vec![lost(vp(6, "", 0))],
        ];
        for procs in rows {
            assert_eq!(vm(procs), DockerVmState::NotIdentified);
        }
        assert_eq!(vm_in(None, |_| Some(Mib(1))), DockerVmState::NotIdentified);
        let gone = vm_in(
            Some(vec![vp(6, BACKEND, 1147), vp(8, SAILOR, 1147)]),
            |_| None,
        );
        assert_eq!(gone, NOT_RUNNING);
    }

    // The path's last element decides, not the kernel's cut name nor a directory. Mutation: match
    // any path that contains the name, and pid 9 or 10 makes two candidates.
    #[test]
    fn docker_vm_name_from_the_paths_last_element() {
        let procs = vec![
            vp(6, BACKEND, 1147),
            vp(8, SAILOR, 1147),
            vp(9, "/tmp/com.docker.sailor/other", 1147),
            vp(10, "/tmp/com.docker.sailor.old", 1147),
        ];
        assert_eq!(vm(procs), found(8));
        assert_eq!(
            vm(vec![
                vp(6, "/x/com.docker.backend2", 1147),
                vp(8, SAILOR, 1147)
            ]),
            NOT_RUNNING
        );
    }

    // The kernel's 15 or 16 bytes of a name say whether an unreadable process may be the backend
    // or the VM. Mutation: a prefix test either way round, or none, reddens a row.
    #[test]
    fn may_be_of_interest_by_the_cut_name() {
        for (comm, want) in [
            (&b"com.docker.backe"[..], true),
            (b"com.docker.back", true),
            (b"com.docker.sailo", true),
            (b"com.docker.krun", false),
            (b"com", false),
            (b"", false),
            (b"zsh", false),
            (b"com.docker.backend2", false),
        ] {
            assert_eq!(
                may_be_of_interest(comm),
                want,
                "{:?}",
                String::from_utf8_lossy(comm)
            );
        }
    }

    // The readings hook replaces the VM's state (1 identified, 2 not identified, any other not
    // running), footprint and pid, the pid standing for the start too. Mutations: ignore the state,
    // and rows 2 and 3 keep the machine's VM; map 2 to not running, and row 3 says so; ignore the
    // footprint, and row 1 keeps 800.
    #[test]
    fn docker_vm_readings_hook() {
        let hook = |state: Option<i64>, pid: Option<i64>| {
            move |name: &str| match name {
                "DockerVMState" => state,
                "DockerVMPID" => pid,
                "DockerVMFootprintMiB" => Some(4096),
                _ => None,
            }
        };
        let at = |pid: i64, start_ns| DockerVm {
            pid: Pid::new(pid).unwrap(),
            start_ns,
            footprint: Mib(4096),
        };
        let id = DockerVmState::Identified;
        assert_eq!(vm_overlay(found(8), hook(Some(1), None)), id(at(8, 80)));
        assert_eq!(vm_overlay(found(8), hook(Some(0), None)), NOT_RUNNING);
        assert_eq!(
            vm_overlay(found(8), hook(Some(2), None)),
            DockerVmState::NotIdentified
        );
        assert_eq!(
            vm_overlay(NOT_RUNNING, hook(Some(1), Some(77))),
            id(at(77, 77))
        );
        assert_eq!(vm_overlay(found(8), |_| None), found(8));
        assert_eq!(vm_overlay(NOT_RUNNING, |_| None), NOT_RUNNING);
        let open = DockerVmState::NotIdentified;
        assert_eq!(vm_overlay(open, |_| None), open);
    }

    fn listed(pid: u32) -> ProcRoot {
        let pid = i32::try_from(pid).unwrap();
        let mut t = ProcTable::new();
        let start = t
            .refresh()
            .unwrap()
            .iter()
            .find(|e| e.pid == pid)
            .unwrap()
            .start_ns;
        root(pid, start)
    }

    // With the reading FailListing at 2, the next two listings fail and the third reads. Mutation:
    // fail every listing while the reading is set, and the third is Failed.
    #[test]
    fn fail_listing_fails_the_next_n_listings() {
        let me = std::process::id();
        let mut s = Sampler {
            fail_listing: || Some(2),
            ..Sampler::new()
        };
        assert_eq!(s.tree(listed(me)), Reading::Failed);
        assert_eq!(s.alive(listed(me)), Err(ListingFailed));
        let Reading::Measured(tree) = s.tree(listed(me)) else {
            panic!("the third listing did not read");
        };
        // A small process's footprint can round to 0 MiB on Linux: its own times show the read.
        assert!(
            tree.times
                .iter()
                .any(|(p, _)| p.get() == i32::try_from(me).unwrap())
        );
    }

    // A tick's tree and its container checks read one listing of the process table. Mutation:
    // list the table again in the container check, and two or three listings count.
    #[test]
    fn a_tick_lists_the_table_once() {
        let me = listed(std::process::id());
        let mut s = Sampler::new();
        crate::store::counted();
        let tree = s.tree(ProcRoot { ..me });
        let client = (s.container_client(), s.container_client());
        assert_eq!(crate::store::counted()[4], 1, "process-table listings");
        assert!(matches!(tree, Reading::Measured(_)));
        assert_eq!(client, (false, false));
    }

    // A reaped child is gone, not measured at zero. Mutation: measure a root the listing does not
    // hold, and its tree reads.
    #[test]
    fn an_exited_root_is_exited() {
        let before = crate::spec::WallNs(
            i64::try_from(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
            )
            .unwrap(),
        );
        let mut child = Command::new("true").spawn().unwrap();
        child.wait().unwrap();
        let gone = ProcRoot {
            pid: Pid::new(child.id().into()).unwrap(),
            start: before,
        };
        let mut s = Sampler::new();
        assert_eq!(s.alive(ProcRoot { ..gone }), Ok(false));
        assert_eq!(s.tree(gone), Reading::Exited);
    }

    // A live childless root reads 0 and is alive with its start, not with an earlier one.
    #[test]
    fn a_childless_child_reads_zero() {
        let mut child = Command::new("sleep").arg("60").spawn().unwrap();
        let r = listed(child.id());
        let mut s = Sampler::new();
        let got = s.footprints(&[ProcRoot { ..r }]);
        let reused = ProcRoot {
            pid: r.pid,
            start: WallNs(r.start.0 - 10 * S),
        };
        let alive = (s.alive(ProcRoot { ..r }), s.alive(reused));
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(got, Ok(vec![Some(Mib(0))]));
        assert_eq!(alive, (Ok(true), Ok(false)));
    }

    // The headroom reads and is within the total; a cgroup at its limit leaves it 0.
    #[test]
    fn host_readings_live() {
        let (total, room) = (mem_total().unwrap(), headroom().unwrap());
        assert!(
            total > Mib(0) && room <= total,
            "headroom {room:?} of {total:?}"
        );
        let a = read_host().unwrap();
        let b = read_host().unwrap();
        assert!(b.wall_ns >= a.wall_ns && b.awake_ns >= a.awake_ns);
        assert!(!gap(&a, &b));
    }
}
