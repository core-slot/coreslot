//! The small files of the state directory (`FORMAT`, `gen`, `degraded`) and the bodies of the
//! requests that target a ticket: cancel and start requests (PROTOCOL.md sections 7.5 and 7.16)
//! and the order override (section 7.12).

use crate::errors::StateError;
use crate::spec::WallNs;
use crate::wire::strict::{ANY_INT, MAX_BODY_BYTES, Malformed, check, malformed, read_strict};

/// `$S/FORMAT`: the line `coreslot-protocol <n>` (PROTOCOL.md section 7.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    pub n: u32,
}

/// The body of `$S/gen` (section 7.8): the gen, never negative, and when it was last reconciled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gen {
    pub value: i64,
    pub reconciled_ns: WallNs,
}

/// The body of `$S/degraded` (section 7.9).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Degraded {
    pub reason: String,
    pub first_ns: WallNs,
    pub count: i64,
}

/// The body of a cancel request, and of a start request, whose requester is the starter. Both
/// fields are at least 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cancel {
    pub requested_ns: WallNs,
    pub requester_pid: i64,
}

/// The body of an order override: the ticket's effective order key, at least 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Order {
    pub order_ns: i64,
}

impl Format {
    /// The line with or without its final LF; `<n>` is 1 to 9 ASCII digits. Anything else is a
    /// malformed `FORMAT`, a state error.
    pub fn decode(body: &[u8]) -> Result<Format, StateError> {
        let line = body.strip_suffix(b"\n").unwrap_or(body);
        let digits = line
            .strip_prefix(b"coreslot-protocol ")
            .filter(|d| d.len() <= 9);
        let n = digits.filter(|d| d.iter().all(u8::is_ascii_digit));
        let n = n.and_then(|d| std::str::from_utf8(d).ok()?.parse().ok());
        let refused = || StateError::MalformedFormat {
            body: body.to_vec(),
        };
        n.map(|n| Format { n }).ok_or_else(refused)
    }

    pub fn encode(&self) -> Vec<u8> {
        format!("coreslot-protocol {}\n", self.n).into_bytes()
    }
}

impl Gen {
    pub fn decode(body: &[u8]) -> Result<Gen, Malformed> {
        let o = read_strict(body)?;
        let (value, ns) = (o.int("gen", ANY_INT)?, o.int("reconciled_ns", ANY_INT)?);
        let g = Gen {
            value,
            reconciled_ns: WallNs(ns),
        };
        g.check().map(|()| g)
    }

    pub fn encode(&self) -> Result<Vec<u8>, Malformed> {
        self.check()?;
        let (g, ns) = (self.value, self.reconciled_ns.0);
        Ok(format!(r#"{{"gen":{g},"reconciled_ns":{ns}}}"#).into_bytes())
    }

    fn check(&self) -> Result<(), Malformed> {
        check(self.value >= 0, "gen is negative")
    }
}

impl Degraded {
    pub fn decode(body: &[u8]) -> Result<Degraded, Malformed> {
        let o = read_strict(body)?;
        let first_ns = WallNs(o.int("first_ns", ANY_INT)?);
        let count = o.int("count", ANY_INT)?;
        Ok(Degraded {
            reason: o.str("reason")?.to_owned(),
            first_ns,
            count,
        })
    }

    /// The body; a reason that makes it exceed 8 KiB is refused, and the caller shortens it.
    pub fn encode(&self) -> Result<Vec<u8>, Malformed> {
        let reason = serde_json::to_string(&self.reason).map_err(|e| malformed(e.to_string()))?;
        let (ns, count) = (self.first_ns.0, self.count);
        let b = format!(r#"{{"reason":{reason},"first_ns":{ns},"count":{count}}}"#);
        check(b.len() <= MAX_BODY_BYTES, "body exceeds 8 KiB")?;
        Ok(b.into_bytes())
    }
}

impl Cancel {
    pub fn decode(body: &[u8]) -> Result<Cancel, Malformed> {
        let o = read_strict(body)?;
        let requested_ns = WallNs(o.int("requested_ns", ANY_INT)?);
        let c = Cancel {
            requested_ns,
            requester_pid: o.int("requester_pid", ANY_INT)?,
        };
        c.check().map(|()| c)
    }

    pub fn encode(&self) -> Result<Vec<u8>, Malformed> {
        self.check()?;
        let (ns, pid) = (self.requested_ns.0, self.requester_pid);
        Ok(format!(r#"{{"requested_ns":{ns},"requester_pid":{pid}}}"#).into_bytes())
    }

    fn check(&self) -> Result<(), Malformed> {
        let ok = self.requested_ns.0 >= 0 && self.requester_pid >= 0;
        check(ok, "requested_ns and requester_pid are at least 0")
    }
}

impl Order {
    pub fn decode(body: &[u8]) -> Result<Order, Malformed> {
        let o = Order {
            order_ns: read_strict(body)?.int("order_ns", ANY_INT)?,
        };
        o.check().map(|()| o)
    }

    pub fn encode(&self) -> Result<Vec<u8>, Malformed> {
        self.check()?;
        Ok(format!(r#"{{"order_ns":{}}}"#, self.order_ns).into_bytes())
    }

    fn check(&self) -> Result<(), Malformed> {
        check(self.order_ns >= 0, "order_ns is negative")
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn refused<T>(decode: fn(&[u8]) -> Result<T, Malformed>, bodies: &str) {
        for body in bodies.lines() {
            assert!(decode(body.as_bytes()).is_err(), "accepted {body}");
        }
    }

    #[test]
    fn format_line() {
        let good: [(&[u8], u32); 5] = [
            (b"coreslot-protocol 8\n", 8),
            (b"coreslot-protocol 8", 8),
            (b"coreslot-protocol 04\n", 4),
            (b"coreslot-protocol 0", 0),
            (b"coreslot-protocol 999999999\n", 999_999_999),
        ];
        for (body, n) in good {
            assert_eq!(Format::decode(body).ok(), Some(Format { n }), "{body:?}");
        }
        let bad: [&[u8]; 13] = [
            b"",
            b"\n",
            b"coreslot-protocol \n",
            b"coreslot-protocol x\n",
            b"coreslot-protocol 1234567890\n",
            b"coreslot-protocol +8\n",
            b"coreslot-protocol 8\r\n",
            b"coreslot-protocol  8\n",
            b"coreslot-protocol 8 \n",
            b"coreslot-protocol 8\n\n",
            b"coreslot-protocol 8\n9\n",
            b"coreslot-protocol 8\n9",
            b"Coreslot-protocol 8\n",
        ];
        for body in bad {
            let got = Format::decode(body);
            let same = matches!(&got, Err(StateError::MalformedFormat { body: b }) if b == body);
            assert!(same, "{body:?}");
        }
        assert_eq!(Format { n: 8 }.encode(), b"coreslot-protocol 8\n");
    }

    #[test]
    fn gen_and_degraded() {
        let g = Gen::decode(br#" {"gen":41,"reconciled_ns":1791719990000000000,"x":{"y":[1]}} "#);
        assert_eq!(
            g.map(|g| (g.value, g.reconciled_ns.0)),
            Ok((41, 1791719990000000000))
        );
        refused(
            Gen::decode,
            r#"{
{"gen":1}
{"gen":1,"reconciled_ns":2,"gen":3}
{"gen":1,"reconciled_ns":2,"x":{"a":1,"a":2}}
{"gen":1.0,"reconciled_ns":2}
{"gen":1e3,"reconciled_ns":2}
{"gen":-1,"reconciled_ns":2}
[1,2]
{"gen":1,"reconciled_ns":"2"}
{"gen":1,"reconciled_ns":2} {}
{"gen":1,"reconciled_ns":2,"s":"\ud800"}
{"gen":1,"reconciled_ns":99999999999999999999}"#,
        );
        assert!(Gen::decode(b"").is_err());
        assert!(Gen::decode(b"{\"gen\":1,\"reconciled_ns\":2,\"s\":\"\xff\"}").is_err());
        let g = Gen {
            value: 42,
            reconciled_ns: WallNs(7),
        };
        assert_eq!(g.encode().unwrap(), br#"{"gen":42,"reconciled_ns":7}"#);
        assert!(Gen { value: -1, ..g }.encode().is_err());

        let reason = "state: <inode> \"mismatch\"\n".to_owned();
        let d = Degraded {
            reason,
            first_ns: WallNs(5),
            count: 2,
        };
        let b = d.encode().unwrap();
        let want = r#"{"reason":"state: <inode> \"mismatch\"\n","first_ns":5,"count":2}"#;
        assert_eq!(String::from_utf8(b.clone()).unwrap(), want);
        assert_eq!(Degraded::decode(&b), Ok(d.clone()));
        refused(
            Degraded::decode,
            r#"not json
{"reason":"x","first_ns":1}
{"reason":1,"first_ns":1,"count":1}
{"reason":"x","first_ns":1,"count":1,"count":2}"#,
        );
        let long = Degraded {
            reason: "x".repeat(MAX_BODY_BYTES),
            ..d
        };
        assert!(long.encode().is_err());
    }

    // A duplicate spelled with an escape is among the rows. Mutation: compare keys before
    // unescaping in the strict reader; that row is then accepted and this goes red.
    #[test]
    fn cancel_body() {
        let c = Cancel {
            requested_ns: WallNs(5),
            requester_pid: 4711,
        };
        let good = r#"{"requested_ns":5,"requester_pid":4711}
{"requested_ns":5,"future":{"a":[1]},"requester_pid":4711}"#;
        for body in good
            .lines()
            .chain([" {\"requested_ns\":5,\"requester_pid\":4711}\n"])
        {
            assert_eq!(Cancel::decode(body.as_bytes()), Ok(c), "{body}");
        }
        let zeros = Cancel::decode(br#"{"requested_ns":0,"requester_pid":0}"#).unwrap();
        assert_eq!((zeros.requested_ns.0, zeros.requester_pid), (0, 0));
        refused(
            Cancel::decode,
            r#"{"requested_ns":5,"requested_ns":6,"requester_pid":4711}
{"requested_ns":5,"requested\u005fns":6,"requester_pid":4711}
{"requested_ns":5}
{"requester_pid":4711}
{"requested_ns":5,"requester_pid":"4711"}
{"requested_ns":5.0,"requester_pid":4711}
{"requested_ns":-1,"requester_pid":4711}
{"requested_ns":null,"requester_pid":4711}
{"requested_ns":5,"requester_pid":-1}
{"requested_ns":5,"requester_pid":4711,"\ud800":1}
"x""#,
        );
        assert!(Cancel::decode(b"").is_err());
        assert_eq!(
            c.encode().unwrap(),
            br#"{"requested_ns":5,"requester_pid":4711}"#
        );
        assert!(
            Cancel {
                requested_ns: WallNs(-1),
                ..c
            }
            .encode()
            .is_err()
        );
        assert!(
            Cancel {
                requester_pid: -1,
                ..c
            }
            .encode()
            .is_err()
        );
    }

    // Mutations: accepting a negative order_ns, or a missing key, reddens a row.
    #[test]
    fn order_body() {
        let b = Order { order_ns: 42 }.encode().unwrap();
        assert_eq!(b, br#"{"order_ns":42}"#);
        assert_eq!(Order::decode(&b), Ok(Order { order_ns: 42 }));
        assert!(Order { order_ns: -1 }.encode().is_err());
        refused(
            Order::decode,
            r#"{"order_ns":-1}
{}
{"order_ns":1,"order_ns":2}
{"order_ns":1.5}
{"order_ns":"1"}
{"order_ns":9223372036854775808}
[1]"#,
        );
        let largest = Order::decode(br#" {"order_ns":9223372036854775807,"later":[1]} "#);
        assert_eq!(largest, Ok(Order { order_ns: i64::MAX }));
    }
}
