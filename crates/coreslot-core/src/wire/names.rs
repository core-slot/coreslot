//! The fixed-width names of tickets, holds and the requests that target a ticket (PROTOCOL.md
//! section 7.1).

use crate::spec::{HoldName, Label, Pid, TicketId, WallNs};

const ORDER_KEY_DIGITS: usize = 20;
const PID_DIGITS: usize = 10;
const SEQ_DIGITS: usize = 6;
const ID_LEN: usize = ORDER_KEY_DIGITS + 1 + PID_DIGITS + 1 + SEQ_DIGITS;
const MAX_DISPLAY: usize = 32;

/// Where a per-process seq counter wraps: 999999 is followed by 0.
pub const SEQ_MODULUS: u32 = 1_000_000;

/// A ticket's file name: its id, then the display it was published with, which is informational
/// and never parsed for meaning (empty when the name has none).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TicketName {
    pub id: TicketId,
    pub display: Vec<u8>,
}

fn display_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'.' || c == b'_'
}

/// Every byte outside `[A-Za-z0-9._]` becomes `_` and the first 32 bytes are kept.
fn sanitize(bytes: &[u8]) -> String {
    let keep = |&c: &u8| if display_byte(c) { char::from(c) } else { '_' };
    bytes.iter().take(MAX_DISPLAY).map(keep).collect()
}

/// The informational suffix of a name derived from a label; an empty label has none.
pub fn display_of(label: &Label) -> String {
    sanitize(label.as_bytes())
}

/// The seq that follows `seq` in a process's counter: it wraps from 999999 to 0.
pub fn next_seq(seq: u32) -> u32 {
    (seq % SEQ_MODULUS + 1) % SEQ_MODULUS
}

/// The order key of a ticket that arrived at `arrival` (PROTOCOL.md section 9): the arrival
/// itself; an arrival before the epoch is 0.
pub fn order_key(arrival: WallNs) -> u64 {
    u64::try_from(arrival.0).unwrap_or(0)
}

/// `%020d-%010d-%06d`: the byte order of these strings is the numeric order of the fields. A
/// seq is below `SEQ_MODULUS`.
fn format_id(first: u64, pid: Pid, seq: u32) -> String {
    format!("{first:020}-{:010}-{seq:06}", pid.get())
}

fn with_display(id: String, display: &[u8]) -> String {
    let d = sanitize(display);
    if d.is_empty() {
        id
    } else {
        format!("{id}-{d}")
    }
}

/// A fixed-width field of ASCII digits only: no sign, no space, no overflow.
fn digits(field: &[u8]) -> Option<u64> {
    if !field.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(field).ok()?.parse().ok()
}

/// The three fields at the start of `name` (the first one in `order_key` whatever it is), and
/// what follows them. A pid outside 1 to `i32::MAX` is no process's, so the name is not one of
/// this client's.
fn parse_fields(name: &[u8]) -> Option<(TicketId, &[u8])> {
    let (id, rest) = name.split_at_checked(ID_LEN)?;
    let (key, id) = id.split_at_checked(ORDER_KEY_DIGITS)?;
    let (pid, seq) = id.strip_prefix(b"-")?.split_at_checked(PID_DIGITS)?;
    let seq = u32::try_from(digits(seq.strip_prefix(b"-")?)?).ok()?;
    let pid = Pid::new(i64::try_from(digits(pid)?).ok()?)?;
    Some((
        TicketId {
            order_key: digits(key)?,
            pid,
            seq,
        },
        rest,
    ))
}

/// A ticket's or hold's name: the three fields, then nothing or `-` and a display of 1 to 32
/// characters of `[A-Za-z0-9._]`.
fn parse_name(name: &[u8]) -> Option<(TicketId, Vec<u8>)> {
    let (id, rest) = parse_fields(name)?;
    let display = rest.strip_prefix(b"-");
    let good =
        |d: &[u8]| (1..=MAX_DISPLAY).contains(&d.len()) && d.iter().all(|&c| display_byte(c));
    if !rest.is_empty() && !display.is_some_and(good) {
        return None;
    }
    Some((id, display.unwrap_or_default().to_vec()))
}

impl TicketId {
    /// Exactly the three fields: the name of a cancel request, a start request or an order
    /// override.
    pub fn parse(name: &[u8]) -> Option<TicketId> {
        let (id, rest) = parse_fields(name)?;
        rest.is_empty().then_some(id)
    }

    pub fn format(&self) -> String {
        format_id(self.order_key, self.pid, self.seq)
    }
}

impl TicketName {
    pub fn new(id: TicketId, label: &Label) -> TicketName {
        let display = display_of(label).into_bytes();
        TicketName { id, display }
    }

    pub fn parse(name: &[u8]) -> Option<TicketName> {
        let (id, display) = parse_name(name)?;
        Some(TicketName { id, display })
    }

    /// The name; a display set by hand is sanitized again, so the name always parses.
    pub fn format(&self) -> String {
        with_display(self.id.format(), &self.display)
    }
}

impl HoldName {
    /// A hold's name; a start before the epoch is no hold's, as its body would be refused.
    pub fn new(start_ns: WallNs, pid: Pid, seq: u32, label: &Label) -> Option<HoldName> {
        let display = display_of(label).into_bytes();
        (start_ns.0 >= 0).then_some(HoldName {
            start_ns,
            pid,
            seq,
            display,
        })
    }

    /// A hold's name; a start above `i64::MAX` is no wall clock, so the name is not a hold's.
    pub fn parse(name: &[u8]) -> Option<HoldName> {
        let (
            TicketId {
                order_key,
                pid,
                seq,
            },
            display,
        ) = parse_name(name)?;
        let start_ns = WallNs(i64::try_from(order_key).ok()?);
        Some(HoldName {
            start_ns,
            pid,
            seq,
            display,
        })
    }

    /// The name, `None` for a start before the epoch; a display set by hand is sanitized again.
    pub fn format(&self) -> Option<String> {
        let id = format_id(u64::try_from(self.start_ns.0).ok()?, self.pid, self.seq);
        Some(with_display(id, &self.display))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn fixture(name: &str) -> Value {
        let path = format!("{}/tests/data/wire/{name}", env!("CARGO_MANIFEST_DIR"));
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    fn label(s: &str) -> Label {
        Label::new(s.as_bytes().to_vec()).unwrap()
    }

    fn id(order_key: u64, pid: i64, seq: u32) -> TicketId {
        let pid = Pid::new(pid).unwrap();
        TicketId {
            order_key,
            pid,
            seq,
        }
    }

    /// A fixture row's id, or `None` for the two rows of each valid section whose pid is 0 or
    /// 9999999999: Go and the grammar call them valid, but a pid is 1 to `i32::MAX` here, so they
    /// are not names of this client.
    fn row_id(row: &Value) -> Option<TicketId> {
        let order_key = row["order_key"].as_str()?.parse().ok()?;
        let seq = u32::try_from(row["seq"].as_u64()?).ok()?;
        Some(TicketId {
            order_key,
            pid: Pid::new(row["pid"].as_i64()?)?,
            seq,
        })
    }

    #[test]
    fn fixture_names() {
        let f = fixture("names.json");
        let text = |row: &Value, key: &str| row[key].as_str().unwrap_or("").to_owned();
        let mut refused = 0;
        for row in f["valid"].as_array().unwrap() {
            let name = text(row, "name");
            let (ticket, hold) = (
                TicketName::parse(name.as_bytes()),
                HoldName::parse(name.as_bytes()),
            );
            let Some(want) = row_id(row) else {
                assert_eq!((ticket, hold), (None, None), "{name}");
                refused += 1;
                continue;
            };
            let (ticket, hold) = (ticket.unwrap(), hold.unwrap());
            assert_eq!((ticket.id, ticket.format()), (want, name.clone()));
            assert_eq!(ticket.display, text(row, "display").into_bytes());
            assert_eq!(
                (hold.pid, hold.seq, hold.display),
                (want.pid, want.seq, ticket.display)
            );
            assert_eq!(u64::try_from(hold.start_ns.0), Ok(want.order_key));
        }
        for row in f["cancel_valid"].as_array().unwrap() {
            let (name, want) = (text(row, "name"), row_id(row));
            assert_eq!(TicketId::parse(name.as_bytes()), want, "{name}");
            refused += usize::from(want.is_none());
            assert!(want.is_none_or(|id| id.format() == name));
        }
        assert_eq!(refused, 4);
        for section in ["invalid", "cancel_invalid"] {
            for row in f[section].as_array().unwrap() {
                let name = text(row, "name").into_bytes();
                assert_eq!(TicketId::parse(&name), None, "{}", row["why"]);
                if section == "invalid" {
                    assert_eq!(TicketName::parse(&name), None, "{}", row["why"]);
                    assert_eq!(HoldName::parse(&name), None, "{}", row["why"]);
                }
            }
        }
    }

    #[test]
    fn fixture_display() {
        for row in fixture("display.json").as_array().unwrap() {
            let l = label(row["label"].as_str().unwrap());
            assert_eq!(display_of(&l), row["display"].as_str().unwrap());
            let name = TicketName::new(id(1, 2, 3), &l).format();
            assert!(TicketName::parse(name.as_bytes()).is_some(), "{name:?}");
        }
    }

    #[test]
    fn name_round_trip() {
        let max = TicketName::new(id(u64::MAX, i32::MAX.into(), 999999), &label("a.b_C9"));
        let want = "18446744073709551615-2147483647-999999-a.b_C9";
        assert_eq!(max.format(), want);
        assert_eq!(TicketName::parse(want.as_bytes()), Some(max));
        let pid = Pid::new(7300).unwrap();
        let hold = HoldName::new(WallNs(1791720000000000000), pid, 4, &label("gate:unit")).unwrap();
        let want = "01791720000000000000-0000007300-000004-gate_unit";
        assert_eq!(hold.format().unwrap(), want);
        assert_eq!(HoldName::parse(want.as_bytes()), Some(hold));
        // A display set by hand is sanitized again, so a formatted name always parses.
        let odd = TicketName {
            id: id(5, 6, 7),
            display: b"a-b/c".to_vec(),
        };
        assert_eq!(odd.format(), "00000000000000000005-0000000006-000007-a_b_c");
        assert_eq!(odd.id.format(), "00000000000000000005-0000000006-000007");
    }

    // Mutation: split the id at its first "-" instead of at the fixed width of 20; the 21-digit
    // order key then parses, and this goes red.
    #[test]
    fn parse_rejects() {
        let bad = "001791720000000000000-0000004711-000001
-1791720000000000000-0000004711-000001
0179172000000000000\u{663}-0000004711-000001
18446744073709551616-0000004711-000001
../01791720000000000000-0000004711-000001
01791720000000000000-0000004711-000001-x-000001
01791720000000000000-0000004711-000001-";
        for n in bad.lines() {
            assert_eq!(TicketName::parse(n.as_bytes()), None, "{n}");
            assert_eq!(TicketId::parse(n.as_bytes()), None, "{n}");
        }
        let good = "01791720000000000000-0000004711-000001";
        assert!(TicketName::parse(format!("{good}-{}", "a".repeat(32)).as_bytes()).is_some());
        assert_eq!(TicketId::parse(format!("{good}-x").as_bytes()), None);
        // A start above i64::MAX is not a hold's.
        let (above, max) = (
            b"09223372036854775808-0000004711-000001",
            b"09223372036854775807-0000004711-000001",
        );
        assert_eq!(HoldName::parse(above), None);
        assert_eq!(
            HoldName::parse(max).map(|h| h.start_ns),
            Some(WallNs(i64::MAX))
        );
    }

    #[test]
    fn seq_wrap_and_order_key() {
        assert_eq!((next_seq(999999), next_seq(0)), (0, 1));
        let wrapped = TicketName::new(id(1, 1, next_seq(999999)), &label(""));
        assert_eq!(wrapped.format(), "00000000000000000001-0000000001-000000");
        let arrivals = [1791720000000000000, 0, -5, i64::MIN, i64::MAX];
        let keys = arrivals.map(|a| order_key(WallNs(a)));
        assert_eq!(keys, [1791720000000000000, 0, 0, 0, 9223372036854775807]);
        assert!(id(5, 9, 1).format() < id(5, 10, 0).format());
        // A start before the epoch is no hold's: it has no name, as its body is refused.
        let pid = Pid::new(1).unwrap();
        assert_eq!(HoldName::new(WallNs(-1), pid, 0, &label("")), None);
        let epoch = HoldName::new(WallNs(0), pid, 0, &label("")).unwrap();
        assert_eq!(
            epoch.format().unwrap(),
            "00000000000000000000-0000000001-000000"
        );
        let early = HoldName {
            start_ns: WallNs(-1),
            ..epoch
        };
        assert_eq!(early.format(), None);
    }
}
