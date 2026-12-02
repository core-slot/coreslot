//! What the engine refuses, and the class of exit status each refusal ends a command with
//! (PROTOCOL.md sections 14 and 19).

use std::time::Duration;

use crate::engine::cancel::TicketRef;
use crate::errors::StateError;
use crate::spec::{HoldName, MAX_STOPS, Mib, Pid, TicketId, Untrusted, format_mib};
use crate::store::side::hold_id;
use crate::wire::escape::escape_human;

/// Why the engine was not opened: a state error, or a state directory whose `FORMAT` names a
/// format this client does not implement (PROTOCOL.md section 15.2), which is no state error.
pub enum Open {
    State(StateError),
    OtherFormat(u32),
}

/// What the engine declines to do; nothing it would have written is written. Each refusal
/// carries what it refuses, so that its text is said here and nowhere else.
pub enum Refusal {
    /// A `--no-wait` run that was not admitted at once; a container request's waits on no hold.
    NotAdmittedAtOnce { container: bool },
    /// A run whose `--timeout`, given here, ran out, with `--on-timeout fail`.
    Timeout(Duration),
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
    /// No waiting ticket is the one named.
    NoSuchTicket(TicketRef),
    /// A label that names several waiting tickets: their ids.
    Ambiguous(Vec<TicketId>),
    /// A mark set on an id that is no live ticket or hold.
    NotLive(TicketId),
    /// A mark removed from an id that carries none, nor does a live hold of its run.
    NoMark(TicketId),
    /// No live hold has the id of this name.
    NoSuchHold(HoldName),
    /// A trim of a hold whose command has exited.
    CommandExited(HoldName),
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
    /// A request the command line should not have made.
    Usage(Misuse),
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
}

/// The class of exit status of PROTOCOL.md section 19 that a refusal ends a command with; the
/// binary maps it to its own status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitClass {
    Usage,
    Refusal,
}

impl ExitClass {
    /// The exit status section 19 gives the class.
    pub fn code(self) -> u8 {
        match self {
            ExitClass::Usage => 64,
            ExitClass::Refusal => 75,
        }
    }
}

impl Refusal {
    /// The class of exit status of PROTOCOL.md section 19, one row per refusal.
    pub fn exit(&self) -> ExitClass {
        match self {
            Refusal::Usage(_) => ExitClass::Usage,
            _ => ExitClass::Refusal,
        }
    }

    /// What the refusal says, after the command's own "coreslot: <command> refused: " (a usage
    /// error's, after "coreslot: "). A label goes through the escaper.
    pub fn text(&self) -> String {
        use Refusal::*;
        let hold = |h: &HoldName| hold_id(h).map_or_else(|| "?".to_owned(), |id| id.format());
        let owner = "not known to be the run's process";
        match self {
            NotAdmittedAtOnce { .. } => "not admitted at once (--no-wait)".into(),
            Timeout(d) => format!("not admitted within {} (--timeout); refusing", go(*d)),
            Cancelled => "the request was cancelled".into(),
            Strict(e) => format!("state error: {}", e.text()),
            OtherFormat(n) => {
                format!("state format {n} is not supported; run coreslot doctor --reset")
            }
            GaveUp(h) => {
                let name = h.format().unwrap_or_else(|| hold(h));
                format!("gave up after {MAX_STOPS} memory stops (run {name})")
            }
            SectionHeld => "the admission section stayed held".into(),
            NoSuchTicket(TicketRef::Id(id)) => format!(
                "no waiting ticket {} (it was admitted, withdrawn or removed)",
                id.format()
            ),
            NoSuchTicket(TicketRef::Label(l)) => format!(
                "no waiting ticket has the label {}",
                escape_human(&Untrusted::new(l.as_bytes().to_vec()))
            ),
            Ambiguous(ids) => {
                let ids: Vec<String> = ids.iter().map(TicketId::format).collect();
                let n = ids.len();
                format!(
                    "{n} waiting tickets have that label; name one by id: {}",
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
            NoSuchHold(h) => format!("hold {}: no such live hold", hold(h)),
            CommandExited(h) => format!(
                "the command of hold {} has exited; its run is releasing the hold",
                hold(h)
            ),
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::spec::{Label, WallNs};

    fn every() -> Vec<Refusal> {
        use Refusal::*;
        let pid = Pid::new(4711).unwrap();
        let id = |seq| TicketId {
            order_key: 1_791_720_600_000_000_000,
            pid,
            seq,
        };
        let unusable = StateError::Unusable {
            path: b"/s".to_vec(),
            detail: "gone".into(),
        };
        let label = |l: &str| Label::new(l.as_bytes().to_vec()).unwrap();
        let h = || HoldName::new(WallNs(1_791_720_600_000_000_000), pid, 2, &label("a b")).unwrap();
        let job = |pid: i64, l: &str| LiveJob {
            pid: Pid::new(pid).unwrap(),
            label: Untrusted::new(l.as_bytes().to_vec()),
        };
        vec![
            NotAdmittedAtOnce { container: false },
            Timeout(Duration::from_secs(1)),
            Timeout(Duration::from_millis(90_500)),
            Timeout(Duration::from_secs(3600)),
            Timeout(Duration::from_millis(250)),
            Cancelled,
            Strict(unusable),
            OtherFormat(9),
            GaveUp(h()),
            SectionHeld,
            NoSuchTicket(TicketRef::Id(id(1))),
            NoSuchTicket(TicketRef::Label(label("ci\x1b[2J"))),
            Ambiguous(vec![id(1), id(2)]),
            NotLive(id(1)),
            NoMark(id(1)),
            NoSuchHold(h()),
            CommandExited(h()),
            NotStoppable(h()),
            ListingFailed(h()),
            PidReused(h(), pid),
            SignalFailed(h(), 3),
            SignalFailed(h(), 1),
            Live {
                holds: vec![job(4711, "hold:three")],
                tickets: vec![job(7, "ci:o-r\x1b[2J"), job(8, "")],
            },
            Live {
                holds: vec![],
                tickets: vec![job(7, "a")],
            },
            Usage(Misuse::TrimToZero),
            Usage(Misuse::TrimAboveAsked(Mib(2048))),
        ]
    }

    /// Every refusal ends its command with PROTOCOL.md section 19's refusal status, 75, and a
    /// usage error with 64; each says what the Go client said, naming what it refuses, its labels
    /// escaped. Mutations: give the refusal class the status 70, and every refusal's row reddens;
    /// print a label without the escaper, and the label rows redden.
    #[test]
    fn each_refusal_is_section_19s_refusal_or_usage_error() {
        let got: Vec<(u8, String)> = every()
            .iter()
            .map(|r| (r.exit().code(), r.text()))
            .collect();
        let hold = "hold 01791720600000000000-0000004711-000002";
        let want = [
            "not admitted at once (--no-wait)",
            "not admitted within 1s (--timeout); refusing",
            "not admitted within 1m30.5s (--timeout); refusing",
            "not admitted within 1h0m0s (--timeout); refusing",
            "not admitted within 250ms (--timeout); refusing",
            "the request was cancelled",
            "state error: /s: gone",
            "state format 9 is not supported; run coreslot doctor --reset",
            "gave up after 3 memory stops (run 01791720600000000000-0000004711-000002-a_b)",
            "the admission section stayed held",
            "no waiting ticket 01791720600000000000-0000004711-000001 (it was admitted, withdrawn \
             or removed)",
            "no waiting ticket has the label ci\\x1b[2J",
            "2 waiting tickets have that label; name one by id: \
             01791720600000000000-0000004711-000001, 01791720600000000000-0000004711-000002",
            "no live ticket or hold 01791720600000000000-0000004711-000001 (it ended, or was \
             cancelled or removed)",
            "01791720600000000000-0000004711-000001 carries no such mark, and no live hold of its \
             run does",
            &format!("{hold}: no such live hold"),
            "the command of hold 01791720600000000000-0000004711-000002 has exited; its run is \
             releasing the hold",
            &format!("{hold}: not stoppable (no victim, or its command has exited)"),
            &format!("{hold}: not known to be the run's process: the process table cannot be read"),
            &format!(
                "{hold}: not known to be the run's process: pid 4711 is gone or started after the \
                 hold"
            ),
            &format!("{hold}: no such process"),
            &format!("{hold}: operation not permitted"),
            "1 live hold (pid 4711, hold:three); 2 live tickets (pid 7, ci:o-r\\x1b[2J, pid 8)",
            "1 live ticket (pid 7, a)",
            "trim --to: want more than 0",
            "trim --to: at most the 2 GiB it asked for",
        ];
        let n = want.len();
        let code = |i: usize| if i + 2 < n { 75 } else { 64 };
        let want: Vec<(u8, String)> = (want.iter().enumerate())
            .map(|(i, t)| (code(i), (*t).to_owned()))
            .collect();
        assert_eq!(got, want);
    }
}
