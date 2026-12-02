//! A run's record of each attempt: its run-log line once the command has ended (PROTOCOL.md
//! section 20) and, with telemetry on as the switch stood at the run's start, its events
//! (docs/telemetry.md), which a call site writes without asking whether the run records.

use std::collections::BTreeMap;
use std::time::Duration;

use coreslot_core::config;
use coreslot_core::engine::Engine;
use coreslot_core::engine::decide::{Clock, How};
use coreslot_core::engine::grant::Grant;
use coreslot_core::engine::nested::NestedMiss;
use coreslot_core::engine::report::{HoldView, Snapshot, WaitReason};
use coreslot_core::engine::ticket::Waiting;
use coreslot_core::engine::tunables::{calm_s, post_kill_s};
use coreslot_core::errors::StateError;
use coreslot_core::hooks;
use coreslot_core::memsample::Sampler;
use coreslot_core::spec::{HoldName, Kib, Label, Mib, MonoNs, Request, Untrusted};
use coreslot_core::state::tail::gap;
use coreslot_core::store::Store;
use coreslot_core::store::format::FormatState;
use coreslot_core::store::runlog::RunRecord;
use coreslot_core::telemetry::{Event, Fields, Recorder};
use coreslot_core::watch::{self, Level, Thresholds};
use coreslot_core::wire::escape::escape_human;
use coreslot_sys::spawn::Usage;
use serde_json::json;

use super::tick::Measured;
use crate::cli::{OnTimeout, RunOpts};
use crate::exit::{ExitStatus, Io};
use crate::support::RealClock;

/// How long the run log's rotation waits to enter the section.
const ROTATE_WAIT: Duration = Duration::from_secs(2);
/// The longest window a run-log line carries.
const MAX_WINDOW_S: f64 = 86_400.0;
/// The most holders a `waiting` line lists, so that it fits a line.
const MAX_HOLDERS: usize = 16;
const SIGKILL: i32 = 9;

/// What one attempt's command did: its status, its start by the monotonic clock and its usage
/// from the reap (`None` for a command that never started), and what its ticks measured.
pub struct Ended {
    pub status: ExitStatus,
    pub started: Option<(MonoNs, Option<Usage>)>,
    pub measured: Option<Measured>,
}

impl Ended {
    /// Whether the command ended by `SIGKILL`; its own exit 137 is no kill.
    pub fn killed(&self) -> bool {
        self.status == ExitStatus::ChildSignal(SIGKILL)
    }
}

/// What an attempt's record names besides how its command ended: its hold, the need granted,
/// the run's stops, this one's included when it stopped the attempt, why it ran outside the
/// budget (the run-log line's reason and the event's closed code), and whether it has a run-log
/// line.
pub struct Of<'a> {
    pub hold: Option<&'a HoldName>,
    pub need: Mib,
    pub stops: u32,
    pub outside: Option<(String, &'static str)>,
    pub log: bool,
}

/// The record of one run across its attempts.
pub struct Record<'s> {
    rec: Recorder<'s>,
    store: &'s Store,
    label: Label,
    on: bool,
    /// The attempt's start, by both clocks: its line's `time_ns`, and where its wait starts.
    start: Clock,
    waited: Duration,
    t: Trace,
    /// The attempt's ticket was published: its wait has an end to write.
    queued: bool,
}

/// Where an attempt's wait went since the last line that said so: seconds per reason, the reason
/// the last step left, when that step returned (`None` before the first), the longest time
/// between two steps, and the steps so far.
#[derive(Default)]
struct Trace {
    secs: BTreeMap<&'static str, f64>,
    reason: &'static str,
    at: Option<MonoNs>,
    max_gap: Duration,
    evals: u64,
}

impl<'s> Record<'s> {
    /// The record of a run of `label` over `store`, recording telemetry when `on`.
    pub fn new(store: &'s Store, label: &Label, on: bool) -> Record<'s> {
        let start = RealClock.now();
        let run = format!("{}-{}", start.wall.0, std::process::id());
        Record {
            rec: Recorder::new(store, &run, label, on),
            store,
            label: label.clone(),
            on,
            start,
            waited: Duration::ZERO,
            t: Trace::default(),
            queued: false,
        }
    }

    /// Whether the run records telemetry, which its command is told.
    pub fn on(&self) -> bool {
        self.on
    }

    /// Writes no line any more: the run found its state directory replaced, or published nothing
    /// its lines could be joined to.
    pub fn stop(&mut self) {
        self.on = false;
        self.rec.stop();
    }

    /// Writes `e` with `f`; a line that fails costs that line alone.
    pub fn emit(&mut self, e: Event, f: &Fields) {
        let _ = self.rec.emit(e, f);
    }

    /// Starts the attempt `n`, from 1, now.
    pub fn attempt(&mut self, n: u32) {
        self.rec.set_attempt(n);
        (self.start, self.t, self.queued) = (RealClock.now(), Trace::default(), false);
    }

    /// The attempt's ticket for `req`, whose need came from `source`, was published by the run
    /// of `opts` on `engine`; `miss` says why an inherited `CORESLOT_HOLD` did not make the run a
    /// pass-through.
    pub fn enqueued(
        &mut self,
        engine: &Engine,
        req: &Request,
        (source, miss): (&str, Option<NestedMiss>),
        opts: &RunOpts,
    ) {
        self.queued = true;
        if !self.on {
            return;
        }
        let snap = engine.snapshot(None, || RealClock.now()).ok();
        let pid = i32::try_from(std::process::id()).unwrap_or(0);
        let own = snap.and_then(|s| s.tickets.into_iter().find(|t| t.name.id.pid.get() == pid));
        let total = config::machine().map_or(Mib(0), |m| m.total);
        let cfg = engine.config().ok();
        let bound = total.saturating_sub(cfg.as_ref().map_or(Mib(0), |c| c.reserve));
        let mut f = Fields::default()
            .with("ticket", own.map(|t| t.name.format()).unwrap_or_default())
            .with("need_mib", req.need.0)
            .with("need_source", source)
            .with("real_memory", req.real_memory)
            .with("typical_s", req.typical_s)
            .with("oversized", req.need > bound)
            .with("timeout_s", opts.timeout.unwrap_or_default().as_secs_f64())
            .with("on_timeout", on_timeout(opts.on_timeout))
            .with("version", env!("CARGO_PKG_VERSION"))
            .with("mem_mib", total.0);
        if let Some(miss) = miss {
            f = f.with("nested_miss", miss.name());
        }
        if let Some(c) = cfg {
            let observe = matches!(c.mode, config::Mode::Observe);
            let mode = if observe { "observe" } else { "enforce" };
            let watch = json!({
                "yellow_points": Thresholds::YELLOW_POINTS,
                "red_points": Thresholds::RED_POINTS,
                "red_samples": Thresholds::RED_SAMPLES,
                "gate_pages_s": Thresholds::GATE_PAGES_S,
                "floor_mib": Thresholds::FLOOR.0,
                "calm_s": calm_s(),
                "post_kill_s": post_kill_s(),
                "spacing_s": coreslot_core::engine::gate::SPACING_S,
            });
            f = f.with("mode", mode).with("reserve_mib", c.reserve.0);
            f = f.with("watch_config", watch);
        }
        self.emit(Event::Enqueue, &f);
    }

    /// After each step of the wait, with why it left the ticket waiting, `None` when it did not.
    pub fn stepped(&mut self, why: Option<WaitReason>) {
        self.charge();
        (self.t.at, self.t.evals) = (Some(RealClock.now().mono), self.t.evals.saturating_add(1));
        if let Some(why) = why {
            self.t.reason = why.text();
        }
    }

    /// Gives the time since the last step to that step's reason; before the first, to the
    /// enqueue: what the attempt waited on meanwhile.
    fn charge(&mut self) {
        let t = &mut self.t;
        let gap = since(t.at.unwrap_or(self.start.mono));
        let why = match t.at {
            Some(_) => {
                t.max_gap = t.max_gap.max(gap);
                t.reason
            }
            None => "enqueue",
        };
        if !why.is_empty() {
            *t.secs.entry(why).or_default() += gap.as_secs_f64();
        }
    }

    /// The seconds per reason to the millisecond, which it clears with the longest gap.
    fn take(&mut self) -> BTreeMap<&'static str, f64> {
        self.t.max_gap = Duration::ZERO;
        let mut secs = std::mem::take(&mut self.t.secs);
        secs.values_mut()
            .for_each(|s| *s = (*s * 1e3).round() / 1e3);
        secs
    }

    /// The `waiting` line beside the one a person reads of `req` left waiting as `w` says, from
    /// that line's snapshot `snap`.
    pub fn waiting(&mut self, req: &Request, w: &Waiting, snap: Option<&Snapshot>) {
        if !self.on {
            return;
        }
        let gap_ms = u64::try_from(self.t.max_gap.as_millis()).unwrap_or(u64::MAX);
        let mut f = Fields::default()
            .with("reason", w.reason.text())
            .with("reason_s", self.take())
            .with("evals", self.t.evals)
            .with("max_gap_ms", gap_ms)
            .with("w_s", w.expected.map(|w| w.as_secs()));
        if let WaitReason::RestartCalm { left } = w.reason {
            f = f.with("calm_left_s", left.as_secs_f64());
        }
        if let Some(s) = snap {
            let now = s.now;
            f = memory(f, s, req.real_memory).with("holders", holders(&s.holds, now.wall.0));
            if s.watch.sampled_ns.0 != 0 {
                let age = now.wall.0.saturating_sub(s.watch.sampled_ns.0).max(0) / 1_000_000;
                f = f
                    .with("level", s.watch.level.name())
                    .with("read_age_ms", age);
            }
        }
        self.emit(Event::Waiting, &f);
    }

    /// The attempt was admitted with `g`, for `req`: its wait ends here.
    pub fn admitted(&mut self, engine: &Engine, g: &Grant<'_>, req: &Request) {
        self.waited = since(self.start.mono);
        if !self.on {
            return;
        }
        let mut f = Fields::default()
            .with("hold", g.name.format().unwrap_or_default())
            .with("waited_s", self.waited.as_secs_f64())
            .with("reason_s", self.take())
            .with("last_reason", self.t.reason)
            .with("w_s", g.expected.map(|w| w.as_secs()));
        let snap = listed(engine);
        let gate = match (g.how, &snap) {
            (How::Idle, _) => "no_holds",
            (_, Some(s)) if !s.watch.fresh => "stale",
            (_, Some(s)) if s.watch.level == Level::Unknown => "unknown",
            (_, Some(_)) => "checked",
            (_, None) => "unknown",
        };
        if let Some(s) = &snap {
            f = memory(f, s, req.real_memory);
        }
        f = f.with("watch_gate", gate);
        let pass = match g.how {
            How::Duration => Some("duration"),
            How::OutOfTurn => Some("turn"),
            How::Forced => Some("forced"),
            How::Turn | How::Idle | How::Container => None,
        };
        if let Some(pass) = pass {
            f = f.with("pass", pass);
        }
        self.emit(Event::Admitted, &f);
    }

    /// The attempt's wait ended without a start, as `e` with `f`.
    pub fn wait_end(&mut self, e: Event, f: Fields) {
        if self.queued {
            let f = self.close_wait(f);
            self.emit(e, &f);
        }
    }

    /// `f` with where a wait that gave no start went.
    fn close_wait(&mut self, f: Fields) -> Fields {
        // Such a wait ends in its sleep, after the last step.
        self.charge();
        self.waited = since(self.start.mono);
        let f = f.with("waited_s", self.waited.as_secs_f64());
        let f = f.with("reason_s", self.take());
        f.with("last_reason", self.t.reason)
    }

    /// The run of `need` starts its command with no ticket, as `kind` for the closed `reason`,
    /// inside the reservation of `parent` when it has one.
    pub fn outside(&mut self, kind: &str, reason: &str, need: Mib, parent: Option<&HoldName>) {
        let mut f = Fields::default()
            .with("kind", kind)
            .with("reason", reason)
            .with("need_mib", need.0);
        if let Some(p) = parent {
            f = f.with("parent", p.format().unwrap_or_default());
        }
        if kind == "fail_open" && self.queued {
            // No other line closes this wait.
            f = self.close_wait(f);
        }
        self.emit(Event::Outside, &f);
    }

    /// Whether the attempt's ticket was published.
    pub fn queued(&self) -> bool {
        self.queued
    }

    /// Appends the run-log line of the attempt that ended as `e`, of `of`, and says on `io` what
    /// kept it from the log; then writes its `ended`, or `not_started`. A command a signal kept
    /// from starting has no line.
    pub fn ended(&mut self, io: &mut Io, e: &Ended, of: Of<'_>) {
        if let (None, ExitStatus::ChildSignal(sig)) = (e.started, e.status) {
            let f = Fields::default().with("reason", signal_name(sig));
            return self.emit(Event::NotStarted, &f);
        }
        let m = e.measured.as_ref();
        let usage = e.started.and_then(|s| s.1);
        let secs = |ns: u64| Duration::from_nanos(ns).as_secs_f64();
        let rss = usage.and_then(|u| u.max_rss_kib).map(Kib);
        let need = of.need;
        let window = m.and_then(|m| gap(&m.peak.readings, need).filter(|_| need > Mib(0)));
        let stopped = m.and_then(|m| m.stopped.as_ref()).filter(|_| e.killed());
        let mut rec = RunRecord {
            time_ns: self.start.wall,
            label: self.label.clone(),
            waited_s: self.waited.as_secs_f64(),
            ran_s: e.started.map_or(0.0, |s| since(s.0).as_secs_f64()),
            user_s: usage.map(|u| secs(u.user_ns)),
            sys_s: usage.map(|u| secs(u.sys_ns)),
            tick_share: m.and_then(|m| watch::share(m.closed.0, m.closed.1, m.closed.2)),
            mem_peak_kib: m.and_then(|m| m.peak.max).max(rss),
            mem_sustained_kib: m.and_then(|m| m.peak.sustained),
            mem_window_s: window.map(|n| (n as f64).min(MAX_WINDOW_S)),
            stops: u32::from(stopped.is_some()) * of.stops,
            exit: i32::from(e.status.code()),
            fail_open: of.outside.as_ref().map(|o| o.0.clone()).unwrap_or_default(),
            container: m.is_some_and(|m| m.container),
        };
        if of.log {
            append(io, self.store, &rec);
        }
        if e.started.is_none() {
            let f = Fields::default().with("reason", "exec");
            return self.emit(Event::NotStarted, &f);
        }
        rec.fail_open.clear();
        let mut f = Fields::default().with("record", line(&rec));
        if let Some(h) = of.hold {
            f = f.with("hold", h.format().unwrap_or_default());
        }
        if let Some((_, code)) = of.outside {
            f = f.with("fail_open", code);
        }
        if let ExitStatus::ChildSignal(sig) = e.status {
            f = f.with("signal", signal_name(sig));
        }
        let by = match stopped {
            Some(s) if s.floor => Some("watchdog_floor"),
            Some(_) => Some("watchdog_red"),
            None if e.killed() => Some("outside"),
            None => None,
        };
        if let Some(by) = by {
            f = f.with("stopped_by", by);
        }
        if let Some(mean) = m.and_then(|m| m.peak.mean()) {
            f = f.with("mean_footprint_mib", mean);
        }
        if let Some(ns) = m.and_then(|m| m.cpu_ns) {
            f = f.with("tree_cpu_s", secs(ns));
        }
        self.emit(Event::Ended, &f);
    }
}

/// `--on-timeout` as the record names it.
pub fn on_timeout(o: OnTimeout) -> &'static str {
    match o {
        OnTimeout::Run => "run",
        OnTimeout::Fail => "fail",
    }
}

/// The run-log line `r` as JSON, its unknown figures left out as the run log leaves them.
fn line(r: &RunRecord) -> serde_json::Value {
    let mut v = json!({
        "time_ns": r.time_ns.0, "label": String::from_utf8_lossy(r.label.as_bytes()),
        "waited_s": r.waited_s, "ran_s": r.ran_s, "user_s": r.user_s, "sys_s": r.sys_s,
        "tick_share": r.tick_share, "mem_peak_kib": r.mem_peak_kib.map(|k| k.0),
        "mem_sustained_kib": r.mem_sustained_kib.map(|k| k.0), "mem_window_s": r.mem_window_s,
        "stops": (r.stops > 0).then_some(r.stops), "exit": r.exit, "fail_open": r.fail_open,
        "container": r.container.then_some(true),
    });
    if let Some(o) = v.as_object_mut() {
        o.retain(|_, x| !x.is_null());
    }
    v
}

/// Up to 16 of the live holds `holds` at `now_ns`, those with the most left to grow into first.
fn holders(holds: &[HoldView], now_ns: i64) -> Vec<serde_json::Value> {
    let mut by: Vec<&HoldView> = holds.iter().collect();
    let growth = |h: &HoldView| h.reserved.0.saturating_sub(h.footprint.map_or(0, |f| f.0));
    by.sort_by_key(|h| std::cmp::Reverse(growth(h)));
    let line = |h: &&HoldView| {
        let mut l = json!({
            "hold": h.name.format().unwrap_or_default(), "need_mib": h.reserved.0,
            "footprint_mib": h.footprint.map_or(0, |f| f.0), "child_exited": h.child_exited,
            "owner_exited": h.owner_exited.unwrap_or(false),
        });
        if let (Some(at), Some(o)) = (h.sampled_ns, l.as_object_mut()) {
            o.insert(
                "sample_age_ms".into(),
                (now_ns.saturating_sub(at.0) / 1_000_000).into(),
            );
        }
        l
    };
    by.iter().take(MAX_HOLDERS).map(line).collect()
}

/// The state directory now with its memory and its holds, which lists the process table: a
/// call site reaches it only with telemetry on, and only at an admission, never for a step. A test
/// build can pause at `run.record-snapshot` to count it.
fn listed(engine: &Engine) -> Option<Snapshot> {
    hooks::point("run.record-snapshot");
    engine
        .snapshot(Some(&mut Sampler::new()), || RealClock.now())
        .ok()
}

/// The headroom, reserve and room keys of `s`, a container waiter's room the real free memory.
fn memory(f: Fields, s: &Snapshot, real: bool) -> Fields {
    let m = s.mem.as_ref();
    let headroom = m.and_then(|m| m.headroom);
    let room = m.and_then(|m| if real { m.real_room } else { m.room });
    f.with("headroom_mib", headroom.map_or(0, |h| h.0))
        .with("headroom_ok", headroom.is_some())
        .with("reserve_mib", m.map_or(0, |m| m.reserve.0))
        .with("room_mib", room.unwrap_or(0).max(0))
}

/// Appends `rec` to the run log of `store` outside the section (PROTOCOL.md section 20): at
/// 10 MiB it first rotates the log inside the section, entered within 2 s, and it appends only
/// while `FORMAT`, read again just before, is still this client's. A rotation that fails costs
/// the rotation, not the line.
fn append(io: &mut Io, store: &Store, rec: &RunRecord) {
    if store.run_log_needs_rotation()
        && let Ok(sec) = store.enter(ROTATE_WAIT)
        && let Err(e) = sec.reconcile().and_then(|_| sec.rotate_run_log())
    {
        say(io, "the run log was not rotated", &e);
    }
    if !matches!(store.read_format(), FormatState::Ours) {
        return;
    }
    if let Err(e) = store.append_run(rec) {
        say(io, "the run log was not written", &e);
    }
}

/// Says `what` and the state error `e`, escaped for a terminal.
fn say(io: &mut Io, what: &str, e: &StateError) {
    let e = escape_human(&Untrusted::new(e.text().into_bytes()));
    let _ = io.err(&format!("coreslot: {what}: {e}"));
}

/// The time since `t` by the monotonic clock.
fn since(t: MonoNs) -> Duration {
    Duration::from_nanos(RealClock.now().mono.0.saturating_sub(t.0))
}

/// A signal's name, as Go's `unix.SignalName` gives it, for the numbers macOS and Linux share.
pub fn signal_name(sig: i32) -> String {
    const NAMES: [&str; 16] = [
        "", "HUP", "INT", "QUIT", "", "", "ABRT", "", "", "KILL", "", "", "", "PIPE", "ALRM",
        "TERM",
    ];
    let name = usize::try_from(sig).ok().and_then(|i| NAMES.get(i));
    match name.filter(|n| !n.is_empty()) {
        Some(n) => format!("SIG{n}"),
        None => format!("signal {sig}"),
    }
}
