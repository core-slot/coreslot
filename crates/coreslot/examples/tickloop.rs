//! A wrapper's steady-state work, without admission, so that its cost can be measured: one hold
//! published for itself, the command started through the spawn primitive, then each second the
//! command's tree sampled and the hold rewritten, and every second tick the section entered, the
//! watch state read, a host sample taken and the watch state written, and one line of a
//! sample's size appended to a file in the state directory. One thread and its event loop;
//! SIGTERM is relayed to the command, and the hold is released once the command has exited.
//!
//! ```text
//! CORESLOT_STATE_DIR=/absolute/dir tickloop -- PROGRAM [ARG...]
//! ```
//!
//! It exits with the command's status (128 + the signal's number for a command a signal ended)
//! and prints on standard error how many times it rewrote the hold.

use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::os::fd::AsFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use coreslot_core::memsample::{self, Reading, Sampler};
use coreslot_core::spec::{Label, MAX_NEED_MIB, Mib, Ns, Pid, ProcRoot, WallNs};
use coreslot_core::store::Store;
use coreslot_core::store::publish::HoldLock;
use coreslot_core::store::section::{Busy, Section};
use coreslot_core::wire::bodies::Hold;
use coreslot_sys::event::{Event, EventLoop};
use coreslot_sys::fs::write_once;
use coreslot_sys::spawn::{Child, Exit, Group, Search, SpawnSpec};

/// SIGTERM's number, the same on macOS and Linux.
const SIGTERM: i32 = 15;
/// How long an entry into the section may wait.
const BOUND: Duration = Duration::from_secs(5);
/// The file the per-sample line is appended to, in the state directory.
const LOG: &str = "tickloop.log";

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("tickloop: {e}");
            ExitCode::from(70)
        }
    }
}

fn run() -> Result<u8, String> {
    let mut argv: Vec<OsString> = std::env::args_os().skip(1).collect();
    if argv.first().is_some_and(|a| a == "--") {
        argv.remove(0);
    }
    let Some((program, args)) = argv.split_first() else {
        return Err("usage: tickloop -- PROGRAM [ARG...]".to_owned());
    };
    let dir = std::env::var_os("CORESLOT_STATE_DIR").ok_or("CORESLOT_STATE_DIR is not set")?;
    let store = Store::open(Path::new(&dir)).map_err(|e| e.text())?;
    let mut hold = own_hold(&store)?;
    let (_, lock) = enter(&store)?.publish_hold(&hold).map_err(|e| e.text())?;
    let ran = supervise(&store, &lock, &mut hold, program, args);
    let released = enter(&store).and_then(|s| lock.release(&s).map_err(|e| e.text()));
    let (exit, rewrites) = ran?;
    released?;
    eprintln!("tickloop: rewrites {rewrites}");
    Ok(match exit {
        Exit::Code(c) => u8::try_from(c).unwrap_or(70),
        Exit::Signal(s) => u8::try_from(s).map_or(70, |s| s.saturating_add(128)),
    })
}

/// This process's hold, as a run would publish it once admitted.
fn own_hold(store: &Store) -> Result<Hold, String> {
    let pid = Pid::new(i64::from(std::process::id())).ok_or("no pid")?;
    let now = store.now_ns();
    Ok(Hold {
        label: Label::new(b"tickloop".to_vec()).map_err(|_| "the label is refused")?,
        pid,
        start_ns: now,
        arrival_ns: now,
        need: Mib(64),
        typical_s: 0,
        stops: 0,
        footprint: Mib(0),
        d_user_ns: Ns(0),
        d_sys_ns: Ns(0),
        d_page_wait_ns: Ns(0),
        normal_share: 0.0,
        sampled_ns: WallNs(0),
        victim: false,
        learned: false,
        child_exited: false,
        cpu_ns: Ns(0),
        typical_cpu_s: 0.0,
        stall_ewma: 0.0,
        container: false,
        no_cpu_s: 0,
        asked: Mib(0),
        trimmed: false,
        target: None,
        forced: false,
        pool_from: None,
    })
}

fn enter(store: &Store) -> Result<Section<'_>, String> {
    store.enter(BOUND).map_err(|b| match b {
        Busy::Held => "the section stayed held".to_owned(),
        Busy::OtherFormat(n) => format!("the state directory is in format {n}"),
        Busy::State(e) => e.text(),
    })
}

/// Starts the command and does the wrapper's work until it has exited and is reaped: its exit
/// and the number of rewrites made.
fn supervise(
    store: &Store,
    lock: &HoldLock,
    hold: &mut Hold,
    program: &OsString,
    args: &[OsString],
) -> Result<(Exit, u64), String> {
    let mut events = EventLoop::new(&[SIGTERM]).map_err(io("the event loop"))?;
    let env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    let started = store.now_ns();
    let child = Child::spawn(&SpawnSpec {
        program,
        args,
        env: &env,
        pass: &[],
        group: Group::Own,
        close_others: false,
        search: Search::NoRelativeEntries,
    })
    .map_err(|e| format!("cannot start the command: {e:?}"))?;
    events.watch_child(child.pid()).map_err(io("watch"))?;
    events
        .arm_timer(Duration::from_secs(1))
        .map_err(io("timer"))?;
    let pid = Pid::new(i64::from(child.pid())).ok_or("no pid")?;
    let mut log = OpenOptions::new();
    let log = log.append(true).create(true).mode(0o600);
    let log = log.open(store.path().join(LOG)).map_err(io(LOG))?;
    let (mut sampler, mut second, mut rewrites) = (Sampler::new(), false, 0u64);
    loop {
        match events.wait(None).map_err(io("wait"))? {
            Some(Event::Timer) => {
                let root = ProcRoot {
                    pid,
                    start: started,
                };
                match sample(store, lock, &mut sampler, root, hold) {
                    Ok(true) => rewrites += 1,
                    Ok(false) => {}
                    Err(e) => eprintln!("tickloop: {e}"),
                }
                second = !second;
                if second && let Err(e) = share(store, &log, hold) {
                    eprintln!("tickloop: {e}");
                }
            }
            Some(Event::Signal(sig)) => {
                child.signal(sig).map_err(io("relay"))?;
            }
            Some(Event::ChildExited | Event::Readable(_)) | None => {}
        }
        if let Some((exit, _)) = child.try_reap().map_err(io("reap"))? {
            return Ok((exit, rewrites));
        }
    }
}

fn io(what: &'static str) -> impl Fn(std::io::Error) -> String {
    move |e| format!("{what}: {e}")
}

/// Measures the command's tree and rewrites the hold with it; `false` when the tree was not
/// measured and nothing was written.
fn sample(
    store: &Store,
    lock: &HoldLock,
    sampler: &mut Sampler,
    root: ProcRoot,
    hold: &mut Hold,
) -> Result<bool, String> {
    let Reading::Measured(tree) = sampler.tree(root) else {
        return Ok(false);
    };
    let cpu = tree
        .times
        .iter()
        .map(|(_, t)| t.user_ns.saturating_add(t.sys_ns));
    hold.cpu_ns = Ns(cpu.fold(0, u64::saturating_add));
    hold.footprint = Mib(tree.footprint.0.min(MAX_NEED_MIB));
    hold.sampled_ns = store.now_ns();
    lock.rewrite(store, hold).map_err(|e| e.text())?;
    Ok(true)
}

/// The shared work of every second tick: the watch state read and written back with a host
/// sample inside the section, and one line appended.
fn share(store: &Store, log: &File, hold: &Hold) -> Result<(), String> {
    let sec = enter(store)?;
    let mut w = store.read_watch();
    w.sample = memsample::read_host();
    w.sampled_ns = store.now_ns();
    sec.write_watch(&w).map_err(|e| e.text())?;
    drop(sec);
    let s = w.sample.ok_or("no host sample")?;
    let line = format!(
        "{} decomp={} swap_ins={} swap_used_mib={} swap_free_mib={} footprint_mib={}\n",
        w.sampled_ns.0, s.decomp, s.swap_ins, s.swap_used.0, s.swap_free.0, hold.footprint.0
    );
    match write_once(log.as_fd(), line.as_bytes()) {
        Ok(true) => Ok(()),
        Ok(false) => Err(format!("{LOG}: the line was written in part")),
        Err(e) => Err(format!("{LOG}: {e}")),
    }
}
