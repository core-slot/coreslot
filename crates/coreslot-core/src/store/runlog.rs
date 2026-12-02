//! The run log (PROTOCOL.md section 20): one JSON line per attempt in `log/runs.jsonl`, appended
//! outside the section with one write, and its one older generation, `log/runs.1.jsonl`.

use std::cell::Cell;
use std::ffi::OsStr;
use std::fs::File;
use std::io::ErrorKind::NotFound;
use std::io::{Read, Seek, SeekFrom};
use std::ops::RangeInclusive;
use std::os::fd::AsFd;
use std::path::PathBuf;

use coreslot_sys::fs::{OpenHow, Stat, write_once};
use serde::Deserialize;

use crate::errors::{Op, StateError};
use crate::spec::{Kib, Label, WallNs};
use crate::store::Store;
use crate::store::layout::Entry;
use crate::store::policy::{ENTRY_CLOSED, FILE_MODE, Stray, check};
use crate::store::section::Section;
use crate::wire::escape::escape_json_line;

/// The longest line, LF included.
pub const MAX_RUN_LINE: usize = 4096;
/// The size at which `runs.jsonl` is rotated to the older generation.
pub const ROTATE_RUN_LOG_AT: u64 = 10 << 20;
/// The most of one generation a reader reads: its end, from the first whole line in it.
const MAX_READ: u64 = 16 << 20;
const RUN_LOG: &str = "runs.jsonl";
const RUN_LOG_OLD: &str = "runs.1.jsonl";
/// The longest duration in seconds a line carries: one whose nanoseconds fit an `i64`.
const SECONDS: RangeInclusive<f64> = 0.0..=9_223_372_036.0;
/// A memory figure in KiB, up to the largest need.
const KIB: RangeInclusive<i64> = 0..=(1 << 40);
const SHARE: RangeInclusive<f64> = 0.0..=1.0;
const MAX_WINDOW_S: f64 = 86_400.0;

/// One run-log line. It has no field for argv or the environment, which the log never contains.
/// An optional figure is `None` when it is not known and is then not written, so that an unknown
/// value is never written as a measured zero.
#[derive(Clone, Debug, PartialEq)]
pub struct RunRecord {
    pub time_ns: WallNs,
    pub label: Label,
    pub waited_s: f64,
    pub ran_s: f64,
    pub user_s: Option<f64>,
    pub sys_s: Option<f64>,
    pub tick_share: Option<f64>,
    pub mem_peak_kib: Option<Kib>,
    pub mem_sustained_kib: Option<Kib>,
    /// The window that would never have reserved less than the attempt later used; a value
    /// outside (0, 86400] reads as unknown.
    pub mem_window_s: Option<f64>,
    /// On the line of a stopped attempt, the stops so far; 0, and then not written, otherwise.
    pub stops: u32,
    pub exit: i32,
    pub fail_open: String,
    /// Container work; written only when true.
    pub container: bool,
}

/// A line as JSON spells it, before its ranges are checked; a key it lacks is the zero value.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Line {
    time_ns: i64,
    label: String,
    waited_s: f64,
    ran_s: f64,
    user_s: Option<f64>,
    sys_s: Option<f64>,
    tick_share: Option<f64>,
    mem_peak_kib: Option<i64>,
    mem_sustained_kib: Option<i64>,
    mem_window_s: Option<f64>,
    stops: i64,
    exit: i64,
    fail_open: String,
    container: bool,
}

/// A window within (0, 86400].
fn in_window(w: &f64) -> bool {
    *w > 0.0 && *w <= MAX_WINDOW_S
}

/// `Some(v)` when `v` is unknown or within `r`; `None` refuses the line.
fn known<T: PartialOrd>(v: Option<T>, r: RangeInclusive<T>) -> Option<Option<T>> {
    match v {
        Some(x) if !r.contains(&x) => None,
        v => Some(v),
    }
}

/// The record a line holds; `None` for a line longer than `MAX_RUN_LINE`, one that does not
/// decode, and one with a value out of its range. A reader skips and counts such a line, so that
/// no extreme value reaches the figures learned from the log.
fn decode(line: &[u8]) -> Option<RunRecord> {
    #[cfg(test)]
    DECODED.set(DECODED.get() + 1);
    if line.len() > MAX_RUN_LINE {
        return None;
    }
    let l: Line = serde_json::from_slice(line).ok()?;
    let kib = |v| known(v, KIB).map(|k| k.map(|k: i64| Kib(k.unsigned_abs())));
    Some(RunRecord {
        time_ns: WallNs(known(Some(l.time_ns), 0..=i64::MAX)??),
        label: Label::new(l.label.into_bytes()).ok()?,
        waited_s: known(Some(l.waited_s), SECONDS)??,
        ran_s: known(Some(l.ran_s), SECONDS)??,
        user_s: known(l.user_s, SECONDS)?,
        sys_s: known(l.sys_s, SECONDS)?,
        tick_share: known(l.tick_share, SHARE)?,
        mem_peak_kib: kib(l.mem_peak_kib)?,
        mem_sustained_kib: kib(l.mem_sustained_kib)?,
        mem_window_s: l.mem_window_s.filter(in_window),
        stops: u32::try_from(l.stops).ok()?,
        exit: i32::try_from(l.exit).ok()?,
        fail_open: l.fail_open,
        container: l.container,
    })
}

/// [`decode`] for a line of `label`; `None` for any other line. A line without a backslash has
/// its strings between quotes as they are: one with no such piece equal to the label is skipped.
fn decode_of(line: &[u8], label: &Label) -> Option<RunRecord> {
    let plain = !label.as_bytes().is_empty() && !line.contains(&b'\\');
    if plain && !line.split(|&b| b == b'"').any(|s| s == label.as_bytes()) {
        return None;
    }
    decode(line).filter(|r| r.label == *label)
}

/// One generation as this thread last read it for one label: its inode, the end of its last
/// whole line read, and the label's records before that end.
struct Kept {
    ino: u64,
    end: u64,
    runs: Vec<RunRecord>,
}

/// The state directory and the label of a [`Store::read_runs_of`], and what it kept of each
/// generation.
type Last = (PathBuf, Label, [Option<Kept>; 2]);

thread_local!(static LAST: Cell<Option<Last>> = const { Cell::new(None) });

#[cfg(test)]
thread_local!(static DECODED: Cell<u32> = const { Cell::new(0) });

impl RunRecord {
    /// Whether every figure is within the range `decode` reads; a NaN or an infinity is in none.
    fn in_range(&self) -> bool {
        let secs = |v: Option<f64>| v.is_none_or(|v| SECONDS.contains(&v));
        let kib =
            |v: Option<Kib>| v.is_none_or(|k| i64::try_from(k.0).is_ok_and(|k| KIB.contains(&k)));
        let times = [
            Some(self.waited_s),
            Some(self.ran_s),
            self.user_s,
            self.sys_s,
        ];
        self.time_ns.0 >= 0
            && times.into_iter().all(secs)
            && self.tick_share.is_none_or(|v| SHARE.contains(&v))
            && kib(self.mem_peak_kib)
            && kib(self.mem_sustained_kib)
            && self.mem_window_s.as_ref().is_none_or(in_window)
    }

    /// The record as compact JSON, its keys in the order of the fields.
    fn encode(&self) -> Vec<u8> {
        let text = |s: &str| serde_json::to_string(s).unwrap_or_default();
        let label = String::from_utf8_lossy(self.label.as_bytes());
        let mut kv = vec![
            ("time_ns", self.time_ns.0.to_string()),
            ("label", text(&label)),
            ("waited_s", self.waited_s.to_string()),
            ("ran_s", self.ran_s.to_string()),
        ];
        let s = |v: Option<f64>| v.map(|v| v.to_string());
        let k = |v: Option<Kib>| v.map(|k| k.0.to_string());
        let figures = [
            ("user_s", s(self.user_s)),
            ("sys_s", s(self.sys_s)),
            ("tick_share", s(self.tick_share)),
            ("mem_peak_kib", k(self.mem_peak_kib)),
            ("mem_sustained_kib", k(self.mem_sustained_kib)),
            ("mem_window_s", s(self.mem_window_s)),
        ];
        kv.extend(figures.into_iter().filter_map(|(k, v)| Some((k, v?))));
        if self.stops > 0 {
            kv.push(("stops", self.stops.to_string()));
        }
        kv.push(("exit", self.exit.to_string()));
        kv.push(("fail_open", text(&self.fail_open)));
        if self.container {
            kv.push(("container", "true".into()));
        }
        let kv: Vec<String> = kv.iter().map(|(k, v)| format!("\"{k}\":{v}")).collect();
        format!("{{{}}}", kv.join(",")).into_bytes()
    }

    /// The record as one line of at most `MAX_RUN_LINE` bytes, LF included, its fail-open reason
    /// shortened on a character boundary when that alone makes it fit. `None` for a record that
    /// cannot fit, or with a figure out of its range.
    fn line(&self) -> Option<Vec<u8>> {
        if !self.in_range() {
            return None;
        }
        let mut r = self.clone();
        loop {
            let mut b = r.encode();
            escape_json_line(&mut b);
            b.push(b'\n');
            if b.len() <= MAX_RUN_LINE {
                return Some(b);
            }
            if r.fail_open.is_empty() {
                return None;
            }
            // Drop at least the excess; escaping can make the next pass shorter than needed.
            let mut cut = r.fail_open.len().saturating_sub(b.len() - MAX_RUN_LINE);
            while !r.fail_open.is_char_boundary(cut) {
                cut -= 1;
            }
            r.fail_open.truncate(cut);
        }
    }
}

impl Store {
    /// Appends `r` to `log/runs.jsonl` with one `O_APPEND` write of at most 4 KiB, outside the
    /// section, recreating `log/` when a reset removed it. It never rotates: a caller that finds
    /// [`Store::run_log_needs_rotation`] rotates first, inside the section.
    pub fn append_run(&self, r: &RunRecord) -> Result<(), StateError> {
        let path = self.path.join(Entry::Log.row().name).join(RUN_LOG);
        let refused = "the run record is out of range, or does not fit 4096 bytes";
        let line = r.line().ok_or_else(|| Op::Write.at(&path, refused))?;
        let Some((f, _)) = self.open_log(RUN_LOG, true)? else {
            return Err(Op::Open.at(&path, "removed as it was created"));
        };
        match write_once(f.as_fd(), &line) {
            Ok(true) => Ok(()),
            Ok(false) => Err(Op::Write.at(&path, "a short write")),
            Err(e) => Err(Op::Write.at(&path, e)),
        }
    }

    /// The run log, the older generation first; a missing file is empty. A line that does not
    /// decode, or holds a value out of its range, is skipped and counted. Each generation is
    /// read from at most its last 16 MiB, from the first whole line in them.
    pub fn read_runs(&self) -> Result<(Vec<RunRecord>, usize), StateError> {
        let (mut runs, mut skipped) = (Vec::new(), 0);
        for name in [RUN_LOG_OLD, RUN_LOG] {
            let path = self.path.join(Entry::Log.row().name).join(name);
            let Some((mut f, Stat { size, .. })) = self.open_log(name, false)? else {
                continue;
            };
            // One byte before the bound, which says whether a line starts at it.
            let from = size.saturating_sub(MAX_READ + 1);
            let mut data = Vec::new();
            let read = f.seek(SeekFrom::Start(from));
            let read = read.and_then(|_| (&mut f).take(MAX_READ + 1).read_to_end(&mut data));
            read.map_err(|e| Op::Read.at(&path, e))?;
            let mut lines = data.split_inclusive(|&b| b == b'\n');
            if from > 0 {
                lines.next(); // the line the bound cuts is no line
            }
            for line in lines {
                match decode(line) {
                    Some(r) => runs.push(r),
                    None => skipped += 1,
                }
            }
        }
        Ok((runs, skipped))
    }

    /// [`Store::read_runs`]' records of `label` alone, read as a run reads them: a generation
    /// this thread read last for the same directory and label is read only from the end of its
    /// last whole line when it is the same file, no shorter, and within the bound. Bytes past the
    /// last LF, a torn line, are read again until a later append makes them a line.
    pub fn read_runs_of(&self, label: &Label) -> Result<Vec<RunRecord>, StateError> {
        let last = LAST.take().filter(|l| l.0 == self.path && l.1 == *label);
        let mut gens = last.map(|l| l.2).unwrap_or_default();
        let mut runs = Vec::new();
        for (name, kept) in [RUN_LOG_OLD, RUN_LOG].into_iter().zip(&mut gens) {
            let path = self.path.join(Entry::Log.row().name).join(name);
            let Some((mut f, st)) = self.open_log(name, false)? else {
                *kept = None;
                continue;
            };
            let from = st.size.saturating_sub(MAX_READ + 1);
            let same = |k: &Kept| k.ino == st.ino && k.end <= st.size && from == 0;
            let new = || Kept {
                ino: st.ino,
                end: from,
                runs: Vec::new(),
            };
            let k = kept.take().filter(same).unwrap_or_else(new);
            let k = kept.insert(k);
            let mut data = Vec::with_capacity(usize::try_from(st.size - k.end).unwrap_or(0));
            let read = f.seek(SeekFrom::Start(k.end));
            let read =
                read.and_then(|_| f.take(from + MAX_READ + 1 - k.end).read_to_end(&mut data));
            read.map_err(|e| Op::Read.at(&path, e))?;
            // The line the bound cuts is no line.
            let (mut cut, mut torn) = (from > 0, None);
            for line in data.split_inclusive(|&b| b == b'\n') {
                let r = (!std::mem::take(&mut cut)).then(|| decode_of(line, label));
                let r = r.flatten();
                if line.ends_with(b"\n") {
                    k.end += line.len() as u64;
                    k.runs.extend(r);
                } else {
                    torn = r;
                }
            }
            runs.extend(k.runs.iter().cloned().chain(torn));
        }
        LAST.set(Some((self.path.clone(), label.clone(), gens)));
        Ok(runs)
    }

    /// The log file `name` through the filesystem policy, and its status: for appending, created
    /// with `log/` when absent; for reading, `None` when absent.
    fn open_log(&self, name: &str, write: bool) -> Result<Option<(File, Stat)>, StateError> {
        for create_excl in [false, write, false] {
            let (append, mode) = (write, FILE_MODE);
            let how = OpenHow {
                write,
                create_excl,
                append,
                mode,
            };
            match self.open_entry(Entry::Log, OsStr::new(name), how) {
                Ok(o) => return Ok(Some((o.file, o.stat))),
                Err(Stray::State(e)) => return Err(e),
                Err(_) => {}
            }
        }
        Ok(None)
    }

    /// Whether `log/runs.jsonl` is at or above 10 MiB.
    pub fn run_log_needs_rotation(&self) -> bool {
        let d = self.existing_dir(Entry::Log).ok().flatten();
        let st = d.and_then(|d| d.stat_at(OsStr::new(RUN_LOG)).ok());
        st.is_some_and(|st| st.size >= ROTATE_RUN_LOG_AT)
    }
}

impl Section<'_> {
    /// Renames `log/runs.jsonl` to `runs.1.jsonl`, replacing the older generation, when it is
    /// still at or above 10 MiB.
    pub fn rotate_run_log(&self) -> Result<(), StateError> {
        self.rotate(Entry::Log, RUN_LOG, RUN_LOG_OLD, ROTATE_RUN_LOG_AT)
    }

    /// Renames the file `name` of the directory `e` to `old`, replacing the older generation,
    /// when it is at or above `bound` bytes; an absent directory or file rotates nothing.
    pub(crate) fn rotate(
        &self,
        e: Entry,
        name: &str,
        old: &str,
        bound: u64,
    ) -> Result<(), StateError> {
        let Some(d) = self.store.existing_dir(e)? else {
            return Ok(());
        };
        let dir = self.store.path.join(e.row().name);
        let (name, old) = (OsStr::new(name), OsStr::new(old));
        let st = match d.stat_at(name) {
            Err(e) if e.kind() == NotFound => return Ok(()),
            st => st.map_err(|e| Op::Lstat.at(&dir.join(name), e))?,
        };
        check(&dir.join(name), &st, false, ENTRY_CLOSED)?;
        if st.size < bound {
            return Ok(());
        }
        match d.stat_at(old) {
            Ok(st) => check(&dir.join(old), &st, false, ENTRY_CLOSED)?,
            Err(e) if e.kind() != NotFound => return Err(Op::Lstat.at(&dir.join(old), e)),
            Err(_) => {}
        }
        d.rename(name, old)
            .map_err(|e| Op::Rename.at(&dir.join(name), e))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::store::policy::tests::{Scratch, ok, open, state_error};
    use crate::store::section::tests::{WAIT, entered};
    use std::fs::OpenOptions;
    use std::path::PathBuf;

    /// The line of a record labelled `label`, as JSON spells it, with the keys `more`.
    fn line(label: &str, more: &str) -> String {
        format!(r#"{{"time_ns":1791720000000000000,"label":"{label}"{more}}}"#)
    }

    fn record(label: &str, more: &str) -> RunRecord {
        decode(line(label, more).as_bytes()).unwrap()
    }

    /// A record whose fail-open reason is `c` `n` times.
    fn failed(c: &str, n: usize) -> RunRecord {
        let mut r = record("x", "");
        r.fail_open = c.repeat(n);
        r
    }

    fn log(s: &Scratch, name: &str) -> PathBuf {
        s.state().join("log").join(name)
    }

    fn lines(s: &Scratch) -> Vec<String> {
        let body = std::fs::read_to_string(log(s, RUN_LOG)).unwrap();
        body.lines().map(String::from).collect()
    }

    fn set_len(s: &Scratch, len: u64) {
        let f = OpenOptions::new().write(true).open(log(s, RUN_LOG));
        f.unwrap().set_len(len).unwrap();
    }

    /// A line is at most 4 KiB, a long fail-open reason is cut to a valid prefix, and a record a
    /// reader would skip is not written. An append never rotates; the rotation at 10 MiB keeps
    /// one generation, and an append after a reset recreates `log/`. Mutations: write the line
    /// without checking its size; drop the writer's window check; rotate below 10 MiB; rotate
    /// inside the append.
    #[test]
    fn the_line_limit_and_rotation() {
        let s = Scratch::new();
        let store = open(&s);
        let (r, long) = (record(r"gate:unit\n\u001b[31mred", ""), failed("é", 4000));
        ok(store.append_run(&r));
        ok(store.append_run(&long));
        assert!(lines(&s).iter().all(|l| l.len() < MAX_RUN_LINE));
        let (runs, skipped) = ok(store.read_runs());
        assert_eq!((&runs[0], skipped), (&r, 0));
        let cut = &runs[1].fail_open;
        assert!(!cut.is_empty() && long.fail_open.starts_with(cut.as_str()));
        let (mut nan, mut wide) = (r.clone(), r.clone());
        (nan.ran_s, wide.mem_window_s) = (f64::NAN, Some(86_401.0));
        state_error(store.append_run(&nan));
        state_error(store.append_run(&wide));
        assert_eq!(lines(&s).len(), 2, "a refused record was written");

        let sec = entered(store.enter(WAIT));
        let old = log(&s, RUN_LOG_OLD);
        std::fs::write(&old, b"previous generation\n").unwrap();
        set_len(&s, ROTATE_RUN_LOG_AT - 1);
        assert!(!store.run_log_needs_rotation());
        ok(sec.rotate_run_log());
        set_len(&s, ROTATE_RUN_LOG_AT);
        ok(store.append_run(&r));
        assert!(store.run_log_needs_rotation(), "the append rotated");
        ok(sec.rotate_run_log());
        assert!(!log(&s, RUN_LOG).exists());
        assert!(old.metadata().unwrap().len() > ROTATE_RUN_LOG_AT);
        ok(store.append_run(&r));
        assert_eq!(lines(&s).len(), 1);
        drop(sec);
        std::fs::remove_dir_all(s.state().join("log")).unwrap();
        ok(store.append_run(&r));
        assert_eq!(lines(&s).len(), 1);
    }

    /// A known figure is written, a measured zero included, an unknown one never; `stops` only
    /// above 0 and `container` only when true, so a plain line is byte for byte the older one;
    /// every field reads back, the older generation first. Mutations: write `sys_s` 0 as
    /// unknown; write `stops` 0; drop a key; read runs.jsonl first.
    #[test]
    fn the_keys_and_the_generations() {
        let s = Scratch::new();
        let store = open(&s);
        assert_eq!(ok(store.read_runs()), (Vec::new(), 0));
        let plain = r#","waited_s":0,"ran_s":0,"exit":0,"fail_open":"""#;
        let full = r#","waited_s":1.5,"ran_s":12.25,"user_s":1.25,"sys_s":0,"tick_share":0.04,"mem_peak_kib":368640,"mem_sustained_kib":307200,"mem_window_s":280,"stops":2,"exit":1,"fail_open":"timeout","container":true"#;
        let want = [line("x", plain), line("y", full)];
        let (plain, full) = (record("x", plain), record("y", full));
        let mut long = full.clone();
        long.fail_open = "x".repeat(5000);
        for r in [&plain, &full, &long] {
            ok(store.append_run(r));
        }
        let got = lines(&s);
        assert_eq!(got[..2], want);
        let head = &got[1][..got[1].find("\"timeout\"").unwrap()];
        assert!(got[2].starts_with(&format!("{head}\"xxx")));
        assert_eq!(got[2].len() + 1, MAX_RUN_LINE);
        std::fs::rename(log(&s, RUN_LOG), log(&s, RUN_LOG_OLD)).unwrap();
        ok(store.append_run(&plain));
        let (runs, skipped) = ok(store.read_runs());
        assert_eq!((&runs[..2], skipped), (&[plain.clone(), full][..], 0));
        assert_eq!((runs.len(), &runs[3]), (4, &plain));
    }

    /// A shortest 17-digit double, as 1/11 is written, reads back as it was. Mutation: parse
    /// floats without serde_json's `float_roundtrip`, and it reads back one ulp off.
    #[test]
    fn a_17_digit_figure_reads_back() {
        let s = Scratch::new();
        let store = open(&s);
        let mut r = record("x", "");
        (r.ran_s, r.tick_share) = (1.0 / 11.0, Some(1.0 / 11.0));
        ok(store.append_run(&r));
        assert_eq!(ok(store.read_runs()), (vec![r], 0));
    }

    /// The fixture's line that does not decode and its cut line are skipped and counted, its old
    /// line is kept with its memory figures unknown, and every line with a value out of its range
    /// is skipped and counted. Mutation: accept the out-of-range line (`mem_peak_kib` at
    /// `i64::MAX` reads as a figure).
    #[test]
    fn malformed_and_out_of_range_lines_are_skipped_and_counted() {
        let s = Scratch::new();
        let store = open(&s);
        let dir = env!("CARGO_MANIFEST_DIR");
        let mut body = std::fs::read(format!("{dir}/tests/data/store/runs-malformed.jsonl"));
        let mut added = [
            r#","mem_peak_kib":9223372036854775807"#,
            r#","mem_sustained_kib":-1"#,
            r#","user_s":1e300"#,
            r#","tick_share":1.5"#,
            r#","stops":-1"#,
            r#","exit":4294967296"#,
            r#","waited_s":-0.5"#,
            r#","time_ns":-1"#,
        ]
        .map(|more| line("x", more))
        .to_vec();
        let pad = format!(r#","fail_open":"{}""#, "x".repeat(4096));
        added.extend([line(&"x".repeat(129), ""), line("x", &pad)]);
        // Unknown and out of range alike: a window outside (0, 86400] reads as none.
        added.push(line("x", r#","mem_window_s":0"#));
        let body = body.as_mut().unwrap();
        added
            .iter()
            .for_each(|l| body.extend(format!("{l}\n").bytes()));
        std::fs::create_dir(s.state().join("log")).unwrap();
        std::fs::write(log(&s, RUN_LOG), body).unwrap();
        let (runs, skipped) = ok(store.read_runs());
        assert_eq!((runs.len(), skipped), (2, 2 + added.len() - 1));
        let old = &runs[0];
        assert_eq!(old.label.as_bytes(), b"old:tests");
        let read = (old.waited_s, old.ran_s, old.user_s, old.mem_peak_kib);
        assert_eq!(read, (0.5, 10.0, Some(20.0), None));
        assert_eq!(runs[1].mem_window_s, None);
    }

    /// Lines appended at once from many threads are whole: every one decodes. Mutation: write the
    /// line in two writes.
    #[test]
    fn concurrent_appends_keep_lines_whole() {
        let s = Scratch::new();
        let store = open(&s);
        let r = failed("y", 3000);
        std::thread::scope(|t| {
            for _ in 0..8 {
                t.spawn(|| (0..50).for_each(|_| ok(store.append_run(&r))));
            }
        });
        assert_eq!(ok(store.read_runs()), (vec![r; 400], 0));
    }

    /// A run decodes whole only the lines that can be its label's, and a later read, by another
    /// `Store` of the same directory, only what was appended since: nothing when nothing was, and
    /// a torn last line again with what is appended to it. A replaced generation is read in full.
    /// Each read equals a whole read kept to the label. Mutations: decode every line whole; skip
    /// a line with a backslash; read the whole log at every read; keep a torn line's record; keep
    /// a generation of another inode.
    #[test]
    fn a_run_reads_only_what_its_label_has_not_read() {
        let s = Scratch::new();
        let store = open(&s);
        let x = Label::new(b"x".to_vec()).unwrap();
        let check = |more: &[&str], torn: &str, want: u32| {
            for l in more {
                ok(store.append_run(&record(l, "")));
            }
            let f = OpenOptions::new().append(true).open(log(&s, RUN_LOG));
            std::io::Write::write_all(&mut f.unwrap(), torn.as_bytes()).unwrap();
            DECODED.take();
            let got = ok(open(&s).read_runs_of(&x));
            assert_eq!(DECODED.take(), want);
            let all = ok(store.read_runs()).0.into_iter();
            assert_eq!(got, all.filter(|r| r.label == x).collect::<Vec<_>>());
        };
        check(&["x", "y", "z", "w"].repeat(10), "", 10);
        check(&[], "", 0);
        // A label spelled with an escape is decoded; the last line is torn.
        let more = format!("{}\n{}", line(r"\u0078", ""), line("x", ""));
        check(&["y", "x"], &more, 3);
        check(&["x"], "", 1); // the torn line and the next are one line, which does not decode
        std::fs::rename(log(&s, RUN_LOG), log(&s, RUN_LOG_OLD)).unwrap();
        // The new runs.jsonl is longer than the old one was.
        check(&["x", "y", "z", "w"].repeat(12), "", 25);
    }

    /// A generation larger than the bound is read from its end, from the first whole line.
    /// Mutation: read the whole file, which reads the oversized first line and skips it.
    #[test]
    fn a_read_is_bounded() {
        let s = Scratch::new();
        let store = open(&s);
        ok(store.append_run(&record("seed", "")));
        set_len(&s, MAX_READ + 4095);
        // The zeros run on into this line, which the bound cuts.
        ok(store.append_run(&failed("y", 4000)));
        let last = record("last", "");
        ok(store.append_run(&last));
        assert_eq!(ok(store.read_runs_of(&last.label)), vec![last.clone()]);
        assert_eq!(ok(store.read_runs()), (vec![last], 0));
    }
}
