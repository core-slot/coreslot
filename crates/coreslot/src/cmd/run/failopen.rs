//! A run outside the budget (PROTOCOL.md section 14): after a state error or another format
//! without `--strict`, or once `--timeout` passed with `--on-timeout run`.

use std::ffi::OsString;
use std::os::fd::AsFd;
use std::time::Duration;

use coreslot_core::engine::Engine;
use coreslot_core::engine::env::child_env;
use coreslot_core::engine::errors::{Open, Refusal};
use coreslot_core::engine::failopen::fail_open_for;
use coreslot_core::spec::{HoldName, Mib, Ns, Pid, Request, WallNs, format_mib};
use coreslot_core::store::Store;
use coreslot_core::store::publish::HoldLock;
use coreslot_core::store::section::Busy;
use coreslot_core::telemetry::Fields;
use coreslot_core::wire::bodies::Hold;

use super::child::Launch;
use super::record::{Of, Record};
use super::tick::Emit;
use crate::exit::{ExitStatus, Io};

/// How long the unbudgeted hold's publication and removal wait to enter the section.
const SECTION_WAIT: Duration = Duration::from_secs(2);

/// What a fail-open run says when it has no usable state directory to write into.
const NOTHING_WRITTEN: &str =
    "nothing was written (hold, degraded record, run log): the state directory cannot be used";

/// An unbudgeted hold published: its name and its lock.
type Published = (HoldName, HoldLock);

/// Why a run runs outside the budget.
pub enum Outside {
    /// The state directory could not be opened or used, or has another format.
    Failed(Open),
    /// `--timeout` passed with `--on-timeout run`.
    TimedOut(Duration),
}

/// Runs the command of `req` outside the budget, for `why`, saying so at once. Where `engine`'s
/// directory is usable and its format understood, it publishes an unbudgeted hold that reserves
/// nothing, so that `status` shows the run, and after a state error records the reason in
/// `degraded`; it says what it could not write. The command gets `CORESLOT_UNBUDGETED` with the
/// reason, and the hold at 3 when there is one. The hold is removed after the command of `launch`,
/// and `rec` appends its run-log line and its events where the hold, or for a timeout a section
/// that stayed held, shows the format understood; otherwise it writes no line.
pub fn run_outside(
    io: &mut Io,
    launch: &mut Launch<'_>,
    why: Outside,
    (engine, rec): (Option<&Engine>, Option<&mut Record<'_>>),
    req: &Request,
    inherited: &[(OsString, OsString)],
) -> ExitStatus {
    let mem = format_mib(req.need);
    let (line, reason, writes, degraded) = match &why {
        Outside::Failed(e) => {
            let f = fail_open_for(e);
            let reason = String::from_utf8_lossy(&f.reason).into_owned();
            let line = match e {
                Open::OtherFormat(_) => format!("{reason}; running unbudgeted with mem={mem}"),
                Open::State(_) => {
                    format!("state error: {reason}; running unbudgeted with mem={mem} (fail-open)")
                }
            };
            (line, f.reason, f.publish_hold, f.record_degraded)
        }
        Outside::TimedOut(d) => {
            let text = Refusal::Timeout(*d, None).text();
            let not_admitted = text.strip_suffix("; refusing").unwrap_or(&text);
            let line = format!(
                "{not_admitted}; running without the budget with mem={mem} (--on-timeout run)"
            );
            (line, b"timeout".to_vec(), true, false)
        }
    };
    if let Err(status) = io.err(&format!("coreslot: {line}")) {
        return status;
    }
    let store = engine.map(Engine::store).filter(|_| writes);
    let written = store.map(|s| publish(s, req, &reason, degraded));
    let unwritten = match (&why, &written) {
        (Outside::Failed(Open::OtherFormat(_)), _) | (_, Some(Ok((_, None)))) => None,
        (Outside::Failed(_), None) => Some(NOTHING_WRITTEN.to_owned()),
        (Outside::Failed(_), Some(Err((e, _)))) => Some(format!(
            "the unbudgeted hold, the degraded record and the run log were not written: {e}"
        )),
        (Outside::Failed(_), Some(Ok((_, Some(e))))) => {
            Some(format!("the degraded record was not written: {e}"))
        }
        (Outside::TimedOut(_), Some(Err((e, _)))) => {
            Some(format!("the unbudgeted hold was not published: {e}"))
        }
        (Outside::TimedOut(_), _) => None,
    };
    if let Some(Err(status)) = unwritten.map(|u| io.err(&format!("coreslot: {u}"))) {
        return status;
    }
    let busy = matches!(written, Some(Err((_, true))));
    let hold = written.and_then(|w| w.ok()).map(|(hold, _)| hold);
    let (logs, kind, code) = match why {
        Outside::Failed(Open::State(_)) => (hold.is_some(), "fail_open", "state_error"),
        Outside::Failed(Open::OtherFormat(_)) => (false, "fail_open", "state_error"),
        Outside::TimedOut(_) => (hold.is_some() || busy, "timeout_run", "timeout"),
    };
    let mut rec = rec;
    if let Some(r) = rec.as_deref_mut() {
        match logs && (hold.is_some() || r.queued()) {
            true => r.outside(kind, code, req.need, None),
            false => r.stop(),
        }
    }
    let on = rec.as_ref().is_some_and(|r| r.on());
    let env = child_env(hold.as_ref().map(|h| &h.0), Some(&reason), on, inherited);
    let fd = hold.as_ref().map(|h| h.1.as_fd());
    let emit = &mut |e, f: Fields| _ = rec.as_deref_mut().map(|r| r.emit(e, &f));
    let live = on.then_some(emit as Emit<'_>);
    let e = super::start_ticking(io, launch, &env, fd, (None, live));
    let name = hold.as_ref().map(|h| h.0.clone());
    if let (Some(store), Some((_, lock))) = (store, hold) {
        // A hold this cannot remove is left to reconciliation.
        if let Ok(sec) = store.enter(SECTION_WAIT) {
            let _ = lock.release(&sec).and_then(|()| sec.bump_gen());
        }
    }
    if let Some(r) = rec {
        let reason = String::from_utf8_lossy(&reason).into_owned();
        let of = Of {
            hold: name.as_ref(),
            need: Mib(0),
            stops: 0,
            outside: Some((reason, code)),
            log: logs,
        };
        r.ended(io, &e, of);
    }
    e.status
}

/// Publishes the unbudgeted hold of `req`, with a need of 0, and bumps `gen`, then records
/// `reason` in `degraded` when `degraded`, in one section entered within 2 s. The hold, and why
/// `degraded` was not written; or why nothing was, and whether because the section stayed held.
fn publish(
    store: &Store,
    req: &Request,
    reason: &[u8],
    degraded: bool,
) -> Result<(Published, Option<String>), (String, bool)> {
    let sec = store.enter(SECTION_WAIT).map_err(|b| match b {
        Busy::Held => (Refusal::SectionHeld.text(), true),
        Busy::OtherFormat(n) => (Refusal::OtherFormat(n).text(), false),
        Busy::State(e) => (e.text(), false),
    })?;
    let pid = Pid::new(std::process::id().into());
    let pid = pid.ok_or(("the process id is out of range".to_owned(), false))?;
    let now = WallNs(store.now_ns().0.max(0));
    let body = Hold {
        label: req.label.clone(),
        pid,
        start_ns: now,
        arrival_ns: now,
        need: Mib(0),
        typical_s: req.typical_s,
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
        pool_from: req.pool_from.clone(),
    };
    let hold = sec.publish_hold(&body).map_err(|e| (e.text(), false))?;
    let _ = sec.bump_gen();
    let recorded = degraded.then(|| sec.write_degraded(reason).err()).flatten();
    Ok((hold, recorded.map(|e| e.text())))
}
