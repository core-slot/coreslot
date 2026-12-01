//! admit.lock's informational body (PROTOCOL.md section 7.7).

use crate::spec::WallNs;
use crate::wire::strict::{ANY_INT, Malformed, check, read_strict};

/// The pid of the client that last entered the admission section and the wall clock of that entry.
/// It is for display only: a reader tolerates an empty, stale or malformed body and never acts on
/// it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdmitLock {
    pub pid: i64,
    pub entered_ns: WallNs,
}

impl AdmitLock {
    /// Any error means the body is not to be shown.
    pub fn decode(body: &[u8]) -> Result<AdmitLock, Malformed> {
        let o = read_strict(body)?;
        let (pid, ns) = (o.int("pid", ANY_INT)?, o.int("entered_ns", ANY_INT)?);
        let a = AdmitLock {
            pid,
            entered_ns: WallNs(ns),
        };
        a.check().map(|()| a)
    }

    /// `{"pid":<pid>,"entered_ns":<ns>}`; a value no reader would accept is refused.
    pub fn encode(&self) -> Result<Vec<u8>, Malformed> {
        self.check()?;
        let (pid, ns) = (self.pid, self.entered_ns.0);
        Ok(format!(r#"{{"pid":{pid},"entered_ns":{ns}}}"#).into_bytes())
    }

    /// The one rule of the body, applied by the writer and by every reader: a positive pid and an
    /// entry time of at least 0.
    fn check(&self) -> Result<(), Malformed> {
        let ok = self.pid > 0 && self.entered_ns.0 >= 0;
        check(ok, "pid is at least 1 and entered_ns at least 0")
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let a = AdmitLock {
            pid: 4711,
            entered_ns: WallNs(1791720000000000000),
        };
        let body = a.encode().unwrap();
        assert_eq!(body, br#"{"pid":4711,"entered_ns":1791720000000000000}"#);
        assert_eq!(AdmitLock::decode(&body), Ok(a));
    }

    // One rule for the writer and the readers. Mutation: let the reader skip it; the pid 0 and
    // negative rows go red.
    #[test]
    fn one_rule() {
        for (pid, entered) in [(0, 1), (-3, 1), (1, -1)] {
            assert!(
                AdmitLock {
                    pid,
                    entered_ns: WallNs(entered)
                }
                .encode()
                .is_err()
            );
        }
        for body in [
            "",
            "{}",
            r#"{"pid":0,"entered_ns":1}"#,
            r#"{"pid":-3,"entered_ns":1}"#,
            r#"{"pid":4711,"entered_ns":-1}"#,
            r#"{"pid":4711}"#,
            r#"{"pid":"4711","entered_ns":1}"#,
            r#"{"pid":4711,"pid":4712,"entered_ns":1}"#,
            r#"{"pid":4711,"entered_ns":1.5}"#,
            "[4711,1]",
        ] {
            assert!(AdmitLock::decode(body.as_bytes()).is_err(), "{body}");
        }
    }
}
