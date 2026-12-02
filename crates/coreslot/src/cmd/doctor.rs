//! `coreslot doctor [--clear] [--reset]`: the state directory, its filesystem, its permissions,
//! its format, the configuration, the degraded record and the readings the watchdog stands on,
//! each checked and reported. `--clear` removes the degraded record; `--reset` recreates the
//! directory as this format when nothing in it is live (`Engine::reset` does the removing).

use std::io::ErrorKind::NotFound;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::Duration;

use coreslot_core::config::{self, paths::STATE_DIR_ENV};
use coreslot_core::engine::Engine;
use coreslot_core::engine::errors::Refusal;
use coreslot_core::engine::report::Snapshot;
use coreslot_core::errors::{Op, StateError};
use coreslot_core::memsample::{self, Reading, Sampler};
use coreslot_core::spec::{FORMAT, Mib, Pid, ProcRoot, Untrusted, format_mib};
use coreslot_core::store::degraded::DegradedRecord;
use coreslot_core::store::format::FormatState;
use coreslot_core::store::section::Busy;
use coreslot_core::wire::escape::escape_human;
use coreslot_sys::fs::{Dir, FsKind};

use crate::cli::DoctorOpts;
use crate::cmd::status::{degraded_since, unread};
use crate::exit::{ExitStatus, Io};
use crate::support::{RealClock, ignored_text, refusal, section_holder_text};
use crate::text::{duration_text, label_text, plural};

/// How long `--clear` waits to enter the admission section, as the Go client's side writes did.
const CLEAR_WAIT: Duration = Duration::from_secs(2);

/// Acts on `--clear` or `--reset`, then reports. Exits 1 when the report found a problem, else 3
/// while degraded mode is recorded, else 0; a refused clear or reset exits 75, and a state error
/// that keeps one from acting 1. A reset that went ahead exits 0 whatever the report after it finds.
pub fn run(opts: &DoctorOpts, io: &mut Io) -> ExitStatus {
    let mut reset = false;
    if opts.clear || opts.reset {
        match act(opts.reset, io) {
            Ok(done) => reset = done,
            Err(s) => return s,
        }
    }
    match report(io) {
        ExitStatus::DoctorProblem | ExitStatus::Degraded if reset => ExitStatus::Ok,
        s => s,
    }
}

/// `--reset` (which removes the degraded record too) or `--clear`: `Ok(true)` when a reset went
/// ahead, `Ok(false)` when the record was cleared or there was nothing to do, else the status the
/// command ends with, said on stderr.
fn act(reset: bool, io: &mut Io) -> Result<bool, ExitStatus> {
    let what = if reset {
        "doctor --reset"
    } else {
        "doctor --clear"
    };
    let opened = Engine::open_read_only();
    let unopened = |e| Refusal::DoctorState(StateError::Unopened(Box::new(e)));
    let opened = opened.map_err(|e| refusal(io, what, &unopened(e), None))?;
    let Some(engine) = opened else {
        // Nothing has run: there is nothing to clear or reset, and nothing to create.
        let said = match reset {
            true => "reset: nothing to reset, no state directory yet (nothing has run)",
            false => "clear: no degraded record",
        };
        return io.out(said).map(|()| false);
    };
    match reset {
        true => reset_dir(io, &engine),
        false => clear(io, &engine).map(|()| false),
    }
}

/// The reset, and what it removed and kept. One that could not remove every entry removed the
/// rest all the same and exits 1.
fn reset_dir(io: &mut Io, engine: &Engine) -> Result<bool, ExitStatus> {
    let what = "doctor --reset";
    let done = engine.reset();
    let done = done.map_err(|r| refusal(io, what, &r, Some(engine)))?;
    if let Some(e) = done.left.first() {
        let (removed, left) = (done.removed, done.left.len());
        let said = io.err(&format!(
            "coreslot: {what}: removed {removed} entries; {left} could not be removed: {}",
            escaped(&e.text())
        ));
        return Err(said.err().unwrap_or(ExitStatus::DoctorProblem));
    }
    let log = std::fs::read_dir(engine.store().path().join("log"));
    let kept = match log.is_ok_and(|mut d| d.next().is_some()) {
        true => "admit.lock, config.toml and the run log",
        false => "admit.lock and config.toml",
    };
    let removed = done.removed;
    let said = io.out(&format!(
        "reset: removed {removed} entries; kept {kept}; wrote FORMAT"
    ));
    said.map(|()| true)
}

/// Removes the degraded record inside the section. A `FORMAT` this client does not implement, or
/// a malformed one, keeps it (75, in doctor's own words, which point at the reset): a client never
/// writes into a directory whose format it has not understood. A state error that keeps it from
/// acting is a problem (1); a section held past its wait is not a state error (70).
fn clear(io: &mut Io, engine: &Engine) -> Result<(), ExitStatus> {
    let (what, st) = ("doctor --clear", engine.store());
    let failed = |io: &mut Io, e| refusal(io, what, &Refusal::DoctorState(e), Some(engine));
    let why = match st.read_format() {
        FormatState::Other(n) => Refusal::OtherFormat(n).text(),
        FormatState::Malformed(e @ StateError::MalformedFormat { .. }) => format!(
            "FORMAT is malformed ({}); `coreslot doctor --reset` rewrites it when nothing is live",
            e.text()
        ),
        FormatState::Malformed(e) => return Err(failed(io, e)),
        FormatState::Absent | FormatState::Ours => String::new(),
    };
    if !why.is_empty() {
        let said = io.err(&format!("coreslot: {what} refused: {}", escaped(&why)));
        return Err(said.err().unwrap_or(ExitStatus::Refusal));
    }
    if st.degraded().map_err(|e| failed(io, e))?.is_none() {
        return io.out("clear: no degraded record");
    }
    let sec = match st.enter(CLEAR_WAIT) {
        Ok(sec) => sec,
        Err(Busy::State(e)) => return Err(failed(io, e)),
        Err(Busy::OtherFormat(n)) => {
            return Err(refusal(io, what, &Refusal::OtherFormat(n), Some(engine)));
        }
        Err(Busy::Held) => {
            let held = "cannot enter the admission section: another client held it for 2s";
            let said = io.err(&format!("coreslot: {what}: {held}"));
            return Err(said.err().unwrap_or(ExitStatus::Internal));
        }
    };
    let cleared = sec.clear_degraded();
    drop(sec);
    cleared.map_err(|e| failed(io, e))?;
    io.out("clear: removed the degraded record")
}

/// The report's lines, and how many of them are problems.
#[derive(Default)]
struct Findings {
    lines: Vec<String>,
    problems: usize,
}

impl Findings {
    fn line(&mut self, l: impl Into<String>) {
        self.lines.push(l.into());
    }

    fn problem(&mut self, l: impl AsRef<str>) {
        self.problems += 1;
        self.line(format!("PROBLEM: {}", l.as_ref()));
    }

    fn check(&mut self, name: &str, readable: bool) {
        match readable {
            true => self.line(format!("reading {name}: readable")),
            false => self.problem(format!("reading {name}: cannot be read")),
        }
    }
}

/// Prints the findings and gives doctor's status for them.
fn report(io: &mut Io) -> ExitStatus {
    let mut f = Findings::default();
    let status = findings(&mut f);
    io.out(&f.lines.join("\n")).map_or_else(|s| s, |()| status)
}

/// Checks the state directory, line by line, as the reference client does.
fn findings(f: &mut Findings) -> ExitStatus {
    let paths = match config::paths() {
        Ok(p) => p,
        Err(e) => {
            f.problem(format!("state directory: {}", escaped(&e.text())));
            return ExitStatus::DoctorProblem;
        }
    };
    let overridden = std::env::var_os(STATE_DIR_ENV).is_some_and(|v| !v.is_empty());
    let source = if overridden {
        STATE_DIR_ENV
    } else {
        "default location"
    };
    f.line(format!(
        "state directory: {} ({source})",
        paths.location_text()
    ));
    if missing(&paths.state_dir) {
        f.line("no state directory yet (nothing has run)");
    }
    let refused_fs = filesystem(&paths.state_dir).err();
    match &refused_fs {
        Some(e) => f.problem(format!("filesystem: {}", escaped(&e.text()))),
        None => f.line("filesystem: host-local"),
    }
    let (clock, mut sampler) = (|| RealClock.now(), Sampler::new());
    let read = Engine::open_read_only().and_then(|e| match e {
        Some(e) => e.snapshot(Some(&mut sampler), clock).map(|s| (s, true)),
        None => Ok((unread(&paths, clock()), false)),
    });
    let cfg_path = path_text(&paths.config_file);
    let (snap, exists) = match read {
        Ok(read) => read,
        Err(_) if refused_fs.is_some() => {
            f.line("permissions: not checked (the filesystem is refused)");
            f.line(format!("configuration: {cfg_path} (not checked)"));
            return problems(f).unwrap_or(ExitStatus::DoctorProblem);
        }
        Err(e) => {
            f.problem(permissions_problem(&e, &paths.state_dir));
            f.line(format!("configuration: {cfg_path} (not checked)"));
            return problems(f).unwrap_or(ExitStatus::DoctorProblem);
        }
    };
    f.line(match exists {
        true => {
            "permissions: every entry of the layout is the user's, a regular file or \
                 directory, not group- or world-writable"
        }
        false => "permissions: nothing to check yet",
    });
    match &snap.format {
        FormatState::Malformed(e) => f.problem(format!(
            "format: FORMAT is malformed ({}); `coreslot doctor --reset` rewrites it when nothing \
             is live",
            escaped(&e.text())
        )),
        FormatState::Other(n) => f.problem(format!(
            "format: {n}, which this client does not implement; runs fail open until `coreslot \
             doctor --reset`"
        )),
        FormatState::Absent => {
            f.line(format!(
                "format: FORMAT not written yet (the first client writes {FORMAT})"
            ));
        }
        FormatState::Ours => f.line(format!("format: {FORMAT}")),
    }
    match &snap.config_error {
        // The file's own error already names it ("configuration <path>: ..."), so it takes no
        // second label; any other reason (the machine's memory, say) keeps the label.
        Some(e) if e.starts_with("configuration ") => f.problem(escaped(e)),
        Some(e) => f.problem(format!("configuration: {}", escaped(e))),
        None => {
            let state = match missing(&paths.config_file) {
                true => "absent, the defaults apply",
                false => "present",
            };
            f.line(format!("configuration: {cfg_path} ({state})"));
            if let Some(m) = snap.mem.as_ref().filter(|m| m.headroom.is_some()) {
                let free = Mib(u64::try_from(m.room.unwrap_or(0)).unwrap_or(0));
                let (reserved, free) = (format_mib(m.reserved), format_mib(free));
                f.line(format!("mem: reserved {reserved}, free {free}"));
            }
            f.line(match config::read(&paths).is_ok_and(|c| c.telemetry) {
                true => "local record: on, for runs started from now on",
                false => {
                    "local record: off (`enabled = true` in [telemetry] turns it on; \
                          anything else is off)"
                }
            });
        }
    }
    let fix = "`coreslot doctor --clear` removes";
    f.line(match &snap.degraded {
        None => "degraded: no".into(),
        Some(DegradedRecord::Malformed) => {
            format!("degraded: recorded, the record is unreadable; {fix} it")
        }
        Some(DegradedRecord::Read(d)) => {
            format!("degraded: {}; {fix} the record", degraded_since(d))
        }
    });
    readings(f, &snap, &mut sampler);
    if snap.section.held {
        let holder = section_holder_text(&snap.section, snap.now.wall);
        f.line(format!("admission section: {holder}"));
    }
    for h in snap.holds.iter().filter(|h| h.owner_exited == Some(true)) {
        // A designed state, not a problem: the command keeps its inherited grant.
        f.line(format!(
            "note: a hold whose owner exited is held by a descendant ({}, pid {}); its \
             reservation frees when that process exits",
            label_text(&h.label),
            h.pid.get()
        ));
    }
    let ignored = ignored_text(&snap.ignored);
    if !ignored.is_empty() {
        f.line(format!(
            "note: ignored entries (malformed or stray, never trusted or removed): {ignored}"
        ));
    }
    match problems(f) {
        Some(s) => s,
        None if snap.degraded.is_some() => ExitStatus::Degraded,
        None => {
            f.line("no problems found");
            ExitStatus::Ok
        }
    }
}

/// With a problem found, the line that counts them and status 1.
fn problems(f: &mut Findings) -> Option<ExitStatus> {
    let n = f.problems;
    (n > 0).then(|| {
        f.line(format!("{n} {} found", plural(n, "problem", "problems")));
        ExitStatus::DoctorProblem
    })
}

/// Whether each reading the watchdog stands on can be read, and the age of the newest machine
/// sample. A reading the platform may lack (page wait, PSI) is not a problem.
fn readings(f: &mut Findings, snap: &Snapshot, sampler: &mut Sampler) {
    let host = memsample::read_host();
    f.check("of paging counters, swap and clocks", host.is_some());
    f.check("of free memory", memsample::headroom().is_some());
    let me = Pid::new(std::process::id().into());
    let root = me.map(|pid| ProcRoot {
        pid,
        start: snap.now.wall,
    });
    let tree = match root.map(|r| sampler.tree(r)) {
        Some(Reading::Measured(t)) => Some(t),
        _ => None,
    };
    f.check("of process times", tree.is_some());
    let own = tree
        .as_ref()
        .and_then(|t| t.times.iter().find(|p| Some(p.0) == me));
    if tree.is_some() && own.is_none_or(|p| p.1.page_wait_ns.is_none()) {
        f.line("reading of page wait: not reported by this system (optional)");
    }
    if cfg!(target_os = "linux") && host.is_none_or(|h| h.psi_some_us.is_none()) {
        f.line("reading of memory pressure (PSI): not reported by this kernel (optional)");
    }
    let (w, now) = (&snap.watch, snap.now.wall.0);
    f.line(match w.sampled_ns.0 {
        0 => "newest machine sample: none yet (no job has run)".into(),
        at => {
            let age = Duration::from_nanos(u64::try_from(now.saturating_sub(at)).unwrap_or(0));
            let (age, level) = (duration_text(age), w.level.name());
            format!("newest machine sample: {age} old, level {level}")
        }
    });
}

/// Whether nothing is at `p`.
fn missing(p: &Path) -> bool {
    matches!(std::fs::symlink_metadata(p), Err(e) if e.kind() == NotFound)
}

/// The state directory's filesystem, or where it is missing that of its nearest existing ancestor,
/// which it would be created on: host-local, or the state error that refuses it.
fn filesystem(dir: &Path) -> Result<(), StateError> {
    let base = dir
        .ancestors()
        .find(|a| a.exists())
        .unwrap_or(Path::new("/"));
    let path = base.as_os_str().as_bytes().to_vec();
    match Dir::open(&base.join(".")).and_then(|d| d.fs_kind()) {
        Ok(FsKind::Local) => Ok(()),
        Ok(FsKind::Refused(kind)) => Err(StateError::RefusedFilesystem { path, kind }),
        Err(e) => Err(Op::Statfs.at(base, e)),
    }
}

/// The state error that kept the directory from being read. A state directory open to group or
/// others is named with the `chmod` that closes it.
fn permissions_problem(e: &StateError, dir: &Path) -> String {
    let fix = match e {
        StateError::Mode { path, .. } if path.as_slice() == dir.as_os_str().as_bytes() => {
            // No backslash: the terminal's escaping would double it.
            let quoted = String::from_utf8_lossy(path).replace('\'', r#"'"'"'"#);
            format!("; `chmod go= '{quoted}'` fixes it")
        }
        _ => String::new(),
    };
    escaped(&format!(
        "permissions and layout: state error: {}{fix}",
        e.text()
    ))
}

fn escaped(text: &str) -> String {
    escape_human(&Untrusted::new(text.as_bytes().to_vec()))
}

fn path_text(p: &Path) -> String {
    escape_human(&Untrusted::new(p.as_os_str().as_bytes().to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A state directory open to group or others is named with the `chmod` that closes it, its
    /// path quoted for a shell and escaped for a terminal; the same mode on an entry below it,
    /// or another error, names none. Mutation: give the `chmod` for every mode error, and the
    /// entry row reddens.
    #[test]
    fn the_chmod_closes_the_state_directory_alone() {
        let mode = |p: &str| StateError::Mode {
            path: p.as_bytes().to_vec(),
            mode: 0o750,
        };
        let dir = Path::new("/s/it's\x1b");
        let rows = [
            permissions_problem(&mode("/s/it's\x1b"), dir),
            permissions_problem(&mode("/s/it's\x1b/log"), dir),
        ];
        assert_eq!(
            rows,
            [
                "permissions and layout: state error: /s/it's\\\\x1b is open to group or \
                 others (mode 0750); `chmod go= '/s/it'\"'\"'s\\x1b'` fixes it",
                "permissions and layout: state error: /s/it's\\\\x1b/log is open to group \
                 or others (mode 0750)",
            ]
        );
    }
}
