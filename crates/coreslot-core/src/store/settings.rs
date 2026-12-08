//! `settings` (PROTOCOL.md section 7.15): this machine's runtime overrides of the configuration,
//! the watchdog's mode, the memory level and the extra reserve. Its keys match exactly; a key with
//! a value it cannot use is that key's absence alone, and an override lasts until it is removed.

use std::ffi::OsStr;
use std::io::ErrorKind::NotFound;

use serde_json::{Map, Value};

use crate::config::{Level, Mode, Settings};
use crate::errors::{Op, StateError};
use crate::spec::Mib;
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
        level: name("level").and_then(Level::named),
        reserve: m.get("reserve_mib").and_then(Value::as_u64).map(Mib),
    }
}

impl Store {
    /// The overrides: none at all when the file is missing, above 4 KiB, not a JSON object or
    /// cannot be read. Read with no section.
    pub fn settings(&self) -> Settings {
        let file = self.read_object(Entry::Settings, MAX_SETTINGS_BYTES);
        file.ok()
            .flatten()
            .map_or_else(Settings::default, |m| settings_of(&m))
    }
}

impl Section<'_> {
    /// Reads the overrides, applies `f` and writes them back with the time they were set, keeping
    /// the keys it does not know; with no override left the file is removed, and removing none is
    /// no error. No `gen` bump.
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
                ("level", s.level.map(|l| l.name().into())),
                ("reserve_mib", s.reserve.map(|r| r.0.into())),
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
    use crate::config::Level;
    use crate::spec::Mib;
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
            level: Some(Level::Medium),
            reserve: Some(Mib(4096)),
        };
        ok(sec.update_settings(|s| *s = all));
        assert_eq!(store.settings(), all);
        let b = body(&p);
        assert_eq!((&b["later"][0], &b["Mode"]), (&1.into(), &"x".into()));
        assert_eq!(
            (&b["level"], &b["reserve_mib"]),
            (&"medium".into(), &4096.into())
        );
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
        for bad in [r#""huge""#, "-1", "1.5", r#""4G""#] {
            let text = format!(r#"{{"watch_mode":"observe","level":{bad},"reserve_mib":{bad}}}"#);
            std::fs::write(&p, text).unwrap();
            let want = Settings {
                watch_mode: Some(Mode::Observe),
                ..Settings::default()
            };
            assert_eq!(store.settings(), want, "{bad}");
        }
    }

    /// Clearing the level and the reserve keeps the file while the mode is set; clearing the mode
    /// too removes it. Mutation: never unlink, and the file remains.
    #[test]
    fn memory_config_removes_its_keys() {
        let s = Scratch::new();
        let store = open(&s);
        let p = s.state().join("settings");
        let sec = entered(store.enter(WAIT));
        ok(sec.update_settings(|s| {
            (s.watch_mode, s.level) = (Some(Mode::Observe), Some(Level::Light));
            s.reserve = Some(Mib(0));
        }));
        ok(sec.update_settings(|s| (s.level, s.reserve) = (None, None)));
        let b = body(&p);
        assert_eq!(b.as_object().unwrap().len(), 2, "{b}");
        assert_eq!(b["watch_mode"], "observe");
        ok(sec.update_settings(|s| s.watch_mode = None));
        assert!(!p.exists());
    }

    /// `watch` and `memory`, writing one after the other, keep each other's keys; `watch config`
    /// removes the mode alone. Mutation: rebuild the body from the changed key alone.
    #[test]
    fn watch_and_memory_keep_each_others_keys() {
        let s = Scratch::new();
        let store = open(&s);
        let sec = entered(store.enter(WAIT));
        ok(sec.update_settings(|s| s.watch_mode = Some(Mode::Observe)));
        ok(sec.update_settings(|s| s.level = Some(Level::Light)));
        let both = Settings {
            watch_mode: Some(Mode::Observe),
            level: Some(Level::Light),
            reserve: None,
        };
        assert_eq!(store.settings(), both);
        ok(sec.update_settings(|s| s.watch_mode = None));
        let level = Settings {
            level: Some(Level::Light),
            ..Settings::default()
        };
        assert_eq!(store.settings(), level);
    }
}
