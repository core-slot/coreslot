#![allow(unused_variables, dead_code)]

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
/// It has no `Display`, so it reaches a terminal only through the escaper:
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

pub struct Request {
    pub need: Mib,
    pub label: Label,
    pub restart: bool,
    pub real_memory: bool,
    pub typical_s: u64,
}

pub fn parse_size(text: &[u8]) -> Option<Mib> {
    todo!()
}
pub fn format_mib(size: Mib) -> String {
    todo!()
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
}
