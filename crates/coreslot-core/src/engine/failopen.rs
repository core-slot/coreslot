//! What a run that fails open writes (PROTOCOL.md section 14). The engine never decides on its
//! own to run outside the budget: its caller does, and asks here what that run may write.

use crate::engine::errors::{Open, Refusal};
use crate::errors::StateError;

/// What a fail-open run writes. `reason` is the text of its notice, of `CORESLOT_UNBUDGETED` and
/// of `degraded`; `publish_hold` is its unbudgeted hold, with a need of 0, and `record_degraded`
/// its degraded record, each written only where the state directory is usable.
pub struct FailOpen {
    pub reason: Vec<u8>,
    pub publish_hold: bool,
    pub record_degraded: bool,
}

/// What a run that fails open because of `e` writes. Under a state error it publishes its
/// unbudgeted hold and records the reason in `degraded`. Under another format (section 15.2) it
/// writes nothing, and neither under a malformed `FORMAT`: a client writes only into a directory
/// whose `FORMAT` it has read and understood.
pub fn fail_open_for(e: &Open) -> FailOpen {
    let (reason, writes) = match e {
        Open::OtherFormat(n) => (Refusal::OtherFormat(*n).text(), false),
        Open::State(e @ StateError::MalformedFormat { .. }) => (e.text(), false),
        Open::State(e) => (e.text(), true),
    };
    FailOpen {
        reason: reason.into_bytes(),
        publish_hold: writes,
        record_degraded: writes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A state error publishes the unbudgeted hold and records `degraded`; another format and a
    /// malformed `FORMAT` write nothing. Mutation: record `degraded` under another format, and
    /// its row reddens.
    #[test]
    fn another_format_writes_nothing() {
        let unusable = StateError::Unusable {
            path: b"/s".to_vec(),
            detail: "gone".into(),
        };
        let malformed = StateError::MalformedFormat {
            body: b"x".to_vec(),
        };
        let got = [
            Open::OtherFormat(9),
            Open::State(malformed),
            Open::State(unusable),
        ]
        .map(|e| {
            let f = fail_open_for(&e);
            let reason = String::from_utf8(f.reason).unwrap_or_default();
            (reason, f.publish_hold, f.record_degraded)
        });
        let other = "state format 9 is not supported; run coreslot doctor --reset";
        let want = [
            (other.to_owned(), false, false),
            (r#"malformed FORMAT "x""#.to_owned(), false, false),
            ("/s: gone".to_owned(), true, true),
        ];
        assert_eq!(got, want);
    }
}
