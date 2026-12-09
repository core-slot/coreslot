//! `settings` (PROTOCOL.md section 7.15): this machine's settings, the watchdog's mode over the
//! configuration's and the memory reserve. Its keys match exactly; a key with a value it cannot
//! use is that key's absence alone, and a setting lasts until it is changed.

use std::ffi::OsStr;
use std::io::ErrorKind::NotFound;

use serde_json::{Map, Value};

use crate::config::{Mode, Settings};
use crate::errors::{Op, StateError};
use crate::store::Store;
use crate::store::layout::Entry;
use crate::store::section::Section;

const MAX_SETTINGS_BYTES: usize = 4 << 10;
/// The modes, by the names the file gives them.
const MODES: [(&str, Mode); 2] = [("observe", Mode::Observe), ("enforce", Mode::Enforce)];

/// The settings `m` holds, each key read alone.
fn settings_of(m: &Map<String, Value>) -> Settings {
    let name = |key| m.get(key).and_then(Value::as_str);
    let mode = name("watch_mode").and_then(|n| MODES.iter().find(|m| m.0 == n));
    Settings {
        watch_mode: mode.map(|m| m.1),
        reserve_pct: (m.get("reserve_pct").and_then(Value::as_u64))
            .and_then(|p| u8::try_from(p).ok())
            .filter(|p| *p <= 100)
            .unwrap_or(0),
    }
}

impl Store {
    /// The settings: none at all when the file is missing, above 4 KiB, not a JSON object or
    /// cannot be read. Read with no section.
    pub fn settings(&self) -> Settings {
        let file = self.read_object(Entry::Settings, MAX_SETTINGS_BYTES);
        file.ok()
            .flatten()
            .map_or_else(Settings::default, |m| settings_of(&m))
    }
}

impl Section<'_> {
    /// Reads the settings, applies `f` and writes them back with the time they were set, keeping
    /// the keys it does not know; with none left, no mode and a reserve of 0, the file is removed,
    /// and removing none is no error. No `gen` bump.
    pub fn update_settings(&self, f: impl FnOnce(&mut Settings)) -> Result<(), StateError> {
        let file = self
            .store
            .read_object(Entry::Settings, MAX_SETTINGS_BYTES)?;
        let mut kept = file.unwrap_or_default();
        let mut s = settings_of(&kept);
        f(&mut s);
        if s == Settings::default() {
            let name = OsStr::new(Entry::Settings.row().name);
            return match self.store.root.unlink(name) {
                Err(e) if e.kind() != NotFound => {
                    Err(Op::Remove.at(&self.store.path.join(name), e))
                }
                _ => Ok(()),
            };
        }
        let mode = s.watch_mode.and_then(|w| MODES.iter().find(|m| m.1 == w));
        let set_ns = self.store.now_ns().0;
        let body = |m: &mut Map<String, Value>| {
            let keys = [
                ("watch_mode", mode.map(|m| m.0.into())),
                (
                    "reserve_pct",
                    (s.reserve_pct > 0).then(|| s.reserve_pct.into()),
                ),
                ("set_ns", Some(set_ns.into())),
            ];
            for (key, v) in keys {
                match v {
                    Some(v) => m.insert(key.into(), v),
                    None => m.remove(key),
                };
            }
            serde_json::to_vec(&m).unwrap_or_default()
        };
        let mut bytes = body(&mut kept);
        if bytes.len() > MAX_SETTINGS_BYTES {
            // The keys kept would make it no override: write it without them.
            bytes = body(&mut Map::new());
        }
        self.store.replace(Entry::Settings, OsStr::new(""), &bytes)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::store::policy::tests::{Scratch, ok, open};
    use crate::store::section::tests::{WAIT, entered};
    use crate::store::trim::tests::padded;

    fn body(p: &std::path::Path) -> Value {
        serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap()
    }

    /// Each key round-trips with the time it was set, unknown keys and a key in another case
    /// survive a rewrite, and clearing every key removes the file; removing none is no error.
    /// Mutation: rebuild the body without the keys read.
    #[test]
    fn the_settings_round_trip() {
        let s = Scratch::new();
        let store = open(&s);
        let p = s.state().join("settings");
        assert_eq!(store.settings(), Settings::default());
        std::fs::write(&p, r#"{"watch_mode":"enforce","later":[1],"Mode":"x"}"#).unwrap();
        let sec = entered(store.enter(WAIT));
        let all = Settings {
            watch_mode: Some(Mode::Observe),
            reserve_pct: 25,
        };
        ok(sec.update_settings(|s| *s = all));
        assert_eq!(store.settings(), all);
        let b = body(&p);
        assert_eq!((&b["later"][0], &b["Mode"]), (&1.into(), &"x".into()));
        assert_eq!(b["reserve_pct"], 25);
        assert!(b["set_ns"].as_i64().unwrap() > 1 << 60);
        ok(sec.update_settings(|s| *s = Settings::default()));
        ok(sec.update_settings(|s| *s = Settings::default()));
        assert!(!p.exists());
    }

    /// A body that is no object is none, never an error; a key in another case is unknown, and so
    /// is an old end time. Mutations: accept an unknown mode; match keys without regard to case;
    /// drop the size check.
    #[test]
    fn a_lenient_read() {
        let pad = |n| padded(r#"{"watch_mode":"observe""#, n);
        let cases = [
            ("{".into(), None),
            ("[]".into(), None),
            (r#"{"watch_mode":"off"}"#.into(), None),
            (r#"{"Watch_mode":"observe"}"#.into(), None),
            (r#"{"watch_mode":"Observe"}"#.into(), None),
            (pad(MAX_SETTINGS_BYTES + 1), None),
            (pad(MAX_SETTINGS_BYTES), Some(Mode::Observe)),
            (
                r#"{"watch_mode":"enforce","until_ns":-1}"#.into(),
                Some(Mode::Enforce),
            ),
        ];
        let s = Scratch::new();
        let store = open(&s);
        let p = s.state().join("settings");
        for (body, want) in cases {
            std::fs::write(&p, &body).unwrap();
            assert_eq!(store.settings().watch_mode, want, "{body:.40}");
        }
        std::fs::remove_file(&p).unwrap();
        std::fs::create_dir(&p).unwrap();
        assert_eq!(store.settings(), Settings::default());
    }

    /// A key whose value cannot be used is that key's absence, never the others'.
    /// Mutation: refuse the whole object on one bad key, and `watch_mode` reads none.
    #[test]
    fn a_bad_key_is_only_that_key() {
        let s = Scratch::new();
        let store = open(&s);
        let p = s.state().join("settings");
        for bad in [r#""huge""#, "-1", "1.5", r#""20%""#, "101", "256"] {
            let text = format!(r#"{{"watch_mode":"observe","reserve_pct":{bad}}}"#);
            std::fs::write(&p, text).unwrap();
            let want = Settings {
                watch_mode: Some(Mode::Observe),
                ..Settings::default()
            };
            assert_eq!(store.settings(), want, "{bad}");
        }
    }

    /// The level and the reserve in MiB an older coreslot wrote are not read, and a rewrite keeps
    /// them. Mutation: read `reserve_mib` as the reserve, and the first row reddens.
    #[test]
    fn old_keys_are_not_read() {
        let s = Scratch::new();
        let store = open(&s);
        let p = s.state().join("settings");
        std::fs::write(&p, r#"{"level":"light","reserve_mib":4096}"#).unwrap();
        assert_eq!(store.settings(), Settings::default());
        let sec = entered(store.enter(WAIT));
        ok(sec.update_settings(|s| s.reserve_pct = 10));
        let b = body(&p);
        assert_eq!(
            (&b["level"], &b["reserve_mib"]),
            (&"light".into(), &4096.into())
        );
    }

    /// `watch` and `memory`, writing one after the other, keep each other's keys; `watch config`
    /// removes the mode alone. Mutation: rebuild the body from the changed key alone.
    #[test]
    fn watch_and_memory_keep_each_others_keys() {
        let s = Scratch::new();
        let store = open(&s);
        let sec = entered(store.enter(WAIT));
        ok(sec.update_settings(|s| s.watch_mode = Some(Mode::Observe)));
        ok(sec.update_settings(|s| s.reserve_pct = 20));
        let both = Settings {
            watch_mode: Some(Mode::Observe),
            reserve_pct: 20,
        };
        assert_eq!(store.settings(), both);
        ok(sec.update_settings(|s| s.watch_mode = None));
        let reserve = Settings {
            reserve_pct: 20,
            ..Settings::default()
        };
        assert_eq!(store.settings(), reserve);
    }
}
