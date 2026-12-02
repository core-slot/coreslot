//! The environment of a run's command (PROTOCOL.md section 17).

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};

use crate::spec::HoldName;

/// The hold the command inherits at descriptor 3.
pub const HOLD: &str = "CORESLOT_HOLD";
/// Why the command runs outside the budget.
pub const UNBUDGETED: &str = "CORESLOT_UNBUDGETED";
/// Telemetry is on for the run the command runs under.
pub const TELEMETRY: &str = "CORESLOT_TELEMETRY";
/// The prefix of every grant variable an older client set.
const GRANTED: &str = "CORESLOT_GRANTED_";

/// Whether `key` is grant context, which a command gets only from its own run; the state
/// directory's override is not.
fn is_context(key: &OsStr) -> bool {
    key.as_bytes().starts_with(GRANTED.as_bytes())
        || [HOLD, UNBUDGETED, TELEMETRY].iter().any(|k| key == *k)
}

/// The command's environment: `inherited` without its grant context, each duplicated key at its
/// last value, then in section 17's order `CORESLOT_HOLD` naming `hold`, `CORESLOT_UNBUDGETED`
/// with the reason `unbudgeted` when it is not empty, and `CORESLOT_TELEMETRY=1` when the run
/// records telemetry. Bytes pass through as they came, valid UTF-8 or not.
pub fn child_env(
    hold: Option<&HoldName>,
    unbudgeted: Option<&[u8]>,
    telemetry: bool,
    inherited: &[(OsString, OsString)],
) -> Vec<(OsString, OsString)> {
    let later = |i: usize, key: &OsStr| inherited.iter().skip(i + 1).any(|(k, _)| k == key);
    let mut env: Vec<(OsString, OsString)> = (inherited.iter().enumerate())
        .filter(|&(i, (k, _))| !is_context(k) && !later(i, k))
        .map(|(_, kv)| kv.clone())
        .collect();
    if let Some(name) = hold.and_then(HoldName::format) {
        env.push((HOLD.into(), name.into()));
    }
    if let Some(reason) = unbudgeted.filter(|r| !r.is_empty()) {
        env.push((UNBUDGETED.into(), OsString::from_vec(reason.to_vec())));
    }
    if telemetry {
        env.push((TELEMETRY.into(), "1".into()));
    }
    env
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Each case of the command's environment, byte for byte: the inherited context goes, a
    /// duplicated key keeps its last value, a value that is not UTF-8 passes intact, and the run's own
    /// variables follow in section 17's order. Mutation: keep an inherited `CORESLOT_HOLD`, and
    /// every row reddens.
    #[test]
    fn the_environment_order_table() {
        const NAME: &str = "01791720600000000000-0000004711-000001-gate";
        let hold = HoldName::parse(NAME.as_bytes()).unwrap();
        let inherited: Vec<(OsString, OsString)> = [
            ("PATH", &b"/bin"[..]),
            ("A", b"1"),
            ("CORESLOT_HOLD", b"01791720000000000000-0000000007-000001"),
            ("CORESLOT_GRANTED_MEM", b"4096"),
            ("CORESLOT_GRANTED_CPU", b"2"),
            ("CORESLOT_UNBUDGETED", b"the parent's"),
            ("CORESLOT_TELEMETRY", b"1"),
            ("CORESLOT_STATE_DIR", b"/s"),
            ("A", b"2"),
            ("BIN", b"\xff\xfe"),
        ]
        .iter()
        .map(|(k, v)| ((*k).into(), OsString::from_vec(v.to_vec())))
        .collect();
        let show = |env: Vec<(OsString, OsString)>| {
            let kv = env.iter().map(|(k, v)| {
                let (k, v) = (k.as_bytes().escape_ascii(), v.as_bytes().escape_ascii());
                format!("{k}={v}")
            });
            kv.collect::<Vec<_>>().join(" ")
        };
        let base = r"PATH=/bin CORESLOT_STATE_DIR=/s A=2 BIN=\xff\xfe";
        let rows = [
            ("admitted", true, None, false, " CORESLOT_HOLD=$H"),
            (
                "fail-open with its hold, recording",
                true,
                Some("state dir gone"),
                true,
                " CORESLOT_HOLD=$H CORESLOT_UNBUDGETED=state dir gone CORESLOT_TELEMETRY=1",
            ),
            (
                "fail-open without a hold",
                false,
                Some("timeout"),
                false,
                " CORESLOT_UNBUDGETED=timeout",
            ),
            (
                "an empty reason is none",
                false,
                Some(""),
                true,
                " CORESLOT_TELEMETRY=1",
            ),
            ("nothing of its own", false, None, false, ""),
        ];
        for (name, held, reason, telemetry, own) in rows {
            let env = child_env(
                held.then_some(&hold),
                reason.map(str::as_bytes),
                telemetry,
                &inherited,
            );
            let want = format!("{base}{}", own.replace("$H", NAME));
            assert_eq!(show(env), want, "{name}");
        }
    }
}
