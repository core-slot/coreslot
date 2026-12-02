//! What the engine refuses, and the class of exit status each refusal ends a command with
//! (PROTOCOL.md sections 14 and 19).

use crate::errors::StateError;
use crate::spec::{MAX_STOPS, TicketId};

/// Why the engine was not opened: a state error, or a state directory whose `FORMAT` names a
/// format this client does not implement (PROTOCOL.md section 15.2), which is no state error.
pub enum Open {
    State(StateError),
    OtherFormat(u32),
}

/// What the engine declines to do; nothing it would have written is written.
pub enum Refusal {
    /// A `--no-wait` run that was not admitted at once.
    NotAdmittedAtOnce,
    /// A run whose `--timeout` ran out, with `--on-timeout fail`.
    Timeout,
    /// A waiting ticket whose cancellation was requested.
    Cancelled,
    /// A state error that refuses: a run's under `--strict`, and every verb's.
    Strict(StateError),
    /// `FORMAT` names this format, which this client does not implement.
    OtherFormat(u32),
    /// A run stopped for memory `MAX_STOPS` times.
    GaveUp,
    /// The admission section stayed held for the whole bound.
    SectionHeld,
    NoSuchTicket,
    NoSuchHold,
    /// A label that names several waiting tickets: their ids.
    Ambiguous(Vec<TicketId>),
    /// A reset while something is live: a hold, a ticket or a client inside the section.
    Live,
}

/// The class of exit status of PROTOCOL.md section 19 that a refusal ends a command with; the
/// binary maps it to its own status. Every refusal is one class now that `--refusal-code` is
/// gone, so the table below decides only that a refusal is a refusal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitClass {
    Refusal,
}

impl ExitClass {
    /// The exit status section 19 gives the class.
    pub fn code(self) -> u8 {
        match self {
            ExitClass::Refusal => 75,
        }
    }
}

impl Refusal {
    /// The class of exit status of PROTOCOL.md section 19, one row per refusal.
    pub fn exit(&self) -> ExitClass {
        use Refusal::*;
        match self {
            NotAdmittedAtOnce | Timeout | Cancelled | Strict(_) | OtherFormat(_) | GaveUp
            | SectionHeld | NoSuchTicket | NoSuchHold | Ambiguous(_) | Live => ExitClass::Refusal,
        }
    }

    /// What the refusal says, after the command's own "coreslot: <command> refused: ".
    pub fn text(&self) -> String {
        use Refusal::*;
        match self {
            NotAdmittedAtOnce => "not admitted at once (--no-wait)".into(),
            Timeout => "not admitted within its --timeout; refusing".into(),
            Cancelled => "the request was cancelled".into(),
            Strict(e) => format!("state error: {}", e.text()),
            OtherFormat(n) => {
                format!("state format {n} is not supported; run coreslot doctor --reset")
            }
            GaveUp => format!("gave up after {MAX_STOPS} memory stops"),
            SectionHeld => "the admission section stayed held".into(),
            NoSuchTicket => "no such ticket in the queue".into(),
            NoSuchHold => "no such live hold".into(),
            Ambiguous(ids) => {
                let ids: Vec<String> = ids.iter().map(TicketId::format).collect();
                let n = ids.len();
                format!(
                    "{n} waiting tickets have that label; name one by id: {}",
                    ids.join(", ")
                )
            }
            Live => "something is live (a hold, a ticket or a client inside the admission \
                     section)"
                .into(),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::spec::Pid;

    fn every() -> Vec<Refusal> {
        use Refusal::*;
        let id = |seq| TicketId {
            order_key: 1_791_720_600_000_000_000,
            pid: Pid::new(4711).unwrap(),
            seq,
        };
        let unusable = StateError::Unusable {
            path: b"/s".to_vec(),
            detail: "gone".into(),
        };
        vec![
            NotAdmittedAtOnce,
            Timeout,
            Cancelled,
            Strict(unusable),
            OtherFormat(9),
            GaveUp,
            SectionHeld,
            NoSuchTicket,
            NoSuchHold,
            Ambiguous(vec![id(1), id(2)]),
            Live,
        ]
    }

    /// Every refusal ends its command with PROTOCOL.md section 19's refusal status, 75, and says
    /// what the Go client said. Mutation: give the refusal class the status 70, and every row
    /// reddens.
    #[test]
    fn each_refusal_is_section_19s_refusal() {
        let got: Vec<(u8, String)> = every()
            .iter()
            .map(|r| (r.exit().code(), r.text()))
            .collect();
        let want = [
            "not admitted at once (--no-wait)",
            "not admitted within its --timeout; refusing",
            "the request was cancelled",
            "state error: /s: gone",
            "state format 9 is not supported; run coreslot doctor --reset",
            "gave up after 3 memory stops",
            "the admission section stayed held",
            "no such ticket in the queue",
            "no such live hold",
            "2 waiting tickets have that label; name one by id: \
             01791720600000000000-0000004711-000001, 01791720600000000000-0000004711-000002",
            "something is live (a hold, a ticket or a client inside the admission section)",
        ];
        let want: Vec<(u8, String)> = want.iter().map(|t| (75, (*t).to_owned())).collect();
        assert_eq!(got, want);
    }
}
