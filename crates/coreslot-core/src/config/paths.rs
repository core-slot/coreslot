//! The state directory, the configuration file and the needs file (PROTOCOL.md sections 4.1, 5.3
//! and 5.4), and the home directory they derive from.

use std::ffi::{OsStr, OsString};
use std::io::ErrorKind::{Interrupted, TimedOut, WouldBlock};
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use coreslot_sys::spawn::{Child, Exit, Group, Search, SpawnError, SpawnSpec};

use crate::errors::StateError;
use crate::hooks;
use crate::spec::Untrusted;
use crate::wire::escape::escape_human;

/// The only override of the state directory.
pub const STATE_DIR_ENV: &str = "CORESLOT_STATE_DIR";

/// The directories getent is looked for in, in order: glibc's on merged-/usr and split-/usr
/// systems, and NixOS's system profile, which has no `/usr/bin/getent`. Each is a root-owned
/// system location; `PATH` is never read, so that a directory early in one process's `PATH` cannot
/// choose the program and cron's short `PATH` still finds it.
const GETENT_DIRS: &[&str] = &["/usr/bin", "/bin", "/run/current-system/sw/bin"];

/// An NSS backend can hang on an unreachable directory server; a lookup that answers at all
/// answers well within this, and a run that cannot learn its home directory fails open rather
/// than hang.
const GETENT_TIMEOUT: Duration = Duration::from_secs(5);

/// More than any passwd line: a getent that prints more is not answering.
const GETENT_MAX: usize = 64 << 10;

/// How often the exit of a getent that has closed its output is looked for.
const POLL: Duration = Duration::from_millis(2);

/// The longest one read of getent's output waits before the deadline is looked at again. It is
/// set before getent starts: macOS refuses to set it on a socket whose peer has gone.
const READ_WAIT: Duration = Duration::from_millis(50);

/// How long a killed getent is waited for before it is left to the system.
const KILL_WAIT: Duration = Duration::from_secs(1);

const SIGKILL: i32 = 9;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paths {
    pub state_dir: PathBuf,
    pub config_file: PathBuf,
    pub needs_file: PathBuf,
}

impl Paths {
    /// The state directory as a person reads it, escaped.
    pub fn location_text(&self) -> String {
        let bytes = self.state_dir.as_os_str().as_bytes().to_vec();
        escape_human(&Untrusted::new(bytes))
    }

    /// Whether the override moved the configuration into the state directory, where it is an
    /// entry of the layout.
    pub(crate) fn config_in_state_dir(&self) -> bool {
        self.config_file.parent() == Some(self.state_dir.as_path())
    }
}

/// The state directory and the files beside it: under `CORESLOT_STATE_DIR`, which must be
/// absolute, that directory and its `config.toml` and `needs.toml`; otherwise the platform's
/// directory under the home directory, with the files in `<home>/.config/coreslot/`.
pub fn paths() -> Result<Paths, StateError> {
    locate(last_value(std::env::vars_os(), STATE_DIR_ENV), home)
}

/// The value of the last entry named `key`: a duplicated environment key is resolved one way
/// everywhere, as the spawn primitive passes it on.
fn last_value(env: impl IntoIterator<Item = (OsString, OsString)>, key: &str) -> Option<OsString> {
    env.into_iter()
        .filter(|(k, _)| k == key)
        .last()
        .map(|(_, v)| v)
}

/// `paths()` for the override's value `over`. `home` is called at most once, and not under the
/// override, since a lookup can start getent.
fn locate(
    over: Option<OsString>,
    home: impl FnOnce() -> Result<PathBuf, StateError>,
) -> Result<Paths, StateError> {
    let (state_dir, files) = match over.filter(|v| !v.is_empty()) {
        Some(v) if !Path::new(&v).is_absolute() => {
            let path = v.into_vec();
            let what = "CORESLOT_STATE_DIR=";
            return Err(StateError::NotAbsolute { what, path });
        }
        Some(v) => (clean(Path::new(&v)), clean(Path::new(&v))),
        None => {
            let home = home()?;
            let state = if cfg!(target_os = "macos") {
                home.join("Library/Application Support/coreslot")
            } else {
                home.join(".local/state/coreslot")
            };
            (state, home.join(".config/coreslot"))
        }
    };
    Ok(Paths {
        state_dir,
        config_file: files.join("config.toml"),
        needs_file: files.join("needs.toml"),
    })
}

/// An absolute path with `.`, `..` and repeated separators resolved by its text alone.
fn clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    for part in path.components() {
        match part {
            Component::Normal(name) => out.push(name),
            Component::ParentDir => _ = out.pop(),
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    out
}

/// The home directory comes from the password database and getent from fixed system paths. It
/// stops environment a repository supplies (HOME, PATH) from moving the budget or choosing the
/// program; its anchor is the root-owned password database and system directories, which
/// repository bytes cannot write.
///
/// It is the real user's entry (`getpwuid_r`), or, when the database has none (a static build
/// reads `/etc/passwd` alone, so an account served by LDAP, SSSD, systemd-homed or winbind is
/// unknown to it), the answer of `getent passwd <uid>`, which asks NSS as `getpwuid` does.
fn home() -> Result<PathBuf, StateError> {
    let hook = hooks::getent();
    let miss = hook.as_ref().is_some_and(|h| h.passwd_miss);
    let program = hook.and_then(|h| h.getent).map(PathBuf::into_os_string);
    let getent = Getent {
        program: program.unwrap_or_else(|| "getent".into()),
        dirs: GETENT_DIRS,
    };
    let lookup = || {
        if miss {
            return Ok(None);
        }
        coreslot_sys::fs::home_of_real_user()
    };
    let uid = coreslot_sys::fs::real_uid();
    home_of(uid, lookup, &getent, GETENT_TIMEOUT)
}

/// Where getent is: `program`, used as given when it holds a slash, else looked for in `dirs`.
struct Getent {
    program: OsString,
    dirs: &'static [&'static str],
}

/// `uid`'s home directory: `lookup`'s answer, or getent's when `lookup` has no entry. getent is
/// not started when the lookup answers or fails; a failed fallback reports both.
fn home_of(
    uid: u32,
    lookup: impl FnOnce() -> io::Result<Option<OsString>>,
    getent: &Getent,
    timeout: Duration,
) -> Result<PathBuf, StateError> {
    let failed = |detail: String| StateError::Machine {
        detail: format!("home directory from the password database: {detail}"),
    };
    let home = match lookup() {
        Ok(Some(home)) => PathBuf::from(home),
        Ok(None) => getent_home(getent, uid, timeout).map_err(|e| {
            failed(format!(
                "no entry for uid {uid} (the NSS fallback failed too: {e})"
            ))
        })?,
        Err(e) => return Err(failed(e.to_string())),
    };
    if !home.is_absolute() {
        let path = home.into_os_string().into_vec();
        return Err(StateError::NotAbsolute {
            what: "home directory ",
            path,
        });
    }
    Ok(home)
}

/// Runs `getent passwd <uid>` for at most `timeout` and returns the home directory (the sixth
/// field) of its answer, which must be exactly one newline-terminated line of seven
/// colon-separated fields whose third is `uid` and whose sixth is an absolute path; anything else
/// is an error, never a guess.
///
/// getent inherits the environment, as getpwuid in the user's other clients does: a variable that
/// changes NSS changes their answer the same way. Its standard input and error are `/dev/null`,
/// and it runs in a process group of its own, which is killed at the deadline so that nothing it
/// started keeps its output open.
fn getent_home(g: &Getent, uid: u32, timeout: Duration) -> Result<PathBuf, String> {
    let deadline = Instant::now() + timeout;
    let name = Path::new(&g.program).display();
    let asked = format!("{name} passwd {uid}");
    let (mut out, theirs) = UnixStream::pair().map_err(|e| e.to_string())?;
    let null = std::fs::File::options()
        .read(true)
        .write(true)
        .open("/dev/null");
    let null = null.map_err(|e| e.to_string())?;
    out.set_read_timeout(Some(READ_WAIT))
        .map_err(|e| e.to_string())?;
    let env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    let child = Child::spawn(&SpawnSpec {
        program: &g.program,
        args: &["passwd".into(), uid.to_string().into()],
        env: &env,
        pass: &[(0, null.as_fd()), (1, theirs.as_fd()), (2, null.as_fd())],
        group: Group::Own,
        close_others: true,
        search: Search::Fixed(g.dirs),
    });
    drop(theirs);
    let child = match child {
        Ok(child) => child,
        Err(SpawnError::NotFound) if g.program.as_bytes().contains(&b'/') => {
            return Err(format!("no getent at {name}"));
        }
        Err(SpawnError::NotFound) => {
            let at: Vec<String> = g.dirs.iter().map(|d| format!("{d}/{name}")).collect();
            return Err(format!("no getent at {}", at.join(", ")));
        }
        Err(e) => return Err(format!("{name} cannot be run: {e:?}")),
    };
    let answer = answer(&child, &mut out, deadline).inspect_err(|_| kill(&child));
    let (exit, text) = answer.map_err(|e| match e {
        None => format!("{asked} did not answer within {timeout:?}"),
        Some(e) => format!("{asked}: {e}"),
    })?;
    match exit {
        Exit::Code(0) => passwd_home(&text, uid).map_err(|e| format!("{asked} printed {e}")),
        // getent's status for a key it did not find.
        Exit::Code(2) => Err(format!("{name} has no entry for uid {uid}")),
        Exit::Code(n) => Err(format!("{asked}: exit status {n}")),
        Exit::Signal(n) => Err(format!("{asked}: signal {n}")),
    }
}

/// The home directory of `text`, which must be one passwd line for `uid` with its newline.
fn passwd_home(text: &[u8], uid: u32) -> Result<PathBuf, String> {
    let line = text.strip_suffix(b"\n");
    let Some(line) = line.filter(|l| !l.is_empty() && !l.contains(&b'\n')) else {
        return Err(format!("{} bytes, not exactly one line", text.len()));
    };
    let fields: Vec<&[u8]> = line.split(|&b| b == b':').collect();
    let &[_, _, id, _, _, home, _] = fields.as_slice() else {
        return Err(format!("{} colon-separated fields, not 7", fields.len()));
    };
    if id != uid.to_string().as_bytes() {
        let id = String::from_utf8_lossy(id);
        return Err(format!("the entry of uid {id:?}, not {uid}"));
    }
    let home = PathBuf::from(OsStr::from_bytes(home));
    if !home.is_absolute() {
        return Err(format!("the home directory {home:?}, not an absolute path"));
    }
    Ok(home)
}

/// What `child` printed on `out` until it closed it, and how it exited, both before `deadline`.
/// `Err(None)` at the deadline, `Err(Some(why))` when the answer cannot be read.
fn answer(
    child: &Child,
    out: &mut UnixStream,
    deadline: Instant,
) -> Result<(Exit, Vec<u8>), Option<String>> {
    let (mut text, mut buf, mut open) = (Vec::new(), [0u8; 4096], true);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(None);
        }
        if !open {
            match child.try_reap().map_err(|e| Some(e.to_string()))? {
                Some((exit, _)) => return Ok((exit, text)),
                None => std::thread::sleep(POLL.min(left)),
            }
            continue;
        }
        match out.read(&mut buf) {
            Ok(0) => open = false,
            Ok(n) => text.extend_from_slice(buf.get(..n).unwrap_or_default()),
            Err(e) if matches!(e.kind(), WouldBlock | TimedOut | Interrupted) => {}
            Err(e) => return Err(Some(e.to_string())),
        }
        if text.len() > GETENT_MAX {
            return Err(Some(format!("printed more than {GETENT_MAX} bytes")));
        }
    }
}

/// Kills `child` and its process group, and reaps it unless it outlasts `KILL_WAIT`.
fn kill(child: &Child) {
    let _ = child.signal_group(SIGKILL);
    let stop = Instant::now() + KILL_WAIT;
    while matches!(child.try_reap(), Ok(None)) && Instant::now() < stop {
        std::thread::sleep(POLL);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use std::cell::Cell;
    use std::fs;
    use std::process::Command;
    use std::time::Instant;

    use super::*;
    use crate::config::tests::{run_helper, scratch};

    const UID: u32 = 4242;
    const FIVE_S: Duration = Duration::from_secs(5);

    /// An executable shell script named `getent` in a directory of its own, standing in for
    /// getent; it receives getent's arguments, `passwd <uid>`.
    ///
    /// A child shell writes it, so this process never holds it open for writing. A thread of the
    /// test executable that forks while the script is written here would give its child that
    /// descriptor until the child execs, and running the script meanwhile fails with ETXTBSY.
    fn fake_getent(body: &str) -> PathBuf {
        let path = scratch("getent").join("getent");
        let write = r#"printf '%s' "$1" > "$2" && chmod 755 "$2""#;
        let mut sh = Command::new("/bin/sh");
        sh.args(["-c", write, "sh", &format!("#!/bin/sh\n{body}\n")]);
        assert!(sh.arg(&path).status().unwrap().success());
        path
    }

    fn at(path: &Path) -> Getent {
        let program = path.as_os_str().to_owned();
        Getent { program, dirs: &[] }
    }

    /// `dirs` as the `'static` list a `Getent` holds; leaked, as a test may.
    fn in_dirs(dirs: &[&Path]) -> Getent {
        let leak = |d: &&Path| &*Box::leak(d.to_str().unwrap().into());
        let dirs: Vec<&'static str> = dirs.iter().map(leak).collect();
        let dirs = Box::leak(dirs.into_boxed_slice());
        let program = "getent".into();
        Getent { program, dirs }
    }

    fn default_dir(home: &Path) -> PathBuf {
        match cfg!(target_os = "macos") {
            true => home.join("Library/Application Support/coreslot"),
            false => home.join(".local/state/coreslot"),
        }
    }

    fn err_text<T>(r: Result<T, StateError>) -> String {
        r.err().map(|e| e.text()).unwrap_or_default()
    }

    /// The NSS fallback takes the home directory from exactly one well-formed passwd line for the
    /// uid asked, and refuses everything else. Rows: name ~ script ("" for none) ~ error ("" for
    /// the home directory /h).
    /// Mutations: field 5 (GECOS) instead of field 6 reddens "success"; dropping the uid
    /// comparison reddens "wrong uid"; dropping the one-line check reddens "two lines".
    #[test]
    fn getent_home_takes_one_strict_line() {
        let table = r#"
            success ~ [ $# = 2 ] && [ $1 = passwd ] || exit 9; echo g:x:$2:1:G:/h:/s ~
            absent ~ ~ no getent at /
            no entry ~ exit 2 ~ has no entry for uid 4242
            fails ~ exit 1 ~ exit status 1
            garbage ~ echo garbage ~ printed 1 colon-separated fields, not 7
            empty ~ : ~ printed 0 bytes, not exactly one line
            six fields ~ echo g:x:$2:1::/h ~ 6 colon-separated fields
            eight fields ~ echo g:x:$2:1::/h:/s:x ~ 8 colon-separated fields
            two lines ~ echo g:x:$2:1::/h:/s; echo g:x:$2:1::/h:/s ~ not exactly one line
            no newline ~ printf g:x:$2:1::/h:/s ~ not exactly one line
            wrong uid ~ echo root:x:0:0:root:/root:/s ~ the entry of uid "0", not 4242
            relative home ~ echo g:x:$2:1::h:/s ~ "h", not an absolute path
            empty home ~ echo g:x:$2:1:::/s ~ not an absolute path"#;
        for row in table.lines().skip(1) {
            let [name, body, want] = row.split('~').map(str::trim).collect::<Vec<_>>()[..] else {
                panic!("{row}");
            };
            let path = match body {
                "" => scratch("absent").join("getent"),
                body => fake_getent(body),
            };
            match (getent_home(&at(&path), UID, FIVE_S), want) {
                (got, "") => assert_eq!(got, Ok("/h".into()), "{name}"),
                (got, want) => assert!(got.as_ref().unwrap_err().contains(want), "{got:?}"),
            }
        }
    }

    /// A getent that does not answer is abandoned at the deadline, even when a process it started
    /// keeps its output open (the shell's sleep holds it after the shell is killed).
    /// Mutation: reading with no deadline holds the call for the whole 30 s sleep.
    #[test]
    fn getent_home_gives_up_at_the_deadline() {
        let path = fake_getent("sleep 30; echo g:x:$2:1::/h:/s");
        let start = Instant::now();
        let err = getent_home(&at(&path), UID, Duration::from_millis(300)).unwrap_err();
        assert!(err.ends_with("did not answer within 300ms"), "{err}");
        assert!(start.elapsed() < FIVE_S, "after {:?}", start.elapsed());
    }

    /// The directories are tried in order and the first that holds an executable getent is used,
    /// even when it fails; a directory named getent is not one.
    /// Mutation: looking getent up through `PATH` instead of these directories reddens the first.
    #[test]
    fn getent_home_tries_the_directories_in_order() {
        let (none, dir) = (scratch("none"), scratch("dir"));
        fs::create_dir(dir.join("getent")).unwrap();
        let good = fake_getent("echo g:x:$2:1::/h:/s");
        let bad = fake_getent("exit 2");
        let (good, bad) = (good.parent().unwrap(), bad.parent().unwrap());
        let home = |dirs: &[&Path]| getent_home(&in_dirs(dirs), UID, FIVE_S);
        assert_eq!(home(&[&none, &dir, good]), Ok("/h".into()));
        let err = home(&[bad, good]).unwrap_err();
        assert!(err.ends_with("has no entry for uid 4242"), "{err}");
        let err = home(&[&none]).unwrap_err();
        assert_eq!(err, format!("no getent at {}/getent", none.display()));
    }

    /// getent runs only when the lookup has no entry for the uid, never when it answers or fails,
    /// and a failed fallback reports both.
    /// Mutations: falling back on every error, or before the lookup, starts getent; dropping the
    /// lookup's part of the error reddens "no entry for uid".
    #[test]
    fn home_of_falls_back_only_for_a_missing_entry() {
        let marker = scratch("marker").join("ran");
        let fake = fake_getent(&format!(": > {:?}; echo g:x:$2:1::/h:/s", marker));
        let g = at(&fake);
        let home = |lookup: io::Result<Option<&str>>, g: &Getent| {
            let lookup = || lookup.map(|h| h.map(OsString::from));
            home_of(UID, lookup, g, FIVE_S).map_err(|e| e.text())
        };
        assert_eq!(home(Ok(Some("/srv/real")), &g), Ok("/srv/real".into()));
        let err = home(Err(io::Error::other("input/output error")), &g).unwrap_err();
        assert!(err.ends_with("database: input/output error"), "{err}");
        assert!(!marker.exists(), "getent ran");
        assert_eq!(home(Ok(None), &g), Ok("/h".into()));
        assert!(marker.exists(), "getent did not run");

        let missing = scratch("gone").join("getent");
        let err = home(Ok(None), &at(&missing)).unwrap_err();
        let want = format!(
            "no entry for uid 4242 (the NSS fallback failed too: no getent at {})",
            missing.display()
        );
        assert!(err.ends_with(&want), "{err}");
        let err = home(Ok(None), &at(&fake_getent("exit 1"))).unwrap_err();
        assert!(err.contains("4242 (the NSS") && err.ends_with("exit status 1)"));
        for relative in ["", "relative/home"] {
            let err = home(Ok(Some(relative)), &g).unwrap_err();
            assert!(err.ends_with("is not an absolute path"), "{err}");
        }
    }

    /// The override, when set and not empty, is the state directory, cleaned, and must be
    /// absolute; it moves the configuration and the needs file with it and looks no home up.
    /// Without it, all three derive from one home lookup.
    /// Mutations: dropping the absolute check reddens the last two rows; not cleaning reddens
    /// the third; looking the home up before the override is read counts 1 under it. `home` is
    /// `FnOnce`, so a second lookup does not compile.
    #[test]
    fn locate_follows_the_override_or_one_home_lookup() {
        let home = Path::new("/nonexistent/home");
        let run = |over: Option<&str>| {
            let n = Cell::new(0);
            let lookup = || {
                n.set(n.get() + 1);
                Ok(home.to_path_buf())
            };
            let got = locate(over.map(OsString::from), lookup);
            (got.map(|p| p.state_dir).map_err(|e| e.text()), n.get())
        };
        let def = Ok(default_dir(home));
        assert_eq!(run(None), (def.clone(), 1));
        assert_eq!(run(Some("")), (def, 1));
        let unclean = run(Some("/srv//state/./x/.."));
        assert_eq!(unclean, (Ok("/srv/state".into()), 0));
        assert_eq!(run(Some("/../srv")), (Ok("/srv".into()), 0));
        let rel = r#"CORESLOT_STATE_DIR="relative/dir" is not an absolute path"#;
        assert_eq!(run(Some("relative/dir")), (Err(rel.into()), 0));
        let dot = r#"CORESLOT_STATE_DIR="." is not an absolute path"#;
        assert_eq!(run(Some(".")), (Err(dot.into()), 0));

        let files = |p: Paths| (p.config_in_state_dir(), p.config_file, p.needs_file);
        let cfg = home.join(".config/coreslot");
        let p = locate(None, || Ok(home.into())).ok().unwrap();
        let want = (false, cfg.join("config.toml"), cfg.join("needs.toml"));
        assert_eq!(files(p), want);
        let p = locate(Some("/srv".into()), || unreachable!()).ok().unwrap();
        let want = (true, "/srv/config.toml".into(), "/srv/needs.toml".into());
        assert_eq!(files(p), want);
        let failing = || Err(StateError::Machine { detail: "x".into() });
        assert_eq!(err_text(locate(None, failing)), "machine: x");
    }

    /// Of two entries of one name the last counts, as the spawn primitive passes them on.
    /// Mutation: taking the first entry reddens it.
    #[test]
    fn a_duplicated_key_is_its_last_value() {
        let env = [("K", "/first"), ("B", "2"), ("K", "/last")];
        let env = env.map(|(k, v)| (OsString::from(k), OsString::from(v)));
        assert_eq!(last_value(env.clone(), "K"), Some("/last".into()));
        assert_eq!(last_value(env, "C"), None);
    }

    /// `paths()` takes the home directory from the password database, never from `$HOME` or the
    /// XDG variables, and reads the override from the environment.
    /// Mutation: reading `$HOME` puts the state directory under /nonexistent.
    #[test]
    fn paths_ignores_home_and_reads_the_override() {
        let home = PathBuf::from(coreslot_sys::fs::home_of_real_user().unwrap().unwrap());
        let fake = OsStr::new("/nonexistent");
        let vars = ["HOME", "XDG_STATE_HOME", "XDG_CONFIG_HOME"].map(|k| (k, fake));
        let got = run_helper(&[STATE_DIR_ENV, "CORESLOT_TESTHOOK_PASSWD_MISS"], &vars);
        let cfg = home.join(".config/coreslot/config.toml");
        assert_eq!(got[0], format!("dir={}", default_dir(&home).display()));
        assert_eq!(got[1], format!("config={}", cfg.display()));

        let base = scratch("override");
        let got = run_helper(&[], &[(STATE_DIR_ENV, base.as_os_str())]);
        assert_eq!(got[0], format!("dir={}", base.display()));
        let got = run_helper(&[], &[(STATE_DIR_ENV, OsStr::new("relative"))]);
        let want = r#"error=CORESLOT_STATE_DIR="relative" is not an absolute path"#;
        assert_eq!(got[0], want);
    }

    /// Mutation: returning the path's display form leaves the newline raw.
    #[test]
    fn location_text_escapes_the_state_directory() {
        let p = locate(Some("/tmp/a\nb\u{202e}".into()), || unreachable!());
        assert_eq!(p.ok().unwrap().location_text(), "/tmp/a\\nb\\u202e");
    }

    /// The password-miss and getent hooks reach the NSS fallback end to end, on a host whose
    /// lookup always answers: the state directory and the files follow getent's answer, and a
    /// getent with no entry fails naming the fallback.
    /// Mutation: ignoring the password-miss hook reddens the first assertion.
    #[cfg(feature = "testhooks")]
    #[test]
    fn the_getent_hooks_reach_the_fallback() {
        let uid = coreslot_sys::fs::real_uid();
        let script = format!("[ $2 = {uid} ] || exit 2; echo g:x:$2:1::/nss/g:/s");
        let getent = fake_getent(&script);
        let miss = ("CORESLOT_TESTHOOK_PASSWD_MISS", OsStr::new("1"));
        let vars = [miss, ("CORESLOT_TESTHOOK_GETENT", getent.as_os_str())];
        let got = run_helper(&[STATE_DIR_ENV], &vars);
        let home = Path::new("/nss/g");
        assert_eq!(got[0], format!("dir={}", default_dir(home).display()));
        let cfg = home.join(".config/coreslot/config.toml");
        assert_eq!(got[1], format!("config={}", cfg.display()));

        let none = fake_getent("exit 2");
        let vars = [miss, ("CORESLOT_TESTHOOK_GETENT", none.as_os_str())];
        let err = &run_helper(&[STATE_DIR_ENV], &vars)[0];
        assert!(
            err.starts_with("error=") && err.contains("NSS fallback"),
            "{err}"
        );
    }
}
