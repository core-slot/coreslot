//! The command of `coreslot run`, through the built binary on a temporary state directory: what
//! it inherits (its descriptors, its hold at 3, the dispositions of SIGINT and SIGPIPE, its
//! arguments and environment byte for byte), and a command the run cannot or will not start.

#[path = "bin/helper.rs"]
mod helper;

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use coreslot_sys::signal::inherited;
use coreslot_sys::spawn::{Child, Exit, Group, Search, SpawnSpec};

const BIN: &str = env!("CARGO_BIN_EXE_coreslot");
const BOUND: Duration = Duration::from_secs(5);
const YES: &[&str] = &["--restart=yes"];

#[test]
fn helper() {
    helper::serve();
}

/// A directory of its own for one test, removed when it ends: the state directory is `state`.
struct Scratch(PathBuf);

/// How a run ended: its exit code, its stdout and its stderr.
type Ended = (i32, Vec<u8>, String);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("coreslot-run-child-{name}-{pid}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        Scratch(dir)
    }

    /// `coreslot run --mem 1M --label child OPTS -- CMD` on this state directory,
    /// with no coreslot context inherited but `vars`, through `/bin/sh -c 'SETUP exec ...'` in
    /// this directory, and `extra` at descriptor 7. Killed after 5 s, and the test fails.
    fn run(&self, setup: &str, opts: &[&str], cmd: &[OsString], vars: &[(&str, &[u8])]) -> Ended {
        self.run_with(setup, opts, cmd, vars, None)
    }

    fn run_with(
        &self,
        setup: &str,
        opts: &[&str],
        cmd: &[OsString],
        vars: &[(&str, &[u8])],
        extra: Option<BorrowedFd<'_>>,
    ) -> Ended {
        static RUNS: AtomicU32 = AtomicU32::new(0);
        let n = RUNS.fetch_add(1, Ordering::Relaxed);
        let (out, err) = (
            self.0.join(format!("out-{n}")),
            self.0.join(format!("err-{n}")),
        );
        let mut env: Vec<(OsString, OsString)> = std::env::vars_os()
            .filter(|(n, _)| !n.as_encoded_bytes().starts_with(b"CORESLOT_"))
            .collect();
        env.push(("CORESLOT_STATE_DIR".into(), self.0.join("state").into()));
        env.push((helper::MODE.into(), "1".into()));
        env.extend(
            vars.iter()
                .map(|(k, v)| ((*k).into(), OsString::from_vec(v.to_vec()))),
        );
        let script = format!("cd \"$1\" && shift && {setup} exec \"$@\"");
        let run = [BIN, "run", "--mem", "1M", "--label", "child"];
        let args: Vec<OsString> = ["-c", &script, "sh"]
            .into_iter()
            .map(OsString::from)
            .chain([self.0.clone().into_os_string()])
            .chain(run.into_iter().chain(opts.iter().copied()).map(Into::into))
            .chain([OsString::from("--")])
            .chain(cmd.iter().cloned())
            .collect();
        let null = File::open("/dev/null").unwrap();
        let (o, e) = (File::create(&out).unwrap(), File::create(&err).unwrap());
        let mut pass = vec![(0, null.as_fd()), (1, o.as_fd()), (2, e.as_fd())];
        pass.extend(extra.map(|fd| (7, fd)));
        let spec = SpawnSpec {
            program: OsStr::new("/bin/sh"),
            args: &args,
            env: &env,
            pass: &pass,
            group: Group::Callers,
            close_others: true,
            search: Search::NoRelativeEntries,
        };
        let child = Killed(Child::spawn(&spec).unwrap());
        let deadline = Instant::now() + BOUND;
        let code = loop {
            match child.0.try_reap().unwrap() {
                Some((Exit::Code(c), _)) => break c,
                Some(other) => panic!("the run ended {other:?}"),
                None => assert!(Instant::now() < deadline, "the run did not end in 5 s"),
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let err = std::fs::read_to_string(&err).unwrap();
        (code, std::fs::read(&out).unwrap(), err)
    }

    fn holds(&self) -> usize {
        let holds = std::fs::read_dir(self.0.join("state").join("holds"));
        holds.into_iter().flatten().count()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A child killed and reaped when the test lets go of it.
struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.signal(9);
        let deadline = Instant::now() + BOUND;
        while matches!(self.0.try_reap(), Ok(None)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn words(words: &[&str]) -> Vec<OsString> {
    words.iter().map(OsString::from).collect()
}

/// The command's descriptors are the standard three, its hold at 3, read-only and the file
/// `CORESLOT_HOLD` names, and what the run's caller passed (7): none of the run's own.
/// Mutation: pass the hold on at 4 as well, and the table has a 4.
#[test]
fn the_command_gets_its_hold_at_3_and_what_the_caller_passed() {
    let s = Scratch::new("fds");
    let extra = File::open("/dev/null").unwrap();
    let (code, out, err) = s.run_with("", YES, &helper::argv(), &[], Some(extra.as_fd()));
    assert_eq!(code, 0, "{err}");
    let said = helper::said(&out);
    let hold = said.iter().find_map(|l| l.strip_prefix("hold "));
    assert!(hold.is_some_and(|h| h != "-"), "{said:?}");
    let want = [
        "fds 0 1 2 3 7",
        "fd3 hold true readonly true",
        &format!("hold {}", hold.unwrap_or_default()),
        "unbudgeted -",
    ];
    assert_eq!(said.get(..4), Some(&want.map(String::from)[..]), "{err}");
    assert_eq!(s.holds(), 0, "the hold outlived the run");
}

/// SIGINT and SIGPIPE ignored by whoever started the run stay ignored in the command, and
/// otherwise come as this process inherited them. Mutation: the spawn primitive gives the
/// command SIGPIPE at its default, and the ignored run reads `sigpipe false`.
#[test]
fn ignored_sigint_and_sigpipe_stay_ignored() {
    let s = Scratch::new("signals");
    let mine = inherited();
    let cases = [
        ("trap '' INT PIPE;", true, true),
        ("", mine.ignored.contains(2), mine.sigpipe_ignored),
    ];
    for (setup, sigint, sigpipe) in cases {
        let (code, out, err) = s.run(setup, YES, &helper::argv(), &[]);
        assert_eq!(code, 0, "{err}");
        let want = format!("ignored sigint {sigint} sigpipe {sigpipe}");
        assert_eq!(helper::said(&out).last(), Some(&want), "{setup:?}");
    }
}

/// A pipeline whose reader leaves early ends: its writer sees the reader gone.
#[test]
fn yes_into_head_ends() {
    let s = Scratch::new("pipe");
    let (code, out, err) = s.run("", YES, &words(&["sh", "-c", "yes | head -1"]), &[]);
    assert_eq!((code, out, err), (0, b"y\n".to_vec(), String::new()));
}

/// An argument and an environment value that are not UTF-8 reach the command byte for byte.
/// Mutation: leave out the arguments that are not UTF-8, and the first field is empty.
#[test]
fn bytes_that_are_not_utf8_arrive_intact() {
    let s = Scratch::new("bytes");
    let mut cmd = words(&["/bin/sh", "-c", "printf '%s|%s' \"$1\" \"$V\"", "sh"]);
    cmd.push(OsString::from_vec(b"a\xff\xfeb".to_vec()));
    let (code, out, err) = s.run("", YES, &cmd, &[("V", b"\x80\x81z")]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(out, b"a\xff\xfeb|\x80\x81z");
}

/// A command found only through `.` in `PATH` is not run, with Go's status 70; one not found is
/// 127 and one not executable 126. Each says why, and the grant is released. Mutation: run a
/// program found through a relative entry as one not found, and the status is 127.
#[test]
fn a_command_found_only_through_dot_is_refused() {
    let s = Scratch::new("dot");
    let make = "printf '#!/bin/sh\\necho ran\\n' > relcmd && chmod +x relcmd && \
                printf '' > plain && PATH=.:/usr/bin:/bin";
    let missing = "coreslot-no-such-command";
    let plain = s.0.join("plain");
    let plain = plain.to_str().unwrap();
    let cases = [
        (
            "relcmd",
            70,
            "exec: \"relcmd\": cannot run executable found relative to current directory"
                .to_owned(),
        ),
        (
            missing,
            127,
            format!("exec: \"{missing}\": executable file not found in $PATH"),
        ),
        (plain, 126, format!("fork/exec {plain}: permission denied")),
    ];
    for (cmd, status, why) in cases {
        let (code, out, err) = s.run(make, YES, &words(&[cmd]), &[]);
        let want = format!("coreslot: cannot run {cmd}: {why}\n");
        assert_eq!((code, out, err), (status, Vec::new(), want));
        assert_eq!(s.holds(), 0, "{cmd}: the hold outlived the run");
    }
}

/// On Linux the command inherits an `oom_score_adj` of 500, unless this process's is higher;
/// with `--restart=no`, or as a container command, it keeps this process's. Mutation: raise
/// every run's score, and the `--restart=no` run reads 500.
#[cfg(target_os = "linux")]
#[test]
fn the_oom_score_is_raised_unless_the_command_must_not_be_restarted() {
    let s = Scratch::new("oom");
    let own = std::fs::read_to_string("/proc/self/oom_score_adj").unwrap();
    let own: i32 = own.trim().parse().unwrap();
    let raised = format!("{}\n", own.max(500));
    let kept = format!("{own}\n");
    let cat = words(&["cat", "/proc/self/oom_score_adj"]);
    let docker = s.0.join("docker").into_os_string();
    let make =
        "printf '#!/bin/sh\\ncat /proc/self/oom_score_adj\\n' > docker && chmod +x docker &&";
    let cases = [
        ("", YES, cat.clone(), raised),
        ("", &["--restart=no"][..], cat, kept.clone()),
        (make, &[][..], vec![docker], kept),
    ];
    for (setup, opts, cmd, want) in cases {
        let (code, out, err) = s.run(setup, opts, &cmd, &[]);
        assert_eq!(
            (code, String::from_utf8_lossy(&out).into_owned(), err),
            (0, want, String::new())
        );
    }
}
