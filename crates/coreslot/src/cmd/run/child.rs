//! A run's command: its start through the spawn primitive, and the wait for its end in the run's
//! event loop.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::fd::BorrowedFd;
use std::path::Path;
use std::time::Duration;

use coreslot_core::spec::Untrusted;
use coreslot_core::wire::escape::escape_human;
use coreslot_sys::event::{Event, EventLoop};
use coreslot_sys::spawn::{Child, Exit, Group, Search, SpawnError, SpawnSpec};

use super::signals;
use crate::exit::ExitStatus;

/// How often a run looks for its command's end when its event loop cannot report it.
const POLL: Duration = Duration::from_millis(100);

/// What every start of a run's command shares.
pub struct Launch<'a> {
    /// The command and its arguments, as given.
    pub argv: &'a [OsString],
    /// Whether the run raises its OOM score before the start: not for a `no_restart` label, a
    /// container command or `--restart=no`.
    pub oom: bool,
    /// The inherited descriptor 3 the run kept: a pass-through's parent hold, or one that is not
    /// a regular file. The command gets it when the run has no hold of its own to give.
    pub kept: Option<BorrowedFd<'a>>,
    /// Whether the command stays in the run's process group whatever its stdin: a
    /// pass-through's, so that a stop round's kill of its parent's command's group reaches it.
    pub same_group: bool,
    /// The loop the run waits in, for its grant and then for its command.
    pub events: EventLoop,
    /// `--run-dir`: where each start writes `pgid`, and the run its `verdict`.
    pub run_dir: Option<&'a Path>,
    /// The command started at least once.
    pub started: bool,
    /// The name of the refusal that ended the run, for its verdict.
    pub why: Option<&'static str>,
}

/// A command that did not start: the run's status, and the notice that says why.
pub struct NotStarted {
    pub status: ExitStatus,
    pub notice: String,
}

/// Starts the command of `launch` with the environment `env` and `at3` at its descriptor 3, in a
/// process group of its own unless `terminal`: stdin is the terminal whose foreground group is
/// the run's, or the run passes through.
/// Every other descriptor the run inherited without close-on-exec is the command's too; the run's
/// own are all close-on-exec. A program named without a slash is looked up in the run's `PATH`,
/// and one found only through a relative entry is not run.
pub fn start(
    launch: &Launch<'_>,
    env: &[(OsString, OsString)],
    at3: Option<BorrowedFd<'_>>,
    terminal: bool,
) -> Result<Child, NotStarted> {
    let Some((program, args)) = launch.argv.split_first() else {
        let notice = "coreslot: cannot run the command: there is none".to_owned();
        let status = ExitStatus::Internal;
        return Err(NotStarted { status, notice });
    };
    if launch.oom {
        raise_oom_score();
    }
    let pass: Vec<(i32, BorrowedFd<'_>)> = at3.into_iter().map(|fd| (3, fd)).collect();
    let group = match terminal {
        true => Group::Callers,
        false => Group::Own,
    };
    let spec = SpawnSpec {
        program,
        args,
        env,
        pass: &pass,
        group,
        close_others: false,
        search: Search::NoRelativeEntries,
    };
    Child::spawn(&spec).map_err(|e| not_started(program, e))
}

/// The status and notice of `program` that could not start for `e`, with Go's texts: 127 for a
/// program not found, 126 for one not executable, and 70 for one found only through a relative
/// `PATH` entry or any other failure.
fn not_started(program: &OsStr, e: SpawnError) -> NotStarted {
    let bytes = program.as_encoded_bytes();
    let name = escape_human(&Untrusted::new(bytes.to_vec()));
    let (status, why) = match e {
        SpawnError::NotFound if !bytes.contains(&b'/') => (
            ExitStatus::NotFound,
            format!("exec: \"{name}\": executable file not found in $PATH"),
        ),
        SpawnError::NotFound => (
            ExitStatus::NotFound,
            format!("fork/exec {name}: no such file or directory"),
        ),
        SpawnError::NotExecutable => (
            ExitStatus::NotExecutable,
            format!("fork/exec {name}: permission denied"),
        ),
        SpawnError::RelativePathEntry => (
            ExitStatus::Internal,
            format!("exec: \"{name}\": cannot run executable found relative to current directory"),
        ),
        SpawnError::Other(e) => (ExitStatus::Internal, format!("fork/exec {name}: {e}")),
    };
    let notice = format!("coreslot: cannot run {name}: {why}");
    NotStarted { status, notice }
}

/// Waits in `events` for `child` to end, and returns its exit code, or 128 and the signal that
/// ended it. A signal the run receives meanwhile is relayed to the command, or stops the run, in
/// terminal mode when `terminal`, and each period of the run's timer goes to `tick`. Where the
/// loop cannot report the command's end, the run looks for it every 100 ms.
pub fn supervise(
    child: &Child,
    events: &mut EventLoop,
    terminal: bool,
    tick: &mut dyn FnMut(&Child),
) -> ExitStatus {
    let mut watched = events.watch_child(child.pid()).is_ok();
    loop {
        match child.try_reap() {
            Ok(Some((Exit::Code(code), _))) => return ExitStatus::Child(code),
            Ok(Some((Exit::Signal(sig), _))) => return ExitStatus::ChildSignal(sig),
            Ok(None) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return ExitStatus::Internal,
        }
        match events.wait((!watched).then_some(POLL)) {
            Ok(Some(Event::Signal(sig))) => signals::while_running(child, sig, terminal),
            Ok(Some(Event::Timer)) => tick(child),
            // The exit is reported once; a reap that does not find it yet looks again.
            Ok(Some(Event::ChildExited)) => watched = false,
            // A run watches no descriptor.
            Ok(None | Some(Event::Readable(_))) => {}
            Err(_) => std::thread::sleep(POLL),
        }
    }
}

/// Raises this process's `oom_score_adj` to 500, never lowering a higher one, before the command
/// starts and inherits it: the kernel's out-of-memory kill then takes a coreslot job rather than
/// the desktop. A score it cannot read or write stays as it is.
#[cfg(target_os = "linux")]
fn raise_oom_score() {
    const PATH: &str = "/proc/self/oom_score_adj";
    const SCORE: i32 = 500;
    let now = std::fs::read_to_string(PATH).ok();
    if now.and_then(|s| s.trim().parse::<i32>().ok()) >= Some(SCORE) {
        return;
    }
    let _ = std::fs::write(PATH, SCORE.to_string());
}

/// macOS has no OOM score.
#[cfg(not(target_os = "linux"))]
fn raise_oom_score() {}
