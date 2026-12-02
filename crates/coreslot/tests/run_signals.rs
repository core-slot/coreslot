//! The signals a run receives while its command runs, through the built binary on a temporary
//! state directory: each of SIGINT, SIGQUIT, SIGTERM and SIGHUP reaches the command's group and
//! the run exits with the command's status; the run does not act on one itself; one that arrives
//! before the start ends the run without its command; one that arrives once the command is
//! reaped reaches nobody. Every run and every command ends by itself or within 5 s; the tests
//! signal only the runs they started.
// Without the hooks only the tests that need no pause point are built.
#![cfg_attr(not(feature = "testhooks"), allow(dead_code))]

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use coreslot_sys::spawn::{Child, Exit, Group, Search, SpawnSpec};

const BIN: &str = env!("CARGO_BIN_EXE_coreslot");
const BOUND: Duration = Duration::from_secs(5);
const SIGNALS: [(i32, &str); 4] = [(2, "INT"), (3, "QUIT"), (15, "TERM"), (1, "HUP")];

/// A directory of its own for one test, removed when it ends: the state directory is `state`,
/// the pause handshake files are in `hooks`.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("coreslot-run-signals-{name}-{pid}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("hooks")).unwrap();
        Scratch(dir)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    /// `coreslot run --restart=yes --mem 1M --label sig -- /bin/sh -c SCRIPT ARGS` on this
    /// state directory, with no coreslot context inherited but `pause`, stdin from `/dev/null`
    /// and its output in files.
    fn start(&self, script: &str, args: &[&Path], pause: Option<&'static str>) -> Run {
        let mut env: Vec<(OsString, OsString)> = std::env::vars_os()
            .filter(|(n, _)| !n.as_encoded_bytes().starts_with(b"CORESLOT_"))
            .collect();
        env.push(("CORESLOT_STATE_DIR".into(), self.path("state").into()));
        env.push(("CORESLOT_TESTHOOK_DIR".into(), self.path("hooks").into()));
        env.extend(pause.map(|p| ("CORESLOT_TESTHOOK_PAUSE".into(), p.into())));
        let run = [
            "run",
            "--restart=yes",
            "--mem",
            "1M",
            "--label",
            "sig",
            "--",
        ];
        let run = run.into_iter().chain(["/bin/sh", "-c", script]);
        let argv: Vec<OsString> = run
            .map(OsString::from)
            .chain(args.iter().map(|p| p.as_os_str().to_owned()))
            .collect();
        let null = File::open("/dev/null").unwrap();
        let out = File::create(self.path("out")).unwrap();
        let err = File::create(self.path("err")).unwrap();
        let pass = [(0, null.as_fd()), (1, out.as_fd()), (2, err.as_fd())];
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
        let hooks = self.path("hooks");
        Run { child, hooks }
    }

    /// How many holds the state directory has.
    fn holds(&self) -> usize {
        let holds = std::fs::read_dir(self.path("state").join("holds"));
        holds.into_iter().flatten().count()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A run this test started; killed and reaped when the test lets go of it.
struct Run {
    child: Child,
    hooks: PathBuf,
}

impl Run {
    fn signal(&self, sig: i32) {
        assert!(self.child.signal(sig).unwrap(), "the run had ended");
    }

    fn handshake(&self, point: &str, end: &str) -> PathBuf {
        let pid = self.child.pid();
        self.hooks.join(format!("{pid}.{point}.{end}"))
    }

    /// Waits until the run has paused at `point`.
    fn paused(&self, point: &str) {
        until(point, || self.handshake(point, "reached").exists());
    }

    /// Lets the run paused at `point` go on.
    fn go(&self, point: &str) {
        std::fs::write(self.handshake(point, "go"), "").unwrap();
    }

    /// Its exit code once it has ended; killed, and the test failed, after 5 s.
    fn finish(&self) -> i32 {
        let mut exit = None;
        until("the run's end", || {
            exit = self.child.try_reap().unwrap().map(|(e, _)| e);
            exit.is_some()
        });
        match exit {
            Some(Exit::Code(c)) => c,
            other => panic!("the run ended {other:?}"),
        }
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

/// The pid a shell wrote to `path`, once it has.
fn pid_in(path: &Path) -> i32 {
    let mut pid = None;
    until("pid file", || {
        pid = std::fs::read_to_string(path)
            .unwrap_or_default()
            .trim()
            .parse()
            .ok();
        pid.is_some()
    });
    pid.unwrap()
}

/// `pid`'s state as `ps` shows it: `None` once it is reaped.
fn state(pid: i32) -> Option<String> {
    let pid = pid.to_string();
    let ps = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid])
        .output();
    let out = String::from_utf8_lossy(&ps.unwrap().stdout)
        .trim()
        .to_owned();
    (!out.is_empty()).then_some(out)
}

/// Whether `pid` has not exited: listed, and not as a zombie.
fn alive(pid: i32) -> bool {
    state(pid).is_some_and(|s| !s.starts_with('Z'))
}

/// Each of SIGINT, SIGQUIT, SIGTERM and SIGHUP sent to the run's pid reaches the command's own
/// group, a shell and the grandchild it runs in the foreground: both die, and the run exits 128
/// and the number, the shell's status, with no hold left. Mutation: relay to the command's pid
/// alone (the grandchild lives on, and the shell waits for it).
#[test]
fn a_signal_to_the_run_reaches_the_command_group() {
    let dir = Scratch::new("group");
    let script = "ulimit -c 0; echo $$ > \"$0\"; \
                  sh -c 'echo $$ > \"$0\"; exec sleep 5' \"$1\"; :";
    for (n, (sig, name)) in SIGNALS.into_iter().enumerate() {
        let (sh_file, gc_file) = (dir.path(&format!("sh{n}")), dir.path(&format!("gc{n}")));
        let run = dir.start(script, &[&sh_file, &gc_file], None);
        let (sh, gc) = (pid_in(&sh_file), pid_in(&gc_file));
        run.signal(sig);
        assert_eq!(run.finish(), 128 + sig, "SIG{name}: the run's status");
        assert!(!alive(sh), "SIG{name}: the shell lives");
        until("grandchild's end", || !alive(gc));
        assert_eq!(dir.holds(), 0, "SIG{name}: a hold is left");
    }
}

/// A SIGINT the run receives while its command runs is relayed, once, and the run itself does
/// not act on it: the command traps it and exits 7, and the run exits 7. Mutations: the run ends
/// with 130 on a SIGINT (it exits 130); the run drops SIGINT outside terminal mode (the command
/// is never interrupted and exits 3).
#[test]
fn sigint_reaches_the_command_and_not_the_run() {
    let dir = Scratch::new("int");
    let (log, pid) = (dir.path("log"), dir.path("pid"));
    let script = "trap 'echo int >> \"$0\"; exit 7' INT; echo $$ > \"$1\"; i=0; \
                  while [ $i -lt 40 ]; do sleep 0.1; i=$((i+1)); done; exit 3";
    let run = dir.start(script, &[&log, &pid], None);
    pid_in(&pid);
    run.signal(2);
    assert_eq!(run.finish(), 7);
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "int\n");
}

/// A signal that arrives after the run was let in and before its command starts ends the run
/// with 128 and its number: the command never runs, and the grant is released. The run is
/// paused at `run.before-start` and sent SIGTERM there; a run that started its command would
/// then pause at `reap.after-wait`. Mutation: start the command whatever is pending (the run
/// reaches `reap.after-wait`).
#[cfg(feature = "testhooks")]
#[test]
fn a_signal_before_the_start_ends_the_run_without_its_command() {
    const POINT: &str = "run.before-start";
    let dir = Scratch::new("before");
    let ran = dir.path("ran");
    let run = dir.start(
        ": > \"$0\"",
        &[&ran],
        Some("run.before-start,reap.after-wait"),
    );
    run.paused(POINT);
    run.signal(15);
    run.go(POINT);
    let (mut exit, started) = (None, run.handshake("reap.after-wait", "reached"));
    until("the run's end or its command's start", || {
        exit = run.child.try_reap().unwrap().map(|(e, _)| e);
        exit.is_some() || started.exists()
    });
    assert!(!started.exists(), "the command started");
    assert_eq!(exit, Some(Exit::Code(143)));
    assert!(!ran.exists(), "the command ran");
    assert_eq!(dir.holds(), 0, "a hold is left");
}

/// With the run paused at `reap.after-wait` once its command is reaped, a SIGTERM to the run
/// sends nothing: a process the command left in its group lives on, and the run exits with the
/// command's own status. The point follows every look for the command's end; the run is let go
/// at each until one finds the command gone from the process table.
#[cfg(feature = "testhooks")]
#[test]
fn a_signal_once_the_command_is_reaped_sends_nothing() {
    const POINT: &str = "reap.after-wait";
    let dir = Scratch::new("reaped");
    let (pid, left) = (dir.path("pid"), dir.path("left"));
    let script = "echo $$ > \"$0\"; sleep 3 & echo $! > \"$1\"; exit 0";
    let run = dir.start(script, &[&pid, &left], Some(POINT));
    loop {
        run.paused(POINT);
        let reaped = std::fs::read_to_string(&pid).ok();
        let reaped = reaped.and_then(|p| p.trim().parse().ok());
        if reaped.is_some_and(|p| state(p).is_none()) {
            break;
        }
        run.go(POINT);
        until("next pause", || !run.handshake(POINT, "go").exists());
    }
    let left = pid_in(&left);
    run.signal(15);
    std::thread::sleep(Duration::from_millis(300));
    assert!(alive(left), "the process left in the command's group died");
    run.go(POINT);
    assert_eq!(run.finish(), 0);
    assert!(alive(left), "the process left in the command's group died");
}
