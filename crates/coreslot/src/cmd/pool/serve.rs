//! `coreslot pool-serve`: the peer's end of an offer or stage session. An offer it can take
//! starts the run's proxy, which waits in this machine's queue, and what the proxy reports goes
//! back as marked lines until it ends or the home's lease does.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, PipeReader, PipeWriter, Read};
use std::os::fd::AsFd;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use coreslot_core::config;
use coreslot_sys::event::{Event, EventLoop};
use coreslot_sys::spawn::{Child, Exit, Group, Search, SpawnSpec, kill_group};
use serde_json::Value;

use super::corner::{Corner, class};
use super::offer::answer_offer;
use super::wire::{LINE_MAX, OfferRequest, POOL, PeerEvent, marked};
use crate::cmd::run::signals::SIGTERM;
use crate::exit::{ExitStatus, Io};
use crate::support::RealClock;

/// A request that stops this long between two bytes ends the session; so does a home this long
/// silent on the wall clock, which goes on while the machine sleeps: the lease.
const SILENCE: Duration = Duration::from_secs(30);
/// How long after the lease's SIGTERM the command's group gets SIGKILL.
const GRACE: Duration = Duration::from_secs(5);
const SIGKILL: i32 = 9;
/// The argv before the command of a label with `prepare`, fixed when the offer is answered: it
/// unsets `CORESLOT_POOL_RUN_DIR`, set for it alone, and `exec`s the command.
const GO_WRAPPER: &str = "unset CORESLOT_POOL_RUN_DIR; exec \"$@\"";

/// Reads the request, evicts what has aged in the corner, and answers in one line marked with
/// the request's nonce; an eligible offer goes on with its proxy. A request without a nonce
/// cannot be answered: that is said on stderr, 64.
pub fn run(io: &mut Io) -> ExitStatus {
    let line = read_line();
    let value: Value = (line.as_deref().ok())
        .and_then(|line| serde_json::from_slice(line).ok())
        .unwrap_or_default();
    let Some(nonce) = value["nonce"].as_str().map(String::from) else {
        let why = line.map_or_else(|e| e.to_string(), |_| "the request has no nonce".into());
        let said = io.err(&format!("coreslot: pool-serve: {why}"));
        return said.map_or_else(|s| s, |()| ExitStatus::Usage);
    };
    let Ok(paths) = config::paths() else {
        return say(io, &nonce, &withdrawn("state"));
    };
    let corner = Corner::new(&paths.state_dir);
    if let Err(e) = corner.evict(SystemTime::now()) {
        let _ = io.err(&format!("coreslot: pool-serve: eviction: {e}"));
    }
    let (event, req) = answer(value, &corner);
    match (say(io, &nonce, &event), event, req) {
        (ExitStatus::Ok, PeerEvent::Offer { eligible: true, .. }, Some(req)) => {
            offered(io, &nonce, &req, &corner)
        }
        (said, ..) => said,
    }
}

/// The pool number first, so that a request of another protocol is told so whatever its keys.
fn answer(value: Value, corner: &Corner) -> (PeerEvent, Option<OfferRequest>) {
    if value["pool"] != POOL {
        return (withdrawn("protocol"), None);
    }
    match serde_json::from_value::<OfferRequest>(value) {
        Err(_) => (withdrawn("invalid"), None),
        Ok(req) if req.stage => (withdrawn("stage"), None),
        Ok(req) => match answer_offer(&req, corner) {
            Ok(event) | Err(event) => (event, Some(req)),
        },
    }
}

fn withdrawn(why: &str) -> PeerEvent {
    PeerEvent::Withdrawn { why: why.into() }
}

/// `event` in one line marked with `nonce`.
fn say(io: &mut Io, nonce: &str, event: &PeerEvent) -> ExitStatus {
    let json = serde_json::to_vec(event).unwrap_or_default();
    let line = String::from_utf8_lossy(&marked(nonce, &json)).into_owned();
    io.out(line.trim_end())
        .map_or_else(|s| s, |()| ExitStatus::Ok)
}

/// Starts the proxy of `req` in a run directory of its own and relays its reports. When it exits
/// before a start it is `withdrawn`, by the name its verdict gives; when the lease ends first,
/// the proxy and its group are ended and nothing more is said.
fn offered(io: &mut Io, nonce: &str, req: &OfferRequest, corner: &Corner) -> ExitStatus {
    let run = corner.run_dir();
    let started = run.and_then(|run| Ok((proxy(req, &run.path)?, run)));
    let Ok(((child, from, to), run)) = started else {
        return say(io, nonce, &withdrawn("state"));
    };
    let key = req.key.as_deref();
    let class = class(req.prepare.as_deref());
    let prepared = || key.is_some_and(|key| corner.prepared(&req.repo, &class, key));
    let mut reports = Reports {
        from: Some(from),
        line: Vec::new(),
    };
    let lapsed = watch(io, nonce, &child, &mut reports, &prepared).unwrap_or(true);
    // Before a start the proxy releases its hold quietly at the end of its 4.
    drop(to);
    let killed = matches!(child.try_reap(), Ok(Some((Exit::Signal(_), _))));
    if lapsed || killed {
        end_group(&child, &run.path);
    }
    if lapsed {
        return ExitStatus::Ok;
    }
    while reports.from.is_some() {
        reports.read(io, nonce, &prepared);
    }
    let verdict = std::fs::read_to_string(run.path.join("verdict")).unwrap_or_default();
    let why = verdict.split_whitespace().nth(2).unwrap_or("state");
    say(io, nonce, &withdrawn(why))
}

/// Starts `coreslot run` as the proxy of `req`, waiting here at the home's arrival, in a group of
/// its own, with stdin `/dev/null`, the session's stdout and stderr, and this environment: the
/// pipe from its 3, what it reports, and the pipe to its 4, the start line's.
fn proxy(req: &OfferRequest, run: &Path) -> io::Result<(Child, PipeReader, PipeWriter)> {
    // Each word as `answer_offer` checked it: a name of the pool's grammar, a number, `yes` or `no`.
    let (from, age, restart) = (&req.caller, req.age_ms, &req.restart);
    let head = format!("run --from={from} --age={age} --await --strict --restart={restart}");
    let mut args: Vec<OsString> = head.split(' ').map(OsString::from).collect();
    args.extend(["--run-dir".into(), run.into()]);
    args.extend(req.mem_mib.map(|n| format!("--mem={n}M").into()));
    args.extend(req.timeout_s.map(|s| format!("--timeout={s}s").into()));
    args.extend(["--label", &req.label, "--"].map(OsString::from));
    let mut env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    if req.prepare.is_some() {
        args.extend(["/bin/sh", "-c", GO_WRAPPER, "sh"].map(OsString::from));
        env.push(("CORESLOT_POOL_RUN_DIR".into(), run.into()));
    }
    args.extend(req.argv.iter().map(OsString::from));
    let ((from, to_3), (from_4, to)) = (io::pipe()?, io::pipe()?);
    let (null, exe) = (File::open("/dev/null")?, std::env::current_exe()?);
    let (out, err) = (io::stdout(), io::stderr());
    let child = Child::spawn(&SpawnSpec {
        program: exe.as_os_str(),
        args: &args,
        env: &env,
        pass: &[
            (0, null.as_fd()),
            (1, out.as_fd()),
            (2, err.as_fd()),
            (3, to_3.as_fd()),
            (4, from_4.as_fd()),
        ],
        group: Group::Own,
        close_others: true,
        search: Search::NoRelativeEntries,
    });
    let child = child.map_err(|_| io::Error::from(io::ErrorKind::NotFound))?;
    Ok((child, from, to))
}

/// Relays the proxy's reports until it exits, `false`, or the lease ends, `true`: at the end of
/// stdin, or once the wall clock has passed `SILENCE` since its last byte.
fn watch(
    io: &mut Io,
    nonce: &str,
    child: &Child,
    reports: &mut Reports,
    prepared: &dyn Fn() -> bool,
) -> io::Result<bool> {
    let mut stdin = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    let mut events = EventLoop::new(&[])?;
    events.watch_read(stdin.as_fd(), 0)?;
    if let Some(from) = &reports.from {
        events.watch_read(from.as_fd(), 1)?;
    }
    events.watch_child(child.pid())?;
    events.arm_timer(Duration::from_secs(1))?;
    let wall = || RealClock.now().wall.0;
    let (mut last, mut buf) = (wall(), [0u8; 4096]);
    loop {
        match events.wait(None)? {
            Some(Event::Readable(0)) => match stdin.read(&mut buf) {
                Ok(0) | Err(_) => return Ok(true),
                Ok(_) => last = wall(),
            },
            Some(Event::Readable(1)) => reports.read(io, nonce, prepared),
            Some(Event::ChildExited) => return Ok(false),
            Some(Event::Timer) => {
                let silent = u64::try_from(wall().saturating_sub(last)).unwrap_or(0);
                if Duration::from_nanos(silent) > SILENCE {
                    return Ok(true);
                }
            }
            _ => {}
        }
    }
}

/// What the proxy reports on its 3, a line at a time.
struct Reports {
    from: Option<PipeReader>,
    line: Vec<u8>,
}

impl Reports {
    /// Reads once, and says the event of each whole line: `wait` as `queued`, `admitted` as
    /// `ready`; a `note`, a notice of the proxy's, is dropped. At its end the pipe is closed.
    fn read(&mut self, io: &mut Io, nonce: &str, prepared: &dyn Fn() -> bool) {
        let Some(from) = &mut self.from else {
            return;
        };
        let mut buf = [0u8; 4096];
        let n = from.read(&mut buf).unwrap_or(0);
        if n == 0 {
            self.from = None;
        }
        self.line.extend_from_slice(&buf[..n]);
        while let Some(end) = self.line.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.line.drain(..=end).collect();
            let text = String::from_utf8_lossy(&line);
            let mut words = text.split_whitespace();
            let (what, n) = (words.next(), words.next().and_then(|w| w.parse().ok()));
            let event = match what {
                Some("wait") => PeerEvent::Queued { exp_s: n },
                Some("admitted") => PeerEvent::Ready {
                    d_s: n,
                    prepared: prepared(),
                    forced: words.next() == Some("1"),
                },
                _ => continue,
            };
            let _ = say(io, nonce, &event);
        }
        if self.line.len() > LINE_MAX {
            self.line.clear();
        }
    }
}

/// Ends the proxy and its command's group, named in the run directory: SIGTERM to both, then
/// SIGKILL to that group `GRACE` later, whether or not its leader or the proxy is gone by then;
/// the proxy is reaped.
fn end_group(child: &Child, run: &Path) {
    let pgid = std::fs::read_to_string(run.join("pgid")).ok();
    let group = pgid.and_then(|p| p.trim().parse::<i32>().ok());
    let _ = child.signal(SIGTERM);
    if let Some(group) = group {
        let _ = kill_group(group, SIGTERM);
    }
    let end = Instant::now() + GRACE;
    while Instant::now() < end && (group.is_some() || matches!(child.try_reap(), Ok(None))) {
        std::thread::sleep(Duration::from_millis(20));
    }
    if let Some(group) = group {
        let _ = kill_group(group, SIGKILL);
    }
    let _ = child.signal(SIGKILL);
    while matches!(child.try_reap(), Ok(None)) {
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// One line from stdin, at most `LINE_MAX` bytes, each read within `SILENCE` of the last; what
/// follows it is a later step's.
fn read_line() -> std::io::Result<Vec<u8>> {
    let mut stdin = File::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    let mut events = EventLoop::new(&[])?;
    events.watch_read(stdin.as_fd(), 0)?;
    let (mut line, mut buf) = (Vec::new(), [0u8; 4096]);
    loop {
        if events.wait(Some(SILENCE))?.is_none() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        let n = stdin.read(&mut buf)?;
        line.extend_from_slice(&buf[..n]);
        if let Some(end) = line.iter().position(|&b| b == b'\n') {
            line.truncate(end);
            return Ok(line);
        }
        if n == 0 || line.len() > LINE_MAX {
            let why = "the request ends before its newline or passes 1 MiB";
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, why));
        }
    }
}
