//! `watch-mode` (PROTOCOL.md section 7.15): this machine's override of the watchdog's mode. Its
//! keys match exactly; it has no end time, so an override lasts until it is removed.

use std::ffi::OsStr;
use std::io::ErrorKind::NotFound;

use serde_json::{Map, Value};

use crate::config::Mode;
use crate::errors::{Op, StateError};
use crate::store::Store;
use crate::store::layout::Entry;
use crate::store::section::Section;

const MAX_WATCH_MODE_BYTES: usize = 4 << 10;
/// The modes, by the names the file gives them.
const MODES: [(&str, Mode); 2] = [("observe", Mode::Observe), ("enforce", Mode::Enforce)];

impl Store {
    /// The override: `None` when there is none, or the file is above 4 KiB, is not a JSON object,
    /// names neither `observe` nor `enforce`, or cannot be read. Read with no section.
    pub fn watch_mode(&self) -> Option<Mode> {
        let file = self.read_object(Entry::WatchMode, MAX_WATCH_MODE_BYTES);
        let name = file.ok()??.get("mode")?.as_str()?.to_owned();
        MODES.iter().find(|m| m.0 == name).map(|m| m.1)
    }
}

impl Section<'_> {
    /// Writes the override `mode`, keeping the keys it does not know, or removes it for `None`;
    /// removing none is no error. No `gen` bump.
    pub fn set_watch_mode(&self, mode: Option<Mode>) -> Result<(), StateError> {
        let name = OsStr::new(Entry::WatchMode.row().name);
        let Some(mode) = mode else {
            return match self.store.root.unlink(name) {
                Err(e) if e.kind() != NotFound => {
                    Err(Op::Remove.at(&self.store.path.join(name), e))
                }
                _ => Ok(()),
            };
        };
        let mode = MODES.iter().find(|m| m.1 == mode).map_or("", |m| m.0);
        let set_ns = self.store.now_ns().0;
        let body = |mut m: Map<String, Value>| {
            m.insert("mode".into(), mode.into());
            m.insert("set_ns".into(), set_ns.into());
            serde_json::to_vec(&m).unwrap_or_default()
        };
        let kept = self
            .store
            .read_object(Entry::WatchMode, MAX_WATCH_MODE_BYTES)?;
        let mut bytes = body(kept.unwrap_or_default());
        if bytes.len() > MAX_WATCH_MODE_BYTES {
            // The keys kept would make it no override: write it without them.
            bytes = body(Map::new());
        }
        self.store.replace(Entry::WatchMode, OsStr::new(""), &bytes)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::store::policy::tests::{Scratch, ok, open};
    use crate::store::section::tests::{WAIT, entered};
    use crate::store::trim::tests::padded;

    /// The override round-trips with the time it was set, keeps unknown keys, and is removed;
    /// removing none is no error. Mutation: rebuild the body without the keys read.
    #[test]
    fn the_override_round_trips() {
        let s = Scratch::new();
        let store = open(&s);
        let p = s.state().join("watch-mode");
        assert_eq!(store.watch_mode(), None);
        std::fs::write(&p, r#"{"mode":"enforce","later":[1],"Mode":"x"}"#).unwrap();
        let sec = entered(store.enter(WAIT));
        for mode in [Mode::Observe, Mode::Enforce] {
            ok(sec.set_watch_mode(Some(mode)));
            assert_eq!(store.watch_mode(), Some(mode));
        }
        let body: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
        assert_eq!((&body["later"][0], &body["Mode"]), (&1.into(), &"x".into()));
        assert!(body["set_ns"].as_i64().unwrap() > 1 << 60);
        ok(sec.set_watch_mode(None));
        ok(sec.set_watch_mode(None));
        assert!(!p.exists());
    }

    /// A body that is not an override is none, never an error; a key in another case is unknown,
    /// and so is an old end time. Mutations: accept an unknown mode; match keys without regard to
    /// case; drop the size check.
    #[test]
    fn a_lenient_read() {
        let pad = |n| padded(r#"{"mode":"observe""#, n);
        let cases = [
            ("{".into(), None),
            ("[]".into(), None),
            (r#"{"mode":"off"}"#.into(), None),
            (r#"{"Mode":"observe"}"#.into(), None),
            (r#"{"mode":"Observe"}"#.into(), None),
            (pad(MAX_WATCH_MODE_BYTES + 1), None),
            (pad(MAX_WATCH_MODE_BYTES), Some(Mode::Observe)),
            (
                r#"{"mode":"enforce","until_ns":-1}"#.into(),
                Some(Mode::Enforce),
            ),
        ];
        let s = Scratch::new();
        let store = open(&s);
        let p = s.state().join("watch-mode");
        for (body, want) in cases {
            std::fs::write(&p, &body).unwrap();
            assert_eq!(store.watch_mode(), want, "{body:.40}");
        }
        std::fs::remove_file(&p).unwrap();
        std::fs::create_dir(&p).unwrap();
        assert_eq!(store.watch_mode(), None);
    }
}
