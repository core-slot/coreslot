//! The opt-in recorder of what a run waited for (docs/telemetry.md): one JSON line per event of a
//! run in `telemetry/events.jsonl`, and there too the machine-wide `memory` line; one line per
//! machine sample in `telemetry/samples.jsonl`. It only observes: it never enters the admission
//! section itself (a tick writes its sample line inside the one it holds), and an error costs its
//! line and is returned for the caller to drop, never to act on.

use std::ffi::OsStr;
use std::io;
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;

use coreslot_sys::fs::{Dir, OpenHow, write_once};
use coreslot_sys::host::{self, LinuxParts, TelemetryReadings};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::memsample::{HostSample, Sampler, gap};
use crate::spec::{HoldName, Label, Mib, WallNs};
use crate::store::Store;
use crate::store::format::FormatState;
use crate::store::holds::LiveHold;
use crate::store::layout::Entry;
use crate::store::policy::{FILE_MODE, Opened, Stray};
use crate::store::runlog::MAX_RUN_LINE;
use crate::store::section::Section;
use crate::watch::{self, Detector, Kept, NoRound, RunningHold, StopRound};
use crate::wire::escape::escape_json_line;

/// A line's `v`.
const SCHEMA: u32 = 1;
const EVENTS: &str = "events.jsonl";
const SAMPLES: &str = "samples.jsonl";
/// Each file's one older generation, and the size at which a file is rotated to it.
const EVENTS_OLD: &str = "events.1.jsonl";
const SAMPLES_OLD: &str = "samples.1.jsonl";
const ROTATE_AT: u64 = 256 << 20;
const MEMORY_STAMP: &str = "memory.stamp";
/// How long a claimed stamp holds: under a run's 30 s cadence, so that a lone run whose ask comes
/// a moment early does not miss a window and write every other time.
const LINE_EVERY_NS: i64 = 25_000_000_000;
/// How many of the largest processes a `memory` line names.
const TOP_N: usize = 5;
/// The keys a run's line has before its event's own; an event key of these names is not written.
const COMMON: [&str; 10] = [
    "v", "e", "time_ns", "up_ns", "awake_ns", "lost", "run", "attempt", "n", "label",
];

/// An event of a run, by the name its line carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    Enqueue,
    Waiting,
    Admitted,
    Interrupted,
    Cancelled,
    Refused,
    Timeout,
    Ended,
    Outside,
    Live,
    NotStarted,
    Stopped,
    Kept,
    Trim,
    Sent,
}

/// The keys an event adds to the common ones of its line, each encoded as it is added and written
/// in that order.
#[derive(Clone, Debug, Default)]
pub struct Fields {
    keys: Vec<(&'static str, Vec<u8>)>,
    /// A value could not be encoded: the line is lost.
    unencodable: bool,
}

impl Fields {
    /// The fields with `key` set to `value`.
    pub fn with(mut self, key: &'static str, value: impl Serialize) -> Fields {
        match serde_json::to_vec(&value) {
            Ok(v) => self.keys.push((key, v)),
            Err(_) => self.unencodable = true,
        }
        self
    }
}

/// The recorder of one run, over the state directory its run opened. It creates nothing before its
/// first line, which makes `telemetry/` and the file.
pub struct Recorder<'s> {
    store: &'s Store,
    run: String,
    label: String,
    attempt: u32,
    /// The run's lines so far.
    n: u64,
    /// The lines not written since the last line that was.
    lost: u64,
    /// No line is written any more, or ever (a recorder not enabled).
    stopped: bool,
}

impl<'s> Recorder<'s> {
    /// The recorder of the run `run_id`; one not `enabled` reads and writes nothing.
    pub fn new(store: &'s Store, run_id: &str, label: &Label, enabled: bool) -> Recorder<'s> {
        Recorder {
            store,
            run: run_id.to_owned(),
            label: String::from_utf8_lossy(label.as_bytes()).into_owned(),
            attempt: 1,
            n: 0,
            lost: 0,
            stopped: !enabled,
        }
    }

    /// Sets the attempt the next lines name, from 1.
    pub fn set_attempt(&mut self, attempt: u32) {
        self.attempt = attempt;
    }

    /// Ends the recorder for a reason `FORMAT` cannot show, such as a failed release: no line is
    /// written after it.
    pub fn stop(&mut self) {
        self.stopped = true;
    }

    /// Writes one line of `event`: the common keys of a run's line, then `fields`.
    pub fn emit(&mut self, event: Event, fields: &Fields) -> io::Result<()> {
        if !self.live() {
            return Ok(());
        }
        self.n += 1;
        self.write(event, fields, true)
    }

    /// Appends the line of the machine sample `i` to `samples.jsonl` in one write, inside the
    /// section `sec` its caller holds, once `events.jsonl` and `samples.jsonl` are each rotated to
    /// one older generation at 256 MiB. A failed rotation of `samples.jsonl` costs the line.
    pub fn sample(&mut self, sec: &Section<'_>, i: &SampleInputs<'_>) -> io::Result<()> {
        self.sample_at(sec, i, ROTATE_AT)
    }

    fn sample_at(&mut self, sec: &Section<'_>, i: &SampleInputs<'_>, bound: u64) -> io::Result<()> {
        if !self.live() {
            return Ok(());
        }
        let d = self.dir()?;
        let _ = sec.rotate(&d, Entry::Telemetry, EVENTS, EVENTS_OLD, bound);
        let rotated = sec.rotate(&d, Entry::Telemetry, SAMPLES, SAMPLES_OLD, bound);
        rotated.map_err(|e| io::Error::other(e.text()))?;
        let mut line = serde_json::to_vec(&sample_line(i))?;
        line.push(b'\n');
        escape_json_line(&mut line);
        let f = self.open(&d, SAMPLES, true)?.file;
        let whole = write_once(f.as_fd(), &line)?;
        whole
            .then_some(())
            .ok_or_else(|| io::Error::other("a short write"))
    }

    /// Writes the machine-wide `memory` line, which names no run, at most once per window across
    /// processes (`claim`), and on macOS only: no other system has its sweep. Go sweeps in a
    /// goroutine so that the caller never waits; here there is one event loop and no thread, so
    /// the sweep is synchronous and the caller waits for one listing and two reads of each of this
    /// user's processes.
    pub fn memory_line(&mut self, sampler: &mut Sampler) -> io::Result<()> {
        if !cfg!(target_os = "macos") {
            return Ok(());
        }
        self.memory_line_of(|| sweep(sampler).map(|(all, vm)| memory_fields(all, vm)))
    }

    /// Writes the `memory` line `read` returns when the stamp is claimed; `None` writes nothing.
    fn memory_line_of(&mut self, read: impl FnOnce() -> Option<Fields>) -> io::Result<()> {
        if !self.live() || !self.claim(MEMORY_STAMP)? {
            return Ok(());
        }
        match read() {
            Some(fields) => self.write("memory", &fields, false),
            None => Ok(()),
        }
    }

    /// Whether a line may be written. `FORMAT` is read before each line, so that no line goes into
    /// a directory whose format this client does not implement; one that finds another format, a
    /// malformed one or none stays silent even if a good one comes back.
    fn live(&mut self) -> bool {
        self.stopped = self.stopped || !matches!(self.store.read_format(), FormatState::Ours);
        !self.stopped
    }

    /// Writes one line of `event`, with the run's keys when `run`, in one write. A line that
    /// cannot be encoded, does not fit 4096 bytes or cannot be written is counted in the `lost` of
    /// the next.
    fn write(&mut self, event: impl Serialize, fields: &Fields, run: bool) -> io::Result<()> {
        let written = self.line(event, fields, run).and_then(|line| {
            let f = self.open(&self.dir()?, EVENTS, true)?.file;
            let whole = write_once(f.as_fd(), &line)?;
            whole
                .then_some(())
                .ok_or_else(|| io::Error::other("a short write"))
        });
        self.lost = match written {
            Ok(()) => 0,
            Err(_) => self.lost.saturating_add(1),
        };
        written
    }

    fn line(&self, event: impl Serialize, fields: &Fields, run: bool) -> io::Result<Vec<u8>> {
        let mut common = Fields::default()
            .with("v", SCHEMA)
            .with("e", event)
            .with("time_ns", host::wall_ns())
            .with("up_ns", host::host_clock_ns())
            .with("awake_ns", host::awake_clock_ns())
            .with("lost", self.lost);
        if run {
            common = common
                .with("run", &self.run)
                .with("attempt", self.attempt)
                .with("n", self.n)
                .with("label", &self.label);
        }
        if fields.unencodable {
            return Err(io::Error::other("a value that cannot be encoded"));
        }
        let own = fields.keys.iter().filter(|(k, _)| !COMMON.contains(k));
        let mut line = vec![b'{'];
        for (i, (key, value)) in common.keys.iter().chain(own).enumerate() {
            if i > 0 {
                line.push(b',');
            }
            serde_json::to_writer(&mut line, key)?;
            line.push(b':');
            line.extend_from_slice(value);
        }
        line.extend_from_slice(b"}\n");
        escape_json_line(&mut line);
        if line.len() > MAX_RUN_LINE {
            return Err(io::Error::other("a line over 4096 bytes"));
        }
        Ok(line)
    }

    /// `telemetry/` through the store's checks, created when absent.
    fn dir(&self) -> io::Result<Dir> {
        let d = self.store.dir(Entry::Telemetry);
        d.map_err(|e| io::Error::other(e.text()))
    }

    /// The telemetry file `name` of `d`, as [`Recorder::dir`] opened it, through the store's
    /// checks, created when absent; opened for appending when `append`.
    fn open(&self, d: &Dir, name: &str, append: bool) -> io::Result<Opened> {
        let name = OsStr::new(name);
        for create_excl in [false, true, false] {
            let how = OpenHow {
                write: true,
                create_excl,
                append,
                mode: FILE_MODE,
            };
            match self.store.open_in(d, Entry::Telemetry, name, how) {
                Ok(opened) => return Ok(opened),
                Err(Stray::State(e)) => return Err(io::Error::other(e.text())),
                Err(_) => {}
            }
        }
        Err(io::Error::other("removed as it was created"))
    }

    /// Claims the stamp `name` when it is due: never claimed (empty), at least 25 s old, or dated
    /// in the future (the clock went back). The claim writes one byte through the descriptor,
    /// which dates the stamp now. There is no lock: two processes that claim in one window both
    /// write a line.
    fn claim(&self, name: &str) -> io::Result<bool> {
        let Opened { file, stat } = self.open(&self.dir()?, name, false)?;
        let age = host::wall_ns().saturating_sub(stat.mtime_ns);
        if stat.size > 0 && (0..LINE_EVERY_NS).contains(&age) {
            return Ok(false);
        }
        file.write_all_at(b"\n", 0)?;
        Ok(true)
    }
}

/// What the line of `samples.jsonl` is made of, gathered inside the section by the tick that took
/// the machine sample.
#[derive(Clone, Copy)]
pub struct SampleInputs<'a> {
    pub time: WallNs,
    /// The host reading; `None` when it or the listing of the live holds failed, which the line
    /// writes as an empty sample.
    pub host: Option<&'a HostSample>,
    /// The detector after its step on this sample, and the stop round chosen on it.
    pub detector: &'a Detector,
    pub round: &'a Result<StopRound, NoRound>,
    pub running: &'a [RunningHold],
    /// Every live hold, which gives the running ones their label and need.
    pub live: &'a [LiveHold],
    /// The admission room, 0 when the headroom is not a reading.
    pub room: i64,
    pub headroom: Option<Mib>,
    pub reserve: Mib,
    pub short: Mib,
    pub ncpu: u32,
    /// The 1-minute load in thousandths, and the kernel's memory pressure level, 0 on Linux.
    pub load1_milli: Option<u32>,
    pub pressure_level: Option<u32>,
    pub readings: &'a TelemetryReadings,
    /// The previous sample and its readings, when the one the detector stepped from was this
    /// process's: the CPU's rates are taken against it.
    pub prev: Option<(&'a HostSample, &'a TelemetryReadings)>,
}

/// The line of the sample `i` (docs/telemetry.md, `samples.jsonl`), each key that was not read
/// absent, never a 0 for unknown. A sample whose reading failed is an empty one: no holds, no
/// headroom and zero readings; it keeps the memory parts, which are a read of their own.
fn sample_line(i: &SampleInputs<'_>) -> Map<String, Value> {
    let (h, t) = (i.host, i.readings);
    let empty = SampleInputs {
        running: &[],
        live: &[],
        room: 0,
        headroom: None,
        reserve: Mib(0),
        ..*i
    };
    let i = if h.is_some() { i } else { &empty };
    let (d, r) = (i.detector, &i.detector.rates);
    let host = |f: fn(&HostSample) -> u64| h.map_or(0, f);
    let job = |j: &RunningHold| {
        let body = i.live.iter().find(|l| l.name == j.name);
        let body = body.and_then(|l| l.body.as_ref());
        json!({"hold": j.name.format(), "arrival_ns": j.arrival_ns.0,
            "label": body.map(|b| String::from_utf8_lossy(b.label.as_bytes())),
            "need_mib": body.map_or(0, |b| b.need.0), "footprint_mib": j.footprint.0,
            "d_user_ns": j.d_user_ns.0, "d_sys_ns": j.d_sys_ns.0, "d_page_wait_ns": j.d_page_wait_ns.0,
            "share": watch::share(j.d_user_ns, j.d_sys_ns, j.d_page_wait_ns),
            "normal_share": j.normal_share, "learned": j.learned, "victim": j.victim,
            "cpu_ns": j.cpu_ns.0, "typical_cpu_s": j.typical_cpu_s, "typical_s": j.typical_s,
            "stall_ewma": j.stall_ewma})
    };
    let jobs: Vec<Value> = i.running.iter().map(job).collect();
    let round = match i.round {
        Ok(round) => {
            let stop: Vec<_> = round.stop.iter().filter_map(HoldName::format).collect();
            // An older round's record is not this round's.
            let this = |k: &Kept| h.is_some_and(|h| k.round_ns == h.wall_ns);
            let kept = d.kept.iter().filter(|(_, k)| this(k)).map(|(n, _)| n);
            let kept: Vec<_> = kept.collect();
            json!({"stop": (!stop.is_empty()).then_some(&stop), "short_mib": i.short.0,
                "kept": (!kept.is_empty()).then_some(kept),
                "no_round": stop.is_empty().then_some("nobody_stoppable")})
        }
        Err(NoRound::PostKill) => json!({"no_round": "post_kill"}),
        Err(NoRound::ListedAlive) => json!({"no_round": "listed_alive"}),
        Err(NoRound::Calm) => json!({}),
    };
    // The CPU's rates against the previous sample, on a pair the detector would rate.
    let pair = h
        .zip(i.prev)
        .filter(|(c, (p, _))| !gap(p, c) && c.wall_ns > p.wall_ns);
    let busy = pair.and_then(|(_, (_, was))| was.cpu_ticks.zip(t.cpu_ticks));
    let busy = busy.filter(|(a, b)| a.total > 0 && b.total > a.total && b.busy >= a.busy);
    let busy = busy.filter(|(a, b)| b.busy - a.busy <= b.total - a.total);
    let busy = busy.map(|(a, b)| 100.0 * (b.busy - a.busy) as f64 / (b.total - a.total) as f64);
    let psi_cpu = pair.and_then(|(c, (p, was))| {
        let s = c.wall_ns.0.saturating_sub(p.wall_ns.0) as f64 / 1e9;
        let us = was.psi_cpu_some_us.zip(t.psi_cpu_some_us);
        us.filter(|(a, b)| b >= a).map(|(a, b)| (b - a) as f64 / s)
    });
    let (vm, lx) = (t.vm_parts.as_ref(), t.linux_parts.as_ref());
    let mib = |k: u64| k >> 10;
    let lx_mib = |f: fn(&LinuxParts) -> Option<u64>| lx.and_then(f).map(mib);
    let load = |l: Option<u32>| l.filter(|_| h.is_some()).map(|l| f64::from(l) / 1000.0);
    let more = json!({"load1": load(i.load1_milli), "load5": load(t.load5_milli),
        "pressure_level": i.pressure_level.filter(|&p| p != 0),
        "cpu_busy_pct": busy, "psi_cpu_some_us_s": psi_cpu,
        "wired": vm.map(|v| mib(v.wired_kib)), "compressor": vm.map(|v| mib(v.compressor_kib)),
        "internal": vm.map(|v| mib(v.internal_kib)), "free": vm.map(|v| mib(v.free_kib)),
        "speculative": vm.map(|v| mib(v.speculative_kib)),
        "purgeable": vm.map(|v| mib(v.purgeable_kib)), "external": vm.map(|v| mib(v.external_kib)),
        "AnonPages": lx_mib(|p| p.anon_pages_kib), "Shmem": lx_mib(|p| p.shmem_kib),
        "Slab": lx_mib(|p| p.slab_kib), "SReclaimable": lx_mib(|p| p.sreclaimable_kib),
        "PageTables": lx_mib(|p| p.page_tables_kib), "Zswap": lx_mib(|p| p.zswap_kib),
        "oom_kill": lx.and_then(|p| p.oom_kill), "psi_full_us": lx.and_then(|p| p.psi_full_us)});
    let Value::Object(mut l) = json!({"v": SCHEMA, "time_ns": i.time.0, "t_ns": host(|h| h.wall_ns.0),
        "awake_ns": host(|h| h.awake_ns.0), "level": d.level.name(), "excess": d.excess,
        "bucket": d.bucket, "gate": d.gate, "decomp_s": r.decomp_s, "swapins_s": r.swapins_s,
        "psi_some_us_s": r.has_psi.then_some(r.psi_some_us_s),
        "swap_used_mib": host(|h| h.swap_used.0), "swap_free_mib": host(|h| h.swap_free.0),
        "vm_free_mib": host(|h| h.vm_volume_free.map_or(0, |m| m.0)), "room_mib": i.room,
        "live_holds": i.live.len(), "headroom_mib": i.headroom.map_or(0, |m| m.0),
        "headroom_ok": i.headroom.is_some(), "reserve_mib": i.reserve.0, "jobs": jobs,
        "ncpu": i.ncpu})
    else {
        return Map::new();
    };
    for v in [round, more] {
        if let Value::Object(o) = v {
            l.extend(o.into_iter().filter(|(_, v)| !v.is_null()));
        }
    }
    l
}

/// What one process holds, as a `memory` line names it.
#[derive(Serialize)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
struct ProcMem {
    name: String,
    footprint_mib: u64,
    resident_mib: u64,
    cpu_s: f64,
    start_ns: i64,
}

/// The `memory` line's keys: Docker's VM when it was identified, and the five largest of `all` by
/// footprint, the largest first, each with its name and footprint.
fn memory_fields(mut all: Vec<ProcMem>, vm: Option<ProcMem>) -> Fields {
    #[derive(Serialize)]
    struct Top<'a> {
        name: &'a str,
        footprint_mib: u64,
    }
    all.sort_by_key(|p| std::cmp::Reverse(p.footprint_mib));
    let top = all.iter().take(TOP_N).map(|p| Top {
        name: &p.name,
        footprint_mib: p.footprint_mib,
    });
    let fields = match vm {
        Some(vm) => Fields::default().with("vm", vm),
        None => Fields::default(),
    };
    fields.with("top", top.collect::<Vec<_>>())
}

/// Every process of this user with its registered name, footprint, resident size, CPU time and
/// start, and Docker's VM process the same way, its registered name being the program's, which
/// the kernel's command name cuts. A process that is gone or cannot be read is skipped; `None`
/// when the table cannot be listed or no process could be read.
#[cfg(target_os = "macos")]
fn sweep(sampler: &mut Sampler) -> Option<(Vec<ProcMem>, Option<ProcMem>)> {
    let uid = coreslot_sys::fs::real_uid();
    let mut table = coreslot_sys::proc::ProcTable::new();
    let procs = table.refresh().ok()?.iter().filter(|p| p.uid == uid);
    let all: Vec<_> = procs.filter_map(|p| read_proc(p.pid, p.start_ns)).collect();
    if all.is_empty() {
        return None;
    }
    let vm = crate::memsample::docker_vm(sampler);
    Some((all, vm.and_then(|vm| read_proc(vm.pid.get(), vm.start_ns))))
}

#[cfg(not(target_os = "macos"))]
fn sweep(_: &mut Sampler) -> Option<(Vec<ProcMem>, Option<ProcMem>)> {
    None
}

#[cfg(target_os = "macos")]
fn read_proc(pid: i32, start_ns: i64) -> Option<ProcMem> {
    use coreslot_sys::proc::{proc_bsd_info, proc_usage_and_resident};
    let (usage, resident_kib) = proc_usage_and_resident(pid).ok()?;
    let info = proc_bsd_info(pid).ok()?;
    Some(ProcMem {
        name: String::from_utf8_lossy(info.name()).into_owned(),
        footprint_mib: usage.footprint_kib >> 10,
        resident_mib: resident_kib >> 10,
        cpu_s: usage.user_ns.saturating_add(usage.sys_ns) as f64 / 1e9,
        start_ns,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use std::fs::{DirBuilder, File, Permissions};
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime};

    use serde_json::{Value, json};

    use super::*;
    use crate::spec::{HostNs, MonoNs, Ns};
    use crate::store::policy::tests::{Scratch, ok, open};
    use crate::store::section::tests::{WAIT, entered};

    fn label() -> Label {
        Label::new(b"go test".to_vec()).unwrap()
    }

    /// A state directory of this client's format.
    fn state() -> (Scratch, Store) {
        let s = Scratch::new();
        let store = open(&s);
        ok(store.write_format());
        (s, store)
    }

    fn rec(store: &Store) -> Recorder<'_> {
        Recorder::new(store, "run-1", &label(), true)
    }

    fn none() -> Fields {
        Fields::default()
    }

    fn tdir(s: &Scratch) -> PathBuf {
        s.state().join("telemetry")
    }

    /// Every line of `events.jsonl`, each whole and JSON.
    fn lines(s: &Scratch) -> Vec<Value> {
        lines_of(s, EVENTS)
    }

    fn lines_of(s: &Scratch, name: &str) -> Vec<Value> {
        let data = std::fs::read(tdir(s).join(name)).unwrap_or_default();
        let line = |l: &[u8]| {
            assert!(l.ends_with(b"\n"), "a line without its LF: {l:?}");
            serde_json::from_slice(l).unwrap()
        };
        data.split_inclusive(|&b| b == b'\n').map(line).collect()
    }

    /// The values of `keys` in each line, null where a line has none.
    fn pick(lines: &[Value], keys: &[&str]) -> Vec<Value> {
        let row = |l: &Value| keys.iter().map(|k| l[k].clone()).collect();
        lines.iter().map(row).collect()
    }

    /// Whether every key of `keys` is in `line`.
    fn has(line: &Value, keys: &[&str]) -> bool {
        keys.iter().all(|k| line.get(k).is_some())
    }

    /// Asks `r` for a `memory` line whose sweep returns `fields`; whether it swept.
    fn ask(r: &mut Recorder<'_>, fields: Option<Fields>) -> bool {
        let mut swept = false;
        let read = || {
            swept = true;
            fields
        };
        r.memory_line_of(read).unwrap();
        swept
    }

    /// The lines of two runs recorded side by side parse, carry the common keys first, and join
    /// by `run`, `n` counting each run's lines; an event's own key of a common name is not
    /// written. Mutations: leave `run` out of a line; count `n` from 0; write an event's `run`.
    #[test]
    fn the_lines_of_a_run_parse_and_join_by_run() {
        let (s, store) = state();
        let (mut a, mut b) = (rec(&store), Recorder::new(&store, "run-2", &label(), true));
        let (t1, run) = (none().with("ticket", "t1"), none().with("run", "x"));
        a.emit(Event::Enqueue, &t1).unwrap();
        b.emit(Event::Enqueue, &none()).unwrap();
        a.set_attempt(2);
        a.emit(Event::Admitted, &run).unwrap();
        b.emit(Event::NotStarted, &none()).unwrap();
        let got = lines(&s);
        assert!(got.iter().all(|l| has(l, &COMMON)));
        let want = [
            json!(["run-1", "enqueue", 1, 1, "t1"]),
            json!(["run-2", "enqueue", 1, 1, null]),
            json!(["run-1", "admitted", 2, 2, null]),
            json!(["run-2", "not_started", 2, 1, null]),
        ];
        assert_eq!(pick(&got, &["run", "e", "n", "attempt", "ticket"]), want);
        let common = pick(&got, &["v", "lost", "label"]);
        assert_eq!(common[3], json!([1, 0, "go test"]));
        let raw = std::fs::read(tdir(&s).join(EVENTS)).unwrap();
        assert!(raw.starts_with(br#"{"v":1,"e":"enqueue","time_ns":"#));
    }

    /// Nothing is written into a directory whose `FORMAT` this client does not implement:
    /// another format, a malformed one or none; a good one coming back does not bring the
    /// recorder back, and no stamp is made. A recorder not enabled, or stopped, reads and writes
    /// nothing either, and none creates anything before its first line. Mutations: write a line
    /// under another format (`live` not reading `FORMAT`); a read that does not latch; `stop`
    /// that sets nothing; a recorder not enabled that writes.
    #[test]
    fn a_recorder_that_meets_another_format_writes_nothing_more() {
        for body in ["coreslot-protocol 99\n", "coreslot-protocol x\n", ""] {
            let (s, store) = state();
            let mut r = rec(&store);
            r.emit(Event::Enqueue, &none()).unwrap();
            let format = s.state().join("FORMAT");
            match body {
                "" => std::fs::remove_file(&format).unwrap(),
                b => std::fs::write(&format, b).unwrap(),
            }
            assert!(!ask(&mut r, Some(none())), "{body:?}");
            ok(store.write_format());
            r.emit(Event::Admitted, &none()).unwrap();
            assert_eq!(lines(&s).len(), 1, "{body:?}");
            assert!(!tdir(&s).join(MEMORY_STAMP).exists(), "{body:?}");
        }
        let (s, store) = state();
        let mut off = Recorder::new(&store, "run-1", &label(), false);
        off.emit(Event::Enqueue, &none()).unwrap();
        assert!(!ask(&mut off, None) && !tdir(&s).exists());
        let mut r = rec(&store);
        r.emit(Event::Enqueue, &none()).unwrap();
        r.stop();
        r.emit(Event::Admitted, &none()).unwrap();
        assert!(!ask(&mut r, Some(none())), "a stopped recorder swept");
        assert_eq!(lines(&s).len(), 1);

        let (s, store) = state();
        let (mut r, sec) = (rec(&store), entered(store.enter(WAIT)));
        let (d, round) = (Detector::default(), Err(NoRound::Calm));
        r.sample(&sec, &bare(&d, &round)).unwrap();
        std::fs::write(s.state().join("FORMAT"), "coreslot-protocol 99\n").unwrap();
        r.sample(&sec, &bare(&d, &round)).unwrap();
        ok(store.write_format());
        r.sample(&sec, &bare(&d, &round)).unwrap();
        assert_eq!(
            lines_of(&s, SAMPLES).len(),
            1,
            "a line under another format"
        );
    }

    const NO_READINGS: TelemetryReadings = TelemetryReadings {
        load5_milli: None,
        cpu_ticks: None,
        psi_cpu_some_us: None,
        vm_parts: None,
        linux_parts: None,
    };

    /// A sample whose reading failed, with the detector `d` and the round `round`.
    fn bare<'a>(d: &'a Detector, round: &'a Result<StopRound, NoRound>) -> SampleInputs<'a> {
        SampleInputs {
            time: WallNs(9),
            host: None,
            detector: d,
            round,
            running: &[],
            live: &[],
            room: 0,
            headroom: None,
            reserve: Mib(0),
            short: Mib(0),
            ncpu: 8,
            load1_milli: None,
            pressure_level: None,
            readings: &NO_READINGS,
            prev: None,
        }
    }

    fn host(wall_s: u64, decomp: u64) -> HostSample {
        HostSample {
            decomp,
            swap_ins: 9,
            psi_some_us: None,
            swap_used: Mib(300),
            swap_free: Mib(100),
            vm_volume_free: Some(Mib(7)),
            mem_available: None,
            wall_ns: HostNs(wall_s * S),
            awake_ns: MonoNs(wall_s * S - S),
        }
    }

    const S: u64 = 1_000_000_000;

    /// The line of a red sample that started a round is docs/telemetry.md's: the detector and the
    /// readings, the jobs with their label, need and share (null for one that reported no time),
    /// the round's holds, shortage and the holds it kept (not an older round's), the CPU's rates
    /// against this process's previous sample and the memory parts in MiB. A round not started
    /// says why, without a shortage; a failed reading is an empty sample, which keeps the parts,
    /// and a pressure level of 0 is no key. Mutations: a share of 0 for no time; write a pressure
    /// level of 0; keep an older round's hold; write the shortage of a
    /// round that did not start; rate the CPU against a sample after a gap.
    #[test]
    fn the_sample_line_is_the_documented_line() {
        use crate::engine::reserve::tests::hold;
        use NoRound::{Calm, ListedAlive, PostKill};
        use coreslot_sys::host::{CpuTicks, LinuxParts, VmParts};
        let live = [1, 2].map(|at| {
            hold(|b| {
                (b.start_ns, b.need, b.label) = (WallNs(at), Mib(at as u64 * 256), label());
            })
        });
        let job = |l: &LiveHold, user_ns: u64| RunningHold {
            name: l.name.clone(),
            arrival_ns: WallNs(1),
            footprint: Mib(512),
            d_user_ns: Ns(user_ns),
            d_sys_ns: Ns(user_ns * 3),
            d_page_wait_ns: Ns(0),
            normal_share: 0.05,
            learned: true,
            victim: true,
            cpu_ns: Ns(8 * S),
            typical_cpu_s: 10.5,
            typical_s: 50,
            stall_ewma: 0.25,
        };
        let running = [job(&live[0], S / 10), job(&live[1], 0)];
        let names = live.each_ref().map(|l| l.name.format().unwrap());
        let (cur, was) = (host(4, 6), host(2, 1));
        let kept = |at| json!({"deadline_ns": 9 * S, "left_s": 3, "done": 0.5, "round_ns": at * S});
        let d = json!({"level": 3, "excess": 12.5, "bucket": 3.0, "gate": true,
            "rates": {"decomp_s": 2.5, "swapins_s": 4.0},
            "kept": {names[0].clone(): kept(4), "older": kept(2)}});
        let d: Detector = serde_json::from_value(d).unwrap();
        let round = Ok(StopRound {
            stop: vec![live[1].name.clone()],
            floor: false,
        });
        let ticks = |busy, total| Some(CpuTicks { busy, total });
        let parts = LinuxParts {
            anon_pages_kib: Some(10 << 10),
            shmem_kib: None,
            slab_kib: Some(2047),
            sreclaimable_kib: None,
            page_tables_kib: None,
            zswap_kib: None,
            oom_kill: Some(3),
            psi_full_us: None,
        };
        let vm = VmParts {
            wired_kib: 2 << 10,
            compressor_kib: 3 << 10,
            internal_kib: 4 << 10,
            free_kib: 5 << 10,
            speculative_kib: 6 << 10,
            purgeable_kib: 7 << 10,
            external_kib: 8 << 10,
        };
        let readings = TelemetryReadings {
            load5_milli: Some(2340),
            cpu_ticks: ticks(150, 500),
            psi_cpu_some_us: Some(3000),
            vm_parts: Some(vm),
            linux_parts: Some(parts),
        };
        let before = TelemetryReadings {
            cpu_ticks: ticks(100, 400),
            psi_cpu_some_us: Some(1000),
            ..NO_READINGS
        };
        let i = SampleInputs {
            host: Some(&cur),
            running: &running,
            live: &live,
            room: -512,
            headroom: Some(Mib(900)),
            reserve: Mib(1000),
            short: Mib(100),
            readings: &readings,
            prev: Some((&was, &before)),
            load1_milli: Some(1500),
            pressure_level: Some(2),
            ..bare(&d, &round)
        };
        let mut want = json!({"v": 1, "time_ns": 9, "t_ns": 4 * S, "awake_ns": 3 * S,
            "level": "red", "excess": 12.5, "bucket": 3.0, "gate": true, "decomp_s": 2.5,
            "swapins_s": 4.0, "psi_some_us_s": null, "swap_used_mib": 300, "swap_free_mib": 100,
            "vm_free_mib": 7, "room_mib": -512, "live_holds": 2, "headroom_mib": 900,
            "headroom_ok": true, "reserve_mib": 1000, "stop": [names[1]], "short_mib": 100,
            "kept": [names[0]], "ncpu": 8, "load5": 2.34, "cpu_busy_pct": 50.0, "load1": 1.5,
            "pressure_level": 2});
        let more = json!({"psi_cpu_some_us_s": 1000.0, "wired": 2, "compressor": 3,
            "internal": 4, "free": 5, "speculative": 6, "purgeable": 7, "external": 8,
            "AnonPages": 10, "Slab": 1, "oom_kill": 3, "jobs": [
                {"hold": names[0], "label": "go test", "arrival_ns": 1, "need_mib": 256,
                "footprint_mib": 512, "d_user_ns": S / 10, "d_sys_ns": 3 * S / 10,
                "d_page_wait_ns": 0, "share": 0.75, "normal_share": 0.05, "learned": true,
                "victim": true, "cpu_ns": 8 * S, "typical_cpu_s": 10.5, "typical_s": 50,
                "stall_ewma": 0.25},
                {"hold": names[1], "label": "go test", "arrival_ns": 1, "need_mib": 512,
                "footprint_mib": 512, "d_user_ns": 0, "d_sys_ns": 0, "d_page_wait_ns": 0,
                "share": null, "normal_share": 0.05, "learned": true, "victim": true,
                "cpu_ns": 8 * S, "typical_cpu_s": 10.5, "typical_s": 50, "stall_ewma": 0.25}]});
        want.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        assert_eq!(Value::Object(sample_line(&i)), want);

        let keys = ["stop", "short_mib", "kept", "no_round"];
        fn line(i: SampleInputs<'_>) -> Value {
            Value::Object(sample_line(&i))
        }
        let rounds = [
            (PostKill, Some("post_kill")),
            (ListedAlive, Some("listed_alive")),
            (Calm, None),
        ];
        for (no, why) in rounds {
            let l = line(SampleInputs {
                round: &Err(no),
                ..i
            });
            assert_eq!(
                json!(pick(&[l], &keys)[0]),
                json!([null, null, null, why]),
                "{why:?}"
            );
        }
        let none = Ok(StopRound {
            stop: vec![],
            floor: true,
        });
        let l = line(SampleInputs { round: &none, ..i });
        assert_eq!(
            json!(pick(&[l], &keys)[0]),
            json!([null, 100, [names[0]], "nobody_stoppable"])
        );
        let l = line(SampleInputs {
            host: Some(&host(30, 6)),
            ..i
        });
        assert!(
            !has(&l, &["cpu_busy_pct"]) && !has(&l, &["psi_cpu_some_us_s"]),
            "{l}"
        );
        let l = line(SampleInputs {
            host: None,
            pressure_level: Some(0),
            ..i
        });
        let keys = "t_ns jobs live_holds room_mib headroom_mib headroom_ok reserve_mib load5 wired";
        let keys: Vec<_> = keys.split(' ').chain(["load1", "pressure_level"]).collect();
        assert_eq!(
            json!(pick(&[l], &keys)[0]),
            json!([0, [], 0, 0, 0, false, 0, null, 2, null, null])
        );
    }

    /// At the bound, the tick's line goes into a new `samples.jsonl` once both files are rotated
    /// to one older generation, which replaces the one before; under it, lines are appended. A
    /// rotation that fails costs the line; `telemetry/` is opened once per line. Mutations: append
    /// the sample before rotating; rotate only `samples.jsonl`; append when the rotation failed;
    /// rotate and open through the store, which reopens `telemetry/` each time (three opens).
    #[test]
    fn the_telemetry_files_rotate_to_one_older_generation() {
        let (s, store) = state();
        let (mut r, sec) = (rec(&store), entered(store.enter(WAIT)));
        let (d, round) = (Detector::default(), Err(NoRound::Calm));
        DirBuilder::new().mode(0o700).create(tdir(&s)).unwrap();
        let put = |name: &str, body: &str| std::fs::write(tdir(&s).join(name), body).unwrap();
        let read = |name: &str| std::fs::read_to_string(tdir(&s).join(name)).unwrap_or_default();
        for (name, body) in [
            (EVENTS, "e1\ne2\n"),
            (SAMPLES, "s1\ns2\n"),
            (SAMPLES_OLD, "s0\n"),
        ] {
            put(name, body);
        }
        crate::store::DIRS.with(|n| n.set(0));
        r.sample_at(&sec, &bare(&d, &round), 6).unwrap();
        assert_eq!(crate::store::DIRS.with(|n| n.get()), 1);
        let got = [EVENTS, EVENTS_OLD, SAMPLES_OLD].map(read);
        assert_eq!(got, ["", "e1\ne2\n", "s1\ns2\n"]);
        r.sample_at(&sec, &bare(&d, &round), 1 << 20).unwrap();
        assert_eq!(lines_of(&s, SAMPLES).len(), 2);
        std::fs::remove_file(tdir(&s).join(SAMPLES_OLD)).unwrap();
        std::fs::create_dir(tdir(&s).join(SAMPLES_OLD)).unwrap();
        assert!(r.sample_at(&sec, &bare(&d, &round), 6).is_err());
        assert_eq!(
            lines_of(&s, SAMPLES).len(),
            2,
            "a line after a failed rotation"
        );
    }

    /// Lines that cannot be written, into a directory that refuses them or over 4096 bytes, are
    /// counted, and the next line written carries the count. Mutations: reset `lost` when a write
    /// fails; write an over-long line anyway.
    #[test]
    fn lines_not_written_are_counted_in_the_next() {
        if coreslot_sys::fs::real_uid() == 0 {
            return; // root writes anywhere
        }
        let (s, store) = state();
        let mut r = rec(&store);
        DirBuilder::new().mode(0o500).create(tdir(&s)).unwrap();
        for _ in 0..3 {
            assert!(r.emit(Event::Waiting, &none()).is_err());
        }
        std::fs::set_permissions(tdir(&s), Permissions::from_mode(0o700)).unwrap();
        let big = none().with("big", "a".repeat(MAX_RUN_LINE));
        assert!(r.emit(Event::Waiting, &big).is_err());
        r.emit(Event::Ended, &none()).unwrap();
        r.emit(Event::Kept, &none()).unwrap();
        let want = [json!(["ended", 4]), json!(["kept", 0])];
        assert_eq!(pick(&lines(&s), &["e", "lost"]), want);
    }

    /// Nothing is written through a symlinked `telemetry/` or `events.jsonl`. Mutations: open the
    /// file following a symlink; skip the directory's check.
    #[test]
    fn a_symlinked_directory_or_file_is_not_written_through() {
        let (s, store) = state();
        let elsewhere = s.0.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        symlink(&elsewhere, tdir(&s)).unwrap();
        assert!(rec(&store).emit(Event::Enqueue, &none()).is_err());
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);

        let (s, store) = state();
        let target = s.0.join("target.jsonl");
        std::fs::write(&target, b"").unwrap();
        DirBuilder::new().mode(0o700).create(tdir(&s)).unwrap();
        symlink(&target, tdir(&s).join(EVENTS)).unwrap();
        assert!(rec(&store).emit(Event::Enqueue, &none()).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"");
    }

    /// The memory line names no run and takes no number from it, and carries the VM and the five
    /// largest processes, the largest first; a second ask inside the window sweeps and writes
    /// nothing, and a line without the VM has no `vm`. Mutations: not writing the stamp writes two
    /// lines; writing the line as a run's gives it `run` and `n`; sort the top ascending; take
    /// every process.
    #[test]
    fn the_memory_line_names_no_run_and_comes_once_per_window() {
        let p = |name: &str, footprint_mib| ProcMem {
            name: name.into(),
            footprint_mib,
            resident_mib: footprint_mib / 2,
            cpu_s: 12.5,
            start_ns: 77,
        };
        let sizes = [5, 50, 500, 20, 7, 9, 1];
        let all = || sizes.map(|n| p(&n.to_string(), n)).into();
        let (s, store) = state();
        let mut r = rec(&store);
        let vm = || Some(p("com.docker.sailor", 6000));
        assert!(ask(&mut r, Some(memory_fields(all(), vm()))));
        assert!(!ask(&mut r, Some(memory_fields(all(), vm()))));
        r.emit(Event::Enqueue, &none()).unwrap();
        let got = lines(&s);
        let want = [json!(["memory", null]), json!(["enqueue", 1])];
        assert_eq!(pick(&got, &["e", "n"]), want);
        let m = &got[0];
        assert!(has(m, &COMMON[..6]) && !has(m, &["run"]) && !has(m, &["label"]));
        let vm = json!({"name": "com.docker.sailor", "footprint_mib": 6000, "resident_mib": 3000,
            "cpu_s": 12.5, "start_ns": 77});
        assert_eq!(m["vm"], vm);
        let top = pick(m["top"].as_array().unwrap(), &["name", "footprint_mib"]);
        let want = [500, 50, 20, 9, 7].map(|n| json!([n.to_string(), n]));
        assert_eq!(top, want);
        let bare = memory_fields(all(), None).keys;
        assert!(bare.iter().all(|(k, _)| *k != "vm"));
    }

    /// A stamp dated in the future (the clock went back) is due, and so is one past the 25 s
    /// window, which ends before a run's 30 s cadence; one inside it is not. Mutations: drop the
    /// future test and the first row stays silent; a 30 s window silences the 27 s row; a 20 s one
    /// sweeps in the 23 s row.
    #[test]
    fn a_stamp_is_due_when_dated_in_the_future_or_past_the_window() {
        for age_s in [-3600i64, 31, 27, 23, 10] {
            let (s, store) = state();
            let mut r = rec(&store);
            assert!(ask(&mut r, None), "a new stamp is due");
            let (now, by) = (SystemTime::now(), Duration::from_secs(age_s.unsigned_abs()));
            let at = if age_s < 0 { now + by } else { now - by };
            let stamp = tdir(&s).join(MEMORY_STAMP);
            let stamp = File::options().write(true).open(stamp);
            stamp.unwrap().set_modified(at).unwrap();
            let due = !(0..25).contains(&age_s);
            assert_eq!(ask(&mut r, None), due, "a stamp {age_s} s old");
        }
    }

    /// The sweep finds this process by its registered name, which the listing cuts at 16 bytes,
    /// with its start time, a footprint, a resident size and CPU time. Mutation: name a process
    /// by its name cut at 16 bytes, as the listing does.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_sweep_finds_this_process_by_its_whole_name() {
        use std::os::unix::ffi::OsStrExt;
        let me = i32::try_from(std::process::id()).unwrap();
        let mut table = coreslot_sys::proc::ProcTable::new();
        let listed = table.refresh().unwrap().iter().find(|e| e.pid == me);
        let start = listed.unwrap().start_ns;
        let exe = std::env::current_exe().unwrap();
        let name = exe.file_name().unwrap().as_bytes();
        let name = &name[..name.len().min(32)];
        assert!(name.len() > 16, "a test binary name past 16 bytes");
        let (all, _) = sweep(&mut Sampler::new()).expect("a sweep");
        let me = |p: &&ProcMem| p.start_ns == start && p.name.as_bytes() == name;
        let found = all.iter().find(me).expect("this process, by its name");
        assert!(found.footprint_mib > 0 && found.resident_mib > 0 && found.cpu_s > 0.0);
    }

    /// The recorder never enters the admission section. Mutation: a call to `enter` or
    /// `enter_to_admit` in this module.
    #[test]
    fn the_recorder_enters_no_section() {
        let source = include_str!("telemetry.rs");
        let code = source.split("#[cfg(test)]").next().unwrap();
        assert!(!code.contains(".enter"));
    }
}
