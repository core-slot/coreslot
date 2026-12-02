//! `coreslot run`: the options made into a request, the wait for its grant, then the command
//! inside it.

pub mod child;
pub mod failopen;
pub mod label;
pub mod line;
pub mod nested;
pub mod peak;
pub mod record;
pub mod request;
pub mod restart;
pub mod signals;
pub mod tick;
pub mod wait;
pub mod watchdog;

use std::ffi::OsString;
use std::os::fd::{AsFd, BorrowedFd};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::Duration;

use coreslot_core::config;
use coreslot_core::engine::Engine;
use coreslot_core::engine::env::child_env;
use coreslot_core::engine::errors::{Open, Refusal};
use coreslot_core::engine::grant::Grant;
use coreslot_core::engine::nested::{Nested, decide_nested};
use coreslot_core::errors::StateError;
use coreslot_core::hooks;
use coreslot_core::memsample::{Reading, Sampler};
use coreslot_core::spec::{Pid, ProcRoot, Request, WallNs};
use coreslot_core::store::Store;
use coreslot_core::telemetry::{Event, Fields};
use coreslot_sys::event::EventLoop;
use coreslot_sys::spawn::{Child, shield_inherited_hold, stdin_is_foreground_terminal};

use crate::cli::RunOpts;
use crate::exit::{ExitStatus, Io};
use crate::support::{self, RealClock};
use child::Launch;
use failopen::Outside;
use record::{Ended, Of, Record};
use request::{Asked, NeedSource};
use tick::{Attempt, Emit, Tick};

/// The period of a granted run's timer: its command's tree is listed every second.
const LISTING_EVERY: Duration = Duration::from_secs(1);
/// The period of the `live` event of a run outside the budget, which no sample sees.
const LIVE_EVERY: Duration = Duration::from_secs(30);

/// Runs `opts`. Its first act shields an inherited hold's descriptor, before anything can start
/// a process. It builds the request reading what it needs of the state directory, and decides
/// from its environment whether it runs inside another run's (PROTOCOL.md section 18). Otherwise
/// it opens the state directory, creating what is missing of it, waits for its grant, and runs
/// the command inside it. A refusal is printed in the run's frame and exits 75; a signal that
/// ends the wait exits 128 and its number; a state error without `--strict` runs the command
/// outside the budget.
pub fn run(opts: &RunOpts, io: &mut Io) -> ExitStatus {
    let mut at3 = shield_inherited_hold();
    let env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    let paths = config::paths().ok();
    let seen = paths.as_ref().map(|p| Store::open_read_only(&p.state_dir));
    let seen = seen.and_then(Result::ok).flatten();
    let asked = request::request(opts, paths.as_ref(), seen.as_ref(), io);
    let events = match EventLoop::new(&signals::watched()) {
        Ok(events) => events,
        Err(e) => return said(io, &format!("coreslot: run: cannot watch signals: {e}")),
    };
    let nested = decide_nested(&env, &mut Sampler::new(), seen.as_ref());
    if let Nested::Own { .. } = nested {
        nested::close_inherited(&mut at3);
    }
    let mut launch = Launch {
        argv: &opts.argv,
        oom: !asked.no_restart && opts.restart != Some(false),
        kept: at3.as_ref().map(AsFd::as_fd),
        same_group: matches!(nested, Nested::PassThrough { .. }),
        events,
    };
    let req = &asked.request;
    let Nested::Own { miss } = nested else {
        return nested::pass_through(io, &mut launch, &nested, (seen.as_ref(), req), &env);
    };
    drop(seen);
    let engine = match Engine::open() {
        Ok(engine) => engine,
        Err(e) => return failed(io, &mut launch, opts, e, (None, None), req, &env),
    };
    if let Some(e) = request::restart_missing(opts, &asked) {
        return io.err(&e.text()).map_or_else(|s| s, |()| ExitStatus::Usage);
    }
    if let Some(Err(s)) = request::over(req, &engine).map(|l| io.err(&l)) {
        return s;
    }
    restart::queued(io, &mut launch, &engine, (&asked, miss), opts, &env)
}

/// A state error or another format `e` of the run of `req`: under `--strict` a refusal,
/// otherwise the run fails open.
pub(super) fn failed(
    io: &mut Io,
    launch: &mut Launch<'_>,
    opts: &RunOpts,
    e: Open,
    (engine, rec): (Option<&Engine>, Option<&mut Record<'_>>),
    req: &Request,
    env: &[(OsString, OsString)],
) -> ExitStatus {
    if !opts.strict {
        let why = Outside::Failed(e);
        return failopen::run_outside(io, launch, why, (engine, rec), req, env);
    }
    let r = match e {
        Open::State(e) => Refusal::Strict(e),
        Open::OtherFormat(n) => Refusal::OtherFormat(n),
    };
    support::refusal(io, "run", &r, engine)
}

/// Runs the command inside the grant of `engine`, its hold at 3, with the tick of the run
/// `asked` with `opts` after `stops` memory stops, releases the grant and records the attempt in
/// `rec`, and returns how the command ended. A release that finds the hold's name no longer names
/// its file has written nothing into the state directory as it now exists, and neither does the
/// run, not even its run-log line; the release's other failures leave its hold to reconciliation.
pub(super) fn run_granted(
    io: &mut Io,
    launch: &mut Launch<'_>,
    (engine, grant): (&Engine, Grant<'_>),
    inherited: &[(OsString, OsString)],
    (opts, asked): (&RunOpts, &Asked),
    (rec, stops): (&mut Record<'_>, usize),
) -> Ended {
    let env = child_env(Some(&grant.name), None, rec.on(), inherited);
    let emit = &mut |e, f: Fields| rec.emit(e, &f);
    let attempt = Attempt {
        engine,
        hold: &grant.hold,
        name: &grant.name,
        need: grant.need,
        argv: &opts.argv,
        pinned: matches!(asked.source, NeedSource::Flag | NeedSource::Pin),
        stoppable: opts.restart == Some(true) && !asked.no_restart,
        stops: u64::try_from(stops).unwrap_or(u64::MAX),
        stats: &asked.stats,
        emit,
    };
    let e = start_ticking(
        io,
        launch,
        &env,
        Some(grant.hold.as_fd()),
        (Some(attempt), None),
    );
    let stopped = e.measured.as_ref().is_some_and(|m| m.stopped.is_some());
    if e.killed() && !stopped {
        let _ = io.err("coreslot: ended by SIGKILL from outside coreslot; not restarted");
    }
    let (name, need) = (grant.name.clone(), grant.need);
    if let Err(err @ (StateError::NotLinked { .. } | StateError::OtherInode { .. })) =
        grant.release()
    {
        let line = format!(
            "coreslot: state error at release: {}; nothing more was written into the state \
             directory, not even the run log",
            err.text()
        );
        let _ = io.err(&line);
        rec.stop();
        return e;
    }
    let stops = u32::try_from(stops).unwrap_or(u32::MAX).saturating_add(1);
    let of = Of {
        hold: Some(&name),
        need,
        stops,
        outside: None,
        log: true,
    };
    rec.ended(io, &e, of);
    e
}

/// Starts the command of `launch` with the environment `env` and `hold` at its descriptor 3, else
/// the inherited descriptor 3 the run kept, with `attempt`, a granted run's, its tick every second
/// while the command runs, or with `live`, a run's outside the budget, its `live` event every 30 s,
/// and returns how the command ended: its own status, or 127, 126 or 70, said, for a command that
/// did not start. A signal that arrived before the start ends the run with 128 and its number, the
/// command not started.
pub(super) fn start_ticking(
    io: &mut Io,
    launch: &mut Launch<'_>,
    env: &[(OsString, OsString)],
    hold: Option<BorrowedFd<'_>>,
    (attempt, live): (Option<Attempt<'_>>, Option<Emit<'_>>),
) -> Ended {
    let ended = |status| Ended {
        status,
        started: None,
        measured: None,
    };
    hooks::point("run.before-start");
    if let Some(sig) = signals::pending(&mut launch.events) {
        return ended(ExitStatus::ChildSignal(sig));
    }
    let terminal = launch.same_group || stdin_is_foreground_terminal();
    // The kernel's clock, unshifted: the tree is found by the start time the kernel lists.
    let (started, at) = (WallNs(coreslot_sys::host::wall_ns()), RealClock.now().mono);
    let child = match child::start(launch, env, hold.or(launch.kept), terminal) {
        Ok(child) => child,
        Err(e) => return ended(io.err(&e.notice).map_or_else(|s| s, |()| e.status)),
    };
    let mut tick = attempt.and_then(|a| Tick::start(a, &child, started, terminal));
    let mut live = live.map(|emit| (emit, Sampler::new()));
    let every = if live.is_some() {
        LIVE_EVERY
    } else {
        LISTING_EVERY
    };
    if (tick.is_some() || live.is_some()) && launch.events.arm_timer(every).is_err() {
        (tick, live) = (None, None);
    }
    let on_timer = &mut |c: &Child| match &mut live {
        Some((emit, sampler)) => live_line(emit, sampler, c, started),
        None => second(&mut tick, c, io),
    };
    let status = child::supervise(&child, &mut launch.events, terminal, on_timer);
    // A restart's wait steps when its ticket is due, not on the attempt's timer.
    let _ = launch.events.disarm_timer();
    let usage = child.try_reap().ok().flatten().map(|(_, u)| u);
    Ended {
        status,
        started: Some((at, usage)),
        measured: tick.map(Tick::ended),
    }
}

/// One second of `tick` while `child` runs. A panic in it is caught here, at the run's
/// boundary: the tick ends, the run says so on `io` and goes on supervising its command.
fn second(tick: &mut Option<Tick<'_>>, child: &Child, io: &mut Io) {
    let Some(t) = tick else {
        return;
    };
    if catch_unwind(AssertUnwindSafe(|| t.second(child, io))).is_err() {
        *tick = None;
        let line =
            "coreslot: the watchdog stopped on an internal error; the command runs on unwatched";
        let _ = io.err(line);
    }
}

/// Writes the `live` event of a run outside the budget: the footprint of `child`'s tree, started
/// at `started`, at this listing. A listing that fails writes none.
fn live_line(emit: Emit<'_>, sampler: &mut Sampler, child: &Child, started: WallNs) {
    let Some(pid) = Pid::new(i64::from(child.pid())) else {
        return;
    };
    if let Reading::Measured(t) = sampler.tree(ProcRoot {
        pid,
        start: started,
    }) {
        emit(
            Event::Live,
            Fields::default().with("footprint_mib", t.footprint.0),
        );
    }
}

/// Says `line` and ends the run as an internal error.
fn said(io: &mut Io, line: &str) -> ExitStatus {
    io.err(line).map_or_else(|s| s, |()| ExitStatus::Internal)
}
