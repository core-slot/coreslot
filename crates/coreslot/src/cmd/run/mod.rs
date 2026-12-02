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

use coreslot_core::engine::Engine;
use coreslot_core::engine::errors::{Open, Refusal};
use coreslot_core::engine::grant::Grant;
use coreslot_sys::event::EventLoop;
use coreslot_sys::signal::inherited;

use crate::cli::{OnTimeout, RunOpts};
use crate::exit::{ExitStatus, Io};
use crate::support;
use wait::Waited;

/// The signals that end a wait, and later reach the command: SIGHUP, SIGINT, SIGQUIT and SIGTERM,
/// the same numbers on macOS and Linux. One the run inherited as ignored stays ignored.
const HANDLED: [i32; 4] = [1, 2, 3, 15];
const SIGINT: i32 = 2;

/// Runs `opts`: opens the state directory, creating what is missing of it, builds the request,
/// waits for its grant, and runs the command inside it. A refusal is printed in the run's frame
/// and exits 75; a signal that ends the wait exits 128 and its number.
pub fn run(opts: &RunOpts, io: &mut Io) -> ExitStatus {
    let engine = match Engine::open() {
        Ok(engine) => engine,
        Err(Open::State(e)) => return state_error(io, opts, &Refusal::Strict(e), None),
        Err(Open::OtherFormat(n)) => return state_error(io, opts, &Refusal::OtherFormat(n), None),
    };
    let handled = HANDLED
        .into_iter()
        .filter(|&s| !inherited().ignored.contains(s));
    let mut events = match EventLoop::new(&handled.collect::<Vec<_>>()) {
        Ok(events) => events,
        Err(e) => return said(io, &format!("coreslot: run: cannot watch signals: {e}")),
    };
    let asked = match request::request(opts, &engine, io) {
        Ok(asked) => asked,
        Err(e) => return io.err(&e.text()).map_or_else(|s| s, |()| ExitStatus::Usage),
    };
    let r = match wait::wait(&engine, &asked.request, opts, &mut events, io) {
        Waited::Granted(grant) => return run_granted(grant),
        Waited::Interrupted(sig) => {
            if sig == SIGINT {
                let _ = io.err("coreslot: interrupted while waiting");
            }
            return ExitStatus::ChildSignal(sig);
        }
        Waited::TimedOut if opts.on_timeout == OnTimeout::Run => return run_unbudgeted(io),
        Waited::TimedOut => Refusal::Timeout(opts.timeout.unwrap_or_default()),
        Waited::Refused(r) => r,
    };
    state_error(io, opts, &r, Some(&engine))
}

/// A refusal of the run. A state error refuses only under `--strict`; otherwise the run fails
/// open.
fn state_error(io: &mut Io, opts: &RunOpts, r: &Refusal, engine: Option<&Engine>) -> ExitStatus {
    match r {
        Refusal::Strict(_) | Refusal::OtherFormat(_) if !opts.strict => run_unbudgeted(io),
        r => support::refusal(io, "run", r, engine),
    }
}

/// Runs the command inside `grant` and returns the run's status.
// filled by the command start
fn run_granted(grant: Grant<'_>) -> ExitStatus {
    let _ = grant.release();
    ExitStatus::Ok
}

/// Runs the command outside the budget: after a state error without `--strict` (PROTOCOL.md
/// section 14), or once `--timeout` passed with `--on-timeout run`.
// filled by the fail-open path and the command start
fn run_unbudgeted(io: &mut Io) -> ExitStatus {
    said(
        io,
        "coreslot: run: running outside the budget is not built yet",
    )
}

/// Says `line` and ends the run as an internal error.
fn said(io: &mut Io, line: &str) -> ExitStatus {
    io.err(line).map_or_else(|s| s, |()| ExitStatus::Internal)
}
