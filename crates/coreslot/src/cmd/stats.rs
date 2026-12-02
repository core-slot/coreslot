//! `coreslot stats [--label L] [--json]`: per label, what its last runs used and the need learned
//! from them. The run log's reading, the JSON writer and the dates are shared with `report`.

use coreslot_core::config::{self, Paths};
use coreslot_core::errors::StateError;
use coreslot_core::needs::{self, Needs};
use coreslot_core::runstats::{self, LabelStats};
use coreslot_core::spec::{Label, Untrusted, WallNs, format_mib, need_text};
use coreslot_core::state::tail::{TAIL_DEFAULT_S, TAIL_FLOOR_S};
use coreslot_core::store::Store;
use coreslot_core::store::runlog::RunRecord;
use coreslot_core::wire::escape::{escape_human, escape_json_line};

use crate::cli::StatsOpts;
use crate::exit::{ExitStatus, Io};
use crate::text::label_text;

/// The version of the `stats --json` document.
const STATS_SCHEMA: u32 = 1;

/// Exits 1 when the state directory, the run log or the configuration cannot be read (a state
/// error, PROTOCOL.md section 19); a needs file that cannot be read is a notice, and every label's
/// current entry is then none.
pub fn run(opts: &StatsOpts, io: &mut Io) -> ExitStatus {
    match config::paths() {
        Ok(paths) => run_in(&paths, opts, io),
        Err(e) => problem(io, "stats", &format!("state directory: {}", e.text())),
    }
}

fn run_in(paths: &Paths, opts: &StatsOpts, io: &mut Io) -> ExitStatus {
    let read = read_run_log(paths).and_then(|log| config::read(paths).map(|_| log));
    let (runs, skipped) = match read {
        Ok(log) => log,
        Err(e) => return problem(io, "stats", &e.text()),
    };
    let wanted = |s: &LabelStats| opts.label.as_ref().is_none_or(|l| *l == s.label);
    let mut stats = runstats::summarize(&runs);
    stats.retain(wanted);
    let needs = match needs::load(&paths.needs_file) {
        Ok(needs) => needs,
        Err(e) => {
            let path = Untrusted::new(paths.needs_file.as_os_str().as_encoded_bytes().to_vec());
            let (path, why) = (escape_human(&path), escape(&e.0));
            let notice = format!("coreslot: stats: needs file {path}: {why}; ignoring it");
            if let Err(s) = io.err(&notice) {
                return s;
            }
            Needs::default()
        }
    };
    match opts.json {
        true => out(io, &json(&stats_json(&stats, skipped, &needs))),
        false => out(io, &stats_text(&stats, skipped, &needs)),
    }
}

/// Both generations of the run log, and the count of lines that did not decode. A machine where
/// nothing has run has an empty log, and nothing is created.
pub fn read_run_log(paths: &Paths) -> Result<(Vec<RunRecord>, usize), StateError> {
    match Store::open_read_only(&paths.state_dir)? {
        Some(store) => store.read_runs(),
        None => Ok((Vec::new(), 0)),
    }
}

/// Says on stderr what `cmd` could not read; the command exits 1.
pub fn problem(io: &mut Io, cmd: &str, text: &str) -> ExitStatus {
    let said = io.err(&format!("coreslot: {cmd}: {text}"));
    said.map_or_else(|s| s, |()| ExitStatus::DoctorProblem)
}

/// Prints `text`, which has no last newline, and exits 0.
pub fn out(io: &mut Io, text: &str) -> ExitStatus {
    io.out(text).map_or_else(|s| s, |()| ExitStatus::Ok)
}

fn escape(text: &str) -> String {
    escape_human(&Untrusted::new(text.as_bytes().to_vec()))
}

/// `n` and `one`, or its plural with an s.
pub fn count(n: usize, one: &str) -> String {
    format!("{n} {one}{}", if n == 1 { "" } else { "s" })
}

pub fn label(l: &Label) -> String {
    label_text(&Untrusted::new(l.as_bytes().to_vec()))
}

fn stats_text(stats: &[LabelStats], skipped: usize, needs: &Needs) -> String {
    let mut b = String::new();
    if stats.is_empty() {
        b.push_str("no runs recorded\n");
    }
    for s in stats {
        b.push_str(&format!("{}  {}\n", label(&s.label), count(s.runs, "run")));
        let reserve = match runstats::window_s(s, TAIL_FLOOR_S) {
            Some(w) => format!("follows use over a {w} s window"),
            None => format!("follows use over a {TAIL_DEFAULT_S} s window (default)"),
        };
        let waited = format!("{:.0}s", runstats::waited_s(s));
        let lines = [
            ("window", span(&s.window)),
            ("need", need_line(s)),
            ("reserve", reserve),
            ("waited", waited),
            ("current", current_text(needs, &s.label)),
        ];
        for (key, value) in lines {
            b.push_str(&format!("  {key}  {value}\n"));
        }
    }
    if skipped > 0 {
        let lines = count(skipped, "line").replacen(' ', " run-log ", 1);
        b.push_str(&format!("skipped {lines} that did not decode\n"));
    }
    b.trim_end_matches('\n').to_owned()
}

/// The need learned from the window and, as the needs file would pin it, the need its peaks alone
/// give; a need below that is the level the runs sustain, and says so.
fn need_line(s: &LabelStats) -> String {
    let peak = runstats::peak_need_of(s).filter(|p| p.0 > 0);
    match (runstats::need_of(s), peak) {
        (_, None) => "nothing measured".into(),
        (Some(n), Some(p)) if n < p => {
            format!("{} sustained (mem = \"{}\")", format_mib(n), need_text(p))
        }
        (_, Some(p)) => format!("{} (mem = \"{}\")", format_mib(p), need_text(p)),
    }
}

fn current_text(needs: &Needs, l: &Label) -> String {
    let entry = match needs.lookup(l) {
        Err(e) => return format!("unreadable: {}", escape(&e.0)),
        Ok(None) => return "none".into(),
        Ok(Some(entry)) => entry,
    };
    let mem = entry
        .mem
        .map(|m| format!("mem = \"{}\" ({})", need_text(m), format_mib(m)));
    let parts: Vec<String> = mem
        .into_iter()
        .chain(entry.no_restart.then(|| "no_restart".into()))
        .collect();
    match parts.is_empty() {
        true => "an entry that sets nothing".into(),
        false => parts.join("  "),
    }
}

/// The JSON document: one label each. The window's sums and peaks are over its last runs
/// (`window_runs`); `mem_peak_kib` and `need` are null when no run recorded a peak, `need` being
/// the need the needs file would pin, learned from the peaks; `current` is null when the needs
/// file has no entry.
fn stats_json(stats: &[LabelStats], skipped: usize, needs: &Needs) -> Json {
    let labels = stats.iter().map(|s| {
        let current = match needs.lookup(&s.label) {
            Err(e) => Json::Obj(vec![
                ("mem", Json::Null),
                ("no_restart", Json::Bool(false)),
                ("error", Json::Str(e.0)),
            ]),
            Ok(None) => Json::Null,
            Ok(Some(e)) => Json::Obj(vec![
                ("mem", e.mem.map_or(Json::Null, |m| Json::Str(need_text(m)))),
                ("no_restart", Json::Bool(e.no_restart)),
            ]),
        };
        let time = |r: Option<&RunRecord>| Json::num(r.map_or(0, |r| r.time_ns.0));
        let peak = runstats::peak_of(s).filter(|k| k.0 > 0);
        let need = runstats::peak_need_of(s).filter(|m| m.0 > 0);
        Json::Obj(vec![
            ("label", Json::str(&s.label)),
            ("runs", Json::num(s.runs)),
            ("window_runs", Json::num(s.window.len())),
            ("first_ns", time(s.window.first())),
            ("last_ns", time(s.window.last())),
            ("mem_peak_kib", peak.map_or(Json::Null, |k| Json::num(k.0))),
            ("need", need.map_or(Json::Null, |m| Json::Str(need_text(m)))),
            ("waited_s", Json::num(runstats::waited_s(s))),
            ("current", current),
        ])
    });
    Json::Obj(vec![
        ("schema", Json::num(STATS_SCHEMA)),
        ("skipped_lines", Json::num(skipped)),
        ("labels", Json::List(labels.collect())),
    ])
}

/// A JSON value, written as Go's encoder indents it.
#[derive(Debug)]
pub enum Json {
    Null,
    Bool(bool),
    /// A number as it is written.
    Num(String),
    Str(String),
    List(Vec<Json>),
    Obj(Vec<(&'static str, Json)>),
}

impl Json {
    pub fn num(n: impl ToString) -> Json {
        Json::Num(n.to_string())
    }

    pub fn str(l: &Label) -> Json {
        Json::Str(String::from_utf8_lossy(l.as_bytes()).into_owned())
    }

    fn write(&self, b: &mut String, depth: usize) {
        let (open, close, items): (_, _, Vec<(Option<&str>, &Json)>) = match self {
            Json::Null => return b.push_str("null"),
            Json::Bool(v) => return b.push_str(if *v { "true" } else { "false" }),
            Json::Num(n) => return b.push_str(n),
            Json::Str(s) => return quote(b, s),
            Json::List(v) => ('[', ']', v.iter().map(|j| (None, j)).collect()),
            Json::Obj(v) => ('{', '}', v.iter().map(|(k, j)| (Some(*k), j)).collect()),
        };
        b.push(open);
        for (i, (key, value)) in items.iter().enumerate() {
            b.push_str(if i == 0 { "\n" } else { ",\n" });
            b.push_str(&"  ".repeat(depth + 1));
            if let Some(key) = key {
                quote(b, key);
                b.push_str(": ");
            }
            value.write(b, depth + 1);
        }
        if !items.is_empty() {
            b.push('\n');
            b.push_str(&"  ".repeat(depth));
        }
        b.push(close);
    }
}

/// `s` as a JSON string: the quote, the backslash and the C0 controls escaped.
fn quote(b: &mut String, s: &str) {
    b.push('"');
    for c in s.chars() {
        match c {
            '"' => b.push_str("\\\""),
            '\\' => b.push_str("\\\\"),
            '\n' => b.push_str("\\n"),
            '\r' => b.push_str("\\r"),
            '\t' => b.push_str("\\t"),
            c if c < ' ' => b.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => b.push(c),
        }
    }
    b.push('"');
}

/// The document as text, with what acts on a terminal escaped and no last newline.
pub fn json(doc: &Json) -> String {
    let mut b = String::new();
    doc.write(&mut b, 0);
    let mut bytes = b.into_bytes();
    escape_json_line(&mut bytes);
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The UTC date and time of `t`: year, month, day, hour and minute.
pub fn utc(t: WallNs) -> [i64; 5] {
    let s = t.0.div_euclid(1_000_000_000);
    let (days, secs) = (s.div_euclid(86_400), s.rem_euclid(86_400));
    // The proleptic Gregorian calendar from days since 1970-01-01, in eras of 400 years.
    let z = days + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (
        doy - (153 * mp + 2) / 5 + 1,
        if mp < 10 { mp + 3 } else { mp - 9 },
    );
    let y = yoe + era * 400 + i64::from(m <= 2);
    [y, m, d, secs / 3600, secs % 3600 / 60]
}

/// The window, such as `5 runs 2026-10-20..21`: its dates from first to last, UTC, as
/// `2026-10-20`, `2026-10-20..21`, `2026-10-30..11-02` or `2026-12-30..2027-01-02`.
fn span(window: &[RunRecord]) -> String {
    let head = count(window.len(), "run");
    let (Some(a), Some(b)) = (window.first(), window.last()) else {
        return head;
    };
    let ([ay, am, ad, ..], [by, bm, bd, ..]) = (utc(a.time_ns), utc(b.time_ns));
    let tail = match () {
        _ if (ay, am, ad) == (by, bm, bd) => String::new(),
        _ if (ay, am) == (by, bm) => format!("..{bd:02}"),
        _ if ay == by => format!("..{bm:02}-{bd:02}"),
        _ => format!("..{by:04}-{bm:02}-{bd:02}"),
    };
    format!("{head} {ay:04}-{am:02}-{ad:02}{tail}")
}

#[cfg(test)]
pub mod tests {
    use std::fs::{DirBuilder, OpenOptions};
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;
    use crate::exit::tests::captured;

    /// A state directory under the temporary directory, removed on drop.
    pub struct Scratch(pub PathBuf);

    impl Scratch {
        /// An empty state directory, or one whose run log is the fixture `fixture`.
        pub fn new(fixture: Option<&str>) -> Scratch {
            static N: AtomicU32 = AtomicU32::new(0);
            let n = N.fetch_add(1, Ordering::Relaxed);
            let name = format!("coreslot-readers-{}-{n}", std::process::id());
            let s = Scratch(std::env::temp_dir().join(name));
            let _ = std::fs::remove_dir_all(&s.0);
            DirBuilder::new().mode(0o700).create(&s.0).unwrap();
            if let Some(f) = fixture {
                let data = std::fs::read(format!("{}/tests/data/{f}", env!("CARGO_MANIFEST_DIR")));
                s.write("log/runs.jsonl", &data.unwrap());
            }
            s
        }

        /// Writes `data` to `name` under the state directory, creating its directory.
        pub fn write(&self, name: &str, data: &[u8]) {
            let path = self.0.join(name);
            let dir = path.parent().unwrap();
            DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(dir)
                .unwrap();
            let mut f = OpenOptions::new();
            let f = f.write(true).create(true).truncate(true).mode(0o600);
            f.open(path).unwrap().write_all(data).unwrap();
        }

        pub fn paths(&self) -> Paths {
            Paths {
                state_dir: self.0.clone(),
                config_file: self.0.join("config.toml"),
                needs_file: self.0.join("needs.toml"),
            }
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// `stats` over `s`: its exit code, stdout and stderr.
    fn stats(s: &Scratch, label: Option<&str>, json: bool) -> (u8, String, String) {
        let label = label.map(|l| Label::new(l.as_bytes().to_vec()).unwrap());
        let (mut io, out, err) = captured();
        let code = run_in(&s.paths(), &StatsOpts { label, json }, &mut io).code();
        (code, out.text(), err.text())
    }

    /// The text names each label's runs, its window and the need learned from it; a fail-open
    /// run's line changes none of it. The JSON keeps Go's keys and counts the line that did not
    /// decode, and `--label` keeps one label. Mutations: learn from the window's first run
    /// instead of its 90th percentile → 2.1 GiB; leave skipped_lines at 0.
    #[test]
    fn the_text_and_the_json() {
        let s = Scratch::new(Some("runs-stats.jsonl"));
        let (code, out, err) = stats(&s, None, false);
        assert_eq!((code, err.as_str()), (0, ""));
        let want = "fastapi:tests  5 runs\n  window  5 runs 2026-10-20..21\n  \
            need  2.7 GiB (mem = \"2765M\")\n  reserve  follows use over a 600 s window (default)\n  \
            waited  3s\n  current  none\npinned:job  1 run\n";
        assert!(out.starts_with(want), "{out}");
        assert!(
            out.ends_with("\nskipped 1 run-log line that did not decode\n"),
            "{out}"
        );
        let want = r#"{
  "schema": 1,
  "skipped_lines": 1,
  "labels": [
    {
      "label": "pinned:job",
      "runs": 1,
      "window_runs": 1,
      "first_ns": 1792580400000000000,
      "last_ns": 1792580400000000000,
      "mem_peak_kib": 1048576,
      "need": "1G",
      "waited_s": 0,
      "current": null
    }
  ]
}
"#;
        assert_eq!(
            stats(&s, Some("pinned:job"), true),
            (0, want.into(), String::new())
        );
    }

    /// A label whose runs hold less than their peaks shows the need admission uses and suggests
    /// its peak-only need as the pin, in the text and in the JSON. Mutation: suggest the need as
    /// the pin → mem = "7G", or "need": "7G".
    #[test]
    fn a_sustained_need() {
        let s = Scratch::new(Some("runs-stats-sustained.jsonl"));
        let want = "  need  7 GiB sustained (mem = \"8G\")\n";
        assert!(stats(&s, None, false).1.contains(want));
        assert!(stats(&s, None, true).1.contains("\"need\": \"8G\","));
    }

    /// Without a log, or without a state directory at all, there is nothing to show, the JSON
    /// list is empty and not null, and nothing is created. Mutation: open the store for writing
    /// → the missing directory is created.
    #[test]
    fn no_log() {
        let s = Scratch::new(None);
        let none = (0, "no runs recorded\n".into(), String::new());
        assert_eq!(stats(&s, None, false), none);
        std::fs::remove_dir(&s.0).unwrap();
        let (code, out, _) = stats(&s, None, true);
        assert!(
            code == 0 && out.contains("\"labels\": []\n") && !s.0.exists(),
            "{out}"
        );
    }

    /// A needs file that cannot be read is one notice, and stats goes on as if it had no
    /// entries; an entry is shown as the needs file sets it. Mutation: fail on the needs file's
    /// error → exit 1.
    #[test]
    fn the_needs_file() {
        let s = Scratch::new(Some("runs-stats.jsonl"));
        s.write("needs.toml", b"[needs\nnot toml\n");
        for json in [false, true] {
            let (code, out, err) = stats(&s, None, json);
            assert_eq!((code, err.matches("needs.toml").count()), (0, 1), "{err}");
            assert!(err.ends_with("; ignoring it\n"), "{err}");
            assert!(json || out.contains("  current  none\n"), "{out}");
        }
        s.write(
            "needs.toml",
            b"[needs.\"pinned:job\"]\nmem = 3\nno_restart = true\n",
        );
        let (_, out, _) = stats(&s, Some("pinned:job"), false);
        assert!(
            out.contains("  current  mem = \"3G\" (3 GiB)  no_restart\n"),
            "{out}"
        );
        let (_, out, _) = stats(&s, Some("pinned:job"), true);
        let want =
            "\"current\": {\n        \"mem\": \"3G\",\n        \"no_restart\": true\n      }";
        assert!(out.contains(want), "{out}");
    }

    /// Each label shows its reservation window: learned from 3 runs that carry one, and the
    /// default under 3, which says so. Mutation: print the default as learned → d's line lacks
    /// "(default)".
    #[test]
    fn the_reservation_window() {
        let s = Scratch::new(None);
        let keys = r#""waited_s":0,"ran_s":1,"mem_window_s":100,"exit":0,"fail_open":"""#;
        let line = |l| format!("{{\"time_ns\":1,\"label\":\"{l}\",{keys}}}\n");
        s.write(
            "log/runs.jsonl",
            ["w", "w", "w", "d", "d"].map(line).concat().as_bytes(),
        );
        let (code, out, _) = stats(&s, None, false);
        let (w, d) = ("over a 150 s window\n", "over a 600 s window (default)\n");
        for (l, n, reserve) in [("w", 3, w), ("d", 2, d)] {
            let want = format!(
                "{l}  {n} runs\n  window  {n} runs 1970-01-01\n  need  nothing measured\n  \
                 reserve  follows use {reserve}"
            );
            assert!(code == 0 && out.contains(&want), "{want:?} in:\n{out}");
        }
    }

    /// The span names the window's runs and dates across a month and a year. Mutation: print the
    /// last date whole when only the day differs.
    #[test]
    fn the_span() {
        let at = |day: i64| RunRecord {
            time_ns: WallNs(1_792_454_400_000_000_000 + day * 86_400_000_000_000),
            ..crate::cmd::report::tests::rec(0, "x")
        };
        let two = |a, b| span(&[at(a), at(b)]);
        assert_eq!(two(0, 0), "2 runs 2026-10-20");
        assert_eq!(two(0, 1), "2 runs 2026-10-20..21");
        assert_eq!(two(10, 13), "2 runs 2026-10-30..11-02");
        assert_eq!(two(71, 74), "2 runs 2026-12-30..2027-01-02");
        assert_eq!(span(&[at(-20_747)]), "1 run 1969-12-31");
    }
}
