//! The machine gate (PROTOCOL.md section 12.4): whether the machine lets a start that passed every
//! other test go now, and if not, why. Every admission path asks it and gets Go 0.14's answer,
//! including the paths where Go does not read a signal:
//!
//! | path      | watch level   | spacing            | restart's rule | pressure  | fall in 60 s |
//! |-----------|---------------|--------------------|----------------|-----------|--------------|
//! | Head      | holds (1)     | holds, records (2) | not asked      | not asked | not asked    |
//! | Passer    | holds (1)     | holds, records (2) | not asked      | not asked | not asked    |
//! | Container | holds (1)     | holds, records (2) | not asked      | not asked | not asked    |
//! | Restart   | restart's (3) | holds, records (2) | holds (3)      | not asked | not asked    |
//! | Idle      | not asked     | not asked          | not asked      | goes (4)  | goes (4)     |
//! | Forced    | not asked     | not asked          | not asked      | not asked | not asked    |
//!
//! "pressure" is the kernel's memory pressure level; "fall in 60 s" is the headroom falling by
//! more than 1 GiB within the last 60 s.
//!
//! 1. A fresh sample (`state::fresh`) at yellow, red or floor holds the start. A stale sample, or
//!    the level unknown, holds nothing.
//! 2. On a fresh green sample, for `calm_s` after `yellow_cleared_ns`, a start within `SPACING_S`
//!    of the last recorded one holds. One that goes returns the host time to record as
//!    `last_admit_ns` once it is admitted. A sample without a host clock, or a clear or a record
//!    later than `host_now` (a reboot keeps `watch.json`), spaces nothing.
//! 3. A restart needs a fresh sample (else `RestartStale`), the level green (else `RestartLevel`),
//!    `calm_s` of green (else `RestartCalm`), and, with the headroom known, a room of its need
//!    plus the margin (else `RestartMargin`); then it is spaced as any start.
//! 4. Go 0.14's idle wait has a bound of 0: it read both signals and never waited on them.
//!
//! `Head`, `Passer`, `Container` and `Restart` are starts with a hold live; `Idle` is the head's
//! start with none, whatever its request. No path asks the watchdog's mode. The turn pass reads
//! the kernel's pressure as a rule of passing (section 10.3), not here; a restart's own tick
//! before it reads the watch state is its caller's.

use std::time::Duration;

use crate::engine::tunables;
use crate::spec::{HostNs, Mib, WallNs};
use crate::state::fresh;
use crate::state::tail::margin;
use crate::store::watch::WatchState;
use crate::watch::Level;

/// For `calm_s` after the level clears, at most one start per this many seconds.
pub const SPACING_S: u64 = 3;

const NS_PER_S: i128 = 1_000_000_000;

/// How a start reaches the gate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdmissionPath {
    /// The head, with a hold live.
    Head,
    /// A waiter that may pass the head, with a hold live.
    Passer,
    /// The head with no hold live: the idle rule.
    Idle,
    /// A forced start (section 13.4).
    Forced,
    /// A container request with a hold live.
    Container,
    /// A restarted run with a hold live: its need, and the room, `None` when the headroom is
    /// unknown.
    Restart { need: Mib, room: Option<i64> },
}

/// Why the gate holds a start back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateReason {
    WatchLevel(Level),
    WatchSpacing,
    RestartStale,
    RestartLevel,
    /// The calm the restart still needs.
    RestartCalm {
        left: Duration,
    },
    RestartMargin,
    /// Not given while the idle wait's bound is 0, as in Go 0.14.
    IdleGrowing,
}

/// The gate's answer. A start that goes carries the host time its caller records as
/// `detector.last_admit_ns` when it admits, `None` when no record is due.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate {
    Go { record_admit: Option<HostNs> },
    Hold(GateReason),
}

const GO: Gate = Gate::Go { record_admit: None };

/// The kernel's readings beside the watch state: its pressure level is normal (`None` when it
/// cannot be read), and the headroom fell by more than 1 GiB within the last 60 s.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostView {
    pub pressure_normal: Option<bool>,
    pub headroom_fell_1g_in_60s: bool,
}

/// What the watch state could tell a start: `watch_gate` in the run log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchGate {
    Checked,
    Stale,
    Unknown,
    NoHolds,
}

/// Whether the machine lets the start on `path` go at `now`, by the module's table. It holds back
/// no hostile party: its anchor is `watch.json`, which the runs' ticks write inside the section
/// from the kernel's readings, and a missing or stale one holds nothing back but a restart.
pub fn machine_gate(
    path: AdmissionPath,
    watch: &WatchState,
    _host: &HostView,
    now: WallNs,
) -> Gate {
    let ok = fresh(watch.sampled_ns, now);
    match path {
        AdmissionPath::Idle | AdmissionPath::Forced => return GO,
        AdmissionPath::Restart { need, room } => {
            if let Some(why) = restart_refusal(ok, watch, now, need, room) {
                return Gate::Hold(why);
            }
        }
        AdmissionPath::Head | AdmissionPath::Passer | AdmissionPath::Container => {}
    }
    match watch.detector.level {
        _ if !ok => GO,
        Level::Unknown => GO,
        l @ (Level::Yellow | Level::Red | Level::Floor) => Gate::Hold(GateReason::WatchLevel(l)),
        Level::Green => spacing(watch, now),
    }
}

/// The first condition that keeps a restart out, `None` when none does; only the first true one
/// counts.
fn restart_refusal(
    ok: bool,
    watch: &WatchState,
    now: WallNs,
    need: Mib,
    room: Option<i64>,
) -> Option<GateReason> {
    if !ok {
        return Some(GateReason::RestartStale);
    }
    if watch.detector.level != Level::Green {
        return Some(GateReason::RestartLevel);
    }
    let left = calm_left(watch, now);
    if !left.is_zero() {
        return Some(GateReason::RestartCalm { left });
    }
    let wanted = i128::from(need.0) + i128::from(margin(need).0);
    room.filter(|&room| i128::from(room) < wanted)
        .map(|_| GateReason::RestartMargin)
}

/// The spacing of a fresh green sample, on the sample's host clock carried to now.
fn spacing(watch: &WatchState, now: WallNs) -> Gate {
    let d = &watch.detector;
    let (host, cleared, last) = (
        host_now(watch, now),
        ns(d.yellow_cleared_ns),
        ns(d.last_admit_ns),
    );
    let epoch = sample_wall(watch) != 0 && cleared <= host && last <= host;
    if !epoch || host - cleared >= seconds(tunables::calm_s()) {
        return GO;
    }
    if last >= cleared && host - last < seconds(SPACING_S) {
        return Gate::Hold(GateReason::WatchSpacing);
    }
    Gate::Go {
        record_admit: u64::try_from(host).ok().map(HostNs),
    }
}

/// What the watch state could tell the start on `path`; `None` for a forced start, which reads
/// nothing.
pub fn watch_gate(path: AdmissionPath, watch: &WatchState, now: WallNs) -> Option<WatchGate> {
    Some(match path {
        AdmissionPath::Forced => return None,
        AdmissionPath::Idle => WatchGate::NoHolds,
        _ if !fresh(watch.sampled_ns, now) => WatchGate::Stale,
        _ if watch.detector.level == Level::Unknown => WatchGate::Unknown,
        _ => WatchGate::Checked,
    })
}

/// How much of `calm_s` a restart still needs at `now`: what the sample's green stretch, carried
/// to now by the sample's age, has not covered yet; all of it without a fresh green sample.
pub fn calm_left(watch: &WatchState, now: WallNs) -> Duration {
    let mut left = seconds(tunables::calm_s());
    if fresh(watch.sampled_ns, now) && watch.detector.level == Level::Green {
        left -= host_now(watch, now) - ns(watch.detector.calm_since_ns);
    }
    Duration::from_nanos(u64::try_from(left.max(0)).unwrap_or(u64::MAX))
}

/// `host_now` (section 7.11): the sample's host clock carried to `now` by the sample's age.
fn host_now(watch: &WatchState, now: WallNs) -> i128 {
    i128::from(sample_wall(watch)) + i128::from(now.0) - i128::from(watch.sampled_ns.0)
}

/// The sample's host clock, 0 without a sample.
fn sample_wall(watch: &WatchState) -> u64 {
    watch.sample.as_ref().map_or(0, |s| s.wall_ns.0)
}

/// A detector time as `watch.json` stores it: 0 for none.
fn ns(t: Option<HostNs>) -> i128 {
    i128::from(t.map_or(0, |t| t.0))
}

fn seconds(s: u64) -> i128 {
    i128::from(s) * NS_PER_S
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::AdmissionPath::{Container, Forced, Head, Idle, Passer};
    use super::GateReason as R;
    use super::*;
    use crate::memsample::HostSample;
    use crate::spec::MonoNs;
    use crate::watch::Detector;

    const S: i64 = 1_000_000_000;
    /// The sample's host clock (Go's `sampleWallNS`).
    const WALL: u64 = 1_000_000_000_000;
    /// The wall clock when the sample was taken.
    const T0: i64 = 5_000 * S;
    /// A restart whose room covers its need and margin: 128 + 256 of 896.
    const ROOMY: AdmissionPath = restart(128, Some(896));
    const PATHS: [AdmissionPath; 6] = [Head, Passer, Container, ROOMY, Idle, Forced];

    const fn restart(need: u64, room: Option<i64>) -> AdmissionPath {
        AdmissionPath::Restart {
            need: Mib(need),
            room,
        }
    }

    fn sample(wall: u64) -> HostSample {
        HostSample {
            decomp: 0,
            swap_ins: 0,
            psi_some_us: None,
            swap_used: Mib(0),
            swap_free: Mib(0),
            vm_volume_free: None,
            mem_available: None,
            wall_ns: HostNs(wall),
            awake_ns: MonoNs(1),
        }
    }

    /// A host time `ns` from the sample's.
    fn host(ns: i64) -> Option<HostNs> {
        Some(HostNs(WALL.checked_add_signed(ns).unwrap()))
    }

    /// `d` on a sample taken at `T0` on the host clock `WALL`.
    fn watched(detector: Detector) -> WatchState {
        let sample = Some(sample(WALL));
        WatchState {
            sampled_ns: WallNs(T0),
            sample,
            detector,
            ..WatchState::default()
        }
    }

    fn level(level: Level) -> WatchState {
        watched(Detector {
            level,
            ..Detector::default()
        })
    }

    /// Green for `s` seconds, never cleared.
    fn calm_since(s: i64) -> WatchState {
        watched(Detector {
            calm_since_ns: host(-s * S),
            ..Detector::default()
        })
    }

    /// Cleared 1 s ago, and a start recorded then when `recorded`.
    fn cleared(recorded: bool) -> WatchState {
        let (yellow_cleared_ns, last) = (host(-S), host(-S));
        let last_admit_ns = last.filter(|_| recorded);
        watched(Detector {
            yellow_cleared_ns,
            last_admit_ns,
            ..Detector::default()
        })
    }

    /// `age` seconds after the sample.
    fn at(age: i64) -> WallNs {
        WallNs(T0 + age * S)
    }

    fn gate(path: AdmissionPath, w: &WatchState, age: i64) -> Gate {
        machine_gate(path, w, &HostView::default(), at(age))
    }

    fn record(ns: i64) -> Gate {
        Gate::Go {
            record_admit: host(ns),
        }
    }

    /// Each path's verdict, in `PATHS`' order, on a sample taken just now.
    fn column(name: &str, w: &WatchState, host: &HostView, want: [Gate; 6]) {
        for (path, want) in PATHS.into_iter().zip(want) {
            assert_eq!(machine_gate(path, w, host, at(0)), want, "{name}: {path:?}");
        }
    }

    /// The level's column: a fresh sample at yellow, red or floor holds every start with a hold
    /// live, a restart under its own reason; the idle and the forced start never read it. Mutation:
    /// ask the level gate on the forced path, and the forced cell reddens.
    #[test]
    fn level_column() {
        for l in [Level::Yellow, Level::Red, Level::Floor] {
            let held = Gate::Hold(R::WatchLevel(l));
            let want = [held, held, held, Gate::Hold(R::RestartLevel), GO, GO];
            column(l.name(), &level(l), &HostView::default(), want);
        }
    }

    /// The spacing's column: within spacing_s of the start recorded after the clear every start
    /// with a hold live holds, a restart too; past it, each goes and says what to record. The
    /// idle and the forced start are not spaced and record nothing. Mutation: the idle path is
    /// spaced, and its cells redden.
    #[test]
    fn spacing_column() {
        let (held, rec, host) = (Gate::Hold(R::WatchSpacing), record(0), HostView::default());
        column(
            "spaced",
            &cleared(true),
            &host,
            [held, held, held, held, GO, GO],
        );
        column("free", &cleared(false), &host, [rec, rec, rec, rec, GO, GO]);
    }

    /// The restart's column: 4 s of the 10 s of calm hold the restart alone, and a room under
    /// its need plus margin holds it once calm. Mutation: the restart skips the calm, and its
    /// cell reddens.
    #[test]
    fn restart_column() {
        let calm = Gate::Hold(R::RestartCalm {
            left: Duration::from_secs(6),
        });
        column(
            "calm",
            &calm_since(4),
            &HostView::default(),
            [GO, GO, GO, calm, GO, GO],
        );
        let short = restart(700, Some(896));
        assert_eq!(
            gate(short, &calm_since(11), 0),
            Gate::Hold(R::RestartMargin)
        );
    }

    /// The kernel pressure's column: no path holds on it, the idle head included, whose wait has
    /// a bound of 0. Mutation: the idle head holds while the pressure is not normal, and its cell
    /// reddens.
    #[test]
    fn pressure_column() {
        for pressure_normal in [Some(false), None, Some(true)] {
            let host = HostView {
                pressure_normal,
                headroom_fell_1g_in_60s: false,
            };
            column(
                &format!("{pressure_normal:?}"),
                &calm_since(11),
                &host,
                [GO; 6],
            );
        }
    }

    /// The headroom fall's column: a fall of more than 1 GiB within 60 s holds no path, the idle
    /// head included (Go's TestNoIdleWait). Mutation: the idle head holds on the fall, and its
    /// cell reddens.
    #[test]
    fn headroom_fall_column() {
        let host = HostView {
            pressure_normal: Some(true),
            headroom_fell_1g_in_60s: true,
        };
        column("fell", &calm_since(11), &host, [GO; 6]);
    }

    /// A yellow sample 1 s old holds admission; one 10 s old is no reading and holds nothing but
    /// a restart. Mutation: dropping the age check holds the head on the 10 s old sample.
    #[test]
    fn stale_level_ignored() {
        let w = level(Level::Yellow);
        assert_eq!(gate(Head, &w, 1), Gate::Hold(R::WatchLevel(Level::Yellow)));
        assert_eq!(gate(Head, &w, 10), GO);
        assert_eq!(gate(ROOMY, &w, 10), Gate::Hold(R::RestartStale));
        assert_eq!(gate(Head, &level(Level::Unknown), 0), GO);
    }

    /// For calm_s after the level clears, each start goes at least spacing_s after the previous
    /// one; after that, none waits and none is recorded. Mutation: recording only the first start
    /// after the clear lets the third start at once.
    #[test]
    fn spacing_after_clear() {
        let mut w = cleared(false);
        // A tick at `age` keeps the sample fresh; an admission writes its record.
        let mut step = |age: i64| {
            w.sampled_ns = at(age);
            w.sample = Some(sample(host(age * S).unwrap().0));
            let g = gate(Head, &w, age);
            if let Gate::Go {
                record_admit: Some(t),
            } = g
            {
                w.detector.last_admit_ns = Some(t);
            }
            g
        };
        assert_eq!(step(0), record(0));
        assert_eq!(step(0), Gate::Hold(R::WatchSpacing));
        assert_eq!(step(3), record(3 * S));
        assert_eq!(step(3), Gate::Hold(R::WatchSpacing));
        assert_eq!(step(6), record(6 * S));
        assert_eq!(step(30), GO, "31 s after the clear");
        assert_eq!(step(30), GO);
    }

    /// Detector times from another clock epoch (a reboot keeps watch.json) and a sample without a
    /// host clock never space a start. Mutations: dropping the epoch check holds the first;
    /// dropping the host clock's check holds the second.
    #[test]
    fn spacing_only_within_the_sample_epoch() {
        let (later, last) = (
            Some(HostNs(500 * WALL)),
            Some(HostNs(500 * WALL + 1_000_000_000)),
        );
        let d = Detector {
            yellow_cleared_ns: later,
            last_admit_ns: last,
            ..Detector::default()
        };
        assert_eq!(gate(Head, &watched(d), 0), GO);
        let unsampled = WatchState {
            sampled_ns: WallNs(T0),
            ..WatchState::default()
        };
        assert_eq!(gate(Head, &unsampled, 1), GO);
    }

    /// A restarted job waits for calm_s of green, then for a room of its need plus max(256 MiB,
    /// need / 10), the room just covering it included; with the headroom unknown the margin
    /// gates nothing. Mutation: the margin compared with `<=` holds the 640 MiB restart.
    #[test]
    fn restart_waits_for_calm_and_margin() {
        let left = Duration::from_secs(5);
        let calm = Gate::Hold(R::RestartCalm { left });
        assert_eq!(gate(restart(640, Some(896)), &calm_since(5), 0), calm);
        let w = calm_since(11);
        assert_eq!(
            gate(restart(768, Some(896)), &w, 0),
            Gate::Hold(R::RestartMargin)
        );
        assert_eq!(gate(restart(640, Some(896)), &w, 0), GO);
        assert_eq!(gate(restart(768, None), &w, 0), GO);
    }

    /// A restart's reasons come in the decision's order: the stale sample, then the level, then
    /// the calm, then the margin. Mutation: testing the calm before the level names a yellow
    /// level's missing calm.
    #[test]
    fn restart_reasons_in_order() {
        let short = restart(700, Some(896));
        assert_eq!(
            gate(short, &level(Level::Yellow), 7),
            Gate::Hold(R::RestartStale)
        );
        for l in [Level::Yellow, Level::Unknown] {
            assert_eq!(
                gate(short, &level(l), 0),
                Gate::Hold(R::RestartLevel),
                "{l:?}"
            );
        }
        let left = Duration::from_secs(6);
        assert_eq!(
            gate(short, &calm_since(4), 0),
            Gate::Hold(R::RestartCalm { left })
        );
        assert_eq!(
            gate(short, &calm_since(11), 0),
            Gate::Hold(R::RestartMargin)
        );
    }

    /// The calm left is calm_s less the green stretch carried to now by the sample's age, never
    /// below 0, and all of calm_s without a fresh green sample. Mutation: leaving out the
    /// sample's age reads 6 s at 2 s of age.
    #[test]
    fn calm_left_carries_the_sample_to_now() {
        let w = calm_since(4);
        assert_eq!(calm_left(&w, at(0)), Duration::from_secs(6));
        assert_eq!(calm_left(&w, at(2)), Duration::from_secs(4));
        assert_eq!(calm_left(&w, at(7)), Duration::from_secs(10), "stale");
        let yellow = Detector {
            level: Level::Yellow,
            ..w.detector.clone()
        };
        assert_eq!(calm_left(&watched(yellow), at(0)), Duration::from_secs(10));
        assert_eq!(calm_left(&calm_since(11), at(0)), Duration::ZERO);
    }

    /// What the watch state told each start: nothing to a forced one, no_holds to the idle head,
    /// and stale, unknown or checked otherwise, a restart's included. Mutation: a stale yellow
    /// sample read as checked.
    #[test]
    fn watch_gate_says_what_the_state_told() {
        let (green, yellow, unknown) = (
            level(Level::Green),
            level(Level::Yellow),
            level(Level::Unknown),
        );
        let told = |path, w, age| watch_gate(path, w, at(age));
        assert_eq!(told(Forced, &green, 0), None);
        assert_eq!(told(Idle, &yellow, 0), Some(WatchGate::NoHolds));
        assert_eq!(told(Head, &green, 0), Some(WatchGate::Checked));
        assert_eq!(told(Head, &yellow, 0), Some(WatchGate::Checked));
        assert_eq!(told(Head, &yellow, 10), Some(WatchGate::Stale));
        assert_eq!(told(Container, &unknown, 0), Some(WatchGate::Unknown));
        assert_eq!(told(ROOMY, &unknown, 0), Some(WatchGate::Unknown));
    }
}
