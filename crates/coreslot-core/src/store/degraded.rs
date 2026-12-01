//! The degraded-mode record (PROTOCOL.md section 7.9): degraded mode is recorded exactly while
//! `degraded` exists, whatever its body.

use std::ffi::OsStr;
use std::io::ErrorKind::NotFound;

use crate::errors::StateError;
use crate::store::Store;
use crate::store::layout::Entry;
use crate::store::policy::unusable;
use crate::wire::files::Degraded;
use crate::wire::strict::{MAX_BODY_BYTES, Malformed};

/// A recorded degraded mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DegradedRecord {
    Read(Degraded),
    /// The file exists and its body cannot be read: degraded mode all the same.
    Malformed,
}

impl Store {
    /// The degraded record: `None` when degraded mode is not recorded.
    pub fn degraded(&self) -> Result<Option<DegradedRecord>, StateError> {
        let Some(body) = self.read_small(Entry::Degraded, MAX_BODY_BYTES)? else {
            return Ok(None);
        };
        Ok(Some(match Degraded::decode(&body) {
            Ok(d) => DegradedRecord::Read(d),
            Err(_) => DegradedRecord::Malformed,
        }))
    }

    /// Records a fail-open run: `reason` becomes the most recent reason, the count increases by
    /// one, and `first_ns` is kept, or now when there was no readable record. Inside the section
    /// only.
    pub fn record_degraded(&self, reason: &[u8]) -> Result<(), StateError> {
        let mut rec = match self.degraded()? {
            Some(DegradedRecord::Read(old)) => old,
            _ => Degraded {
                reason: String::new(),
                first_ns: self.now_ns(),
                count: 0,
            },
        };
        rec.reason = String::from_utf8_lossy(reason).into_owned();
        rec.count = rec.count.saturating_add(1);
        let path = self.path.join(Entry::Degraded.row().name);
        let body = encode_shortened(rec).map_err(|m| unusable(&path, m.0))?;
        self.replace(Entry::Degraded, OsStr::new(""), &body)
    }

    /// Removes the degraded record; no record is no error. Inside the section only.
    pub fn clear_degraded_record(&self) -> Result<(), StateError> {
        let name = OsStr::new(Entry::Degraded.row().name);
        match self.root.unlink(name) {
            Err(e) if e.kind() != NotFound => Err(unusable(&self.path.join(name), e)),
            _ => Ok(()),
        }
    }
}

/// The record's body, its reason shortened on a character boundary until the body fits 8 KiB.
fn encode_shortened(mut d: Degraded) -> Result<Vec<u8>, Malformed> {
    loop {
        match d.encode() {
            Ok(body) => return Ok(body),
            Err(e) if d.reason.is_empty() => return Err(e),
            Err(_) => {}
        }
        // Drop at least the excess of the escaped reason, and try again.
        let escaped = serde_json::to_string(&d.reason).map_or(d.reason.len(), |s| s.len());
        let rest = format!(
            r#"{{"reason":,"first_ns":{},"count":{}}}"#,
            d.first_ns.0, d.count
        );
        let over = (escaped + rest.len()).saturating_sub(MAX_BODY_BYTES).max(1);
        let mut cut = d.reason.len().saturating_sub(over);
        while !d.reason.is_char_boundary(cut) {
            cut -= 1;
        }
        d.reason.truncate(cut);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::spec::WallNs;
    use crate::store::policy::tests::{Scratch, ok, open};

    fn read(d: Option<DegradedRecord>) -> Degraded {
        match d {
            Some(DegradedRecord::Read(d)) => d,
            _ => panic!("no readable record"),
        }
    }

    /// A record counts the fail-open runs and keeps its first time; one over a malformed record
    /// starts anew; clearing removes it, and clearing nothing is no error. Mutation: start a new
    /// record over a readable one.
    #[test]
    fn the_record_counts_and_restarts_over_a_malformed_one() {
        let s = Scratch::new();
        let store = open(&s);
        assert_eq!(ok(store.degraded()), None);
        ok(store.record_degraded(b"first"));
        let first = read(ok(store.degraded()));
        ok(store.record_degraded(b"second \xff"));
        let second = read(ok(store.degraded()));
        assert_eq!((second.count, second.first_ns), (2, first.first_ns));
        assert_eq!(second.reason, "second \u{fffd}");
        let p = s.state().join("degraded");
        std::fs::write(&p, r#"{"reason":"x","first_ns":1,"count":7,"count":8}"#).unwrap();
        assert_eq!(ok(store.degraded()), Some(DegradedRecord::Malformed));
        ok(store.record_degraded(b"third"));
        let third = read(ok(store.degraded()));
        assert_eq!(third.count, 1);
        assert!(third.first_ns > WallNs(1));
        ok(store.clear_degraded_record());
        assert_eq!(ok(store.degraded()), None);
        ok(store.clear_degraded_record());
    }

    /// A reason too long for 8 KiB is shortened on a character boundary until the body fits.
    /// Mutation: encode the record once, without shortening.
    #[test]
    fn a_long_reason_is_shortened_to_fit() {
        let s = Scratch::new();
        let store = open(&s);
        for (reason, least) in [
            ("é".repeat(5000), MAX_BODY_BYTES - 8),
            ("\u{1}".repeat(3000), 0),
        ] {
            ok(store.record_degraded(reason.as_bytes()));
            let body = std::fs::read(s.state().join("degraded")).unwrap();
            assert!(
                (least..=MAX_BODY_BYTES).contains(&body.len()),
                "{}",
                body.len()
            );
            assert!(reason.starts_with(&read(ok(store.degraded())).reason));
        }
    }
}
