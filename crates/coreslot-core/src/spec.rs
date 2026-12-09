/// The format of the state directory this client implements (PROTOCOL.md section 15).
pub const FORMAT: u32 = 8;

/// The stops after which a restarted run gives up (PROTOCOL.md section 24).
pub const MAX_STOPS: u32 = 3;

macro_rules! unit {
    ($(#[$doc:meta])* $name:ident($int:ty)) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(pub $int);

        impl $name {
            pub fn checked_add(self, other: Self) -> Option<Self> {
                self.0.checked_add(other.0).map(Self)
            }
            pub fn checked_sub(self, other: Self) -> Option<Self> {
                self.0.checked_sub(other.0).map(Self)
            }
            pub fn saturating_add(self, other: Self) -> Self {
                Self(self.0.saturating_add(other.0))
            }
            pub fn saturating_sub(self, other: Self) -> Self {
                Self(self.0.saturating_sub(other.0))
            }
        }
    };
}

unit!(
    /// A size in MiB.
    Mib(u64)
);
unit!(
    /// A size in KiB.
    Kib(u64)
);
unit!(
    /// A duration in nanoseconds.
    Ns(u64)
);
unit!(
    /// The wall clock in nanoseconds since the Unix epoch, as a body or a name carries it.
    WallNs(i64)
);
unit!(
    /// The monotonic clock in nanoseconds: it never goes back and stops while the machine sleeps.
    MonoNs(u64)
);
unit!(
    /// The host clock in nanoseconds: it never goes back and runs while the machine sleeps.
    HostNs(u64)
);

/// A process id, 1 to `i32::MAX`: never 0, never negative, never a process group.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Pid(i32);

impl Pid {
    /// The pid `n`, or `None` outside 1 to `i32::MAX`.
    pub fn new(n: i64) -> Option<Pid> {
        i32::try_from(n).ok().filter(|&p| p >= 1).map(Pid)
    }

    pub fn get(self) -> i32 {
        self.0
    }
}

/// A process as a listing saw it: its pid and its start time, which tell it from a later process
/// that reuses the pid.
pub struct ProcRoot {
    pub pid: Pid,
    pub start: WallNs,
}

/// The longest label, in bytes.
pub const MAX_LABEL_BYTES: usize = 128;

/// A run's label: valid UTF-8 of at most 128 bytes, possibly empty (PROTOCOL.md section 7.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Label(Vec<u8>);

/// Why bytes are not a label.
#[derive(Debug, PartialEq)]
pub enum LabelError {
    /// Longer than `MAX_LABEL_BYTES`; the length in bytes.
    TooLong(usize),
    NotUtf8,
}

impl Label {
    pub fn new(bytes: Vec<u8>) -> Result<Label, LabelError> {
        if bytes.len() > MAX_LABEL_BYTES {
            return Err(LabelError::TooLong(bytes.len()));
        }
        if std::str::from_utf8(&bytes).is_err() {
            return Err(LabelError::NotUtf8);
        }
        Ok(Label(bytes))
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

/// The name of a machine of the pool, as `--from` gives it and a ticket or a hold carries it:
/// `[a-z0-9][a-z0-9.-]{0,62}`, so it is never an option, a path or a hidden file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolName(String);

impl PoolName {
    pub fn new(s: &str) -> Option<PoolName> {
        let ok = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
        let first = s.bytes().next().is_some_and(ok);
        (first && s.len() <= 63 && s.bytes().all(|b| ok(b) || b == b'.' || b == b'-'))
            .then(|| PoolName(s.into()))
    }

    /// `s` made a pool name: lower-cased, every character outside `[a-z0-9.-]` replaced by `-`,
    /// leading `.` and `-` dropped, at most `max` characters; `None` when nothing is left.
    pub fn lossy(s: &str, max: usize) -> Option<PoolName> {
        let keep = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '-';
        let s = s.to_ascii_lowercase().replace(|c| !keep(c), "-");
        PoolName::new(
            &s.trim_start_matches(['.', '-'])
                .chars()
                .take(max)
                .collect::<String>(),
        )
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A ticket's identity: the first three fields of its name (PROTOCOL.md section 7.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TicketId {
    pub order_key: u64,
    pub pid: Pid,
    pub seq: u32,
}

/// A hold's file name: its start time, its owner's pid, its seq and the display it was published
/// with, which is informational and never parsed for meaning (PROTOCOL.md section 7.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HoldName {
    pub start_ns: WallNs,
    pub pid: Pid,
    pub seq: u32,
    pub display: Vec<u8>,
}

/// Text chosen outside coreslot: a label as read back, a container's name, an inherited value.
/// It has no `Display`, so it reaches a terminal only through the escaper. It is built and read
/// as bytes:
///
/// ```
/// let text = coreslot_core::spec::Untrusted::new(b"\x1b]0;x\x07".to_vec());
/// assert_eq!(text.as_bytes(), b"\x1b]0;x\x07");
/// ```
///
/// but never printed:
///
/// ```compile_fail
/// let text = coreslot_core::spec::Untrusted::new(b"\x1b]0;x\x07".to_vec());
/// println!("{text}");
/// ```
pub struct Untrusted(Vec<u8>);

impl Untrusted {
    pub fn new(bytes: Vec<u8>) -> Untrusted {
        Untrusted(bytes)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

/// The largest MiB amount of a request or a body (1 PiB), so that summing a full directory of them
/// never overflows.
pub const MAX_NEED_MIB: u64 = 1 << 30;

/// What a client asks for: `need` of memory for a run labelled `label`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub need: Mib,
    pub label: Label,
    /// A stopped command coming back: it waits for calm and a margin over its need.
    pub restart: bool,
    /// A container request: it waits only on real memory (PROTOCOL.md section 12.1).
    pub real_memory: bool,
    /// The label's typical run time in whole seconds; 0 is unknown, which never passes.
    pub typical_s: u64,
    /// A stopped command's first arrival, which keeps its place; `None` arrives at its enqueue.
    pub arrival: Option<WallNs>,
    /// The home machine of a run offered here, which its ticket and its holds carry.
    pub pool_from: Option<PoolName>,
}

impl Request {
    /// Checks the need's bounds, 1 to `MAX_NEED_MIB`; the label's are its type's. A need outside
    /// them is input that can never be valid.
    pub fn validate(&self) -> Result<(), String> {
        if (1..=MAX_NEED_MIB).contains(&self.need.0) {
            return Ok(());
        }
        Err(format!(
            "a need of {} MiB: want 1 to {MAX_NEED_MIB}",
            self.need.0
        ))
    }
}

/// The need of a label with no pin and no counted run, on a machine of `total`.
pub fn cold_start_mib(total: Mib) -> Mib {
    Mib((total.0 / 4).clamp(1, 4096))
}

/// One to nine ASCII decimal digits and nothing else: no sign, no space, leading zeros allowed. It
/// is the number of the FORMAT line (PROTOCOL.md section 7.6); nine digits always fit.
pub fn parse_digits(text: &[u8]) -> Option<u32> {
    if !digits(text, 9) {
        return None;
    }
    Some(
        text.iter()
            .fold(0, |n, &d| n * 10 + u32::from(d.wrapping_sub(b'0'))),
    )
}

/// One to `most` ASCII decimal digits and nothing else.
fn digits(text: &[u8], most: usize) -> bool {
    !text.is_empty() && text.len() <= most && text.iter().all(u8::is_ascii_digit)
}

/// A memory size: a number of at most six digits and three decimals, then `G` (GiB, also meant
/// when no suffix follows) or `M` (MiB). The result is in MiB, rounded up to a whole MiB.
pub fn parse_size(text: &[u8]) -> Option<Mib> {
    let (number, unit) = match text.split_last()? {
        (b'G', rest) => (rest, 1024),
        (b'M', rest) => (rest, 1),
        _ => (text, 1024),
    };
    let mut parts = number.splitn(2, |&b| b == b'.');
    let whole = parts.next().unwrap_or_default();
    let frac = parts.next();
    if !digits(whole, 6) || frac.is_some_and(|f| !digits(f, 3)) {
        return None;
    }
    let frac = frac.unwrap_or_default();
    let digit = |d: &u8| u64::from(d.wrapping_sub(b'0'));
    let whole = whole.iter().fold(0, |n, d| n * 10 + digit(d));
    // The decimals as thousandths: "5" is 500, "05" is 50.
    let thousandths = (0..3).fold(0, |n, i| n * 10 + frac.get(i).map_or(0, digit));
    // At most 999,999,999 thousandths of a GiB, far from overflow.
    Some(Mib(((whole * 1000 + thousandths) * unit).div_ceil(1000)))
}

/// A size for a person: MiB below 1 GiB, GiB with one decimal above it.
pub fn format_mib(size: Mib) -> String {
    if size.0 < 1024 {
        return format!("{} MiB", size.0);
    }
    let tenths = (u128::from(size.0) * 10 + 512) / 1024;
    if tenths % 10 == 0 {
        format!("{} GiB", tenths / 10)
    } else {
        format!("{}.{} GiB", tenths / 10, tenths % 10)
    }
}

/// A size as a need's value, which `parse_size` reads back exactly: whole GiB as `<n>G`, anything
/// else as `<n>M`.
pub fn need_text(size: Mib) -> String {
    if size.0.is_multiple_of(1024) {
        format!("{}G", size.0 / 1024)
    } else {
        format!("{}M", size.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mib_checked_add_at_the_bound() {
        assert_eq!(Mib(u64::MAX - 1).checked_add(Mib(1)), Some(Mib(u64::MAX)));
        assert_eq!(Mib(u64::MAX).checked_add(Mib(1)), None);
    }

    #[test]
    fn pid_bounds() {
        assert_eq!(Pid::new(0), None);
        assert_eq!(Pid::new(i64::from(i32::MAX) + 1), None);
    }

    #[test]
    fn label_bounds() {
        assert!(Label::new(vec![b'a'; MAX_LABEL_BYTES]).is_ok());
        assert_eq!(
            Label::new(vec![b'a'; MAX_LABEL_BYTES + 1]),
            Err(LabelError::TooLong(129))
        );
        assert_eq!(Label::new(vec![0xff]), Err(LabelError::NotUtf8));
        assert!(Label::new(Vec::new()).is_ok());
    }

    #[test]
    fn parse_size_table() {
        for (text, want) in [
            ("3", 3072),
            ("3G", 3072),
            ("3.1G", 3175),
            ("768M", 768),
            ("0", 0),
            ("1.5", 1536),
            ("0.01G", 11),
            ("2816M", 2816),
            // The bounds of the grammar, six digits and three decimals: a comparison that is
            // strict where the grammar's is not rejects them.
            ("999999G", 1_023_998_976),
            ("1.234M", 2),
            ("0.001", 2),
        ] {
            assert_eq!(parse_size(text.as_bytes()), Some(Mib(want)), "{text:?}");
        }
        for bad in [
            "", "-1", "3g", "3GB", "3GiB", "1.2345G", "1e3", " 3G", "3..4", ".5G", "1234567G",
            "3.", "3.G", "G", "M", "+3", "3 ",
        ] {
            assert_eq!(parse_size(bad.as_bytes()), None, "{bad:?} accepted");
        }
        assert_eq!(parse_size(b"3\xffG"), None);
    }

    #[test]
    fn format_mib_table() {
        for (mib, want) in [
            (9728, "9.5 GiB"),
            (8192, "8 GiB"),
            (1100, "1.1 GiB"),
            (768, "768 MiB"),
            (128, "128 MiB"),
            (1023, "1023 MiB"),
            (1024, "1 GiB"),
        ] {
            assert_eq!(format_mib(Mib(mib)), want, "{mib}");
        }
        assert!(format_mib(Mib(u64::MAX)).ends_with(" GiB"));
    }

    #[test]
    fn need_text_table() {
        for (mib, want) in [(3072, "3G"), (2816, "2816M"), (128, "128M")] {
            assert_eq!(need_text(Mib(mib)), want, "{mib}");
            assert_eq!(parse_size(want.as_bytes()), Some(Mib(mib)), "{want}");
        }
    }

    #[test]
    fn validate_bounds() {
        let base = || Request {
            need: Mib(3072),
            label: Label::new(b"gate:unit".to_vec()).unwrap(),
            restart: false,
            real_memory: false,
            typical_s: 0,
            arrival: None,
            pool_from: None,
        };
        assert_eq!(base().validate(), Ok(()));
        for (need, valid) in [
            (0, false),
            (1, true),
            (40960, true),
            (MAX_NEED_MIB, true),
            (MAX_NEED_MIB + 1, false),
        ] {
            let req = Request {
                need: Mib(need),
                ..base()
            };
            assert_eq!(req.validate().is_ok(), valid, "need {need}");
        }
        assert_eq!(
            Request {
                need: Mib(0),
                ..base()
            }
            .validate(),
            Err(format!("a need of 0 MiB: want 1 to {MAX_NEED_MIB}"))
        );
        // The label rows of the same table: 64 two-byte characters are 128 bytes.
        assert!(Label::new("é".repeat(64).into_bytes()).is_ok());
        assert!(Label::new(format!("{}x", "é".repeat(64)).into_bytes()).is_err());
        assert!(Label::new(b"gate\xff".to_vec()).is_err());
    }

    #[test]
    fn cold_start_bounds() {
        for (total, want) in [(0, 1), (3, 1), (8192, 2048), (16384, 4096), (65536, 4096)] {
            assert_eq!(cold_start_mib(Mib(total)), Mib(want), "{total}");
        }
    }

    #[test]
    fn parse_digits_table() {
        assert_eq!(parse_digits(b"8"), Some(8));
        assert_eq!(parse_digits(b"007"), Some(7));
        assert_eq!(parse_digits(b"999999999"), Some(999_999_999));
        for bad in [&b""[..], b"1234567890", b"-1", b"+1", b" 1", b"1 ", b"1a"] {
            assert_eq!(parse_digits(bad), None, "{bad:?}");
        }
    }
}
