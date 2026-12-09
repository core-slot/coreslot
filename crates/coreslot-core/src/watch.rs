//! The watchdog's detector and its stop choice (PROTOCOL.md sections 23.3 to 23.5): the host
//! readings and the running holds' time deltas become a memory level, and a red or floor level a
//! stop list. Nothing here reads a clock or does I/O, so every sampler advances one shared
//! detector, which `watch.json` carries between samples (section 7.11).

use std::collections::BTreeMap;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::memsample::{HostSample, gap};
use crate::spec::{HoldName, HostNs, Mib, Ns, WallNs};
use crate::store::holds::LiveHold;

/// The detector's thresholds. They were configuration and are now the Go coreslot's defaults;
/// calibration/README.md has the numbers.
pub struct Thresholds;

impl Thresholds {
    /// Chosen on the records: 1 of 339 full-speed samples is held by it, none of 74 control samples.
    pub const YELLOW_POINTS: f64 = 20.0;
    /// Chosen on the records: none of 947 full-speed or slowing samples reaches it.
    pub const RED_POINTS: f64 = 40.0;
    /// Not calibrated: red needs danger held for tens of seconds (about 20 s).
    pub const RED_SAMPLES: f64 = 10.0;
    /// Chosen: the records give the same levels at 1000, 3000 and 10 000.
    pub const GATE_PAGES_S: f64 = 1000.0;
    /// Not calibrated: a round value; no record has a floor sample.
    pub const FLOOR: Mib = Mib(2048);
}

/// The part of a period a hold's time must reach to count toward E: an idle polling job is mostly
/// system time and says nothing about memory. Not calibrated.
const MIN_WORK_SHARE: f64 = 0.10;
/// The footprint a hold must reach to raise E, or to take a kept hold's place in a round: a
/// smaller tree's system time need not be memory work, and its stop frees nothing. Not calibrated.
const MIN_FOOTPRINT: Mib = Mib(128);
/// Samples in a row below yellow that clear the yellow latch.
const CLEAR_SAMPLES: u32 = 15;
/// Swap growth over the window that makes the floor an edge.
const FLOOR_GROWTH: Mib = Mib(256);
/// The window of real readings the floor and the freshness of the evidence look at.
const WINDOW_NS: u64 = 20_000_000_000;
/// The time constant, in seconds, of a run's smoothed stall share (`stall_ewma`).
pub const STALL_TAU_S: f64 = 10.0;
/// The most of the smoothed stall share the keep estimate counts, so that a hold that stalls
/// almost wholly is not predicted to need forever.
const MAX_STALL: f64 = 0.8;

/// The machine's memory level, in increasing order. Admission waits at yellow and above; unknown
/// is no reading, which never counts toward calm; only the floor can still stop something then.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    #[default]
    Green,
    Unknown,
    Yellow,
    Red,
    Floor,
}

impl Level {
    /// The level's name as `status` and telemetry print it.
    pub fn name(self) -> &'static str {
        const NAMES: [&str; 5] = ["green", "unknown", "yellow", "red", "floor"];
        NAMES.get(self as usize).copied().unwrap_or("unknown")
    }
}

/// `watch.json` writes a level as its integer, 0 green to 4 floor; any other value is malformed.
impl Serialize for Level {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u8(*self as u8)
    }
}

impl<'de> Deserialize<'de> for Level {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match u64::deserialize(d)? {
            0 => Ok(Level::Green),
            1 => Ok(Level::Unknown),
            2 => Ok(Level::Yellow),
            3 => Ok(Level::Red),
            4 => Ok(Level::Floor),
            _ => Err(D::Error::custom("a level is 0 to 4")),
        }
    }
}

/// One running hold as its run last wrote it (PROTOCOL.md sections 7.4 and 23.3): its tree's
/// footprint and time deltas since the run's previous tick, its label's normal share, which
/// `learned` says the run log gave, and what the keep rule estimates its remaining time from.
#[derive(Clone, Debug, PartialEq)]
pub struct RunningHold {
    pub name: HoldName,
    pub arrival_ns: WallNs,
    pub footprint: Mib,
    pub d_user_ns: Ns,
    pub d_sys_ns: Ns,
    pub d_page_wait_ns: Ns,
    pub normal_share: f64,
    pub learned: bool,
    pub victim: bool,
    pub cpu_ns: Ns,
    /// 0 when unknown, as `typical_s`.
    pub typical_cpu_s: f64,
    pub typical_s: u64,
    pub stall_ewma: f64,
}

/// The paging counters' rates per second over the last period.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Rates {
    pub decomp_s: f64,
    pub swapins_s: f64,
    pub psi_some_us_s: f64,
    pub has_psi: bool,
}

/// What the detector keeps of one real reading: when, the swap used, and whether its excess
/// reached yellow with the gate open.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Point {
    #[serde(with = "host_ns")]
    pub at_ns: HostNs,
    #[serde(rename = "swap_used_mib", with = "mib")]
    pub swap_used: Mib,
    pub hot: bool,
}

/// What a red round recorded of a hold it kept as nearly finished: the host time by which its
/// first keep predicted it to end, the predicted remaining seconds and the progress at the round
/// that last kept it, and that round's host time.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Kept {
    #[serde(with = "host_ns")]
    pub deadline_ns: HostNs,
    pub left_s: f64,
    pub done: f64,
    #[serde(with = "host_ns")]
    pub round_ns: HostNs,
}

/// The machine's watch state between samples, as `watch.json`'s `detector` (PROTOCOL.md section
/// 7.11): a key missing starts afresh, a key it does not know is kept, and a value out of range
/// makes the body malformed. Its times are the samples' host clock; `None` is written as 0.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Detector {
    /// The real readings of the last 20 s, oldest first.
    #[serde(deserialize_with = "null_is_empty")]
    pub window: Vec<Point>,
    pub rates: Rates,
    pub excess: f64,
    pub gate: bool,
    #[serde(deserialize_with = "bucket")]
    pub bucket: f64,
    pub level: Level,
    /// The last level that was not unknown.
    pub known: Level,
    /// Latched until 15 samples in a row below yellow.
    pub yellow: bool,
    pub below: u32,
    #[serde(with = "host_ns_or_none")]
    pub yellow_cleared_ns: Option<HostNs>,
    /// `None` while the level is not green.
    #[serde(with = "host_ns_or_none")]
    pub calm_since_ns: Option<HostNs>,
    #[serde(with = "host_ns_or_none")]
    pub last_round_ns: Option<HostNs>,
    /// The last round was written in observe mode.
    pub observed: bool,
    /// The last round was a floor round.
    pub round_floor: bool,
    #[serde(with = "host_ns_or_none")]
    pub last_admit_ns: Option<HostNs>,
    /// The hold names the last round listed.
    #[serde(deserialize_with = "null_is_empty")]
    pub stop: Vec<String>,
    /// By hold name, the holds a red round kept as nearly finished; a record lasts as long as its
    /// hold is live.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub kept: BTreeMap<String, Kept>,
    /// The keys this client does not know, written back as they were read.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

/// A unit type as `watch.json` writes it: a plain integer.
macro_rules! as_integer {
    ($module:ident, $unit:ident) => {
        mod $module {
            use super::*;

            pub fn serialize<S: Serializer>(v: &$unit, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_u64(v.0)
            }
            pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<$unit, D::Error> {
                u64::deserialize(d).map($unit)
            }
        }
    };
}
as_integer!(host_ns, HostNs);
as_integer!(mib, Mib);

/// A host-clock time that may be none, which `watch.json` writes as 0.
mod host_ns_or_none {
    use super::*;

    pub fn serialize<S: Serializer>(t: &Option<HostNs>, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u64(t.map_or(0, |t| t.0))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<HostNs>, D::Error> {
        u64::deserialize(d).map(|n| (n != 0).then_some(HostNs(n)))
    }
}

/// A list the reference client writes as `null` while it is empty, read as empty.
pub(crate) fn null_is_empty<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Vec<T>, D::Error> {
    Ok(Option::<Vec<T>>::deserialize(d)?.unwrap_or_default())
}

/// The red bucket never leaves 0 to `RED_SAMPLES`: a larger one read back would hold red long
/// after the danger.
fn bucket<'de, D: Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
    let b = f64::deserialize(d)?;
    let fits = (0.0..=Thresholds::RED_SAMPLES).contains(&b);
    fits.then_some(b)
        .ok_or_else(|| D::Error::custom("the bucket is 0 to red_samples"))
}

impl Detector {
    /// Moves the detector from sample `prev` to `next` and returns the level; `None` is a sample
    /// with no reading. A pair it cannot compare (a gap) is unknown and keeps the bucket and the
    /// latch, unless the floor holds, which needs no rate. The bucket and the latch keep only
    /// fresh evidence: a reading more than the window after the last real one, or before it,
    /// empties both. A sample with no reading leaves the window as it was.
    pub fn advance(
        &mut self,
        prev: Option<&HostSample>,
        next: Option<&HostSample>,
        holds: &[RunningHold],
    ) -> Level {
        let was = self.known;
        let next = next.filter(|c| c.wall_ns.0 != 0);
        let pair = prev
            .filter(|p| p.wall_ns.0 != 0)
            .zip(next)
            .filter(|(p, c)| !gap(p, c) && c.wall_ns > p.wall_ns);
        self.rates = pair.map_or_else(Rates::default, |(p, c)| rates(p, c));
        (self.excess, self.gate) = (0.0, false);
        let Some(cur) = next else {
            (self.level, self.calm_since_ns) = (Level::Unknown, None);
            return Level::Unknown;
        };
        let now = cur.wall_ns;
        if let Some(last) = self.window.last()
            && (now < last.at_ns || now.0 - last.at_ns.0 > WINDOW_NS)
        {
            (self.bucket, self.yellow) = (0.0, false);
        }
        if let Some((p, c)) = pair {
            self.excess = excess(holds, c.wall_ns.0.saturating_sub(p.wall_ns.0));
            let r = self.rates;
            self.gate =
                r.decomp_s + r.swapins_s >= Thresholds::GATE_PAGES_S || r.psi_some_us_s > 0.0;
        }
        self.window
            .retain(|p| p.at_ns <= now && now.0 - p.at_ns.0 <= WINDOW_NS);
        let hot = self.gate && self.excess >= Thresholds::YELLOW_POINTS;
        self.window.push(Point {
            at_ns: now,
            swap_used: cur.swap_used,
            hot,
        });
        let recent = self.window.len().saturating_sub(3);
        let hot = self.window.iter().skip(recent).filter(|p| p.hot).count();
        let low = self
            .window
            .iter()
            .fold(cur.swap_used, |low, p| low.min(p.swap_used));
        let room = [cur.vm_volume_free, Some(cur.swap_free), cur.mem_available];
        let room = room.into_iter().flatten().fold(Mib(0), Mib::saturating_add);
        let floor = room < Thresholds::FLOOR && cur.swap_used.saturating_sub(low) >= FLOOR_GROWTH;
        if pair.is_none() {
            // The floor needs no rate: a real reading still reaches it.
            (self.level, self.calm_since_ns) = (Level::Unknown, None);
            if floor {
                (self.level, self.known) = (Level::Floor, Level::Floor);
            }
            return self.level;
        }
        self.bucket = if self.gate && self.excess >= Thresholds::RED_POINTS {
            (self.bucket + 1.0).min(Thresholds::RED_SAMPLES) // saturated, so red ends with the danger
        } else {
            (self.bucket - 0.5).max(0.0)
        };
        if hot >= 2 {
            (self.yellow, self.below) = (true, 0);
        } else if self.excess >= Thresholds::YELLOW_POINTS {
            self.below = 0;
        } else if self.yellow {
            self.below = self.below.saturating_add(1);
            self.yellow = self.below < CLEAR_SAMPLES;
        }
        self.level = match () {
            _ if floor => Level::Floor,
            _ if self.bucket >= Thresholds::RED_SAMPLES => Level::Red,
            _ if self.yellow => Level::Yellow,
            _ => Level::Green,
        };
        self.known = self.level;
        if self.level != Level::Green {
            self.calm_since_ns = None;
        } else if self.calm_since_ns.is_none() {
            self.calm_since_ns = Some(now);
        }
        if self.level == Level::Green && was >= Level::Yellow {
            self.yellow_cleared_ns = Some(now);
        }
        self.level
    }

    /// Drops the kept records of the holds that are no longer live: a record lasts as long as its
    /// hold, also while the hold's run misses a tick.
    pub fn prune(&mut self, live: &[HoldName]) {
        let live: Vec<String> = live.iter().filter_map(HoldName::format).collect();
        self.kept.retain(|hold, _| live.contains(hold));
    }
}

/// The counters' rates per second from `p` to `c`, a pair that is no gap and whose clock advanced.
fn rates(p: &HostSample, c: &HostSample) -> Rates {
    let s = c.wall_ns.0.saturating_sub(p.wall_ns.0) as f64 / 1e9;
    let per_s = |a: u64, b: u64| b.saturating_sub(a) as f64 / s;
    let psi = p.psi_some_us.zip(c.psi_some_us).map(|(a, b)| per_s(a, b));
    Rates {
        decomp_s: per_s(p.decomp, c.decomp),
        swapins_s: per_s(p.swap_ins, c.swap_ins),
        psi_some_us_s: psi.unwrap_or(0.0),
        has_psi: psi.is_some(),
    }
}

/// S, the part of a hold's time over a period spent in the system or waiting for pages; `None`
/// when it reported no time.
pub fn share(user: Ns, sys: Ns, page_wait: Ns) -> Option<f64> {
    let total = user.0 as f64 + sys.0 as f64 + page_wait.0 as f64;
    (total > 0.0).then(|| (sys.0 as f64 + page_wait.0 as f64) / total)
}

/// The stall excess E in points: the mean of max(0, S − normal) over the learned holds that worked
/// for at least a tenth of the period of `period_ns`, weighted by their time, or the same mean over
/// those of them whose footprint reaches 128 MiB when that is smaller; a mean over no hold is 0.
pub fn excess(holds: &[RunningHold], period_ns: u64) -> f64 {
    let mean = |(s, w): (f64, f64)| if w > 0.0 { 100.0 * s / w } else { 0.0 };
    let (mut all, mut big) = ((0.0, 0.0), (0.0, 0.0));
    for h in holds {
        let w = h.d_user_ns.0 as f64 + h.d_sys_ns.0 as f64 + h.d_page_wait_ns.0 as f64;
        if let Some(s) = share(h.d_user_ns, h.d_sys_ns, h.d_page_wait_ns)
            && h.learned
            && w >= MIN_WORK_SHARE * period_ns as f64
        {
            let x = w * (s - h.normal_share).max(0.0);
            all = (all.0 + x, all.1 + w);
            if h.footprint >= MIN_FOOTPRINT {
                big = (big.0 + x, big.1 + w);
            }
        }
    }
    mean(all).min(mean(big))
}

/// The stall share smoothed over `STALL_TAU_S`: `s` alone for the first value, else `prev` moved
/// towards `s` for a period of `period_s` seconds.
pub fn smooth(prev: f64, s: f64, first: bool, period_s: f64) -> f64 {
    if first {
        s
    } else {
        prev + (1.0 - (-period_s / STALL_TAU_S).exp()) * (s - prev)
    }
}

/// Seconds as whole ns, the one conversion of a float to an integer here: negative or NaN is 0,
/// past the range is `u64::MAX` (what `as` does from a float), so a deadline saturates.
fn ns_of_secs(s: f64) -> u64 {
    (s * 1e9) as u64
}

/// The record a red round at host time `now` writes when it may keep `h` as nearly finished: its
/// estimate ends within its label's typical run time and, when an earlier round kept it (`rec`),
/// the round comes before the deadline that first keep set and the estimate is smaller than the
/// one last recorded. The first keep sets the deadline to `now` plus its estimate.
fn keeps(h: &RunningHold, rec: Option<&Kept>, now: HostNs) -> Option<Kept> {
    if h.typical_cpu_s <= 0.0 || h.typical_cpu_s.is_nan() {
        return None;
    }
    let done = h.cpu_ns.0 as f64 / 1e9 / h.typical_cpu_s;
    if done >= 1.0 {
        return None;
    }
    let typical = h.typical_s as f64;
    let left = typical * (1.0 - done) / (1.0 - h.stall_ewma.clamp(0.0, MAX_STALL));
    let deadline_ns = match rec {
        _ if left >= typical => return None,
        None => HostNs(now.0.saturating_add(ns_of_secs(left))),
        Some(r) if now >= r.deadline_ns || left >= r.left_s => return None,
        Some(r) => r.deadline_ns,
    };
    Some(Kept {
        deadline_ns,
        left_s: left,
        done,
        round_ns: now,
    })
}

/// Why no round started at a red or floor sample, or that the level is below red.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoRound {
    Calm,
    /// `post_kill_s` has not passed since the last round.
    PostKill,
    /// A hold the last round listed still runs as a victim.
    ListedAlive,
}

/// A round that started: the holds it lists, maybe none, and whether it is a floor round.
#[derive(Clone, Debug, PartialEq)]
pub struct StopRound {
    pub stop: Vec<HoldName>,
    pub floor: bool,
}

/// Starts a stop round at host time `now` when one is due (PROTOCOL.md section 23.5) and records
/// it in `d`: the level is red or floor, `post_kill_s` has passed since the last round, and no
/// hold it listed still runs as a victim, except that under enforce a round written in observe
/// mode holds nothing back. `short` is the sample's shortage, what the round must free.
pub fn choose(
    d: &mut Detector,
    holds: &[RunningHold],
    live: &[LiveHold],
    short: Mib,
    now: HostNs,
    post_kill_s: u64,
    observe: bool,
) -> Result<StopRound, NoRound> {
    if d.level < Level::Red {
        return Err(NoRound::Calm);
    }
    if !d.observed || observe {
        let last = d.last_round_ns.map_or(0, |t| t.0);
        if now.0 >= last && now.0 - last < post_kill_s.saturating_mul(1_000_000_000) {
            return Err(NoRound::PostKill);
        }
        let listed = |h: &RunningHold| h.name.format().is_some_and(|n| d.stop.contains(&n));
        if holds.iter().any(|h| h.victim && listed(h)) {
            return Err(NoRound::ListedAlive);
        }
    }
    let floor = d.level == Level::Floor;
    let (stop, kept) = round_list(d, holds, live, short, now);
    d.stop = stop.iter().filter_map(HoldName::format).collect();
    (d.kept, d.last_round_ns, d.observed, d.round_floor) = (kept, Some(now), observe, floor);
    Ok(StopRound { stop, floor })
}

/// The holds a round at host time `now` would stop, at `d`'s level, as [`choose`] lists them,
/// keep rule included, without starting the round: it writes nothing into `d`. `status` shows its
/// first as the next victim.
pub fn stop_preview(
    d: &Detector,
    holds: &[RunningHold],
    live: &[LiveHold],
    short: Mib,
    now: HostNs,
) -> Vec<HoldName> {
    round_list(d, holds, live, short, now).0
}

/// The list of a round at `d`'s level and the keep records it would leave: the one path of
/// [`choose`] and [`stop_preview`].
fn round_list(
    d: &Detector,
    holds: &[RunningHold],
    live: &[LiveHold],
    short: Mib,
    now: HostNs,
) -> (Vec<HoldName>, BTreeMap<String, Kept>) {
    // The oldest live hold, running or not: a starved oldest spares no running hold in its place.
    // A run outside the budget (need 0) never counts, so the oldest budgeted job stays exempt.
    let open = |h: &&LiveHold| matches!(&h.body, Some(b) if !b.child_exited && b.need.0 > 0);
    let key = |h: &&LiveHold| (h.body.as_ref().map(|b| b.arrival_ns), h.name.format());
    let oldest = live.iter().filter(open).min_by_key(key).map(|h| &h.name);
    let mut kept = d.kept.clone();
    let floor = d.level == Level::Floor;
    let stop = stop_list(holds, oldest, floor, short, &mut kept, now);
    (stop, kept)
}

/// Whether `next`, the hold a round that keeps `kept` stops in its place, alone frees `need` and at
/// least 128 MiB, and has done less CPU work: a keep never trades a stop for that of a tree that
/// frees nothing.
fn substitutes(next: &RunningHold, kept: &RunningHold, need: Mib) -> bool {
    next.footprint >= need.max(MIN_FOOTPRINT) && next.cpu_ns < kept.cpu_ns
}

/// The holds a round at `at` stops: victims, newest arrival first, never `oldest`, the oldest live
/// hold, until their footprints sum to `max(short, 1)`. A red round takes learned victims only, and
/// passes over the newest of them when it `keeps` and the next victim alone covers what the round
/// must free, holds at least 128 MiB and has done less CPU work: one substitute, never a chain. A
/// floor round keeps nothing and takes every learned victim first, then the learning ones. The
/// record of a hold it kept goes into `kept`.
fn stop_list(
    holds: &[RunningHold],
    oldest: Option<&HoldName>,
    floor: bool,
    short: Mib,
    kept: &mut BTreeMap<String, Kept>,
    at: HostNs,
) -> Vec<HoldName> {
    let name = |h: &RunningHold| h.name.format().unwrap_or_default();
    let others = holds.iter().filter(|h| Some(&h.name) != oldest);
    let mut newest: Vec<_> = others.map(|h| (h, name(h))).collect();
    newest.sort_by(|a, b| (b.0.arrival_ns, &b.1).cmp(&(a.0.arrival_ns, &a.1)));
    let need = short.max(Mib(1));
    let (mut stop, mut freed) = (Vec::new(), Mib(0));
    for learned in [true, false] {
        if !learned && !floor {
            break;
        }
        let pass = |(h, _): &&(&RunningHold, String)| h.victim && h.learned == learned;
        let cands: Vec<_> = newest.iter().filter(pass).collect();
        for (i, (h, name)) in cands.iter().enumerate() {
            if freed >= need {
                break;
            }
            if i == 0
                && !floor
                && let Some(rec) = keeps(h, kept.get(name), at)
                && cands.get(1).is_some_and(|c| substitutes(c.0, h, need))
            {
                kept.insert(name.clone(), rec);
                continue;
            }
            stop.push(h.name.clone());
            freed = freed.saturating_add(h.footprint);
        }
    }
    stop
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::*;
    use crate::engine::reserve::tests::hold;
    use crate::spec::{Label, MonoNs, Pid};
    use serde_json::json;

    const TICK: u64 = 2_000_000_000;

    /// Each level has its own name. Mutation: swap the names of red and floor.
    #[test]
    fn the_level_names() {
        use Level::*;
        let names = [Green, Unknown, Yellow, Red, Floor].map(Level::name);
        assert_eq!(names, ["green", "unknown", "yellow", "red", "floor"]);
    }

    fn named(seq: u32) -> HoldName {
        let no_label = Label::new(Vec::new()).unwrap();
        HoldName::new(WallNs(1), Pid::new(1).unwrap(), seq, &no_label).unwrap()
    }

    fn seqs(names: &[HoldName]) -> Vec<u32> {
        names.iter().map(|n| n.seq).collect()
    }

    fn kept_seqs(kept: &BTreeMap<String, Kept>) -> Vec<u32> {
        let parse = |k: &String| HoldName::parse(k.as_bytes());
        kept.keys().filter_map(parse).map(|n| n.seq).collect()
    }

    /// A learned hold of `mib` that spent `user`, `sys` and `page` ms of a tick against `normal`.
    fn timed(user: f64, sys: f64, page: f64, normal: f64, mib: u64) -> RunningHold {
        let ns = |ms: f64| Ns((ms * 1e6) as u64);
        RunningHold {
            name: named(0),
            arrival_ns: WallNs(0),
            footprint: Mib(mib),
            d_user_ns: ns(user),
            d_sys_ns: ns(sys),
            d_page_wait_ns: ns(page),
            normal_share: normal,
            learned: true,
            victim: false,
            cpu_ns: Ns(0),
            typical_cpu_s: 0.0,
            typical_s: 0,
            stall_ewma: 0.0,
        }
    }

    /// A 1 GiB hold that spent a tick with `share` of it in the system, against `normal`.
    fn job(share: f64, normal: f64) -> RunningHold {
        let mut h = timed(0.0, 0.0, 0.0, normal, 1024);
        h.d_sys_ns = Ns((share * 2e9) as u64);
        h.d_user_ns = Ns(TICK - h.d_sys_ns.0);
        h
    }

    fn sized(mut h: RunningHold, mib: u64) -> RunningHold {
        h.footprint = Mib(mib);
        h
    }

    fn small24(user: f64, sys: f64, page: f64, normal: f64) -> RunningHold {
        timed(user, sys, page, normal, 24)
    }

    fn victim(seq: u32, arrival: i64, mib: u64, learned: bool) -> RunningHold {
        let mut h = timed(0.0, 0.0, 0.0, 0.0, mib);
        (h.name, h.arrival_ns) = (named(seq), WallNs(arrival));
        (h.victim, h.learned) = (true, learned);
        h
    }

    /// A hold 80 % through its label's typical 10 CPU seconds, whose label typically runs 50 s:
    /// with no stall it has 10 s left.
    fn near(seq: u32, arrival: i64) -> RunningHold {
        let mut h = victim(seq, arrival, 512, true);
        (h.cpu_ns, h.typical_cpu_s, h.typical_s) = (Ns(8_000_000_000), 10.0, 50);
        h
    }

    /// `near`, but with `cpu` CPU seconds and a stall that puts its estimate over its typical time.
    fn young(seq: u32, arrival: i64, cpu: u64, mib: u64) -> RunningHold {
        let mut h = sized(near(seq, arrival), mib);
        (h.cpu_ns, h.stall_ewma) = (Ns(cpu * 1_000_000_000), 0.2);
        h
    }

    fn kept(deadline_ns: HostNs, left_s: f64) -> Kept {
        Kept {
            deadline_ns,
            left_s,
            done: 0.0,
            round_ns: HostNs(0),
        }
    }

    /// The oldest of `holds`, as when every live hold is running.
    fn oldest(holds: &[RunningHold]) -> Option<&HoldName> {
        holds.iter().min_by_key(|h| h.arrival_ns).map(|h| &h.name)
    }

    /// `holds` as live budgeted holds whose commands run.
    fn live(holds: &[RunningHold]) -> Vec<LiveHold> {
        let each = |h: &RunningHold| LiveHold {
            name: h.name.clone(),
            ..hold(|b| (b.arrival_ns, b.need) = (h.arrival_ns, Mib(1)))
        };
        holds.iter().map(each).collect()
    }

    fn listed(holds: &[RunningHold], floor: bool, short: u64) -> Vec<u32> {
        let (mut kept, first, at) = (BTreeMap::new(), oldest(holds), HostNs(0));
        seqs(&stop_list(holds, first, floor, Mib(short), &mut kept, at))
    }

    /// One sample every 2 s, as the watchdog takes them, on a machine with room in swap.
    struct Feed {
        d: Detector,
        prev: HostSample,
        pages: u64,
        swap: (u64, u64, u64, u64), // used, free, the VM volume's free, available
    }

    fn feed() -> Feed {
        let prev = HostSample {
            decomp: 0,
            swap_ins: 0,
            psi_some_us: None,
            swap_used: Mib(0),
            swap_free: Mib(0),
            vm_volume_free: None,
            mem_available: None,
            wall_ns: HostNs(1_000_000_000_000),
            awake_ns: MonoNs(1_000_000_000_000),
        };
        let (d, swap) = (Detector::default(), (0, 8192, 100_000, 0));
        Feed {
            d,
            prev,
            pages: 0,
            swap,
        }
    }

    impl Feed {
        /// The next sample, with the paging gate open (2500 pages/s) or closed.
        fn step(&mut self, gate: bool, holds: &[RunningHold]) -> Level {
            self.pages += if gate { 5000 } else { 0 };
            let mut cur = self.after(2e9, 2e9);
            cur.decomp = self.pages;
            (cur.swap_used, cur.swap_free) = (Mib(self.swap.0), Mib(self.swap.1));
            cur.vm_volume_free = Some(Mib(self.swap.2));
            cur.mem_available = Some(Mib(self.swap.3));
            self.jump(cur, holds)
        }

        /// The last sample with its clocks moved by `wall` and `awake` ns.
        fn after(&self, wall: f64, awake: f64) -> HostSample {
            let mut s = self.prev;
            s.wall_ns.0 = s.wall_ns.0.wrapping_add_signed(wall as i64);
            s.awake_ns.0 = s.awake_ns.0.wrapping_add_signed(awake as i64);
            s
        }

        fn jump(&mut self, cur: HostSample, holds: &[RunningHold]) -> Level {
            let l = self.d.advance(Some(&self.prev), Some(&cur), holds);
            self.prev = cur;
            l
        }

        fn hot(&mut self, n: usize) -> Level {
            let hot = [job(0.6, 0.04)];
            (0..n).map(|_| self.step(true, &hot)).last().unwrap()
        }

        fn calm(&mut self) -> Level {
            self.step(false, &[job(0.04, 0.04)])
        }

        fn levels(&mut self, n: usize, holds: &[RunningHold]) -> Vec<Level> {
            (0..n).map(|_| self.step(true, holds)).collect()
        }
    }

    fn e(holds: &[RunningHold]) -> f64 {
        excess(holds, TICK)
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }

    /// Learned holds weigh by their time; small trees, idle and learning holds carry no excess,
    /// but a small tree's time still weighs. Mutations: return the mean over every counted hold
    /// alone, and the 24 MiB pair is 67.7; `>` for `>=` reddens the 128 MiB row.
    #[test]
    fn excess_weighs_learned_trees_from_128_mib() {
        let ramp = timed(800.0, 600.0, 600.0, 0.04, 5120);
        let calm = timed(6000.0, 0.0, 0.0, 0.04, 512);
        let mut cold = timed(6000.0, 6000.0, 0.0, 0.0, 512);
        cold.learned = false;
        assert!(close(e(std::slice::from_ref(&ramp)), 56.0));
        assert!(close(e(&[ramp.clone(), calm]), 14.0));
        assert!(close(e(&[ramp, cold]), 56.0));
        let pair = [
            small24(16.5, 1595.1, 0.0, 0.41),
            small24(13.3, 1443.6, 0.0, 0.207),
        ];
        assert_eq!(e(&pair), 0.0);
        for (mib, want) in [(0, 0.0), (100, 0.0), (127, 0.0), (128, 79.0)] {
            assert!(close(e(&[sized(job(0.99, 0.2), mib)]), want), "{mib} MiB");
        }
        let big = sized(job(0.6, 0.04), 2048);
        let both = e(&[big, timed(10_700.0, 0.0, 0.0, 0.1, 99)]);
        assert!(close(both, 100.0 * 2e9 * 0.56 / 12.7e9));
        let big = timed(500.0, 500.0, 0.0, 0.2, 2048);
        assert!(close(e(&[big, small24(16.0, 1584.0, 0.0, 0.2)]), 30.0));
    }

    /// Mutation: drop the busy floor, and the idle pair is yellow at once.
    #[test]
    fn calm_machines_stay_green() {
        let idle = timed(5.0, 20.0, 0.0, 0.04, 1024);
        let mut cold = job(0.82, 0.0);
        cold.learned = false;
        for holds in [vec![job(0.27, 0.25)], vec![idle.clone(), idle], vec![cold]] {
            let mut f = feed();
            assert!(f.levels(30, &holds).iter().all(|&l| l == Level::Green));
            assert!(f.d.excess < Thresholds::YELLOW_POINTS);
        }
    }

    /// Mutation: zero E whenever a counted hold is under the footprint floor turns the pairs green.
    #[test]
    fn yellow_needs_the_gate_in_two_of_three() {
        let mut f = feed();
        for _ in 0..10 {
            assert_eq!(f.step(false, &[job(0.5, 0.25)]), Level::Green);
        }
        assert_eq!(f.levels(2, &[job(0.5, 0.25)])[1], Level::Yellow);
        let big = sized(job(0.45, 0.2), 2048);
        for small in [
            small24(20.0, 1980.0, 0.0, 0.2),
            small24(100.0, 9900.0, 0.0, 0.2),
        ] {
            let levels = feed().levels(3, &[big.clone(), small]);
            assert_eq!(levels[2], Level::Yellow);
        }
    }

    /// Mutations: a red_samples of 5 turns the ninth sample red; an uncapped bucket stays red
    /// after the danger; a timer reset by every clean sample never reddens the flicker.
    #[test]
    fn red_is_a_saturated_leaky_bucket() {
        assert_eq!(feed().hot(9), Level::Yellow);
        assert_eq!(feed().hot(10), Level::Red);
        let mut f = feed();
        assert_eq!(f.hot(15), Level::Red);
        assert!((0..20).all(|_| f.calm() < Level::Red));
        let mut f = feed();
        assert!((0..25).any(|_| [f.hot(1), f.calm()].contains(&Level::Red)));
        let mut f = feed();
        f.step(true, &[job(0.68, 0.25)]);
        assert_eq!(f.d.bucket, 1.0);
        let calm = [job(0.25, 0.25)];
        assert!((0..30).all(|_| f.step(false, &calm) != Level::Red));
        assert_eq!(f.d.bucket, 0.0);
    }

    /// The first calm sample after two hot ones still sees two among the last three; a warm one
    /// with the gate shut restarts the count. Mutation: clearing after 5 turns the yellow rows green.
    #[test]
    fn yellow_clears_after_fifteen_below() {
        let (y, g) = (Level::Yellow, Level::Green);
        for (warm, calm, want) in [(false, 15, y), (false, 16, g), (true, 18, y), (true, 19, g)] {
            let mut f = feed();
            f.hot(2);
            let mut l = Level::Unknown;
            for i in 0..calm {
                let k = usize::from(warm && i == 3); // E 25 with the gate shut, else E 0
                l = f.step(false, &[job([0.04, 0.5][k], [0.04, 0.25][k])]);
            }
            assert_eq!(l, want, "warm {warm}, {calm} calm samples");
        }
    }

    /// A gap is unknown. A real reading more than 20 s after the last real one, or before it,
    /// empties the bucket and clears the latch; within 20 s, across a short sleep or a reboot too,
    /// both hold. Mutations: never emptying turns the stale rows red or yellow; dropping the
    /// clock-back term turns that row; emptying at 20 s turns the 20 s row green.
    #[test]
    fn gaps_are_unknown_and_keep_only_fresh_evidence() {
        let (g, r, y) = (Level::Green, Level::Red, Level::Yellow);
        let rows = [
            (600e9, 2e9, false, g, g),
            (3600e9, 3600e9, false, g, g),
            (21e9, 21e9, false, g, g),
            (-1e12, -1e12, false, g, g),
            (10e9, 10e9, false, r, y),
            (20e9, 20e9, false, r, y),
            (17e9, 2e9, false, r, y),
            (2e9, 2e9, true, r, y),
        ];
        for (wall, awake, back, after_red, after_yellow) in rows {
            let mut f = feed();
            f.hot(10);
            f.calm();
            f.pages = if back { 0 } else { f.pages + 1_000_000 };
            let mut cur = f.after(wall, awake);
            cur.decomp = f.pages;
            assert!(gap(&f.prev, &cur));
            assert_eq!(f.jump(cur, &[job(0.6, 0.04)]), Level::Unknown);
            assert_eq!(f.hot(1), after_red, "after {wall} ns, back {back}");
            if back {
                continue; // a reboot 2 s later is a gap through its counters alone
            }
            let mut f = feed();
            f.hot(3);
            assert!(f.d.level == y && f.d.bucket < Thresholds::RED_SAMPLES);
            let cur = f.after(wall, awake);
            assert_eq!(f.jump(cur, &[]), Level::Unknown);
            assert_eq!(f.calm(), after_yellow, "latch after {wall} ns");
        }
    }

    /// Mutations: letting a sample with no reading clear the window delays red; never emptying the
    /// bucket turns the hidden sleep red.
    #[test]
    fn no_reading_keeps_the_bucket_and_the_window() {
        for (wall, awake, want) in [(4e9, 4e9, Level::Red), (600e9, 4e9, Level::Green)] {
            let mut f = feed();
            f.hot(10);
            let prev = f.prev;
            assert_eq!(f.d.advance(Some(&prev), None, &[]), Level::Unknown);
            assert_eq!(f.d.bucket, Thresholds::RED_SAMPLES);
            assert_eq!(f.d.calm_since_ns, None);
            let cur = f.after(wall, awake);
            assert_eq!(f.d.advance(None, Some(&cur), &[]), Level::Unknown);
            f.prev = cur;
            assert_eq!(f.hot(1), want);
        }
    }

    /// Mutations: swap room from SwapFree alone makes the MemAvailable case floor; returning
    /// unknown before the floor rule makes the gap case unknown.
    #[test]
    fn floor_is_an_edge() {
        let mut f = feed();
        f.swap = (4096, 1024, 0, 0);
        assert!((0..15).all(|_| f.step(false, &[]) != Level::Floor));
        let grow = |f: &mut Feed| {
            f.swap.0 += 30;
            f.step(false, &[])
        };
        assert_eq!((0..10).map(|_| grow(&mut f)).last(), Some(Level::Floor));
        let mut f = feed();
        f.swap = (1024, 1024, 0, 8192);
        assert!((0..10).all(|_| grow(&mut f) != Level::Floor));
        for (free, want) in [(1024, Level::Floor), (8192, Level::Unknown)] {
            let mut f = feed();
            f.swap = (4096, free, 0, 0);
            (0..3).for_each(|_| _ = f.step(false, &[]));
            let mut cur = f.after(10e9, 10e9);
            cur.swap_used = Mib(4396);
            assert_eq!(f.jump(cur, &[]), want);
            assert_eq!(f.d.known == Level::Floor, want == Level::Floor);
        }
    }

    /// Mutation: comparing with the level just before, which is unknown, records nothing.
    #[test]
    fn a_clear_through_a_gap_is_recorded() {
        let mut f = feed();
        f.hot(3);
        (0..CLEAR_SAMPLES).for_each(|_| _ = f.calm());
        let cur = f.after(10e9, 10e9);
        assert_eq!(f.jump(cur, &[]), Level::Unknown);
        assert_eq!(f.calm(), Level::Green);
        assert_eq!(f.d.yellow_cleared_ns, Some(f.prev.wall_ns));
        assert_eq!(f.d.calm_since_ns, Some(f.prev.wall_ns));
    }

    /// The recorded ticks of two learned 24 MiB trees that went red in v0.9.1 leave it green, and
    /// a learned 5 GiB hog beside a learning observer goes red at the tenth sample and is listed.
    /// Mutation: drop the footprint floor, and the small trees go red.
    #[test]
    fn small_trees_never_red_and_a_large_hog_does() {
        let ticks = [
            (true, 10.3, 1245.5, 125.8, 1129.7, 5.5),
            (true, 12.1, 1364.9, 10.3, 1244.7, 0.0),
            (true, 12.7, 1480.4, 11.7, 1307.5, 0.0),
            (true, 11.6, 1404.2, 12.2, 1425.7, 0.0),
            (true, 10.4, 1422.2, 12.3, 1436.0, 0.0),
            (false, 10.4, 1526.3, 10.6, 1459.7, 0.0),
            (false, 10.7, 1525.9, 10.5, 1515.8, 0.0),
            (true, 14.5, 1449.4, 10.9, 1534.8, 0.0),
            (true, 13.6, 1440.0, 14.5, 1457.0, 0.0),
            (true, 11.3, 1403.5, 13.7, 1406.6, 0.0),
            (true, 12.3, 1370.9, 11.4, 1385.2, 0.0),
            (true, 13.2, 1448.4, 12.8, 1389.1, 0.0),
            (true, 16.5, 1595.1, 13.3, 1443.6, 0.0),
        ];
        let mut f = feed();
        for (gate, mu, ms, pu, ps, pw) in ticks {
            let holds = [small24(mu, ms, 0.0, 0.41), small24(pu, ps, pw, 0.207)];
            assert_eq!(f.step(gate, &holds), Level::Green);
            assert_eq!(f.d.bucket, 0.0);
        }
        let mut observer = victim(1, 1, 1, false);
        observer.d_user_ns = Ns(10_000_000);
        let mut hog = sized(job(0.72, 0.003), 5120);
        (hog.name, hog.arrival_ns, hog.victim) = (named(2), WallNs(2), true);
        let holds = [observer, hog];
        let levels = feed().levels(10, &holds);
        assert_eq!(levels.iter().position(|&l| l == Level::Red), Some(9));
        assert_eq!(listed(&holds, false, 0), [2]);
    }

    /// Victims newest first until their footprints cover the shortage, at least one, never the
    /// oldest live hold, never a learning one in a red round. Mutation: list the oldest hold, and
    /// the round of the oldest alone lists it. Mutation: take the oldest from the running holds
    /// again, and the round whose oldest live hold is not running spares 1.
    #[test]
    fn stop_list_newest_first_never_the_oldest() {
        let four = [(1, 8192), (5, 307), (6, 410), (7, 512)];
        let mut holds = four.map(|(s, mib)| victim(s, i64::from(s), mib, true));
        assert_eq!(listed(&holds, false, 1024), [7, 6, 5]);
        let (starved, mut kept, at) = (named(0), BTreeMap::new(), HostNs(0));
        let all = stop_list(&holds, Some(&starved), false, Mib(1 << 20), &mut kept, at);
        assert_eq!(seqs(&all), [7, 6, 5, 1]);
        assert_eq!(listed(&holds, false, 1 << 20), [7, 6, 5]);
        assert_eq!(listed(&holds, false, 0), [7]);
        assert!(listed(&holds[..1], false, 1024).is_empty());
        holds[3].learned = false;
        assert_eq!(listed(&holds, false, 1 << 20), [6, 5]);
        holds[1..].iter_mut().for_each(|h| h.victim = false);
        assert!(listed(&holds, false, 1024).is_empty());
    }

    /// A floor round lists the learned victims, then the learning ones, newest first.
    /// Mutation: ignoring the floor flag lists the learned one alone to the end.
    #[test]
    fn a_floor_round_takes_learning_holds() {
        let holds = [
            (1, 2048, true),
            (2, 8192, false),
            (4, 300, true),
            (3, 100, false),
        ];
        let holds = holds.map(|(s, mib, l)| victim(s, i64::from(s), mib, l));
        assert_eq!(listed(&holds, false, 1 << 20), [4]);
        assert_eq!(listed(&holds, true, 200), [4]);
        assert_eq!(listed(&holds, true, 350), [4, 3]);
        assert_eq!(listed(&holds, true, 1 << 20), [4, 3, 2]);
    }

    /// Rows: typical CPU s, CPU s, stall, typical s, an earlier record (deadline after now in s,
    /// left_s) and the record wanted (left_s, deadline after now in s). Mutations, each reddening
    /// its row: dropping the typical CPU test, letting progress reach 1, keeping at the typical run
    /// time, dropping the stall clip, the deadline or the shrink test.
    #[test]
    fn keeps_a_nearly_finished_hold() {
        let now = HostNs(100_000_000_000);
        let same = keeps(&near(3, 3), None, now).unwrap().left_s;
        let rows = [
            (10.0, 8, 0.0, 50, None, Some((10.0, 10.0))),
            (0.0, 8, 0.0, 50, None, None),
            (10.0, 10, 0.0, 50, None, None),
            (10.0, 1, 0.2, 50, None, None),
            (10.0, 5, 0.5, 50, None, None),
            (10.0, 8, 0.5, 50, None, Some((20.0, 20.0))),
            (10.0, 9, 0.95, 100, None, Some((50.0, 50.0))),
            (10.0, 8, 0.0, 50, Some((1.0, 12.0)), Some((10.0, 1.0))),
            (10.0, 8, 0.0, 50, Some((0.0, 12.0)), None),
            (10.0, 8, 0.0, 50, Some((1.0, same)), None),
            (10.0, 8, 0.0, 50, Some((1.0, 8.0)), None),
        ];
        let at = |s: f64| HostNs(now.0 + ns_of_secs(s));
        for (i, (cpu_s, cpu, stall, typical, rec, want)) in rows.into_iter().enumerate() {
            let mut h = near(3, 3);
            (h.typical_cpu_s, h.cpu_ns) = (cpu_s, Ns(cpu * 1_000_000_000));
            (h.stall_ewma, h.typical_s) = (stall, typical);
            let rec = rec.map(|(d, left_s)| kept(at(d), left_s));
            let got = keeps(&h, rec.as_ref(), now);
            let us = |s: f64| (s * 1e6).round() as u64; // the estimate is a float
            let want = want.map(|(left, d)| (us(left), us(d) * 1000 + now.0, now));
            let got = got.map(|k| {
                (
                    us(k.left_s),
                    k.deadline_ns.0.div_ceil(1000) * 1000,
                    k.round_ns,
                )
            });
            assert_eq!(got, want, "row {i}");
        }
    }

    /// Mutation: add the estimate to the round's time with a wrapping add.
    #[test]
    fn a_deadline_from_a_huge_estimate_saturates() {
        assert_eq!(ns_of_secs(1e300), u64::MAX);
        assert_eq!((ns_of_secs(-1.0), ns_of_secs(f64::NAN)), (0, 0));
        let mut h = near(3, 3);
        h.typical_s = u64::MAX;
        let k = keeps(&h, None, HostNs(100)).unwrap();
        assert_eq!(k.deadline_ns, HostNs(u64::MAX));
    }

    /// Rows over the oldest, a younger 2 (CPU s, MiB) and a nearly finished newest 3: the
    /// shortage, the floor flag, the list and the kept. Mutations: dropping the CPU comparison
    /// keeps 3 when 2 did more; dropping the coverage test keeps it when 2 does not cover or it
    /// takes a chain; keeping behind the newest lists only 4 in the last case; applying the rule at
    /// the floor lists nothing there.
    #[test]
    fn a_red_round_passes_over_a_nearly_finished_newest_victim() {
        type Row = (u64, u64, u64, bool, &'static [u32], &'static [u32]);
        let rows: [Row; 6] = [
            (1, 512, 100, false, &[2], &[3]),
            (9, 512, 100, false, &[3], &[]),
            (8, 512, 100, false, &[3], &[]),
            (1, 512, 512, false, &[2], &[3]),
            (1, 512, 800, false, &[3, 2], &[]),
            (1, 512, 100, true, &[3], &[]),
        ];
        let other = kept(HostNs(0), 1.0);
        let round = |holds: &[RunningHold], short, floor| {
            let mut kept = BTreeMap::from([("other".to_owned(), other)]);
            let first = oldest(holds);
            let stop = stop_list(holds, first, floor, Mib(short), &mut kept, HostNs(77));
            assert_eq!(kept.remove("other"), Some(other));
            (seqs(&stop), kept_seqs(&kept))
        };
        for (cpu, mib, short, floor, stop, kept) in rows {
            let holds = [near(1, 1), young(2, 2, cpu, mib), near(3, 3)];
            assert_eq!(round(&holds, short, floor), (stop.to_vec(), kept.to_vec()));
        }
        let chain = [
            near(1, 1),
            young(2, 2, 1, 300),
            young(4, 2, 1, 300),
            near(3, 3),
        ];
        assert_eq!(round(&chain, 500, false), (vec![3], vec![]));
        let alone = round(&[near(1, 1), near(3, 3)], 100, false);
        assert_eq!(alone, (vec![3], vec![]));
        let newest = [
            near(1, 1),
            young(2, 2, 1, 1024),
            near(3, 3),
            young(4, 4, 1, 512),
        ];
        assert_eq!(round(&newest, 1000, false), (vec![4, 3], vec![]));
        for (next, stop, kept) in [(24, vec![3], vec![]), (2048, vec![2], vec![3])] {
            let holds = [near(1, 1), young(2, 2, 1, next), sized(near(3, 3), 4096)];
            assert_eq!(round(&holds, 0, false), (stop, kept));
        }
    }

    /// The preview lists what a round would, the keep included, and leaves the detector as it
    /// was. Mutation: the preview calls `stop_list` at the floor (no keep), and lists 3, not 2.
    #[test]
    fn the_preview_lists_what_a_round_would_and_records_nothing() {
        let holds = [near(1, 1), young(2, 2, 1, 512), near(3, 3)];
        let mut d = Detector::default();
        d.level = Level::Red;
        let before = d.clone();
        let live = live(&holds);
        let preview = stop_preview(&d, &holds, &live, Mib(100), HostNs(77));
        assert_eq!((seqs(&preview), &d), (vec![2], &before));
        let round = choose(&mut d, &holds, &live, Mib(100), HostNs(77), 0, false).unwrap();
        assert_eq!((round.stop, kept_seqs(&d.kept)), (preview, vec![3]));
    }

    /// An older run outside the budget (need 0, its command alive) never counts as the oldest: the
    /// round spares the oldest budgeted job. Mutation: include unbudgeted holds in the oldest.
    #[test]
    fn a_run_outside_the_budget_is_never_the_oldest() {
        let holds = [victim(1, 1, 512, true), victim(2, 2, 512, true)];
        let mut live = live(&holds);
        let outside = hold(|b| b.arrival_ns = WallNs(0));
        live.push(LiveHold {
            name: named(0),
            ..outside
        });
        let mut d = Detector::default();
        d.level = Level::Floor;
        let preview = stop_preview(&d, &holds, &live, Mib(1 << 20), HostNs(0));
        assert_eq!(seqs(&preview), [2]);
    }

    /// Mutation: pruning by the running holds instead drops a hold that missed a tick.
    #[test]
    fn prune_keeps_the_records_of_live_holds() {
        let mut d = Detector::default();
        d.kept = [1, 2]
            .map(|s| (named(s).format().unwrap(), kept(HostNs(1), 1.0)))
            .into();
        d.prune(&[named(1), named(3)]);
        assert_eq!(kept_seqs(&d.kept), [1]);
        d.prune(&[]);
        assert!(d.kept.is_empty());
    }

    #[test]
    fn smooth_has_a_ten_second_time_constant() {
        assert_eq!(smooth(0.7, 0.3, true, 2.0), 0.3);
        assert!(close(smooth(0.0, 1.0, false, 2.0), 1.0 - (-0.2f64).exp()));
        assert_eq!(share(Ns(0), Ns(0), Ns(0)), None);
        assert_eq!(share(Ns(1), Ns(2), Ns(1)), Some(0.75));
    }

    /// Mutations: dropping the post-kill wait, the listed-alive test or the observe exception
    /// reddens its line.
    #[test]
    fn a_round_is_due_after_post_kill_with_its_listed_holds_gone() {
        let holds = [victim(1, 1, 8192, true), victim(2, 2, 512, true)];
        let at = |s: u64| HostNs(100_000_000_000 + s * 1_000_000_000);
        let mut d = Detector::default();
        d.level = Level::Red;
        let round = |d: &mut Detector, holds, s, observe| {
            let round = choose(d, holds, &live(holds), Mib(100), at(s), 15, observe);
            round.map(|r| (seqs(&r.stop), r.floor))
        };
        assert_eq!(round(&mut d, &holds, 0, false), Ok((vec![2], false)));
        assert_eq!(d.last_round_ns, Some(at(0)));
        assert!(!d.observed && !d.round_floor);
        assert_eq!(d.stop, [named(2).format().unwrap()]);
        assert_eq!(round(&mut d, &holds, 14, false), Err(NoRound::PostKill));
        assert_eq!(round(&mut d, &holds, 15, false), Err(NoRound::ListedAlive));
        let mut container = holds.clone();
        container[1].victim = false;
        assert_eq!(round(&mut d, &container, 15, false), Ok((vec![], false)));
        let mut d = Detector::default();
        d.level = Level::Floor;
        assert_eq!(round(&mut d, &holds, 0, true), Ok((vec![2], true)));
        assert!(d.observed && d.round_floor);
        assert_eq!(round(&mut d, &holds, 1, true), Err(NoRound::PostKill));
        assert!(round(&mut d, &holds, 1, false).is_ok());
        d.level = Level::Yellow;
        assert_eq!(round(&mut d, &holds, 60, false), Err(NoRound::Calm));
    }

    /// A list spelled `null`, as the reference client writes an empty one, reads as empty.
    /// Mutations: dropping the bucket's range check reads the 11 back; refusing `null` fails the
    /// last row.
    #[test]
    fn the_detector_keeps_unknown_keys_and_refuses_out_of_range() {
        let body = json!({"level": 3, "bucket": 10, "calm_since_ns": 0, "last_round_ns": 5,
            "stop": ["x"], "window": [{"at_ns": 4, "swap_used_mib": 7, "hot": true}],
            "kept": {"h": {"deadline_ns": 9, "left_s": 1.5, "done": 0.5, "round_ns": 5}},
            "future": {"a": 1}});
        let d: Detector = serde_json::from_value(body.clone()).unwrap();
        assert_eq!((d.level, d.bucket), (Level::Red, 10.0));
        assert_eq!((d.calm_since_ns, d.last_round_ns), (None, Some(HostNs(5))));
        assert_eq!(
            (d.window[0].at_ns, d.window[0].swap_used),
            (HostNs(4), Mib(7))
        );
        let back = serde_json::to_value(&d).unwrap();
        for key in ["level", "last_round_ns", "stop", "window", "kept", "future"] {
            assert_eq!(back[key], body[key], "{key}");
        }
        assert_eq!(back["calm_since_ns"], 0);
        for bad in r#"{"level":5} {"bucket":11} {"bucket":-1} {"below":-1}"#.split(' ') {
            assert!(serde_json::from_str::<Detector>(bad).is_err(), "{bad}");
        }
        let empty = serde_json::from_str::<Detector>("{}").unwrap();
        assert_eq!(empty, Detector::default());
        let null = r#"{"window":null,"stop":null}"#;
        assert_eq!(serde_json::from_str::<Detector>(null).unwrap(), empty);
        assert!(!serde_json::to_string(&empty).unwrap().contains("kept"));
    }
}
