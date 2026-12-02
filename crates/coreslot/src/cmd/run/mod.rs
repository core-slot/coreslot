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
use coreslot_core::hooks;
use coreslot_core::memsample::Sampler;
use coreslot_core::spec::{Request, WallNs};
use coreslot_core::store::Store;
use coreslot_sys::event::EventLoop;
use coreslot_sys::spawn::{Child, shield_inherited_hold, stdin_is_foreground_terminal};

use crate::cli::{OnTimeout, RunOpts};
use crate::exit::{ExitStatus, Io};
use crate::support;
use child::Launch;
use failopen::Outside;
use request::{Asked, NeedSource};
use signals::SIGINT;
use tick::{Attempt, Tick};
use wait::Waited;

/// The period of a granted run's timer: its command's tree is listed every second.
const LISTING_EVERY: Duration = Duration::from_secs(1);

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
        events,
    };
    let req = &asked.request;
    match nested {
        Nested::PassThrough { .. } => {
            return nested::pass_through(io, &mut launch, None, req, &env);
        }
        Nested::Unbudgeted { reason } => {
            return nested::pass_through(io, &mut launch, Some(&reason), req, &env);
        }
        Nested::Own { .. } => {}
    }
    drop(seen);
    let engine = match Engine::open() {
        Ok(engine) => engine,
        Err(e) => return failed(io, &mut launch, opts, e, None, req, &env),
    };
    if let Some(e) = request::restart_missing(opts, &asked) {
        return io.err(&e.text()).map_or_else(|s| s, |()| ExitStatus::Usage);
    }
    if let Some(Err(s)) = request::over(req, &engine).map(|l| io.err(&l)) {
        return s;
    }
    let failure = match wait::wait(&engine, req, opts, &mut launch.events, io) {
        Waited::Granted(grant) => {
            return run_granted(io, &mut launch, (&engine, grant), &env, (opts, &asked));
        }
        Waited::Interrupted(sig) => {
            if sig == SIGINT {
                let _ = io.err("coreslot: interrupted while waiting");
            }
            return ExitStatus::ChildSignal(sig);
        }
        Waited::TimedOut if opts.on_timeout == OnTimeout::Run => {
            let why = Outside::TimedOut(opts.timeout.unwrap_or_default());
            return failopen::run_outside(io, &mut launch, why, Some(&engine), req, &env);
        }
        Waited::TimedOut => Refusal::Timeout(opts.timeout.unwrap_or_default()),
        Waited::Refused(Refusal::Strict(e)) => {
            let e = Open::State(e);
            return failed(io, &mut launch, opts, e, Some(&engine), req, &env);
        }
        Waited::Refused(Refusal::OtherFormat(n)) => {
            let e = Open::OtherFormat(n);
            return failed(io, &mut launch, opts, e, Some(&engine), req, &env);
        }
        Waited::Refused(r) => r,
    };
    support::refusal(io, "run", &failure, Some(&engine))
}

/// A state error or another format `e` of the run of `req`: under `--strict` a refusal,
/// otherwise the run fails open.
fn failed(
    io: &mut Io,
    launch: &mut Launch<'_>,
    opts: &RunOpts,
    e: Open,
    engine: Option<&Engine>,
    req: &Request,
    env: &[(OsString, OsString)],
) -> ExitStatus {
    if !opts.strict {
        return failopen::run_outside(io, launch, Outside::Failed(e), engine, req, env);
    }
    let r = match e {
        Open::State(e) => Refusal::Strict(e),
        Open::OtherFormat(n) => Refusal::OtherFormat(n),
    };
    support::refusal(io, "run", &r, engine)
}

/// Runs the command inside the grant of `engine`, its hold at 3, with the tick of the run
/// `asked` with `opts`, and returns the run's status.
fn run_granted(
    io: &mut Io,
    launch: &mut Launch<'_>,
    (engine, grant): (&Engine, Grant<'_>),
    inherited: &[(OsString, OsString)],
    (opts, asked): (&RunOpts, &Asked),
) -> ExitStatus {
    let env = child_env(Some(&grant.name), None, false, inherited);
    let attempt = Attempt {
        engine,
        hold: &grant.hold,
        name: &grant.name,
        need: grant.need,
        argv: &opts.argv,
        pinned: matches!(asked.source, NeedSource::Flag | NeedSource::Pin),
        stoppable: opts.restart == Some(true) && !asked.no_restart,
    };
    let status = start_ticking(io, launch, &env, Some(grant.hold.as_fd()), Some(attempt));
    let _ = grant.release();
    status
}

/// Starts the command of `launch` with the environment `env` and `hold` at its descriptor 3, else
/// the inherited descriptor 3 the run kept, and returns the run's status once the command has
/// ended: its own, or 127, 126 or 70, said, for a command that did not start. A signal that
/// arrived before the start ends the run with 128 and its number, the command not started.
fn start_command(
    io: &mut Io,
    launch: &mut Launch<'_>,
    env: &[(OsString, OsString)],
    hold: Option<BorrowedFd<'_>>,
) -> ExitStatus {
    start_ticking(io, launch, env, hold, None)
}

/// [`start_command`], and with `attempt`, a granted run's, its tick every second while the
/// command runs.
fn start_ticking(
    io: &mut Io,
    launch: &mut Launch<'_>,
    env: &[(OsString, OsString)],
    hold: Option<BorrowedFd<'_>>,
    attempt: Option<Attempt<'_>>,
) -> ExitStatus {
    hooks::point("run.before-start");
    if let Some(sig) = signals::pending(&mut launch.events) {
        return ExitStatus::ChildSignal(sig);
    }
    let terminal = stdin_is_foreground_terminal();
    // The kernel's clock, unshifted: the tree is found by the start time the kernel lists.
    let started = WallNs(coreslot_sys::host::wall_ns());
    let child = match child::start(launch, env, hold.or(launch.kept), terminal) {
        Ok(child) => child,
        Err(e) => return io.err(&e.notice).map_or_else(|s| s, |()| e.status),
    };
    let mut tick = attempt.and_then(|a| Tick::start(a, &child, started, terminal));
    if tick.is_some() && launch.events.arm_timer(LISTING_EVERY).is_err() {
        tick = None;
    }
    let on_timer = &mut |c: &Child| second(&mut tick, c, io);
    let status = child::supervise(&child, &mut launch.events, terminal, on_timer);
    if let Some(t) = &mut tick {
        t.ended();
    }
    status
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

/// Says `line` and ends the run as an internal error.
fn said(io: &mut Io, line: &str) -> ExitStatus {
    io.err(line).map_or_else(|s| s, |()| ExitStatus::Internal)
}
