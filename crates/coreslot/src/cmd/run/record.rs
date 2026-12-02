//! A run's record of each attempt: its run-log line once the command has ended (PROTOCOL.md
//! section 20).

use std::time::Duration;

use coreslot_core::engine::Engine;
use coreslot_core::engine::decide::Clock;
use coreslot_core::errors::StateError;
use coreslot_core::spec::{Kib, Label, Mib, MonoNs, Untrusted};
use coreslot_core::state::tail::gap;
use coreslot_core::store::format::FormatState;
use coreslot_core::store::runlog::RunRecord;
use coreslot_core::watch;
use coreslot_core::wire::escape::escape_human;
use coreslot_sys::spawn::Usage;

use super::tick::Measured;
use crate::exit::{ExitStatus, Io};
use crate::support::RealClock;

/// How long the run log's rotation waits to enter the section.
const ROTATE_WAIT: Duration = Duration::from_secs(2);
/// The longest window a run-log line carries.
const MAX_WINDOW_S: f64 = 86_400.0;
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

/// The record of one run across its attempts: the attempt's start, by both clocks, which is its
/// line's `time_ns` and where its wait starts, and how long that wait took.
pub struct Record {
    start: Clock,
    waited: Duration,
}

impl Record {
    /// The record of a run that starts now.
    pub fn new() -> Record {
        Record {
            start: RealClock.now(),
            waited: Duration::ZERO,
        }
    }

    /// Starts an attempt now.
    pub fn attempt(&mut self) {
        self.start = RealClock.now();
    }

    /// The attempt was admitted: its wait ends here.
    pub fn admitted(&mut self) {
        self.waited = since(self.start.mono);
    }

    /// Appends the run-log line of the attempt of `label` that ended as `e` with the `need`
    /// granted and the run's `stops`, this one's included when it stopped the attempt, and says
    /// on `io` what kept it from the log. A command a signal kept from starting has no line.
    pub fn ended(
        &self,
        (io, engine): (&mut Io, &Engine),
        e: &Ended,
        (label, need, stops): (&Label, Mib, u32),
    ) {
        if let (None, ExitStatus::ChildSignal(_)) = (e.started, e.status) {
            return;
        }
        let m = e.measured.as_ref();
        let usage = e.started.and_then(|s| s.1);
        let secs = |ns: u64| Duration::from_nanos(ns).as_secs_f64();
        let kib = |m: Mib| Kib(m.0.saturating_mul(1024));
        let rss = usage.and_then(|u| u.max_rss_kib).map(Kib);
        let window = m.and_then(|m| gap(&m.peak.readings, need).filter(|_| need > Mib(0)));
        let stopped = m.is_some_and(|m| m.stopped.is_some()) && e.killed();
        let rec = RunRecord {
            time_ns: self.start.wall,
            label: label.clone(),
            waited_s: self.waited.as_secs_f64(),
            ran_s: e.started.map_or(0.0, |s| since(s.0).as_secs_f64()),
            user_s: usage.map(|u| secs(u.user_ns)),
            sys_s: usage.map(|u| secs(u.sys_ns)),
            tick_share: m.and_then(|m| watch::share(m.closed.0, m.closed.1, m.closed.2)),
            mem_peak_kib: m.and_then(|m| m.peak.max).map(kib).max(rss),
            mem_sustained_kib: m.and_then(|m| m.peak.sustained).map(kib),
            mem_window_s: window.map(|n| (n as f64).min(MAX_WINDOW_S)),
            stops: u32::from(stopped) * stops,
            exit: i32::from(e.status.code()),
            fail_open: String::new(),
            container: m.is_some_and(|m| m.container),
        };
        append(io, engine, &rec);
    }
}

/// Appends `rec` to the run log of `engine` outside the section (PROTOCOL.md section 20): at
/// 10 MiB it first rotates the log inside the section, entered within 2 s, and it appends only
/// while `FORMAT`, read again just before, is still this client's. A rotation that fails costs
/// the rotation, not the line.
fn append(io: &mut Io, engine: &Engine, rec: &RunRecord) {
    let store = engine.store();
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
