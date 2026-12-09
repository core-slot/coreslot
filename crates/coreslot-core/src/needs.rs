//! The needs file: one per machine, beside the configuration, with what a labelled run needs when
//! its `--mem` leaves it out.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]

use std::fmt;
use std::path::{Path, PathBuf};

use crate::spec::{Label, Mib, PoolName};

/// The needs file that goes with the configuration file `cfg_path`.
pub fn path_for(cfg_path: &Path) -> PathBuf {
    cfg_path
        .parent()
        .unwrap_or(Path::new(""))
        .join("needs.toml")
}

/// A loaded needs file. An entry is read only when its label is looked up, so a bad entry fails
/// only the runs with that label.
#[derive(Debug, Default)]
pub struct Needs {
    entries: toml::Table,
}

/// What the needs file says about one label.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Entry {
    /// The run is never stopped to free memory.
    pub no_restart: bool,
    /// The run's need; `None` when the entry leaves it out.
    pub mem: Option<Mib>,
    /// The hosts of the pool a waiting run may be offered to.
    pub where_: Where,
    /// Commands that must be found on the machine that takes the run.
    pub needs: Vec<String>,
    /// Run in that machine's workspace when the files of `prepare_key` changed.
    pub prepare: Option<String>,
    pub prepare_key: Vec<String>,
}

/// A label's `where`: it permits offering a run to those hosts, never pins it to one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Where {
    #[default]
    Never,
    Anywhere,
    Hosts(Vec<PoolName>),
}

/// Why the needs file, or one of its entries, cannot be read.
#[derive(Debug, PartialEq, Eq)]
pub struct NeedsError(pub String);

impl fmt::Display for NeedsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NeedsError {}

/// Reads the needs file at `path`, through symbolic links. A missing file is an empty `Needs`.
pub fn load(path: &Path) -> Result<Needs, NeedsError> {
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Needs::default()),
        Err(err) => return Err(NeedsError(err.to_string())),
    };
    let text = String::from_utf8(data)
        .map_err(|_| NeedsError("the needs file is not valid UTF-8".into()))?;
    parse(&text)
}

/// Reads the text of a needs file. Only the TOML syntax and the shape of `[needs]` are checked
/// here; an entry is checked when it is looked up.
pub fn parse(text: &str) -> Result<Needs, NeedsError> {
    let mut raw: toml::Table = text
        .parse()
        .map_err(|err: toml::de::Error| NeedsError(err.to_string()))?;
    match raw.remove("needs") {
        None => Ok(Needs::default()),
        Some(toml::Value::Table(entries)) => Ok(Needs { entries }),
        Some(_) => Err(NeedsError("[needs] is not a table".into())),
    }
}

impl Needs {
    /// The entry for `label`. An empty label finds nothing. `mem` is a size above 0, a string or
    /// an integer of GiB; `no_restart` is a boolean. Other keys are ignored; a known key with a
    /// bad value is an error naming the label and the key.
    pub fn lookup(&self, label: &Label) -> Result<Option<Entry>, NeedsError> {
        let Ok(name) = std::str::from_utf8(label.as_bytes()) else {
            return Ok(None);
        };
        if name.is_empty() {
            return Ok(None);
        }
        let Some(value) = self.entries.get(name) else {
            return Ok(None);
        };
        let Some(table) = value.as_table() else {
            return Err(NeedsError(format!("[needs.{name:?}] is not a table")));
        };
        let bad = |key: &str, why: String| NeedsError(format!("[needs.{name:?}] {key}: {why}"));
        let mut entry = Entry::default();
        if let Some(value) = table.get("mem") {
            entry.mem = Some(size(value).map_err(|why| bad("mem", why))?);
        }
        if let Some(value) = table.get("no_restart") {
            entry.no_restart = value
                .as_bool()
                .ok_or_else(|| bad("no_restart", "want a boolean".into()))?;
        }
        if let Some(value) = table.get("where") {
            let want = r#"want "anywhere", "local" or a list of host names"#;
            entry.where_ = where_(value).ok_or_else(|| bad("where", want.into()))?;
        }
        if let Some(value) = table.get("needs") {
            let name = |n: &str| !n.is_empty() && !n.contains('/');
            let names = strings(value, name);
            entry.needs =
                names.ok_or_else(|| bad("needs", "want a list of command names".into()))?;
        }
        if let Some(value) = table.get("prepare") {
            let line = value.as_str().filter(|s| !s.is_empty());
            let line = line.ok_or_else(|| bad("prepare", "want a command line".into()))?;
            entry.prepare = Some(line.to_owned());
        }
        if let Some(value) = table.get("prepare_key") {
            let inside =
                |p: &str| !p.is_empty() && !p.starts_with('/') && !p.split('/').any(|c| c == "..");
            let want = "want a list of paths inside the repository";
            entry.prepare_key =
                strings(value, inside).ok_or_else(|| bad("prepare_key", want.into()))?;
        }
        Ok(Some(entry))
    }
}

/// `where`: "anywhere", "local", or a list of host names, which never sends when empty.
fn where_(value: &toml::Value) -> Option<Where> {
    match value.as_str() {
        Some("anywhere") => Some(Where::Anywhere),
        Some("local") => Some(Where::Never),
        Some(_) => None,
        None => {
            let hosts = value
                .as_array()?
                .iter()
                .map(|v| v.as_str().and_then(PoolName::new));
            let hosts = hosts.collect::<Option<Vec<_>>>()?;
            Some(if hosts.is_empty() {
                Where::Never
            } else {
                Where::Hosts(hosts)
            })
        }
    }
}

/// A list of strings, each of which `ok` takes.
fn strings(value: &toml::Value, ok: impl Fn(&str) -> bool) -> Option<Vec<String>> {
    let each = value
        .as_array()?
        .iter()
        .map(|v| v.as_str().filter(|s| ok(s)).map(String::from));
    each.collect()
}

/// A value written as a size above 0, a string or a TOML integer of GiB, in MiB.
fn size(value: &toml::Value) -> Result<Mib, String> {
    let text = match value {
        toml::Value::String(text) => text.clone(),
        toml::Value::Integer(n) => n.to_string(),
        other => return Err(format!("want a string or an integer, not {other}")),
    };
    match crate::spec::parse_size(text.as_bytes()) {
        None => Err(format!(
            "{text:?} is not a size: want a number of GiB, such as 3 or 2.5G, or of MiB, such as 768M"
        )),
        Some(Mib(0)) => Err("needs more than 0".into()),
        Some(mib) => Ok(mib),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn label(text: &str) -> Label {
        Label::new(text.as_bytes().to_vec()).unwrap()
    }

    /// A fresh directory under the system's temporary one, removed when dropped.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> TempDir {
            let dir =
                std::env::temp_dir().join(format!("coreslot-needs-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn path_beside_the_config() {
        assert_eq!(
            path_for(Path::new("/etc/coreslot/config.toml")),
            Path::new("/etc/coreslot/needs.toml")
        );
    }

    // An entry holds a mem pin, as a string or a TOML integer of GiB, and the no_restart mark; a
    // key it does not know is ignored, the removed docker_mem and docker_forward among them even
    // with values they never took, and an empty label finds nothing. Mutation: read only strings
    // → entry "b" red; reject an unknown key → entry "a" red.
    #[test]
    fn needs_entry() {
        let needs = parse(
            r#"
[needs."a"]
mem = "2G"
no_restart = true
colour = "red"
docker_mem = "0"
docker_forward = "yes"
[needs."b"]
mem = 3
[needs.""]
mem = 1
"#,
        )
        .unwrap();
        for (name, want) in [
            (
                "a",
                Entry {
                    mem: Some(Mib(2048)),
                    no_restart: true,
                    ..Entry::default()
                },
            ),
            (
                "b",
                Entry {
                    mem: Some(Mib(3072)),
                    ..Entry::default()
                },
            ),
        ] {
            assert_eq!(needs.lookup(&label(name)), Ok(Some(want)), "{name}");
        }
        for name in ["", "c"] {
            assert_eq!(needs.lookup(&label(name)), Ok(None), "{name:?}");
        }
        let bare = parse("[needs.\"a\"]\nno_restart = false\n").unwrap();
        assert_eq!(bare.lookup(&label("a")), Ok(Some(Entry::default())));
    }

    // A bad value is an error naming the label and the key. Mutation: drop the key from the
    // message → red.
    #[test]
    fn lookup_bad_value() {
        for key in [
            r#"mem = "x""#,
            r#"mem = "0""#,
            "mem = 0",
            "mem = -1",
            "mem = 1.5",
            r#"no_restart = "no""#,
        ] {
            let needs = parse(&format!("[needs.\"a\"]\n{key}\n")).unwrap();
            let err = needs.lookup(&label("a")).unwrap_err().0;
            let name = key.split_whitespace().next().unwrap();
            assert!(err.contains("\"a\"") && err.contains(name), "{key}: {err}");
        }
        let needs = parse("[needs]\na = 1\n").unwrap();
        assert_eq!(
            needs.lookup(&label("a")),
            Err(NeedsError("[needs.\"a\"] is not a table".into()))
        );
    }

    // The file is checked as TOML and for a [needs] that is a table, and nothing more: a bad
    // entry fails only its own label. Mutation: check every entry on load → the good label red.
    #[test]
    fn parse_checks_only_the_shape() {
        assert!(parse("[needs\n").is_err());
        assert_eq!(
            parse("needs = 1\n").unwrap_err(),
            NeedsError("[needs] is not a table".into())
        );
        let needs = parse("[other]\nx = 1\n").unwrap();
        assert_eq!(needs.lookup(&label("a")), Ok(None));
        let needs =
            parse("[needs.\"bad\"]\nmem = \"x\"\n[needs.\"good\"]\nmem = \"1G\"\n").unwrap();
        assert!(needs.lookup(&label("bad")).is_err());
        assert_eq!(
            needs.lookup(&label("good")),
            Ok(Some(Entry {
                mem: Some(Mib(1024)),
                ..Entry::default()
            }))
        );
    }

    // The pool keys: `where` is "anywhere", "local", or a list of host names, empty for never;
    // `needs` command names; `prepare` a command line; `prepare_key` paths inside the repository.
    // Mutations: read `where = []` as anywhere → "d" red; accept a path above the repository in
    // `prepare_key` → its bad row red.
    #[test]
    fn pool_keys() {
        let needs = parse(
            r#"
[needs."a"]
where = "anywhere"
needs = ["node", "npm"]
prepare = "npm ci"
prepare_key = ["package-lock.json", "sub/x.lock"]
[needs."b"]
where = ["alpha", "beta.local"]
[needs."c"]
where = "local"
[needs."d"]
where = []
"#,
        )
        .unwrap();
        let strings = |s: &[&str]| s.iter().map(|&s| s.to_owned()).collect::<Vec<_>>();
        let a = Entry {
            where_: Where::Anywhere,
            needs: strings(&["node", "npm"]),
            prepare: Some("npm ci".into()),
            prepare_key: strings(&["package-lock.json", "sub/x.lock"]),
            ..Entry::default()
        };
        let hosts = ["alpha", "beta.local"].map(|h| PoolName::new(h).unwrap());
        let b = Entry {
            where_: Where::Hosts(hosts.to_vec()),
            ..Entry::default()
        };
        let got = ["a", "b", "c", "d"].map(|n| needs.lookup(&label(n)).unwrap().unwrap());
        assert_eq!(got, [a, b, Entry::default(), Entry::default()]);
        for key in [
            r#"where = "somewhere""#,
            "where = 1",
            r#"where = ["Alpha"]"#,
            r#"where = ["-x"]"#,
            r#"needs = "node""#,
            "needs = [1]",
            r#"needs = [""]"#,
            r#"needs = ["bin/node"]"#,
            "prepare = 1",
            r#"prepare = """#,
            r#"prepare_key = "x""#,
            r#"prepare_key = ["/etc/x"]"#,
            r#"prepare_key = ["a/../../x"]"#,
        ] {
            let needs = parse(&format!("[needs.\"a\"]\n{key}\n")).unwrap();
            let err = needs.lookup(&label("a")).unwrap_err().0;
            let name = key.split_whitespace().next().unwrap();
            assert!(err.contains("\"a\"") && err.contains(name), "{key}: {err}");
        }
    }

    #[test]
    fn load_missing() {
        let dir = TempDir::new("missing");
        let needs = load(&dir.0.join("needs.toml")).unwrap();
        assert_eq!(needs.lookup(&label("a")), Ok(None));
    }

    // A dotfile manager links the needs file: it is read through the link. Mutation: refuse a
    // symbolic link → red.
    #[test]
    fn load_through_a_symlink() {
        let dir = TempDir::new("symlink");
        let real = dir.0.join("real.toml");
        std::fs::write(&real, "[needs.\"a\"]\nmem = \"768M\"\n").unwrap();
        let link = dir.0.join("needs.toml");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(
            load(&link).unwrap().lookup(&label("a")),
            Ok(Some(Entry {
                mem: Some(Mib(768)),
                ..Entry::default()
            }))
        );
        std::fs::write(&real, [0xff, b'\n']).unwrap();
        assert!(load(&link).is_err());
        assert!(load(&dir.0).is_err());
    }
}
