//! `trim.json` (PROTOCOL.md section 7.13): the requests to trim live holds, by hold id. It is not a
//! strict body; its keys match exactly, so a key in another case is unknown.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;

use serde_json::{Map, Value, json};

use crate::errors::StateError;
use crate::spec::{HoldName, Mib};
use crate::store::Store;
use crate::store::layout::Entry;
use crate::store::policy::{bytes_of, unusable};
use crate::store::section::Section;

/// A file above it reads as no request, and a rewrite that would pass it is refused.
const MAX_TRIM_BYTES: usize = 64 << 10;

pub(crate) type ObjectRead = Result<Option<Map<String, Value>>, StateError>;

/// The requests `trim.json` holds, as read.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TrimRequests {
    holds: Map<String, Value>,
}

/// One hold's request: a target when its `to_mib` is an integer of at least 1, else a plain trim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrimRequest {
    pub to: Option<Mib>,
}

/// A hold's id, the first three fields of its name: its key in `trim.json`.
fn id_of(hold: &HoldName) -> Option<String> {
    let mut id = hold.clone();
    id.display.clear();
    id.format()
}

impl TrimRequests {
    /// The request for `hold`; none when its entry is missing or is not an object.
    pub fn get(&self, hold: &HoldName) -> Option<TrimRequest> {
        let entry = self.holds.get(&id_of(hold)?)?.as_object()?;
        let to = entry
            .get("to_mib")
            .and_then(Value::as_i64)
            .filter(|&n| n >= 1);
        Some(TrimRequest {
            to: to.map(|n| Mib(n.unsigned_abs())),
        })
    }
}

impl Store {
    /// The requests. A missing file, one above 64 KiB, and one that is not a JSON object with an
    /// object under `holds` are no request; only a file that breaks the filesystem policy is an
    /// error. Read with no section: the file is replaced whole, never rewritten in place.
    pub fn read_trim(&self) -> Result<TrimRequests, StateError> {
        let mut file = self
            .read_object(Entry::TrimJson, MAX_TRIM_BYTES)?
            .unwrap_or_default();
        let holds = match file.remove("holds") {
            Some(Value::Object(holds)) => holds,
            _ => Map::new(),
        };
        Ok(TrimRequests { holds })
    }

    /// The JSON object the file `e` holds, matching its keys exactly; `None` when the file is
    /// missing, above `limit` or not a JSON object.
    pub(crate) fn read_object(&self, e: Entry, limit: usize) -> ObjectRead {
        let body = self.read_small(e, limit)?.filter(|b| b.len() <= limit);
        Ok(body.and_then(|b| serde_json::from_slice(&b).ok()))
    }
}

impl Section<'_> {
    /// Asks to trim `hold`: `{}` for a plain trim, or `{"to_mib": N}` for a target. The rewrite
    /// keeps, as they were read, the entries of the other holds `holds/` lists and every key it
    /// does not know, and drops the rest. One that would pass 64 KiB is not written. No `gen`
    /// bump: no admission reads it.
    pub fn write_trim(&self, hold: &HoldName, to: Option<Mib>) -> Result<(), StateError> {
        let entry = to.map_or(json!({}), |to| json!({ "to_mib": to.0 }));
        self.rewrite_trim(hold, Some(entry))
    }

    /// Removes the entry of `hold`, as a rewrite does; with no file, nothing is written.
    pub fn drop_trim(&self, hold: &HoldName) -> Result<(), StateError> {
        self.rewrite_trim(hold, None)
    }

    /// Rewrites `trim.json` with `entry` as the entry of `hold`, or without one for `None`.
    fn rewrite_trim(&self, hold: &HoldName, entry: Option<Value>) -> Result<(), StateError> {
        let path = self.store.path.join(Entry::TrimJson.row().name);
        let Some(id) = id_of(hold) else {
            return Err(unusable(&path, "not a hold's name"));
        };
        let file = self.store.read_object(Entry::TrimJson, MAX_TRIM_BYTES)?;
        if file.is_none() && entry.is_none() {
            return Ok(());
        }
        let names = self.store.names(Entry::Holds)?;
        let names = names.iter().filter_map(|n| HoldName::parse(n.as_bytes()));
        let listed: HashSet<String> = names.filter_map(|n| id_of(&n)).collect();
        let mut file = file.unwrap_or_default();
        let mut holds = match file.remove("holds") {
            Some(Value::Object(holds)) => holds,
            _ => Map::new(),
        };
        holds.retain(|k, v| v.is_object() && listed.contains(k));
        match entry {
            Some(entry) => holds.insert(id.clone(), entry),
            None => holds.remove(&id),
        };
        let entries = holds.len();
        file.insert("holds".into(), Value::Object(holds));
        let body = serde_json::to_vec(&file).unwrap_or_default();
        if body.len() > MAX_TRIM_BYTES {
            let path = bytes_of(&path);
            return Err(StateError::Full { path, entries });
        }
        self.store.replace(Entry::TrimJson, OsStr::new(""), &body)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod tests {
    use super::*;
    use crate::spec::{Label, Pid, WallNs};
    use crate::store::policy::tests::{Scratch, ok, open, state_error};
    use crate::store::section::tests::{WAIT, entered};

    /// The JSON object `head` (`{` and its first keys) and a `pad` key making it `n` bytes long.
    pub(crate) fn padded(head: &str, n: usize) -> String {
        format!(r#"{head},"pad":"{}"}}"#, "x".repeat(n - head.len() - 10))
    }

    /// The `n`-th hold of these tests.
    fn hold(n: i64) -> HoldName {
        let (label, start) = (Label::new(Vec::new()).unwrap(), WallNs(1 << 60 | n));
        HoldName::new(start, Pid::new(4711).unwrap(), 1, &label).unwrap()
    }

    fn id(n: i64) -> String {
        id_of(&hold(n)).unwrap()
    }

    /// Lists the holds `ns` in `holds/`.
    fn list(s: &Scratch, ns: impl Iterator<Item = i64>) {
        std::fs::create_dir_all(s.state().join("holds")).unwrap();
        for name in ns.map(|n| hold(n).format().unwrap()) {
            std::fs::write(s.state().join("holds").join(name), b"").unwrap();
        }
    }

    fn write(s: &Scratch, body: &str) {
        std::fs::write(s.state().join("trim.json"), body).unwrap();
    }

    /// What `trim.json` asks of the holds `ns`: no request, a plain trim, or a target.
    fn targets(store: &Store, ns: impl Iterator<Item = i64>) -> Vec<Option<Option<u64>>> {
        let t = ok(store.read_trim());
        ns.map(|n| t.get(&hold(n)).map(|r| r.to.map(|m| m.0)))
            .collect()
    }

    /// A missing, oversized or malformed file is no request, a key in another case is unknown, a
    /// bad entry is skipped alone, an entry is a request whatever else it holds, and `to_mib` is
    /// a target only as an integer of at least 1. Mutations: drop the size check (the file of
    /// 64 KiB + 1 reads); match keys without regard to case; truncate a fractional `to_mib`.
    #[test]
    fn a_lenient_read() {
        let (s, a) = (Scratch::new(), id(1));
        let store = open(&s);
        assert_eq!(targets(&store, 1..2), [None]);
        let pad = |n| padded(&format!(r#"{{"holds":{{"{a}":{{}}}}"#), n);
        let bad = format!(
            r#"{{"holds":{{"{a}":{{"later":[1]}},"{}":7,"x":{{}}}},"u":1}}"#,
            id(2)
        );
        let mut files = vec![
            (pad(MAX_TRIM_BYTES), Some(None)),
            (pad(MAX_TRIM_BYTES + 1), None),
            (r#"{"holds":"#.into(), None),
            ("[1]".into(), None),
            (r#"{"holds":[1]}"#.into(), None),
            (format!(r#"{{"Holds":{{"{a}":{{}}}}}}"#), None),
            (bad, Some(None)),
        ];
        let entries = [
            (r#"{"to_mib":3072}"#, Some(3072)),
            (r#"{"to_mib":3072,"later":[1]}"#, Some(3072)),
            (r#"{"To_mib":3072}"#, None),
            ("{}", None),
            (r#"{"to_mib":0}"#, None),
            (r#"{"to_mib":-1}"#, None),
            (r#"{"to_mib":"3G"}"#, None),
            (r#"{"to_mib":1.5}"#, None),
            (r#"{"to_mib":null}"#, None),
            (r#"{"to_mib":9223372036854775808}"#, None),
        ];
        let entry = |(e, to)| (format!(r#"{{"holds":{{"{a}":{e}}}}}"#), Some(to));
        files.extend(entries.map(entry));
        for (body, want) in files {
            write(&s, &body);
            assert_eq!(targets(&store, 1..2), [want], "{body:.60}");
        }
    }

    /// A rewrite keeps a listed hold's entry as it was read and every unknown key, a key in
    /// another case among them, and drops a hold no longer listed; dropping an entry keeps the
    /// rest, and with no file writes none. Mutations: match keys without regard to case (`Holds`
    /// is lost); rebuild the others' entries as `{}`; skip the pruning.
    #[test]
    fn a_rewrite_keeps_listed_entries_and_unknown_keys() {
        let s = Scratch::new();
        let store = open(&s);
        let (x, y, gone) = (id(1), id(2), id(3));
        let kept = format!(r#""{x}":{{"to_mib":3072,"later":[1]}}"#);
        let other = format!(r#""Holds":{{"{x}":{{}}}},"v":2"#);
        write(
            &s,
            &format!(r#"{{"holds":{{{kept},"{gone}":{{}}}},{other}}}"#),
        );
        list(&s, 1..3);
        let sec = entered(store.enter(WAIT));
        for (to, entry) in [(None, "{}"), (Some(Mib(4096)), r#"{"to_mib":4096}"#)] {
            ok(sec.write_trim(&hold(2), to));
            let want = format!(r#"{{"holds":{{{kept},"{y}":{entry}}},{other}}}"#);
            let want: Value = serde_json::from_str(&want).unwrap();
            let body = std::fs::read(s.state().join("trim.json")).unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), want);
        }
        ok(sec.drop_trim(&hold(2)));
        assert_eq!(targets(&store, 1..4), [Some(Some(3072)), None, None]);
        std::fs::remove_file(s.state().join("trim.json")).unwrap();
        ok(sec.drop_trim(&hold(1)));
        assert!(!s.state().join("trim.json").exists(), "dropping wrote");
    }

    /// A rewrite that would pass 64 KiB is refused and leaves the file as it was; the file is
    /// checked as a file of the layout. Mutation: write without the size check (the next read
    /// finds no request at all).
    #[test]
    fn a_rewrite_past_64_kib_is_refused() {
        let s = Scratch::new();
        let store = open(&s);
        let sec = entered(store.enter(WAIT));
        list(&s, 1..2000);
        let read = || std::fs::read(s.state().join("trim.json")).unwrap();
        let mut n = 1;
        while n < 2000 && sec.write_trim(&hold(n), None).is_ok() {
            n += 1;
        }
        let (before, err) = (read(), state_error(sec.write_trim(&hold(n), None)));
        assert!(matches!(err, StateError::Full { .. }), "{}", err.text());
        assert_eq!(read(), before);
        assert!(n > 1000 && targets(&store, 1..n).iter().all(Option::is_some));
        drop(sec);
        std::fs::remove_file(s.state().join("trim.json")).unwrap();
        std::fs::create_dir(s.state().join("trim.json")).unwrap();
        state_error(store.read_trim());
    }
}
