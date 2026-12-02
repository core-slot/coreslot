//! A run's attempts (PROTOCOL.md section 24): it waits for its grant and runs its command inside
//! it; a command a stop round killed comes back to the queue at the run's first arrival, until its
//! third stop. One `--timeout` bounds all the waits together.

use std::ffi::OsString;

use coreslot_core::engine::Engine;
use coreslot_core::engine::errors::{Open, Refusal};
use coreslot_core::runstats;
use coreslot_core::spec::{MAX_NEED_MIB, MAX_STOPS, Mib, Request};

use super::child::Launch;
use super::failopen::{self, Outside};
use super::record::Record;
use super::request::{Asked, NeedSource};
use super::signals::SIGINT;
use super::tick::Shared;
use super::wait::{self, Around, Waited, after};
use crate::cli::{OnTimeout, RunOpts};
use crate::exit::{ExitStatus, Io};
use crate::support::{self, RealClock, command_text};

/// What a run stopped at the floor asks of the agent.
const FLOOR_ASK: &str = "; the whole machine ran out of memory (swap nearly full); free memory \
outside coreslot (close something)";

/// Runs `asked` with `opts` on `engine`: waits for its grant and runs the command of `launch`
/// with the environment `env` inside it, again after each stop round that killed it, and returns
/// the run's status. A restart waits as any request does, under the restart's conditions, its
/// need at least the peak its stopped command reached; it gives up after the third stop, and a
/// `--no-wait` run does not come back, since a restart waits for calm.
pub fn queued(
    io: &mut Io,
    launch: &mut Launch<'_>,
    engine: &Engine,
    asked: &Asked,
    opts: &RunOpts,
    env: &[(OsString, OsString)],
) -> ExitStatus {
    let mut rec = Record::new();
    let end = opts.timeout.map(|t| after(RealClock.now().mono, t));
    let mut req = asked.request.clone();
    let (mut reasons, mut floor, mut least) = (Vec::new(), false, Mib(0));
    let cmd = command_text(&opts.argv);
    loop {
        rec.attempt();
        let mut own = Steps(req.restart.then(|| Shared::new(engine, &req.label)));
        let waited = wait::wait(engine, (&req, end), opts, &mut launch.events, io, &mut own);
        let grant = match waited {
            Waited::Granted(g) => g,
            w => {
                let stop = reasons.last().map(|why| (why, ask(floor)));
                return not_granted(io, launch, engine, (&req, opts, env), w, stop);
            }
        };
        rec.admitted();
        let (first, name) = (grant.arrival_ns, grant.name.clone());
        let stops = reasons.len();
        let e = super::run_granted(
            io,
            launch,
            (engine, grant),
            env,
            (opts, asked),
            (&rec, stops),
        );
        let killed = e.killed();
        let Some(m) = e.measured.filter(|_| killed) else {
            return e.status;
        };
        let Some(stopped) = m.stopped else {
            return e.status;
        };
        reasons.push(stopped.why);
        floor = stopped.floor;
        let (why, ask) = (reasons.last().map_or("", String::as_str), ask(floor));
        if opts.no_wait {
            let line = format!(
                "{cmd} was stopped for memory ({why}) and not restarted because of --no-wait{ask}"
            );
            return said(io, &line);
        }
        if reasons.len() >= MAX_STOPS as usize {
            let status = support::refusal(io, "run", &Refusal::GaveUp(name), Some(engine));
            for (i, why) in reasons.iter().enumerate() {
                let _ = io.err(&format!("coreslot: stop {}: {why}", i + 1));
            }
            let _ = io.err(&format!("coreslot: run {cmd} alone, or narrow it{ask}"));
            return status;
        }
        let back = [ask, " before it comes back"].concat();
        let back = if ask.is_empty() { "" } else { &back };
        let n = reasons.len();
        let _ = io.err(&format!(
            "coreslot: memory stop {n} of {MAX_STOPS}: {cmd} was stopped ({why}){back}; it was \
             declared restartable (--restart=yes), so coreslot restarts it by itself; do not run \
             it again"
        ));
        if asked.source == NeedSource::Learned && n == 1 {
            // A learned need comes back with the label's bursts reserved.
            let runs = engine.store().read_runs().map(|r| r.0).unwrap_or_default();
            least = runstats::peak_need_of(&runstats::of(&req.label, &runs)).unwrap_or(Mib(0));
        }
        let peak = m.peak.max.unwrap_or(Mib(0));
        let need = peak.max(asked.request.need).max(least);
        (req.need, req.restart, req.arrival) = (need.min(Mib(MAX_NEED_MIB)), true, Some(first));
    }
}

/// What a wait that gave no grant ends the run of `req` with, after `stop`, the last stop's
/// reason and what it asks, for a restart: a restart's timeout refuses, and never runs outside
/// the budget.
fn not_granted(
    io: &mut Io,
    launch: &mut Launch<'_>,
    engine: &Engine,
    (req, opts, env): (&Request, &RunOpts, &[(OsString, OsString)]),
    w: Waited<'_>,
    stop: Option<(&String, &str)>,
) -> ExitStatus {
    let timeout = opts.timeout.unwrap_or_default();
    let failure = match w {
        Waited::Granted(_) => return ExitStatus::Internal,
        Waited::Interrupted(sig) => {
            if sig == SIGINT {
                let _ = io.err("coreslot: interrupted while waiting");
            }
            return ExitStatus::ChildSignal(sig);
        }
        Waited::TimedOut => {
            if let Some((why, ask)) = stop {
                let text = Refusal::Timeout(timeout).text();
                let within = text.strip_prefix("not admitted within ").unwrap_or(&text);
                let d = within.split(" (--timeout)").next().unwrap_or(within);
                let cmd = command_text(&opts.argv);
                let line = format!(
                    "{cmd} was stopped for memory ({why}) and not restarted: the run's --timeout of {d} ran out{ask}"
                );
                return said(io, &line);
            }
            if opts.on_timeout == OnTimeout::Run {
                let why = Outside::TimedOut(timeout);
                return failopen::run_outside(io, launch, why, Some(engine), req, env);
            }
            Refusal::Timeout(timeout)
        }
        Waited::Refused(Refusal::Strict(e)) => {
            return super::failed(io, launch, opts, Open::State(e), Some(engine), req, env);
        }
        Waited::Refused(Refusal::OtherFormat(n)) => {
            return super::failed(
                io,
                launch,
                opts,
                Open::OtherFormat(n),
                Some(engine),
                req,
                env,
            );
        }
        Waited::Refused(r) => r,
    };
    support::refusal(io, "run", &failure, Some(engine))
}

/// What the run does around its wait's steps: a restart's own tick.
struct Steps<'e>(Option<Shared<'e>>);

impl Around for Steps<'_> {
    /// A restart takes its part in the tick in a section entry of its own just before each step,
    /// while a hold is live, so that the watch state its step reads is fresh and calm is measured
    /// when no command's run ticks: the step itself does not tick.
    fn before_step(&mut self) {
        if let Some(own) = &mut self.0 {
            own.tick(RealClock.now(), true);
        }
    }
}

/// What a line about a stop at the floor asks of the agent; nothing after a red stop.
fn ask(floor: bool) -> &'static str {
    if floor { FLOOR_ASK } else { "" }
}

/// Says `line` and ends the run with the refusal code.
fn said(io: &mut Io, line: &str) -> ExitStatus {
    io.err(&format!("coreslot: {line}"))
        .map_or_else(|s| s, |()| ExitStatus::Refusal)
}
