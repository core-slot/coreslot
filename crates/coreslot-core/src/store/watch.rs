//! `watch.json` (PROTOCOL.md section 7.11): the watchdog's shared state, the last machine sample
//! and the detector that advanced on it. It is not a strict body: a missing, unreadable, oversized
//! or malformed file is the empty state, and a key it does not know is kept.

use std::ffi::OsStr;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::errors::StateError;
use crate::memsample::HostSample;
use crate::spec::{HoldName, HostNs, MAX_NEED_MIB, Mib, MonoNs, Ns, WallNs};
use crate::store::Store;
use crate::store::layout::Entry;
use crate::store::policy::unusable;
use crate::store::section::Section;
use crate::watch::{Detector, RunningHold, Thresholds};

/// The bound on `watch.json`, which grows with the live holds.
const MAX_WATCH_BYTES: usize = 1 << 20;

/// The shared watch state.
#[derive(Clone, Debug, PartialEq)]
pub struct WatchState {
    /// The wall clock of the client that took the sample, when it did; 0 with no sample.
    pub sampled_ns: WallNs,
    /// The host readings; `None` with no reading.
    pub sample: Option<HostSample>,
    /// The running holds as their runs last wrote them.
    pub holds: Vec<RunningHold>,
    /// Every live hold at the sample, running or not; none when it was not read.
    pub live: Vec<HoldName>,
    /// The admission room, negative when the holds reserve more than there is.
    pub room: i64,
    /// How far the headroom is under the reserve.
    pub short: Mib,
    pub detector: Detector,
    /// The top-level keys this client does not know, written back as they were read.
    pub other: Map<String, Value>,
}

impl Default for WatchState {
    fn default() -> WatchState {
        WatchState {
            sampled_ns: WallNs(0),
            sample: None,
            holds: Vec::new(),
            live: Vec::new(),
            room: 0,
            short: Mib(0),
            detector: Detector::default(),
            other: Map::new(),
        }
    }
}

/// `watch.json` as JSON spells it, under Go's keys, before its ranges are checked. A key it
/// lacks is the zero value; a key it does not know in `sample` is dropped.
#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct Body {
    sampled_ns: i64,
    sample: SampleBody,
    detector: Detector,
    #[serde(flatten)]
    other: Map<String, Value>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct SampleBody {
    #[serde(skip_serializing_if = "Option::is_none")]
    host: Option<HostBody>,
    jobs: Vec<JobBody>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    live: Vec<String>,
    room_mib: i64,
    short_mib: u64,
}

/// A reading Go writes as 0 where it is not read is left out instead.
#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct HostBody {
    decomp: u64,
    swap_ins: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    psi_some_us: Option<u64>,
    swap_used_mib: u64,
    swap_free_mib: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    vm_volume_free_mib: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mem_available_mib: Option<u64>,
    wall_ns: u64,
    awake_ns: u64,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct JobBody {
    hold: String,
    arrival_ns: i64,
    footprint_mib: u64,
    d_user_ns: u64,
    d_sys_ns: u64,
    d_page_wait_ns: u64,
    normal_share: f64,
    learned: bool,
    victim: bool,
    cpu_ns: u64,
    typical_cpu_s: f64,
    typical_s: u64,
    stall_ewma: f64,
}

/// An amount up to the largest need.
fn mib(n: u64) -> Option<Mib> {
    (n <= MAX_NEED_MIB).then_some(Mib(n))
}

fn share(f: f64) -> Option<f64> {
    (0.0..=1.0).contains(&f).then_some(f)
}

/// The state a body holds; `None` when a value is out of its range.
fn decode(b: Body) -> Option<WatchState> {
    let s = b.sample;
    let sample = s.host.filter(|h| h.wall_ns != 0).map(|h| HostSample {
        decomp: h.decomp,
        swap_ins: h.swap_ins,
        psi_some_us: h.psi_some_us,
        swap_used: Mib(h.swap_used_mib),
        swap_free: Mib(h.swap_free_mib),
        vm_volume_free: h.vm_volume_free_mib.map(Mib),
        mem_available: h.mem_available_mib.map(Mib),
        wall_ns: HostNs(h.wall_ns),
        awake_ns: MonoNs(h.awake_ns),
    });
    let hold = |j: JobBody| {
        Some(RunningHold {
            name: HoldName::parse(j.hold.as_bytes())?,
            arrival_ns: (j.arrival_ns >= 0).then_some(WallNs(j.arrival_ns))?,
            footprint: mib(j.footprint_mib)?,
            d_user_ns: Ns(j.d_user_ns),
            d_sys_ns: Ns(j.d_sys_ns),
            d_page_wait_ns: Ns(j.d_page_wait_ns),
            normal_share: share(j.normal_share)?,
            learned: j.learned,
            victim: j.victim,
            cpu_ns: Ns(j.cpu_ns),
            typical_cpu_s: (j.typical_cpu_s >= 0.0).then_some(j.typical_cpu_s)?,
            typical_s: j.typical_s,
            stall_ewma: share(j.stall_ewma)?,
        })
    };
    Some(WatchState {
        sampled_ns: (b.sampled_ns >= 0).then_some(WallNs(b.sampled_ns))?,
        sample,
        holds: s.jobs.into_iter().map(hold).collect::<Option<_>>()?,
        live: s
            .live
            .iter()
            .filter_map(|n| HoldName::parse(n.as_bytes()))
            .collect(),
        room: s.room_mib,
        short: mib(s.short_mib)?,
        detector: b.detector,
        other: b.other,
    })
}

/// The body of `w`; a hold name that does not format is written as an empty one, which no
/// reader reads back.
fn encode(w: &WatchState) -> Body {
    let host = w.sample.map(|h| HostBody {
        decomp: h.decomp,
        swap_ins: h.swap_ins,
        psi_some_us: h.psi_some_us,
        swap_used_mib: h.swap_used.0,
        swap_free_mib: h.swap_free.0,
        vm_volume_free_mib: h.vm_volume_free.map(|m| m.0),
        mem_available_mib: h.mem_available.map(|m| m.0),
        wall_ns: h.wall_ns.0,
        awake_ns: h.awake_ns.0,
    });
    let job = |h: &RunningHold| JobBody {
        hold: h.name.format().unwrap_or_default(),
        arrival_ns: h.arrival_ns.0,
        footprint_mib: h.footprint.0,
        d_user_ns: h.d_user_ns.0,
        d_sys_ns: h.d_sys_ns.0,
        d_page_wait_ns: h.d_page_wait_ns.0,
        normal_share: h.normal_share,
        learned: h.learned,
        victim: h.victim,
        cpu_ns: h.cpu_ns.0,
        typical_cpu_s: h.typical_cpu_s,
        typical_s: h.typical_s,
        stall_ewma: h.stall_ewma,
    };
    Body {
        sampled_ns: w.sampled_ns.0,
        sample: SampleBody {
            host,
            jobs: w.holds.iter().map(job).collect(),
            live: w.live.iter().filter_map(HoldName::format).collect(),
            room_mib: w.room,
            short_mib: w.short.0,
        },
        detector: w.detector.clone(),
        other: w.other.clone(),
    }
}

/// Whether `read` would read `w` back as it is: every value in the range `decode` and the
/// detector's reader check, and every float finite, which JSON cannot spell otherwise.
fn fits(w: &WatchState) -> bool {
    let finite = |f: &[f64]| f.iter().all(|f| f.is_finite());
    let hold = |h: &RunningHold| {
        h.name.format().is_some()
            && h.arrival_ns.0 >= 0
            && mib(h.footprint.0).is_some()
            && share(h.normal_share).is_some()
            && share(h.stall_ewma).is_some()
            && finite(&[h.typical_cpu_s])
            && h.typical_cpu_s >= 0.0
    };
    let (d, r) = (&w.detector, &w.detector.rates);
    w.sampled_ns.0 >= 0
        && w.sample.is_none_or(|h| h.wall_ns.0 != 0)
        && w.holds.iter().all(hold)
        && mib(w.short.0).is_some()
        && (0.0..=Thresholds::RED_SAMPLES).contains(&d.bucket)
        && finite(&[d.excess, r.decomp_s, r.swapins_s, r.psi_some_us_s])
        && d.kept.values().all(|k| finite(&[k.left_s, k.done]))
}

/// The state `body` holds; the empty state for one above 1 MiB, or that does not decode.
fn read(body: &[u8]) -> WatchState {
    let decoded = (body.len() <= MAX_WATCH_BYTES).then(|| serde_json::from_slice(body).ok());
    decoded.flatten().and_then(decode).unwrap_or_default()
}

impl Store {
    /// The shared watch state; the empty state when the file is missing, cannot be read, is
    /// above 1 MiB or does not decode with every value in its range. Read with no section: the
    /// file is replaced whole, never rewritten in place.
    pub fn read_watch(&self) -> WatchState {
        match self.read_small(Entry::WatchJson, MAX_WATCH_BYTES) {
            Ok(Some(body)) => read(&body),
            _ => WatchState::default(),
        }
    }
}

impl Section<'_> {
    /// Replaces the shared watch state with a plain rename, without a `gen` bump. A state with a
    /// value out of its range or a float that is not finite, or that passes 1 MiB, is not written.
    pub fn write_watch(&self, w: &WatchState) -> Result<(), StateError> {
        let path = self.store.path.join(Entry::WatchJson.row().name);
        let body = serde_json::to_vec(&encode(w)).map_err(|e| unusable(&path, e))?;
        if !fits(w) || body.len() > MAX_WATCH_BYTES {
            return Err(unusable(
                &path,
                "a value is out of range, or the state passes 1 MiB",
            ));
        }
        self.store.replace(Entry::WatchJson, OsStr::new(""), &body)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::store::policy::tests::{Scratch, ok, open};
    use crate::store::section::tests::{WAIT, entered};
    use crate::store::trim::tests::padded;
    use crate::watch::Level;

    const HOLD: &str = "00000000000000000005-0000004711-000001-b";
    const SAMPLE: &str = r#"{"host":{"decomp":6,"swap_ins":9,"swap_used_mib":300,"swap_free_mib":100,
        "vm_volume_free_mib":0,"wall_ns":4000000000,"awake_ns":3000000000},"jobs":[{"hold":"HOLD",
        "arrival_ns":3,"footprint_mib":512,"d_user_ns":400000000,"d_sys_ns":1600000000,
        "d_page_wait_ns":7,"normal_share":0.05,"learned":true,"victim":true,"cpu_ns":8000000000,
        "typical_cpu_s":10.5,"typical_s":50,"stall_ewma":0.25}],"room_mib":-512,"short_mib":100}"#;

    fn sample() -> Value {
        serde_json::from_str(&SAMPLE.replace("HOLD", HOLD)).unwrap()
    }

    fn state() -> WatchState {
        let detector = format!(r#"{{"level":3,"stop":["{HOLD}"],"later":{{"x":[1]}}}}"#);
        let body = format!(
            r#"{{"sampled_ns":7,"sample":{},"detector":{detector},"v":2}}"#,
            sample()
        );
        let w = read(body.as_bytes());
        assert!(w.sample.is_some() && w.holds.len() == 1 && w.detector.level == Level::Red);
        w
    }

    /// The state round-trips through a plain rename, a second write replacing the first, with
    /// the sample under Go's keys and the unknown keys kept; one with a value out of range or not
    /// finite, or past 1 MiB, is not written. Whatever is wrong with the file reads as the empty
    /// state, never an error. Mutations: publish without replacement (the second write is lost);
    /// drop the top-level unknown keys; drop the writer's share check, its finiteness check of the
    /// detector or its size check; read a negative `sampled_ns`.
    #[test]
    fn the_state_round_trips_and_an_unreadable_one_is_empty() {
        let s = Scratch::new();
        let store = open(&s);
        assert_eq!(store.read_watch(), WatchState::default());
        let sec = entered(store.enter(WAIT));
        ok(sec.write_watch(&WatchState::default()));
        let w = state();
        ok(sec.write_watch(&w));
        assert_eq!(store.read_watch(), w);
        let body = std::fs::read(s.state().join("watch.json")).unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["sample"], sample());
        assert_eq!(
            (&body["v"], &body["detector"]["later"]["x"][0]),
            (&2.into(), &1.into())
        );
        let none = WatchState {
            sample: None,
            ..state()
        };
        ok(sec.write_watch(&none));
        assert_eq!(store.read_watch(), none);
        let (mut nan, mut inf, mut big) = (state(), state(), state());
        (nan.holds[0].normal_share, inf.detector.excess) = (f64::NAN, f64::INFINITY);
        big.other
            .insert("pad".into(), "x".repeat(MAX_WATCH_BYTES).into());
        for bad in [nan, inf, big] {
            assert!(sec.write_watch(&bad).is_err());
        }
        assert_eq!(store.read_watch(), none, "a refused state was written");

        let p = s.state().join("watch.json");
        let good = r#"{"sampled_ns":7,"sample":{"host":{"wall_ns":1}},"detector":{"level":2}}"#;
        std::fs::write(&p, good).unwrap();
        assert_eq!(store.read_watch().sampled_ns, WallNs(7));
        let pad = padded(r#"{"sampled_ns":7"#, MAX_WATCH_BYTES + 1);
        let job = |j: &str| format!(r#"{{"sample":{{"jobs":[{{"hold":"{HOLD}"{j}}}]}}}}"#);
        for bad in [
            "{",
            r#"{"sampled_ns":-1}"#,
            r#"{"sample":{"short_mib":-1}}"#,
            r#"{"sample":{"host":{"wall_ns":1,"swap_used_mib":-1}}}"#,
            r#"{"sample":{"jobs":[{"hold":"x"}]}}"#,
            &job(r#","normal_share":2"#),
            &job(r#","arrival_ns":-1"#),
            r#"{"detector":{"level":5}}"#,
            &pad,
        ] {
            std::fs::write(&p, bad).unwrap();
            assert_eq!(store.read_watch(), WatchState::default(), "{bad:.60}");
        }
        std::fs::remove_file(&p).unwrap();
        std::fs::create_dir(&p).unwrap();
        assert_eq!(store.read_watch(), WatchState::default());
    }

    /// Every live hold is written as `sample.live` and read back; none writes no key, and a name
    /// that does not parse is not read. Mutation: omit `live` from the body.
    #[test]
    fn the_live_holds_round_trip_and_none_writes_no_key() {
        let s = Scratch::new();
        let store = open(&s);
        let sec = entered(store.enter(WAIT));
        let live = vec![HoldName::parse(HOLD.as_bytes()).unwrap()];
        let w = WatchState { live, ..state() };
        ok(sec.write_watch(&w));
        assert_eq!(store.read_watch(), w);
        let p = s.state().join("watch.json");
        let body = || serde_json::from_slice::<Value>(&std::fs::read(&p).unwrap()).unwrap();
        assert_eq!(body()["sample"]["live"], serde_json::json!([HOLD]));
        ok(sec.write_watch(&state()));
        assert_eq!(body()["sample"].get("live"), None);
        let bad = format!(r#"{{"sample":{{"live":["x","{HOLD}"]}}}}"#);
        std::fs::write(&p, bad).unwrap();
        assert_eq!(store.read_watch().live, w.live);
    }

    /// A shortest 17-digit double, as 1/11 is written, reads back as it was. Mutation: parse
    /// floats without serde_json's `float_roundtrip`, and it reads back one ulp off.
    #[test]
    fn a_17_digit_float_round_trips() {
        let s = Scratch::new();
        let store = open(&s);
        let sec = entered(store.enter(WAIT));
        let mut w = state();
        (w.holds[0].normal_share, w.detector.excess) = (1.0 / 11.0, 1.0 / 11.0);
        ok(sec.write_watch(&w));
        assert_eq!(store.read_watch(), w);
    }
}
