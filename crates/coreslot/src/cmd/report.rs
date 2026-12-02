//! `coreslot report [--days N] [--json]`: what the run log says coreslot did in the last N days.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use coreslot_core::config::{self, Paths};
use coreslot_core::runstats::{self, MAX_STOPS};
use coreslot_core::spec::{Label, Mib, WallNs, format_mib};
use coreslot_core::store::runlog::RunRecord;

use super::stats::{Json, count, json, label, out, problem, read_run_log, utc};
use crate::cli::ReportOpts;
use crate::exit::{ExitStatus, Io};
use crate::text::{duration_text, plural};

/// The version of the `report --json` document.
const REPORT_SCHEMA: u32 = 1;
/// An attempt waited when its `waited_s` is at least this.
const WAITED_FROM_S: f64 = 1.0;
/// The labels the text lists; `--json` lists all.
const HEAVIEST_SHOWN: usize = 5;
/// A `waited_s` or `ran_s` above a year is not a measurement.
const MAX_RECORD_S: f64 = 365.0 * 24.0 * 3600.0;
const DAY_NS: i64 = 86_400_000_000_000;

/// The text's fixed reminder that the report has no counterfactual.
const NOT_MEASURED: [&str; 3] = [
    "what these runs would have done without coreslot is not measured here;",
    "results measured on one 16 GB MacBook Air, with and without room, are in",
    "https://github.com/core-slot/coreslot/blob/main/evidence/air-v04/README.md",
];

/// What `report` prints. An attempt is a run-log line; a run is a line without stops, or a
/// give-up. `skipped_lines` counts the lines that did not decode, lie in the future or hold an
/// impossible value; `fail_open_runs` the runs outside the budget.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    pub days: u32,
    pub since_ns: i64,
    pub until_ns: i64,
    pub skipped_lines: usize,
    pub runs: usize,
    pub attempts: usize,
    pub fail_open_runs: usize,
    pub labels: usize,
    pub waits: Waits,
    pub stops: Stops,
    pub heaviest: Vec<Heavy>,
}

/// Over the attempts that waited at least `WAITED_FROM_S`; over 2 and 10 minutes count the waits
/// above 120 and 600 s.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Waits {
    pub attempts: usize,
    pub total_s: f64,
    pub median_s: f64,
    pub p90_s: f64,
    pub longest_s: f64,
    pub over_2_min: usize,
    pub over_10_min: usize,
}

/// The attempts stopped for memory, the `ran_s` they lost, and the runs that gave up after
/// `MAX_STOPS` stops.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Stops {
    pub stopped_attempts: usize,
    pub lost_s: f64,
    pub gave_up_runs: usize,
}

/// One label in the window. The peak, `ran_s` and `waited_s` cover every attempt, stopped ones
/// included; the need is the one learned from the whole log, as `stats` prints it. `container`
/// says an attempt in the window was container work, which the peak and the need leave out.
#[derive(Clone, Debug, PartialEq)]
pub struct Heavy {
    pub label: Label,
    pub runs: usize,
    pub attempts: usize,
    pub peak: Option<Mib>,
    pub need: Option<Mib>,
    pub ran_s: f64,
    pub waited_s: f64,
    pub container: bool,
}

pub fn run(opts: &ReportOpts, io: &mut Io) -> ExitStatus {
    let since_epoch = SystemTime::now().duration_since(UNIX_EPOCH);
    let now = i64::try_from(since_epoch.unwrap_or_default().as_nanos());
    match config::paths() {
        Ok(paths) => run_in(&paths, opts, io, now.unwrap_or(i64::MAX)),
        Err(e) => problem(io, "report", &format!("state directory: {}", e.text())),
    }
}

/// Exits 1 when the state directory or the run log cannot be read.
fn run_in(paths: &Paths, opts: &ReportOpts, io: &mut Io, now: i64) -> ExitStatus {
    let (runs, skipped) = match read_run_log(paths) {
        Ok(log) => log,
        Err(e) => return problem(io, "report", &e.text()),
    };
    let rep = build(&runs, skipped, now, opts.days);
    match opts.json {
        true => out(io, &json(&report_json(&rep))),
        false => out(io, &human(&rep)),
    }
}

/// The report on the attempts that started in the `days` before `now`. `all` is the whole log,
/// from which the learned needs come; a line that cannot be a measurement taken before now
/// counts as skipped.
pub fn build(all: &[RunRecord], skipped: usize, now: i64, days: u32) -> Report {
    let secs = 0.0..=MAX_RECORD_S;
    let plausible = |r: &&RunRecord| {
        let (t, w) = (r.time_ns.0, r.waited_s);
        t > 0 && t <= now && secs.contains(&w) && secs.contains(&r.ran_s)
    };
    let valid: Vec<RunRecord> = all.iter().filter(plausible).cloned().collect();
    let learned = runstats::summarize(&valid);
    let need = |l: &Label| learned.iter().find(|s| s.label == *l);
    let since_ns = now.saturating_sub(i64::from(days) * DAY_NS);
    let skipped_lines = skipped + all.len() - valid.len();
    let mut rep = Report {
        days,
        since_ns,
        until_ns: now,
        skipped_lines,
        ..Report::default()
    };
    let (mut by_label, mut waited) = (BTreeMap::new(), Vec::new());
    for r in valid.iter().filter(|r| r.time_ns.0 >= since_ns) {
        let is_run = r.stops == 0 || r.stops == MAX_STOPS;
        rep.attempts += 1;
        rep.runs += usize::from(is_run);
        // Never stopped: a run outside the budget ticks nothing.
        rep.fail_open_runs += usize::from(!r.fail_open.is_empty());
        if r.waited_s >= WAITED_FROM_S {
            waited.push(r.waited_s);
        }
        if r.stops > 0 {
            rep.stops.stopped_attempts += 1;
            rep.stops.lost_s += r.ran_s;
            rep.stops.gave_up_runs += usize::from(r.stops == MAX_STOPS);
        }
        let h = by_label.entry(r.label.as_bytes()).or_insert_with(|| Heavy {
            label: r.label.clone(),
            runs: 0,
            attempts: 0,
            peak: None,
            need: need(&r.label).and_then(runstats::need_of),
            ran_s: 0.0,
            waited_s: 0.0,
            container: false,
        });
        (h.attempts, h.runs) = (h.attempts + 1, h.runs + usize::from(is_run));
        (h.ran_s, h.waited_s) = (h.ran_s + r.ran_s, h.waited_s + r.waited_s);
        h.container |= r.container;
        h.peak = h.peak.max(r.mem_peak_kib.map(|k| Mib(k.0.div_ceil(1024))));
    }
    rep.labels = by_label.len();
    waited.sort_by(f64::total_cmp);
    let (n, at) = (waited.len(), |i: usize| {
        waited.get(i).copied().unwrap_or(0.0)
    });
    let last = n.saturating_sub(1);
    rep.waits = Waits {
        attempts: n,
        total_s: waited.iter().fold(0.0, |a, b| a + b), // an empty sum is -0
        median_s: (at(last / 2) + at(n / 2)) / 2.0,
        p90_s: at(last.min(n * 9 / 10)),
        longest_s: at(last),
        over_2_min: waited.iter().filter(|&&s| s > 120.0).count(),
        over_10_min: waited.iter().filter(|&&s| s > 600.0).count(),
    };
    rep.heaviest = by_label.into_values().collect();
    rep.heaviest.sort_by(|a, b| {
        let by_peak = b.peak.cmp(&a.peak).then(b.ran_s.total_cmp(&a.ran_s));
        by_peak.then(a.label.as_bytes().cmp(b.label.as_bytes()))
    });
    rep
}

fn secs(s: f64) -> String {
    duration_text(Duration::try_from_secs_f64(s).unwrap_or_default())
}

/// The rows, each column but the last padded to its widest cell and two spaces.
fn table(rows: &[Vec<String>]) -> String {
    let mut b = String::new();
    for row in rows {
        for (c, cell) in row.iter().enumerate() {
            let w = rows
                .iter()
                .filter_map(|r| r.get(c))
                .map(|s| s.chars().count())
                .max();
            let pad = if c + 1 < row.len() {
                w.unwrap_or(0) + 2 - cell.chars().count()
            } else {
                0
            };
            b += &format!("{cell}{}", " ".repeat(pad));
        }
        b.push('\n');
    }
    b
}

fn human(rep: &Report) -> String {
    let [y, mo, d, h, mi] = utc(WallNs(rep.since_ns));
    let since = format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02} UTC");
    let days = count(rep.days as usize, "day");
    let mut lines = vec![("window", format!("last {days}, since {since}"))];
    let (w, st, from) = (&rep.waits, &rep.stops, secs(WAITED_FROM_S));
    if rep.attempts == 0 {
        lines.push(("runs", "none recorded in the window".into()));
    } else {
        let (labels, attempts) = (count(rep.labels, "label"), count(rep.attempts, "attempt"));
        let fail_open = match rep.fail_open_runs {
            0 => String::new(),
            n => format!("; {} outside the budget", count(n, "run")),
        };
        lines.push((
            "runs",
            format!("{} in {labels} ({attempts}{fail_open})", rep.runs),
        ));
        if w.attempts == 0 {
            lines.push(("waits", format!("no attempt waited {from} or more")));
        } else {
            let (total, median, p90) = (secs(w.total_s), secs(w.median_s), secs(w.p90_s));
            let (n, longest) = (count(w.attempts, "attempt"), secs(w.longest_s));
            let text = format!("total {total}, median {median}, p90 {p90}, longest {longest}");
            lines.push(("waits", format!("{n} waited {from} or more: {text}")));
            let (two, ten) = (w.over_2_min, w.over_10_min);
            lines.push(("", format!("{two} waited over 2 min, {ten} over 10 min")));
        }
        if st.stopped_attempts == 0 {
            lines.push(("stops", "none".into()));
        } else {
            let (n, lost) = (count(st.stopped_attempts, "attempt"), secs(st.lost_s));
            let text = format!("{n} stopped for memory, {lost} of run time lost to stops");
            lines.push(("stops", text));
            let gave_up = count(st.gave_up_runs, "run");
            lines.push(("gave up", format!("{gave_up}, after {MAX_STOPS} stops")));
        }
    }
    let line = |(key, text): &(&str, String)| format!("{key:<12}  {text}\n");
    let mut b: String = lines.iter().map(line).collect();
    if !rep.heaviest.is_empty() {
        b += "heaviest labels: peak, ran and waited cover every attempt, stopped ones included;\n\
              need is what coreslot learned from the whole log\n";
        let mib = |m: Option<Mib>| m.map_or("-".into(), format_mib);
        let head = [
            "  label", "runs", "attempts", "peak", "need", "ran", "waited",
        ];
        let shown = &rep.heaviest[..rep.heaviest.len().min(HEAVIEST_SHOWN)];
        let rows = shown.iter().map(|h| {
            let name = format!("  {}", label(&h.label));
            let (runs, attempts) = (h.runs.to_string(), h.attempts.to_string());
            let (ran, waited) = (secs(h.ran_s), secs(h.waited_s));
            vec![name, runs, attempts, mib(h.peak), mib(h.need), ran, waited]
        });
        b += &table(&[vec![head.map(String::from).to_vec()], rows.collect()].concat());
        if let n @ 1.. = rep.heaviest.len().saturating_sub(HEAVIEST_SHOWN) {
            b += &format!("  and {n} more (--json lists all)\n");
        }
        let marked: Vec<_> = shown
            .iter()
            .filter(|h| h.container)
            .map(|h| label(&h.label))
            .collect();
        if !marked.is_empty() {
            let names = marked.join(", ");
            b += &format!(
                "  container labels: {names} (peak and need leave out their containers)\n"
            );
        }
    }
    let mut tail: Vec<_> = ["not measured", "", ""]
        .into_iter()
        .zip(NOT_MEASURED.map(String::from))
        .collect();
    if let n @ 1.. = rep.skipped_lines {
        let what = "undecodable, in the future or holding an impossible value";
        tail.push((
            "skipped",
            format!("{n} run-log {}: {what}", plural(n, "line", "lines")),
        ));
    }
    b += &tail.iter().map(line).collect::<String>();
    b.trim_end_matches('\n').to_owned()
}

fn report_json(rep: &Report) -> Json {
    let mib = |m: Option<Mib>| m.map_or(Json::Null, |m| Json::num(m.0));
    let heaviest = rep.heaviest.iter().map(|h| {
        let mut kv = vec![
            ("label", Json::str(&h.label)),
            ("runs", Json::num(h.runs)),
            ("attempts", Json::num(h.attempts)),
            ("peak_mib", mib(h.peak)),
            ("need_mib", mib(h.need)),
            ("ran_s", Json::num(h.ran_s)),
            ("waited_s", Json::num(h.waited_s)),
        ];
        kv.extend(h.container.then_some(("container", Json::Bool(true))));
        Json::Obj(kv)
    });
    let (w, st) = (&rep.waits, &rep.stops);
    let waits = Json::Obj(vec![
        ("attempts", Json::num(w.attempts)),
        ("total_s", Json::num(w.total_s)),
        ("median_s", Json::num(w.median_s)),
        ("p90_s", Json::num(w.p90_s)),
        ("longest_s", Json::num(w.longest_s)),
        ("over_2_min", Json::num(w.over_2_min)),
        ("over_10_min", Json::num(w.over_10_min)),
    ]);
    let stops = Json::Obj(vec![
        ("stopped_attempts", Json::num(st.stopped_attempts)),
        ("lost_s", Json::num(st.lost_s)),
        ("gave_up_runs", Json::num(st.gave_up_runs)),
    ]);
    Json::Obj(vec![
        ("schema", Json::num(REPORT_SCHEMA)),
        ("days", Json::num(rep.days)),
        ("since_ns", Json::num(rep.since_ns)),
        ("until_ns", Json::num(rep.until_ns)),
        ("skipped_lines", Json::num(rep.skipped_lines)),
        ("runs", Json::num(rep.runs)),
        ("attempts", Json::num(rep.attempts)),
        ("fail_open_runs", Json::num(rep.fail_open_runs)),
        ("labels", Json::num(rep.labels)),
        ("waits", waits),
        ("stops", stops),
        ("heaviest", Json::List(heaviest.collect())),
    ])
}

#[cfg(test)]
pub mod tests {
    use coreslot_core::spec::Kib;

    use super::*;
    use crate::cmd::stats::tests::Scratch;
    use crate::exit::tests::captured;

    /// The fixture's "now", 2026-11-04 12:00 UTC: `runs-report.jsonl` places its runs from six
    /// days before it, one per hour, with a run at exactly seven days before it, one a nanosecond
    /// earlier, and one an hour after it.
    const NOW: i64 = 1_793_793_600_000_000_000;

    /// The record of a plain line of `l` at `time`, as the store reads it.
    pub fn rec(time: i64, l: &str) -> RunRecord {
        let s = Scratch::new(None);
        let line = format!(r#"{{"time_ns":{time},"label":"{l}","waited_s":0,"ran_s":0}}"#);
        s.write("log/runs.jsonl", line.as_bytes());
        read_run_log(&s.paths())
            .ok()
            .and_then(|(mut r, _)| r.pop())
            .unwrap()
    }

    /// The fixture's records as the store decodes them, with the lines it skipped, and its
    /// state directory.
    fn fixture() -> (Vec<RunRecord>, usize, Scratch) {
        let s = Scratch::new(Some("runs-report.jsonl"));
        let (runs, skipped) = read_run_log(&s.paths()).unwrap_or_else(|e| panic!("{}", e.text()));
        (runs, skipped, s)
    }

    /// The JSON document over seven days is `report.golden.json`, byte for byte and so as a JSON
    /// value: its keys and shape, and every figure, worked out by hand from the fixture. build
    /// waited 0.5, 1, 2, 3, 4, 5, 30, 120, 150, 600, 700 and 900 s and once ran outside the
    /// budget, and two runs before the window peaked at twice its peak inside it; e2e was stopped
    /// twice and then finished, and in another run gave up after its third stop. Four lines are
    /// not plausible (one in the future, a negative run time, a wait above a year, a negative
    /// peak; the store itself skips the second and the fourth) and count as skipped with the two
    /// that do not decode. Mutations: rename fail_open_runs back to fail_open; filter the window
    /// with > instead of >= (the run at exactly seven days drops); count over 2 min with >= 120
    /// (5, not 4); take p90 as the longest wait; learn the need from the window instead of the
    /// whole log (build's need 2930); count a stopped attempt as a run; keep lines from the
    /// future (e2e is no longer the heaviest).
    #[test]
    fn the_golden() {
        let (runs, skipped, _s) = fixture();
        assert_eq!((runs.len(), skipped), (38, 4));
        let got = json(&report_json(&build(&runs, skipped, NOW, 7))) + "\n";
        let dir = env!("CARGO_MANIFEST_DIR");
        let golden = std::fs::read_to_string(format!("{dir}/tests/data/report.golden.json"));
        assert_eq!(
            got,
            golden.unwrap(),
            "a change to the document raises its schema"
        );
    }

    /// Six days cut the run at the edge, one day holds nothing, and an empty log neither.
    /// Mutation: filter the window with > instead of >=.
    #[test]
    fn the_cuts() {
        let (runs, skipped, _s) = fixture();
        let mut six = build(&runs, skipped, NOW, 7);
        (six.days, six.since_ns, six.runs, six.attempts) = (6, NOW - 6 * DAY_NS, 28, 32);
        let b = &mut six.heaviest[1];
        (b.runs, b.attempts, b.ran_s, b.waited_s) = (13, 13, 780.0, 2515.75);
        assert_eq!(build(&runs, skipped, NOW, 6), six);
        let empty = |days: u32, skipped_lines| {
            let since_ns = NOW - i64::from(days) * DAY_NS;
            Report {
                days,
                since_ns,
                until_ns: NOW,
                skipped_lines,
                ..Report::default()
            }
        };
        assert_eq!(build(&runs, skipped, NOW, 1), empty(1, 6));
        assert_eq!(build(&[], 0, NOW, 7), empty(7, 0));
    }

    /// A label with container work in the window says so, and only says so: its figures are
    /// those of the same records without the mark. Mutations: set the flag from the whole log →
    /// c is marked; let the flag leave a record out of the peak → the figures differ; drop the
    /// shown-labels-only cut → hidden is named.
    #[test]
    fn a_container_label_is_marked() {
        let r = |l, ran_s, kib: u64, container| RunRecord {
            ran_s,
            mem_peak_kib: Some(Kib(kib)),
            container,
            ..rec(NOW - 3_600_000_000_000, l)
        };
        let old = RunRecord {
            container: true,
            ..rec(NOW - 30 * DAY_NS, "c")
        };
        let (a, b, c) = (
            r("a", 10.0, 4096, true),
            r("a", 20.0, 2048, false),
            r("b", 30.0, 1024, false),
        );
        let recs = vec![a, b, c, old, r("c", 40.0, 512, false)];
        let rep = build(&recs, 0, NOW, 7);
        let want = "  container labels: a (peak and need leave out their containers)\n";
        assert!(human(&rep).contains(want), "{}", human(&rep));
        let plain = recs.iter().map(|r| RunRecord {
            container: false,
            ..r.clone()
        });
        let plain = build(&plain.collect::<Vec<_>>(), 0, NOW, 7);
        assert!(!human(&plain).contains("container labels"));
        let mut unmarked = rep.clone();
        unmarked
            .heaviest
            .iter_mut()
            .for_each(|h| h.container = false);
        assert_eq!(unmarked, plain);
        let doc = json(&report_json(&rep));
        assert_eq!(doc.matches("\"container\": true").count(), 1, "{doc}");
        let mut recs: Vec<_> = (0..=5).map(|i| r("", 0.0, (9 - i) << 20, false)).collect();
        for (i, r) in recs.iter_mut().enumerate() {
            r.label = Label::new(i.to_string().into_bytes()).unwrap();
        }
        recs[5].label = Label::new(b"hidden".to_vec()).unwrap();
        recs[5].container = true;
        let out = human(&build(&recs, 0, NOW, 7));
        assert!(!out.contains("container labels"), "{out}");
        assert!(out.contains("  and 1 more (--json lists all)\n"), "{out}");
    }

    /// The text carries each figure and the fixed line on what is not measured, with no result
    /// (a ratio, a percentage) in it and no saving anywhere; an empty log says so. Mutations:
    /// print the need in the needs file's unit ("5860M"); put "0.40 of unwrapped" in the line;
    /// sum the waits from -0, and an empty report says "-0".
    #[test]
    fn the_text() {
        let (runs, skipped, _s) = fixture();
        let out = human(&build(&runs, skipped, NOW, 7)) + "\n";
        for want in [
            "window        last 7 days, since 2026-10-28 12:00 UTC\n",
            "runs          29 in 4 labels (33 attempts; 1 run outside the budget)\n",
            "waits         11 attempts waited 1s or more: total 41m55s, median 30s, p90 11m40s, longest 15m00s\n",
            "              4 waited over 2 min, 2 over 10 min\n",
            "stops         5 attempts stopped for memory, 2m00s of run time lost to stops\n",
            "gave up       1 run, after 3 stops\n",
            "  label      runs  attempts  peak     need     ran     waited\n",
            "  e2e        2     6         3.9 GiB  3.7 GiB  3m00s   1s\n",
            "  build      14    14        2.9 GiB  5.7 GiB  14m00s  41m56s\n",
            "not measured  what these runs would have done without coreslot is not measured here;\n              \
             results measured on one 16 GB MacBook Air, with and without room, are in\n              \
             https://github.com/core-slot/coreslot/blob/main/evidence/air-v04/README.md\n",
            "skipped       6 run-log lines: undecodable, in the future or holding an impossible value\n",
        ] {
            assert!(out.contains(want), "{want:?} in:\n{out}");
        }
        // A decimal (0.4), a ratio (2x) or a percentage.
        let (from, to) = (
            out.find("not measured").unwrap(),
            out.find("skipped").unwrap(),
        );
        let b = &out.as_bytes()[from..to];
        let is = |i: usize, f: fn(&u8) -> bool| b.get(i).is_some_and(f);
        let claim = (0..b.len()).any(|i| {
            let decimal = is(i + 1, |c| *c == b'.') && is(i + 2, u8::is_ascii_digit);
            let ratio = is(i + 1, |c| *c == b'x') && !is(i + 2, u8::is_ascii_alphanumeric);
            b[i] == b'%' || is(i, u8::is_ascii_digit) && (decimal || ratio)
        });
        assert!(!out.to_lowercase().contains("saved") && !claim, "{out}");
        let doc = json(&report_json(&build(&[], 0, NOW, 7)));
        assert!(doc.contains("\"total_s\": 0,"), "{doc}");
        let empty = human(&build(&[], 0, NOW, 7));
        assert!(
            empty.contains("runs          none recorded in the window\n"),
            "{empty}"
        );
        assert!(!empty.contains("skipped"), "{empty}");
    }

    /// `--json` is the report of the state directory's log for the days asked, whole; without a
    /// log the text says none were recorded. Mutation: report 7 days whatever `--days` says.
    #[test]
    fn the_command() {
        let (runs, skipped, s) = fixture();
        let report = |s: &Scratch, days, json| {
            let (mut io, out, err) = captured();
            let code = run_in(&s.paths(), &ReportOpts { days, json }, &mut io, NOW).code();
            (code, out.text(), err.text())
        };
        let want = json(&report_json(&build(&runs, skipped, NOW, 3650))) + "\n";
        assert_eq!(report(&s, 3650, true), (0, want, String::new()));
        let (code, out, _) = report(&Scratch::new(None), 7, false);
        assert!(code == 0 && out.contains("runs          none recorded in the window\n"));
    }
}
