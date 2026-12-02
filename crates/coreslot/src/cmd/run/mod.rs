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

use coreslot_core::config;
use coreslot_core::engine::Engine;
use coreslot_core::engine::env::child_env;
use coreslot_core::engine::errors::{Open, Refusal};
use coreslot_core::engine::grant::Grant;
use coreslot_core::engine::nested::{Nested, decide_nested};
use coreslot_core::hooks;
use coreslot_core::memsample::Sampler;
use coreslot_core::spec::Request;
use coreslot_core::store::Store;
use coreslot_sys::event::EventLoop;
use coreslot_sys::signal::inherited;
use coreslot_sys::spawn::shield_inherited_hold;

use crate::cli::{OnTimeout, RunOpts};
use crate::exit::{ExitStatus, Io};
use crate::support;
use failopen::Outside;
use wait::Waited;

/// The signals that end a wait, and later reach the command: SIGHUP, SIGINT, SIGQUIT and SIGTERM,
/// the same numbers on macOS and Linux. One the run inherited as ignored stays ignored.
const HANDLED: [i32; 4] = [1, 2, 3, 15];
const SIGINT: i32 = 2;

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
    match decide_nested(&env, &mut Sampler::new(), seen.as_ref()) {
        Nested::PassThrough { .. } => {
            return nested::pass_through(io, None, &asked.request, &env, at3.as_ref());
        }
        Nested::Unbudgeted { reason } => {
            let req = &asked.request;
            return nested::pass_through(io, Some(&reason), req, &env, at3.as_ref());
        }
        Nested::Own { .. } => nested::close_inherited(&mut at3),
    }
    drop(seen);
    let engine = match Engine::open() {
        Ok(engine) => engine,
        Err(e) => return failed(io, opts, e, None, &asked.request, &env),
    };
    if let Some(e) = request::restart_missing(opts, &asked) {
        return io.err(&e.text()).map_or_else(|s| s, |()| ExitStatus::Usage);
    }
    if let Some(Err(s)) = request::over(&asked.request, &engine).map(|l| io.err(&l)) {
        return s;
    }
    let handled = HANDLED
        .into_iter()
        .filter(|&s| !inherited().ignored.contains(s));
    let mut events = match EventLoop::new(&handled.collect::<Vec<_>>()) {
        Ok(events) => events,
        Err(e) => return said(io, &format!("coreslot: run: cannot watch signals: {e}")),
    };
    let req = &asked.request;
    let failure = match wait::wait(&engine, req, opts, &mut events, io) {
        Waited::Granted(grant) => return run_granted(grant, &env),
        Waited::Interrupted(sig) => {
            if sig == SIGINT {
                let _ = io.err("coreslot: interrupted while waiting");
            }
            return ExitStatus::ChildSignal(sig);
        }
        Waited::TimedOut if opts.on_timeout == OnTimeout::Run => {
            let why = Outside::TimedOut(opts.timeout.unwrap_or_default());
            return failopen::run_outside(io, why, Some(&engine), req, &env);
        }
        Waited::TimedOut => Refusal::Timeout(opts.timeout.unwrap_or_default()),
        Waited::Refused(Refusal::Strict(e)) => {
            return failed(io, opts, Open::State(e), Some(&engine), req, &env);
        }
        Waited::Refused(Refusal::OtherFormat(n)) => {
            return failed(io, opts, Open::OtherFormat(n), Some(&engine), req, &env);
        }
        Waited::Refused(r) => r,
    };
    support::refusal(io, "run", &failure, Some(&engine))
}

/// A state error or another format `e` of the run of `req`: under `--strict` a refusal,
/// otherwise the run fails open.
fn failed(
    io: &mut Io,
    opts: &RunOpts,
    e: Open,
    engine: Option<&Engine>,
    req: &Request,
    env: &[(OsString, OsString)],
) -> ExitStatus {
    if !opts.strict {
        return failopen::run_outside(io, Outside::Failed(e), engine, req, env);
    }
    let r = match e {
        Open::State(e) => Refusal::Strict(e),
        Open::OtherFormat(n) => Refusal::OtherFormat(n),
    };
    support::refusal(io, "run", &r, engine)
}

/// Runs the command inside `grant`, its hold at 3, and returns the run's status.
fn run_granted(grant: Grant<'_>, inherited: &[(OsString, OsString)]) -> ExitStatus {
    let env = child_env(Some(&grant.name), None, false, inherited);
    let status = start_command(&env, Some(grant.hold.as_fd()));
    let _ = grant.release();
    status
}

/// Starts the command with the environment `env` and `at3` at its descriptor 3, and returns the
/// run's status once it has ended.
// filled by the command start
fn start_command(env: &[(OsString, OsString)], at3: Option<BorrowedFd<'_>>) -> ExitStatus {
    let _ = (env, at3);
    hooks::point("run.before-start");
    ExitStatus::Ok
}
/// Says `line` and ends the run as an internal error.
fn said(io: &mut Io, line: &str) -> ExitStatus {
    io.err(line).map_or_else(|s| s, |()| ExitStatus::Internal)
}
