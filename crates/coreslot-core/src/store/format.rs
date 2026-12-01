//! `FORMAT` (PROTOCOL.md sections 7.6 and 15): the format of the state directory, which every
//! entry reads before it changes anything.

use std::ffi::OsStr;

use crate::errors::StateError;
use crate::spec::FORMAT;
use crate::store::Store;
use crate::store::layout::Entry;
use crate::wire::files::Format;

/// What `FORMAT` says.
pub enum FormatState {
    Absent,
    /// The format this client implements.
    Ours,
    /// A well-formed format this client does not implement: it writes nothing.
    Other(u32),
    /// A malformed `FORMAT`, or one that fails the filesystem policy: the state error that says
    /// which.
    Malformed(StateError),
}

/// A `FORMAT` longer than this is malformed whatever it holds.
const FORMAT_LIMIT: usize = 64;

impl Store {
    pub fn read_format(&self) -> FormatState {
        let body = match self.read_small(Entry::Format, FORMAT_LIMIT) {
            Ok(None) => return FormatState::Absent,
            Ok(Some(body)) => body,
            Err(e) => return FormatState::Malformed(e),
        };
        match Format::decode(&body) {
            Ok(Format { n: FORMAT }) => FormatState::Ours,
            Ok(Format { n }) => FormatState::Other(n),
            Err(e) => FormatState::Malformed(e),
        }
    }

    /// Writes `FORMAT` naming the format this client implements, replacing it. Inside the
    /// section only, when it is absent.
    pub fn write_format(&self) -> Result<(), StateError> {
        let body = Format { n: FORMAT }.encode();
        self.replace(Entry::Format, OsStr::new(""), &body)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::store::policy::tests::{Scratch, ok, open};

    fn read(s: &Scratch, body: Option<&str>) -> String {
        let p = s.state().join("FORMAT");
        match body {
            Some(b) => std::fs::write(&p, b).unwrap(),
            None => drop(std::fs::remove_file(&p)),
        }
        state(open(s).read_format())
    }

    fn state(f: FormatState) -> String {
        match f {
            FormatState::Absent => "absent".into(),
            FormatState::Ours => "ours".into(),
            FormatState::Other(n) => format!("other {n}"),
            FormatState::Malformed(StateError::MalformedFormat { .. }) => "malformed".into(),
            FormatState::Malformed(e) => e.text(),
        }
    }

    /// `FORMAT` is ours, another format, or malformed as section 7.6 reads it; reading it writes
    /// nothing. Mutation: read a `FORMAT` naming any format as ours.
    #[test]
    fn format_states() {
        let s = Scratch::new();
        drop(open(&s));
        assert_eq!(read(&s, None), "absent");
        for (body, want) in [
            ("coreslot-protocol 8\n", "ours"),
            ("coreslot-protocol 08", "ours"),
            ("coreslot-protocol 9\n", "other 9"),
            ("coreslot-protocol 7", "other 7"),
            ("coreslot-protocol 0\n", "other 0"),
            ("coreslot-protocol 8\n\n", "malformed"),
            ("coreslot-protocol x\n", "malformed"),
            ("coreslot-protocol -1\n", "malformed"),
            ("coreslot-protocol \n", "malformed"),
            ("coreslot-protocol 8 \n", "malformed"),
            ("coreslot-protocol 8\r\n", "malformed"),
            ("coreslot-protocol 0000000008", "malformed"),
            ("", "malformed"),
        ] {
            assert_eq!(read(&s, Some(body)), want, "{body:?}");
        }
        assert_eq!(std::fs::read_dir(s.state()).unwrap().count(), 2);
        let store = open(&s);
        std::fs::remove_file(s.state().join("FORMAT")).unwrap();
        std::fs::create_dir(s.state().join("FORMAT")).unwrap();
        assert!(state(store.read_format()).contains("is not a regular file"));
    }

    #[test]
    fn write_format_names_this_format() {
        let s = Scratch::new();
        let store = open(&s);
        ok(store.write_format());
        let body = std::fs::read(s.state().join("FORMAT")).unwrap();
        assert_eq!(body, b"coreslot-protocol 8\n");
        assert!(matches!(store.read_format(), FormatState::Ours));
    }
}
