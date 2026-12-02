//! What the engine refuses, and the class of exit status each refusal ends a command with
//! (PROTOCOL.md sections 14 and 19).

use std::time::Duration;

use crate::engine::cancel::TicketRef;
use crate::errors::StateError;
use crate::spec::{HoldName, Label, MAX_STOPS, Mib, Pid, TicketId, Untrusted, format_mib};
use crate::store::side::hold_id;
use crate::wire::escape::escape_human;

/// Why the engine was not opened: a state error, or a state directory whose `FORMAT` names a
/// format this client does not implement (PROTOCOL.md section 15.2), which is no state error.
pub enum Open {
    State(StateError),
    OtherFormat(u32),
}

/// What the engine declines to do; nothing it would have written is written. Each refusal
/// carries every subject its line names (the verb, the label, the ids), so that its text is said
/// here and nowhere else; the command only frames it.
pub enum Refusal {
    /// A `--no-wait` run that was not admitted at once; a container request's waits on no hold.
    /// A restart of a stopped run is one too: it waits for calm, which `--no-wait` does not.
    NotAdmittedAtOnce {
        container: bool,
        restart: Option<Stopped>,
    },
    /// A run whose `--timeout`, given here, ran out, with `--on-timeout fail`; a restart's always.
    Timeout(Duration, Option<Stopped>),
    /// A waiting ticket whose cancellation was requested.
    Cancelled,
    /// A state error that refuses: a run's under `--strict`, and every verb's.
    Strict(StateError),
    /// `FORMAT` names this format, which this client does not implement.
    OtherFormat(u32),
    /// The run of this hold was stopped for memory `MAX_STOPS` times.
    GaveUp(HoldName),
    /// The admission section stayed held for the whole bound.
    SectionHeld,
    /// No waiting ticket is the one `verb` names; for a move, the ticket or the one it is placed
    /// by, and the id is the moved ticket's.
    NoSuchTicket { verb: Verb, target: TicketRef },
    /// A label that names several waiting tickets for `verb`: the label and their ids.
    Ambiguous {
        verb: Verb,
        label: Label,
        ids: Vec<TicketId>,
    },
    /// A mark set on an id that is no live ticket or hold.
    NotLive(TicketId),
    /// A mark removed from an id that carries none, nor does a live hold of its run.
    NoMark(TicketId),
    /// No live hold has the id of this name, for `verb`, a trim or a stop.
    NoSuchHold { verb: Verb, hold: HoldName },
    /// A trim of a hold whose command has exited: the hold's label.
    CommandExited(Label),
    /// A stop of a hold that is no victim (do-not-stop included) or whose command has exited.
    NotStoppable(HoldName),
    /// A stop whose process listing failed.
    ListingFailed(HoldName),
    /// A stop of a hold whose pid is below 2, gone, or a process that started after the hold.
    PidReused(HoldName, Pid),
    /// A stop whose signal failed with this errno (`ESRCH`, `EPERM`).
    SignalFailed(HoldName, i32),
    /// A reset while tickets or holds are live.
    Live {
        holds: Vec<LiveJob>,
        tickets: Vec<LiveJob>,
    },
    /// A state error that keeps `doctor --reset` from acting: a problem doctor found.
    DoctorState(StateError),
    /// A request the command line should not have made.
    Usage(Misuse),
}

/// A run's last memory stop, which a refused restart names: the command as messages show it, why
/// it was stopped, and whether the whole machine ran out of memory (a floor stop).
pub struct Stopped {
    pub command: String,
    pub why: String,
    pub floor: bool,
}

impl Stopped {
    /// That the command was stopped and not restarted, for `cause`, as the reference client said.
    fn text(&self, cause: &str) -> String {
        let ask = "; the whole machine ran out of memory (swap nearly full); free memory outside \
                   coreslot (close something)";
        let floor = if self.floor { ask } else { "" };
        let (command, why) = (&self.command, &self.why);
        format!("{command} was stopped for memory ({why}) and not restarted{cause}{floor}")
    }
}

/// The command a refusal of a named ticket or hold answers, which its line names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verb {
    Cancel,
    Start,
    Move,
    Trim,
    Stop,
}

impl Verb {
    /// The verb as the command line spells it.
    pub fn name(self) -> &'static str {
        match self {
            Verb::Cancel => "cancel",
            Verb::Start => "start",
            Verb::Move => "move",
            Verb::Trim => "trim",
            Verb::Stop => "stop",
        }
    }
}

/// A live ticket or hold, as a refused reset names it: its pid and its label.
pub struct LiveJob {
    pub pid: Pid,
    pub label: Untrusted,
}

/// The requests that are usage errors (PROTOCOL.md section 19), not refusals.
pub enum Misuse {
    /// A trim to 0 MiB.
    TrimToZero,
    /// A trim to more than the need the hold asked, given here.
    TrimAboveAsked(Mib),
    /// A move next to the ticket itself, named by its id or by a label that names it.
    NextToItself,
}

/// The class of exit status of PROTOCOL.md section 19 that a refusal ends a command with; the
/// binary maps it to its own status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitClass {
    Usage,
    Refusal,
    /// A problem `doctor` found: 1.
    Problem,
}

impl Refusal {
    /// The class of exit status of PROTOCOL.md section 19, one row per refusal.
    pub fn exit(&self) -> ExitClass {
        match self {
            Refusal::Usage(_) => ExitClass::Usage,
            Refusal::DoctorState(_) => ExitClass::Problem,
            _ => ExitClass::Refusal,
        }
    }

    /// What the refusal says, after the command's own "coreslot: <command> refused: " (a usage
    /// error's, after "coreslot: "). A label goes through the escaper.
    pub fn text(&self) -> String {
        use Refusal::*;
        let hold = |h: &HoldName| hold_id(h).map_or_else(|| "?".to_owned(), |id| id.format());
        let label = |l: &Label| escape_human(&Untrusted::new(l.as_bytes().to_vec()));
        let owner = "not known to be the run's process";
        match self {
            NotAdmittedAtOnce {
                restart: Some(s), ..
            } => s.text(" because of --no-wait"),
            NotAdmittedAtOnce { .. } => "not admitted at once (--no-wait)".into(),
            Timeout(d, Some(s)) => s.text(&format!(": the run's --timeout of {} ran out", go(*d))),
            Timeout(d, None) => format!("not admitted within {} (--timeout); refusing", go(*d)),
            Cancelled => "the request was cancelled".into(),
            Strict(e) | DoctorState(e) => e.error(),
            OtherFormat(n) => {
                format!("state format {n} is not supported; run coreslot doctor --reset")
            }
            GaveUp(h) => {
                let name = h.format().unwrap_or_else(|| hold(h));
                format!("gave up after {MAX_STOPS} memory stops (run {name})")
            }
            SectionHeld => "the admission section stayed held".into(),
            NoSuchTicket {
                target: TicketRef::Label(l),
                ..
            } => format!("no waiting ticket has the label {}", label(l)),
            NoSuchTicket {
                verb: Verb::Move,
                target: TicketRef::Id(id),
            } => format!(
                "ticket {} or the one it is placed by is not waiting (admitted, withdrawn or \
                 removed)",
                id.format()
            ),
            NoSuchTicket {
                target: TicketRef::Id(id),
                ..
            } => format!(
                "no waiting ticket {} (it was admitted, withdrawn or removed)",
                id.format()
            ),
            Ambiguous {
                verb,
                label: l,
                ids,
            } => {
                let ids: Vec<String> = ids.iter().map(TicketId::format).collect();
                format!(
                    "{} waiting tickets have the label {}; {} one by id: {}",
                    ids.len(),
                    label(l),
                    verb.name(),
                    ids.join(", ")
                )
            }
            NotLive(id) => format!(
                "no live ticket or hold {} (it ended, or was cancelled or removed)",
                id.format()
            ),
            NoMark(id) => format!(
                "{} carries no such mark, and no live hold of its run does",
                id.format()
            ),
            NoSuchHold {
                verb: Verb::Trim,
                hold: h,
            } => format!(
                "no live hold {} (it has ended, or the id is not a hold's)",
                hold(h)
            ),
            NoSuchHold { hold: h, .. } => format!("hold {}: no such live hold", hold(h)),
            CommandExited(l) => {
                let name = match l.as_bytes() {
                    [] => "(no label)".into(),
                    _ => label(l),
                };
                format!("the command of {name} has exited; its run is releasing the hold")
            }
            NotStoppable(h) => format!(
                "hold {}: not stoppable (no victim, or its command has exited)",
                hold(h)
            ),
            ListingFailed(h) => format!(
                "hold {}: {owner}: the process table cannot be read",
                hold(h)
            ),
            PidReused(h, pid) => format!(
                "hold {}: {owner}: pid {} is gone or started after the hold",
                hold(h),
                pid.get()
            ),
            SignalFailed(h, errno) => {
                let why = match errno {
                    1 => "operation not permitted".to_owned(),
                    3 => "no such process".to_owned(),
                    n => format!("errno {n}"),
                };
                format!("hold {}: {why}", hold(h))
            }
            Live { holds, tickets } => {
                let kind = |jobs: &[LiveJob], kind: &str| {
                    let each = jobs.iter().map(|j| match j.label.as_bytes() {
                        [] => format!("pid {}", j.pid.get()),
                        _ => format!("pid {}, {}", j.pid.get(), escape_human(&j.label)),
                    });
                    let (n, s) = (jobs.len(), if jobs.len() == 1 { "" } else { "s" });
                    let each: Vec<String> = each.collect();
                    (n > 0).then(|| format!("{n} live {kind}{s} ({})", each.join(", ")))
                };
                let both = [kind(holds, "hold"), kind(tickets, "ticket")];
                both.into_iter().flatten().collect::<Vec<_>>().join("; ")
            }
            Usage(Misuse::TrimToZero) => "trim --to: want more than 0".into(),
            Usage(Misuse::TrimAboveAsked(asked)) => {
                format!("trim --to: at most the {} it asked for", format_mib(*asked))
            }
            Usage(Misuse::NextToItself) => "move: a ticket cannot be moved next to itself".into(),
        }
    }
}

/// `d` as Go's `Duration.String` prints it: `1s`, `1m30s`, `1h0m0s`, `1.5s`, `250ms`.
fn go(d: Duration) -> String {
    let ns = d.as_nanos();
    let frac = |v: u128, unit: u128, digits: usize| {
        let f = format!("{:0digits$}", v % unit);
        match f.trim_end_matches('0') {
            "" => format!("{}", v / unit),
            f => format!("{}.{f}", v / unit),
        }
    };
    let (h, m) = (ns / 3_600_000_000_000, ns / 60_000_000_000 % 60);
    let s = frac(ns % 60_000_000_000, 1_000_000_000, 9);
    match ns {
        0 => "0s".into(),
        1..1_000 => format!("{ns}ns"),
        1_000..1_000_000 => format!("{}µs", frac(ns, 1_000, 3)),
        1_000_000..1_000_000_000 => format!("{}ms", frac(ns, 1_000_000, 6)),
        _ if h > 0 => format!("{h}h{m}m{s}s"),
        _ if m > 0 => format!("{m}m{s}s"),
        _ => format!("{s}s"),
    }
}
