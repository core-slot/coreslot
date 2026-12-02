//! What the run log says about each label: what it needs, learned from its last counted runs.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]

pub use crate::spec::MAX_STOPS;
use crate::spec::{Kib, Label, Mib};
use crate::state::tail::{TAIL_FACTOR_DEN, TAIL_FACTOR_NUM, TAIL_MAX_WINDOW_S, TAIL_MIN_WINDOWS};
use crate::store::runlog::RunRecord;

/// How many of a label's latest counted runs its need rests on.
pub const WINDOW_RUNS: usize = 20;
/// How far under its peak a run's figure may fall: 1 GiB.
pub const SUSTAIN_CAP: Kib = Kib(1 << 20);
/// How many runs of a window must report their CPU time before the label has a typical one.
pub const MIN_CPU_RUNS: usize = 10;

/// One label's counted runs: labelled, not run outside the budget, not stopped.
#[derive(Clone, Debug, PartialEq)]
pub struct LabelStats {
    pub label: Label,
    /// Every counted run of the label.
    pub runs: usize,
    /// Its last `WINDOW_RUNS` counted runs by time, oldest first.
    pub window: Vec<RunRecord>,
}

/// Whether `r` says what its label needs.
fn counted(r: &RunRecord) -> bool {
    !r.label.as_bytes().is_empty() && r.fail_open.is_empty() && r.stops == 0
}

/// The counted runs of `label` in `runs`, whatever order the log has them in.
pub fn of(label: &Label, runs: &[RunRecord]) -> LabelStats {
    let counted = runs.iter().filter(|r| r.label == *label && counted(r));
    let mut rs: Vec<RunRecord> = counted.cloned().collect();
    rs.sort_by_key(|r| r.time_ns);
    let n = rs.len();
    let window = rs.split_off(n.saturating_sub(WINDOW_RUNS));
    LabelStats {
        label: label.clone(),
        runs: n,
        window,
    }
}

/// Every label with a counted run, in the order of its bytes.
pub fn summarize(runs: &[RunRecord]) -> Vec<LabelStats> {
    let mut labels: Vec<&Label> = runs
        .iter()
        .filter(|r| counted(r))
        .map(|r| &r.label)
        .collect();
    labels.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
    labels.dedup();
    labels.into_iter().map(|l| of(l, runs)).collect()
}

/// What the label needs: the 90th percentile of its window's figures, rounded up to a whole MiB
/// and at least 1. A run's figure is its sustained level, never above its peak nor more than
/// `SUSTAIN_CAP` under it; the peak for a run without a sustained level; none for a run without
/// a peak. `None` when no run has a figure.
pub fn need_of(stats: &LabelStats) -> Option<Mib> {
    let figure = |r: &RunRecord, peak: Kib| match r.mem_sustained_kib {
        None => peak,
        Some(s) => s.min(peak).max(peak.saturating_sub(SUSTAIN_CAP)),
    };
    p90_mib(&stats.window, figure).map(|m| m.max(Mib(1)))
}

/// The 90th percentile of the window's peaks alone, rounded up to a whole MiB: what a stopped run
/// comes back with, and the pin `stats` suggests. `None` when no run measured one.
pub fn peak_need_of(stats: &LabelStats) -> Option<Mib> {
    p90_mib(&stats.window, |_, peak| peak)
}

/// The window's largest peak; `None` when no run has one.
pub fn peak_of(stats: &LabelStats) -> Option<Kib> {
    stats.window.iter().filter_map(|r| r.mem_peak_kib).max()
}

/// The seconds the window's runs waited, summed.
pub fn waited_s(stats: &LabelStats) -> f64 {
    stats.window.iter().fold(0.0, |a, r| a + r.waited_s) // an empty sum is -0
}

/// Whether a run of the label may let its reservation follow what it uses: no counted run of its
/// window was container work, whose memory the run's own tree leaves out. The run adds its own
/// conditions (not pinned, no container work of its own, its first attempt).
pub fn follows_use(stats: &LabelStats) -> bool {
    !stats.window.iter().any(|r| r.container)
}

/// The typical run time: the 90th percentile of the window's `ran_s`, rounded up to a whole
/// second and at least 1; `None` for an empty window.
pub fn typical_s(stats: &LabelStats) -> Option<u64> {
    let ran = sorted(stats.window.iter().map(|r| r.ran_s));
    p90(&ran).map(|s| whole_up(s).max(1))
}

/// The typical CPU time: the median of `user_s + sys_s` over the window's runs that report both;
/// `None` when fewer than `MIN_CPU_RUNS` do.
pub fn typical_cpu_s(stats: &LabelStats) -> Option<f64> {
    let both = |r: &RunRecord| Some(r.user_s? + r.sys_s?);
    let cpu = sorted(stats.window.iter().filter_map(both));
    median(&cpu).filter(|_| cpu.len() >= MIN_CPU_RUNS)
}

/// The median of the window's tick shares, the live measure's own definition; `None` when no run
/// has one.
pub fn normal_share(stats: &LabelStats) -> Option<f64> {
    median(&sorted(stats.window.iter().filter_map(|r| r.tick_share)))
}

/// The label's reservation window in seconds (PROTOCOL.md section 20): with at least
/// `TAIL_MIN_WINDOWS` runs carrying a `mem_window_s` in (0, `TAIL_MAX_WINDOW_S`], 1.5 times the
/// largest, rounded up, at least `floor_s` and at most `TAIL_MAX_WINDOW_S`; `None` otherwise,
/// and the caller's default (`TAIL_DEFAULT_S`) applies. Any other value is ignored as if absent.
/// The window is a convenience, not a control: the run-log lines it reads can be appended by any
/// process of the user, which can already pin needs or write holds. The floor bounds the harm of
/// a forged or honestly short window, and the range check and the cap keep a forged or corrupt
/// long one from overflowing; a long window only keeps the need longer.
pub fn window_s(stats: &LabelStats, floor_s: u64) -> Option<u64> {
    let max = TAIL_MAX_WINDOW_S as f64;
    let keys = stats.window.iter().filter_map(|r| r.mem_window_s);
    let keyed: Vec<f64> = keys.filter(|w| *w > 0.0 && *w <= max).collect(); // a NaN fails both
    if keyed.len() < TAIL_MIN_WINDOWS {
        return None;
    }
    let largest = keyed.into_iter().fold(0.0, f64::max);
    let s = whole_up(largest * TAIL_FACTOR_NUM as f64 / TAIL_FACTOR_DEN as f64);
    Some(s.clamp(floor_s, TAIL_MAX_WINDOW_S))
}

/// The 90th percentile of `figure` over the window's runs that have a peak, in KiB, rounded up to
/// a whole MiB; `None` when none has one.
fn p90_mib(window: &[RunRecord], figure: impl Fn(&RunRecord, Kib) -> Kib) -> Option<Mib> {
    let mut figs: Vec<Kib> = window
        .iter()
        .filter_map(|r| Some(figure(r, r.mem_peak_kib?)))
        .collect();
    figs.sort_unstable();
    p90(&figs).map(|k| Mib(k.0.div_ceil(1024)))
}

/// `v` in ascending order.
fn sorted(v: impl Iterator<Item = f64>) -> Vec<f64> {
    let mut v: Vec<f64> = v.collect();
    v.sort_by(f64::total_cmp);
    v
}

/// The element at the 90th percentile of `sorted`: index n·9/10, the last at most.
fn p90<T: Copy>(sorted: &[T]) -> Option<T> {
    let last = sorted.len().checked_sub(1)?;
    sorted.get(last.min(sorted.len() * 9 / 10)).copied()
}

/// The median of `sorted`: the mean of its two middle elements.
fn median(sorted: &[f64]) -> Option<f64> {
    let n = sorted.len();
    Some((sorted.get(n.checked_sub(1)? / 2)? + sorted.get(n / 2)?) / 2.0)
}

/// `x` rounded up to a whole number. `as` saturates: a NaN or a negative value is 0, and one past
/// `u64::MAX` is `u64::MAX`; every figure here is range-checked well inside it.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn whole_up(x: f64) -> u64 {
    x.ceil() as u64
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::spec::WallNs;
    use crate::state::tail::{TAIL_DEFAULT_S, TAIL_FLOOR_S};

    /// 1 GiB in KiB.
    const G: u64 = 1 << 20;

    fn label(l: &str) -> Label {
        Label::new(l.as_bytes().to_vec()).unwrap()
    }

    /// A counted run of `l` at 2026-10-20T00:00:00Z + i seconds that ran 10 s.
    fn run(l: &str, i: i64) -> RunRecord {
        RunRecord {
            time_ns: WallNs(1_792_454_400_000_000_000 + i * 1_000_000_000),
            label: label(l),
            waited_s: 0.0,
            ran_s: 10.0,
            user_s: None,
            sys_s: None,
            tick_share: None,
            mem_peak_kib: None,
            mem_sustained_kib: None,
            mem_window_s: None,
            stops: 0,
            exit: 0,
            fail_open: String::new(),
            container: false,
        }
    }

    /// `run("x", i)` changed by `f`.
    fn at(i: i64, f: impl FnOnce(&mut RunRecord)) -> RunRecord {
        let mut r = run("x", i);
        f(&mut r);
        r
    }

    /// `size` GiB in KiB, rounded up.
    fn gib(size: f64) -> Option<Kib> {
        Some(Kib(whole_up(size * G as f64)))
    }

    /// A window of `runs` as they are.
    fn win(runs: Vec<RunRecord>) -> LabelStats {
        let (label, runs, window) = (label("x"), runs.len(), runs);
        LabelStats {
            label,
            runs,
            window,
        }
    }

    fn only(runs: &[RunRecord]) -> LabelStats {
        let mut all = summarize(runs);
        assert_eq!(all.len(), 1, "{all:?}");
        all.remove(0)
    }

    /// The window is the last 20 counted runs of a label by time, whatever order the log has them
    /// in. Mutation: a window of all runs instead of the last 20.
    #[test]
    fn the_window_is_the_last_twenty() {
        let s = only(
            &[24]
                .into_iter()
                .chain(0..24)
                .map(|i| run("x", i))
                .collect::<Vec<_>>(),
        );
        let want: Vec<_> = (5..25).map(|i| run("x", i)).collect();
        assert_eq!((s.runs, s.window), (25, want));
    }

    /// With few runs the need is the largest peak, a failed run's included, rounded up to a whole
    /// MiB. Mutation: leave failed runs out of the peak, or round down (2764).
    #[test]
    fn the_need_is_the_largest_peak_rounded_up() {
        let r2 = at(2, |r| r.mem_peak_kib = gib(2.7));
        let r3 = at(3, |r| (r.mem_peak_kib, r.exit) = (gib(3.0), 1));
        let s = only(&[at(1, |r| r.mem_peak_kib = gib(2.1)), r2.clone(), r3]);
        assert_eq!((need_of(&s), peak_of(&s)), (Some(Mib(3072)), gib(3.0)));
        assert_eq!(need_of(&only(&[r2])), Some(Mib(2765)));
        let none = only(&[run("x", 1)]);
        assert_eq!((need_of(&none), peak_of(&none)), (None, None));
    }

    /// Unlabelled, fail-open and stopped runs say nothing about what a label needs; waiting is
    /// summed over the window, from +0. Mutations: count fail-open runs; count a run with stops;
    /// take the last run's waited_s instead of the sum; sum from -0 (`Iterator::sum`).
    #[test]
    fn uncounted_runs_and_the_wait() {
        let timeout = at(4, |r| r.fail_open = "timeout".into());
        assert_eq!(summarize(&[run("", 1), timeout]), vec![]);
        let s = of(&label("x"), &[run("x", 1), at(2, |r| r.stops = 1)]);
        assert_eq!((s.runs, s.window), (1, vec![run("x", 1)]));
        let rs = [5.0, 6.0, 1.0].map(|w| at(1, |r| r.waited_s = w));
        assert_eq!(waited_s(&only(&rs)), 12.0);
        assert!(
            waited_s(&win(vec![])).is_sign_positive(),
            "an empty sum is -0"
        );
    }

    /// The need is the 90th percentile of the window's peaks: of 20 peaks, 1 to 20 GiB, the
    /// 19th. Mutations: take the maximum where the rule says the 90th percentile (20 GiB); the
    /// 18th by nearest rank (18 GiB).
    #[test]
    fn the_need_is_the_90th_percentile() {
        let runs: Vec<_> = (1..=20)
            .map(|i| at(i, |r| r.mem_peak_kib = gib(i as f64)))
            .collect();
        let s = of(&label("x"), &runs);
        let want = Some(Mib(19 * 1024));
        assert_eq!((need_of(&s), peak_need_of(&s)), (want, want));
    }

    /// A counted run at i with a peak and, when `sustained` is not 0, a sustained level.
    fn line(i: i64, peak: u64, sustained: u64) -> RunRecord {
        at(i, |r| {
            r.mem_peak_kib = Some(Kib(peak));
            r.mem_sustained_kib = (sustained != 0).then_some(Kib(sustained));
        })
    }

    fn need(runs: Vec<RunRecord>) -> Option<Mib> {
        need_of(&win(runs))
    }

    /// A line's figure is its sustained level, never above its peak nor more than 1 GiB under
    /// it, and a sustained level without a peak is not counted; a label whose peaks are all 0
    /// needs 1 MiB while its peak-only need stays 0; a small run's figure can fall more than its
    /// peak's tenth. Mutations: drop the cap side → 3072; drop the sustained side → 8192; count
    /// a line with the key and no peak → known alone; floor the peak-only need too → 1.
    #[test]
    fn the_figure() {
        assert_eq!(need(vec![line(1, 8 * G, 15 * G / 2)]), Some(Mib(7680)));
        assert_eq!(need(vec![line(1, 8 * G, 3 * G)]), Some(Mib(7168)));
        assert_eq!(need(vec![line(1, 8 * G, 9 * G)]), Some(Mib(8192)));
        let key_only = at(2, |r| r.mem_sustained_kib = Some(Kib(9 * G)));
        assert_eq!(need(vec![key_only.clone()]), None);
        assert_eq!(need(vec![line(1, 4 * G, 0), key_only]), Some(Mib(4096)));
        let zero = win(vec![line(1, 0, 0)]);
        let got = (need_of(&zero), peak_need_of(&zero));
        assert_eq!(got, (Some(Mib(1)), Some(Mib(0))));
        assert_eq!(need(vec![line(1, 512 << 10, 100 << 10)]), Some(Mib(100)));
    }

    /// Of 20 lines that peak at 8G, the need falls only once 19 sustain 7G, while the peak-only
    /// need stays the peak; `summarize` carries both. Mutations: index n*9/10 − 1 → 7168 at 18;
    /// fill the peak-only need from the need → 7168.
    #[test]
    fn the_need_moves_at_nineteen_of_twenty() {
        for (n, want) in [(18, 8192), (19, 7168)] {
            let sustained = |i| if i < n { 7 * G } else { 0 };
            let s = only(
                &(0..20)
                    .map(|i| line(i + 1, 8 * G, sustained(i)))
                    .collect::<Vec<_>>(),
            );
            let got = (need_of(&s), peak_need_of(&s));
            assert_eq!(got, (Some(Mib(want)), Some(Mib(8192))), "{n}");
        }
    }

    /// The normal share is the median of the window's tick shares; a run without one adds
    /// nothing, and a run's user_s and sys_s are not a tick share. Mutation: read user_s and sys_s
    /// as a share as well, and the median is 0.4.
    #[test]
    fn the_normal_share_is_the_median_of_tick_shares() {
        let mut window = [0.1, 0.5, 0.3]
            .map(|s| at(1, |r| r.tick_share = Some(s)))
            .to_vec();
        let timed = at(8, |r| (r.user_s, r.sys_s) = (Some(1.0), Some(9.0)));
        window.extend([timed.clone(), run("x", 9)]);
        assert_eq!(normal_share(&win(window)), Some(0.3));
        assert_eq!(normal_share(&win(vec![timed])), None);
    }

    /// The typical run time is the 90th percentile of ran_s rounded up, at least 1 s; an empty
    /// window has none. The typical CPU time is the median of user_s + sys_s over the runs that
    /// report both, and unknown below 10 of them. Mutations: the largest run time gives 20, rounding
    /// down 18, no floor 0; counting a run with one key reaches 10 CPU times with 9; the mean
    /// gives 12.
    #[test]
    fn the_typical_times() {
        let window = (0..20).map(|i| at(i, |r| r.ran_s = i as f64 + 0.2));
        let instant = at(0, |r| r.ran_s = 0.0);
        let got = [window.collect(), vec![instant], vec![]].map(|w| typical_s(&win(w)));
        assert_eq!(got, [Some(19), Some(1), None]);
        let both = |i, u, s| at(i, |r| (r.user_s, r.sys_s) = (Some(u), s));
        let mut cpu: Vec<_> = (0..9).map(|i| both(i, i as f64 + 1.0, Some(1.0))).collect();
        cpu.push(both(9, 100.0, None));
        assert_eq!(typical_cpu_s(&win(cpu.clone())), None);
        cpu.push(both(10, 60.0, Some(4.0)));
        assert_eq!(typical_cpu_s(&win(cpu)), Some(6.5));
    }

    /// The learned window is 1.5 times the largest key in range, rounded up, between the floor
    /// and a day, once 3 runs carry one; unknown otherwise, and the default applies. Each case
    /// names its mutation.
    #[test]
    fn the_reservation_window() {
        let w = |keys: &[Option<f64>]| {
            let runs = keys
                .iter()
                .zip(0..)
                .map(|(&k, i)| at(i, |r| r.mem_window_s = k));
            window_s(&win(runs.collect()), TAIL_FLOOR_S)
        };
        let (k, n) = (Some, None);
        // Mutation: learning from 2 keyed runs → 150.
        assert_eq!(w(&[k(100.0), k(100.0)]), None);
        assert_eq!(w(&[]).unwrap_or(TAIL_DEFAULT_S), 600);
        assert_eq!(w(&[k(100.0); 3]), Some(150));
        // Mutation: dropping the floor → 60.
        assert_eq!(w(&[k(40.0); 3]), Some(TAIL_FLOOR_S));
        // Mutation: truncating instead of rounding up → 151.
        assert_eq!(w(&[k(101.0), k(50.0), k(50.0)]), Some(152));
        // Mutation: taking the last key instead of the largest → 120 (the floor over 90).
        assert_eq!(w(&[k(300.0), k(50.0), k(60.0)]), Some(450));
        // Mutation: counting every run, keyed or not → 150.
        assert_eq!(w(&[n, k(100.0), n, k(100.0), n]), None);
        // Mutation: dropping the range check → 120, the NaN taking the largest.
        let odd = [k(1e10), k(0.0), k(-5.0), k(f64::NAN)];
        assert_eq!(w(&[&odd[..], &[k(100.0); 3]].concat()), Some(150));
        // Mutation: dropping the cap → 120 000.
        assert_eq!(w(&[k(80000.0), k(10.0), k(10.0)]), Some(TAIL_MAX_WINDOW_S));
    }

    /// A label one of whose window's runs was container work does not follow its use; one that
    /// left the window does not count. Mutation: always follow → true for the marked window.
    #[test]
    fn container_work_in_the_window_does_not_follow_use() {
        let mut runs: Vec<_> = (0..21).map(|i| run("x", i)).collect();
        assert!(follows_use(&only(&runs)));
        runs[0].container = true;
        assert!(follows_use(&only(&runs)), "a run out of the window");
        runs[20].container = true;
        assert!(!follows_use(&only(&runs)));
    }
}
