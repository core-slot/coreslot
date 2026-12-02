//! `coreslot run` outside the budget and inside another run, through the built binary on a
//! temporary state directory: a state error fails open, `--strict` refuses, another format writes
//! nothing, a run inside a live parent hold passes through, and an inherited descriptor 3 that is
//! not a live parent's is closed. The command is the helper, which says what it inherited; where
//! a run is about to start it, the tests pause the run at `run.before-start` and look at what it
//! holds there.
// Without the hooks only the tests that need no pause point are built.
#![cfg_attr(not(feature = "testhooks"), allow(dead_code))]

#[path = "bin/helper.rs"]
mod helper;

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use coreslot_core::spec::{HoldName, Label, Pid};
use coreslot_core::store::Store;
use coreslot_core::store::publish::HoldLock;
use coreslot_core::wire::bodies::Hold;
use coreslot_sys::fs::try_lock_exclusive;
use coreslot_sys::spawn::{Child, Exit, Group, Search, SpawnSpec};

const BIN: &str = env!("CARGO_BIN_EXE_coreslot");
const BOUND: Duration = Duration::from_secs(5);
const PAUSE: &str = "run.before-start";

#[test]
fn helper() {
    helper::serve();
}

/// A directory of its own for one test, removed when it ends: the state directory is `state`,
/// the pause handshake files are in `hooks`.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("coreslot-run-failopen-{name}-{pid}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("hooks")).unwrap();
        Scratch(dir)
    }

    fn state(&self) -> PathBuf {
        self.0.join("state")
    }

    /// `coreslot run ARGS -- HELPER` on this state directory with no coreslot context inherited
    /// but `vars`, `at3` at its descriptor 3, and its stdout and stderr in files.
    fn start(&self, args: &str, vars: &[(&str, &str)], at3: Option<BorrowedFd<'_>>) -> Run {
        static RUNS: AtomicU32 = AtomicU32::new(0);
        let n = RUNS.fetch_add(1, Ordering::Relaxed);
        let (out, err) = (
            self.0.join(format!("out-{n}")),
            self.0.join(format!("err-{n}")),
        );
        let mut env: Vec<(OsString, OsString)> = std::env::vars_os()
            .filter(|(n, _)| !n.as_encoded_bytes().starts_with(b"CORESLOT_"))
            .collect();
        env.push(("CORESLOT_STATE_DIR".into(), self.state().into()));
        env.push(("CORESLOT_TESTHOOK_DIR".into(), self.0.join("hooks").into()));
        env.push((helper::MODE.into(), "1".into()));
        env.extend(vars.iter().map(|(k, v)| ((*k).into(), (*v).into())));
        let argv: Vec<OsString> = ["run"]
            .into_iter()
            .chain(args.split(' '))
            .chain(["--"])
            .map(Into::into)
            .chain(helper::argv())
            .collect();
        let null = File::open("/dev/null").unwrap();
        let (o, e) = (File::create(&out).unwrap(), File::create(&err).unwrap());
        let mut pass = vec![(0, null.as_fd()), (1, o.as_fd()), (2, e.as_fd())];
        pass.extend(at3.map(|fd| (3, fd)));
        let spec = SpawnSpec {
            program: OsStr::new(BIN),
            args: &argv,
            env: &env,
            pass: &pass,
            group: Group::Callers,
            close_others: true,
            search: Search::NoRelativeEntries,
        };
        let child = Child::spawn(&spec).unwrap();
        Run {
            child,
            out,
            err,
            hooks: self.0.join("hooks"),
        }
    }

    /// `coreslot run ARGS -- HELPER` to its end: its exit code and stderr.
    fn run(&self, args: &str) -> (i32, String) {
        self.start(args, &[], None).finish()
    }

    /// The names in the state directory's `sub`, sorted.
    fn names(&self, sub: &str) -> Vec<String> {
        let names = std::fs::read_dir(self.state().join(sub))
            .into_iter()
            .flatten();
        let mut names: Vec<String> = names
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// Every file under the state directory with its contents, sorted by path.
    fn tree(&self) -> Vec<(PathBuf, Vec<u8>)> {
        fn walk(dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
            for e in std::fs::read_dir(dir).into_iter().flatten() {
                let path = e.unwrap().path();
                match path.is_dir() {
                    true => walk(&path, out),
                    false => out.push((path.clone(), std::fs::read(&path).unwrap_or_default())),
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.state(), &mut out);
        out.sort();
        out
    }

    /// A hold of this test process, as a parent run's: its name and its lock.
    fn hold(&self, store: &Store) -> (String, HoldLock) {
        let (now, pid) = (store.now_ns(), std::process::id());
        let name = HoldName::new(now, Pid::new(pid.into()).unwrap(), 0, &label()).unwrap();
        let body = format!(
            r#"{{"label":"parent","pid":{pid},"start_ns":{0},"arrival_ns":{0},"need_mib":1,"stops":0,"footprint_mib":0,"d_user_ns":0,"d_sys_ns":0,"d_page_wait_ns":0,"normal_share":0,"sampled_ns":0,"victim":false,"learned":false,"child_exited":false}}"#,
            now.0
        );
        let body = Hold::decode(body.as_bytes(), &name).ok().unwrap();
        let sec = store.enter(BOUND).ok().unwrap();
        let (name, lock) = sec.publish_hold(&body).ok().unwrap();
        (name.format().unwrap(), lock)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn label() -> Label {
    Label::new(b"parent".to_vec()).unwrap()
}

struct Run {
    child: Child,
    out: PathBuf,
    err: PathBuf,
    hooks: PathBuf,
}

impl Run {
    fn stderr(&self) -> String {
        std::fs::read_to_string(&self.err).unwrap()
    }

    /// What the helper said of what it inherited, its signal line left out.
    fn said(&self) -> Vec<String> {
        let mut said = helper::said(&std::fs::read(&self.out).unwrap());
        said.retain(|l| !l.starts_with("ignored "));
        said
    }

    fn handshake(&self, end: &str) -> PathBuf {
        self.hooks
            .join(format!("{}.{PAUSE}.{end}", self.child.pid()))
    }

    /// Waits until the run has paused where it would start its command.
    fn paused(&self) {
        until("pause before the start", || {
            self.handshake("reached").exists()
        });
    }

    /// Lets a paused run go on.
    fn go(&self) {
        std::fs::write(self.handshake("go"), "").unwrap();
    }

    /// Its exit code and stderr once it has ended; killed, and the test failed, after 5 s.
    fn finish(&self) -> (i32, String) {
        let mut exit = None;
        until("end of the run", || {
            exit = self.child.try_reap().unwrap().map(|(e, _)| e);
            exit.is_some()
        });
        let code = match exit {
            Some(Exit::Code(c)) => c,
            other => panic!("the run ended {other:?}"),
        };
        (code, self.stderr())
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = self.child.signal(9);
        let deadline = Instant::now() + BOUND;
        while matches!(self.child.try_reap(), Ok(None)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Polls `cond` every 20 ms until it holds; the test fails after 5 s.
fn until(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + BOUND;
    while !cond() {
        assert!(Instant::now() < deadline, "no {what} after 5 s");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Whether some open description holds `path`'s lock: a fresh one cannot take it.
fn locked(path: &Path) -> bool {
    let file = File::open(path).unwrap();
    !try_lock_exclusive(file.as_fd()).unwrap()
}

/// A state directory open to others is a state error: the run fails open at once, says so, and
/// writes nothing into it; `--strict` refuses. The command runs with `CORESLOT_UNBUDGETED` set to
/// the reason and nothing at descriptor 3.
#[test]
fn a_loose_state_directory_fails_open_and_strict_refuses() {
    let s = Scratch::new("loose");
    std::fs::create_dir(s.state()).unwrap();
    std::fs::set_permissions(s.state(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let why = format!(
        "state error: {} is open to group or others (mode 0755)",
        s.state().display()
    );
    let r = s.start("--restart=yes --mem 64M", &[], None);
    let (code, err) = r.finish();
    let reason = why.strip_prefix("state error: ").unwrap_or_default();
    let said = ["fds 0 1 2", "hold -", &format!("unbudgeted {reason}")];
    assert_eq!(r.said(), said);
    let want = format!(
        "coreslot: {why}; running unbudgeted with mem=64 MiB (fail-open)\n\
         coreslot: nothing was written (hold, degraded record, run log): the state directory cannot be used\n"
    );
    assert_eq!((code, err), (0, want));
    let (code, err) = s.run("--restart=yes --strict --mem 64M");
    assert_eq!(
        (code, err),
        (75, format!("coreslot: {why}; refusing (--strict)\n"))
    );
    assert_eq!(s.tree(), [], "a fail-open run wrote into the directory");
}

/// A directory of format 7 is another format: the run fails open with the one notice that names
/// `doctor --reset` and leaves the directory as it found it, byte for byte; `--strict` refuses
/// with that notice. Mutation: record `degraded` through a store opened on the directory, and
/// the tree changes. The command runs with `CORESLOT_UNBUDGETED` set to the reason and nothing at
/// descriptor 3.
#[test]
fn another_format_fails_open_and_writes_nothing() {
    let s = Scratch::new("format");
    assert_eq!(s.run("--restart=yes --mem 1M").0, 0);
    std::fs::write(s.state().join("FORMAT"), "coreslot-protocol 7\n").unwrap();
    let before = s.tree();
    let other = "coreslot: state format 7 is not supported; run coreslot doctor --reset";
    let r = s.start("--restart=yes --mem 64M", &[], None);
    let (code, err) = r.finish();
    assert_eq!(
        (code, err),
        (0, format!("{other}; running unbudgeted with mem=64 MiB\n"))
    );
    let reason = other.strip_prefix("coreslot: ").unwrap_or_default();
    let said = ["fds 0 1 2", "hold -", &format!("unbudgeted {reason}")];
    assert_eq!(r.said(), said);
    let (code, err) = s.run("--restart=yes --strict --mem 64M");
    assert_eq!((code, err), (75, format!("{other}; refusing (--strict)\n")));
    let after = s.tree();
    let changed: Vec<_> = after.iter().filter(|f| !before.contains(f)).collect();
    assert!(
        after == before,
        "another format's directory changed: {changed:?}"
    );
}

/// An invalid configuration is a state error in a usable directory: the run publishes an
/// unbudgeted hold that reserves nothing and records the reason in `degraded` before it would
/// start its command, and removes the hold after. The command gets that hold at descriptor 3,
/// read-only, with `CORESLOT_HOLD` naming it and `CORESLOT_UNBUDGETED` the reason.
#[cfg(feature = "testhooks")]
#[test]
fn a_state_error_publishes_an_unbudgeted_hold_and_records_it() {
    let s = Scratch::new("config");
    assert_eq!(s.run("--restart=yes --mem 1M").0, 0);
    std::fs::write(
        s.state().join("config.toml"),
        "[memory]\nreserve = \"lots\"\n",
    )
    .unwrap();
    let r = s.start(
        "--restart=yes --mem 64M",
        &[("CORESLOT_TESTHOOK_PAUSE", PAUSE)],
        None,
    );
    r.paused();
    let holds = s.names("holds");
    let [hold] = holds.as_slice() else {
        panic!("holds {holds:?}, want the unbudgeted one");
    };
    let body = std::fs::read_to_string(s.state().join("holds").join(hold)).unwrap();
    assert!(body.contains(r#""need_mib":0,"#), "the hold {body}");
    assert!(
        locked(&s.state().join("holds").join(hold)),
        "the unbudgeted hold is not held"
    );
    let degraded = std::fs::read_to_string(s.state().join("degraded")).unwrap();
    assert!(
        degraded.contains("reserve") && degraded.contains(r#""count":1"#),
        "{degraded}"
    );
    r.go();
    let (code, err) = r.finish();
    assert_eq!(code, 0, "{err}");
    assert!(
        err.starts_with("coreslot: state error: ") && err.ends_with(" (fail-open)\n"),
        "{err}"
    );
    assert_eq!(err.lines().count(), 1, "{err}");
    let said = r.said();
    let fd3 = [
        "fds 0 1 2 3",
        "fd3 hold true readonly true",
        &format!("hold {hold}"),
    ];
    assert_eq!(said.get(..3), Some(&fd3.map(String::from)[..]));
    let reason = said.get(3).and_then(|l| l.strip_prefix("unbudgeted "));
    assert!(reason.is_some_and(|r| r.contains("reserve")), "{said:?}");
    assert_eq!(s.names("holds"), Vec::<String>::new());
}

/// A run inside a live hold of its parent passes through: no ticket, no hold, no `gen` bump and
/// no notice, and it keeps the parent's descriptor to pass it on unchanged, so the parent's hold
/// stays locked while only this run has its description. Mutations: decide the run is ordinary,
/// and it publishes a hold of its own; close the inherited descriptor, and the parent's hold is
/// free. The command gets the parent's descriptor at 3 and the environment as inherited.
#[cfg(feature = "testhooks")]
#[test]
fn a_run_inside_a_live_parent_hold_passes_through() {
    let s = Scratch::new("nested");
    let store = Store::open(&s.state()).ok().unwrap();
    let (name, lock) = s.hold(&store);
    let before = std::fs::read(s.state().join("gen")).unwrap_or_default();
    let vars = [
        ("CORESLOT_HOLD", name.as_str()),
        ("CORESLOT_TESTHOOK_PAUSE", PAUSE),
    ];
    let r = s.start("--restart=yes --mem 64M", &vars, Some(lock.as_fd()));
    drop(lock);
    r.paused();
    assert_eq!(
        s.names("queue"),
        Vec::<String>::new(),
        "the pass-through queued"
    );
    assert_eq!(
        s.names("holds"),
        std::slice::from_ref(&name),
        "the pass-through published a hold"
    );
    assert!(
        locked(&s.state().join("holds").join(&name)),
        "the parent's descriptor was closed"
    );
    r.go();
    assert_eq!(r.finish(), (0, String::new()));
    let fd3 = [
        "fds 0 1 2 3",
        "fd3 hold true readonly true",
        &format!("hold {name}"),
    ];
    assert_eq!(r.said(), [&fd3[..], &["unbudgeted -"]].concat());
    assert_eq!(
        std::fs::read(s.state().join("gen")).unwrap_or_default(),
        before
    );
}

/// A run started with a stale `CORESLOT_HOLD`, a hold of its parent that is gone, and a regular
/// file at descriptor 3 is an ordinary request: it closes that file at once and would give its
/// command its own hold at 3. Mutation: pass the inherited descriptor on, and the file stays
/// locked. The command's descriptor 3 is the run's hold, which `CORESLOT_HOLD` names.
#[cfg(feature = "testhooks")]
#[test]
fn a_stale_hold_variable_gives_the_command_its_own_hold() {
    let s = Scratch::new("stale");
    let store = Store::open(&s.state()).ok().unwrap();
    let me = Pid::new(std::process::id().into()).unwrap();
    let stale = HoldName::new(store.now_ns(), me, 7, &label())
        .unwrap()
        .format()
        .unwrap();
    let path = s.0.join("not-a-hold");
    let file = File::create(&path).unwrap();
    assert!(try_lock_exclusive(file.as_fd()).unwrap());
    let vars = [
        ("CORESLOT_HOLD", stale.as_str()),
        ("CORESLOT_TESTHOOK_PAUSE", PAUSE),
    ];
    let r = s.start("--restart=yes --mem 1M", &vars, Some(file.as_fd()));
    drop(file);
    r.paused();
    until("inherited file closed", || !locked(&path));
    let holds = s.names("holds");
    let [own] = holds.as_slice() else {
        panic!("holds {holds:?}, want the run's own");
    };
    assert_ne!(own, &stale);
    assert!(
        locked(&s.state().join("holds").join(own)),
        "the run's own hold is not held"
    );
    r.go();
    assert_eq!(r.finish(), (0, String::new()));
    let fd3 = [
        "fds 0 1 2 3",
        "fd3 hold true readonly true",
        &format!("hold {own}"),
    ];
    assert_eq!(r.said(), [&fd3[..], &["unbudgeted -"]].concat());
}
