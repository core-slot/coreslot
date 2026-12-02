//! How a failure of the store becomes the engine's, under the error classes of PROTOCOL.md
//! section 14: a state error, another format (section 15.2, which is not a state error) and a
//! section held past its bound each stay distinct, so that a caller acts on each.

use crate::engine::errors::{Open, Refusal};
use crate::errors::StateError;
use crate::store::format::FormatState;
use crate::store::section::Busy;

/// A state error refuses where it reaches a refusal: a verb's always, a run's under `--strict`.
impl From<StateError> for Refusal {
    fn from(e: StateError) -> Refusal {
        Refusal::Strict(e)
    }
}

impl From<Open> for Refusal {
    fn from(e: Open) -> Refusal {
        match e {
            Open::State(e) => Refusal::Strict(e),
            Open::OtherFormat(n) => Refusal::OtherFormat(n),
        }
    }
}

impl From<Busy> for Refusal {
    fn from(b: Busy) -> Refusal {
        match b {
            Busy::Held => Refusal::SectionHeld,
            Busy::OtherFormat(n) => Refusal::OtherFormat(n),
            Busy::State(e) => Refusal::Strict(e),
        }
    }
}

/// Whether the engine may use a state directory whose `FORMAT` reads `f`: an absent one (the
/// first section entry writes it) and this client's own may be used; another format is refused
/// with its number, and a malformed one is a state error.
pub(crate) fn understood(f: FormatState) -> Result<(), Open> {
    match f {
        FormatState::Absent | FormatState::Ours => Ok(()),
        FormatState::Other(n) => Err(Open::OtherFormat(n)),
        FormatState::Malformed(e) => Err(Open::State(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unusable() -> StateError {
        StateError::Unusable {
            path: b"/s".to_vec(),
            detail: "gone".into(),
        }
    }

    /// Each failure of the store keeps its class as a refusal. Mutation: make a held section a
    /// state error, and its row reddens.
    #[test]
    fn failures_keep_their_class() {
        let got: Vec<String> = [
            Refusal::from(unusable()),
            Refusal::from(Open::State(unusable())),
            Refusal::from(Open::OtherFormat(9)),
            Refusal::from(Busy::Held),
            Refusal::from(Busy::OtherFormat(6)),
            Refusal::from(Busy::State(unusable())),
        ]
        .iter()
        .map(Refusal::text)
        .collect();
        let format = |n| format!("state format {n} is not supported; run coreslot doctor --reset");
        let state = "state error: /s: gone".to_owned();
        let held = "the admission section stayed held".to_owned();
        let want = [
            state.clone(),
            state.clone(),
            format(9),
            held,
            format(6),
            state,
        ];
        assert_eq!(got, want);
    }

    /// Only an absent `FORMAT` and this client's own are used. Mutation: take another format for
    /// ours, and its row reddens.
    #[test]
    fn only_this_format_is_understood() {
        let malformed = StateError::MalformedFormat {
            body: b"x".to_vec(),
        };
        let got = [
            FormatState::Absent,
            FormatState::Ours,
            FormatState::Other(9),
            FormatState::Malformed(malformed),
        ]
        .map(|f| match understood(f) {
            Ok(()) => "used".to_owned(),
            Err(Open::OtherFormat(n)) => format!("other {n}"),
            Err(Open::State(e)) => e.text(),
        });
        assert_eq!(got, ["used", "used", "other 9", r#"malformed FORMAT "x""#]);
    }
}
