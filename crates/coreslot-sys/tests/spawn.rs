//! The spawn primitive and the child handle. The helper is this test executable started again
//! with `MODE` set, running only the test `helper`, which does the mode's job and exits.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::time::{Duration, Instant};

use coreslot_sys::signal::inherited;
use coreslot_sys::spawn::capture as capture_output;
use coreslot_sys::spawn::{
    Child, Exit, Group, Input, Output, Search, SpawnError, SpawnSpec, Usage, kill_group,
    shield_inherited_hold, stdin_is_foreground_terminal,
};
use rustix::process::Pid;

const MODE: &str = "CORESLOT_SYS_TEST_HELPER";
const HARNESS: [&str; 5] = [
    "--exact",
    "helper",
    "--nocapture",
    "--test-threads=1",
    "--quiet",
];
const SYSTEM_PATH: &str = "/usr/bin:/bin";

/// The helper's body; without `MODE` it does nothing.
#[test]
fn helper() {
    let Some(mode) = std::env::var_os(MODE) else {
        return;
    };
    match mode.to_str() {
        Some("report") => report(),
        Some("fds") => fds(),
        Some("table") => table(),
        Some("relay") => relay(),
        Some("lookup") => lookup(),
        Some("shield") => shield(),
        Some("burn") => burn(),
        Some("reap") => reap(),
        Some("nofork") => nofork(),
        _ => panic!("unknown helper mode {mode:?}"),
    }
}

/// Spawns `true` with this user limited to one process, so that its fork fails: how the spawn
/// refused, or the pid it gave when it did not. Root is not limited, and says so.
fn nofork() {
    if rustix::process::geteuid().is_root() {
        return println!("helper: root");
    }
    let one = rustix::process::Rlimit {
        current: Some(1),
        maximum: Some(1),
    };
    rustix::process::setrlimit(rustix::process::Resource::Nproc, one).unwrap();
    let env = system_env();
    match Child::spawn(&spec("true", &[], &env, &[])) {
        Err(SpawnError::Other(e)) => println!("helper: refused {:?}", e.kind()),
        Err(_) => println!("helper: refused otherwise"),
        Ok(child) => println!("helper: spawned pid {}", child.pid()),
    }
}

/// What this process inherited, and where it stands.
fn report() {
    let i = inherited();
    let own = rustix::process::getpgrp() == rustix::process::getpid();
    println!(
        "helper: sigpipe {} sigint {} usr2 {} fg {} own_group {own}",
        i.sigpipe_ignored,
        i.ignored.contains(libc::SIGINT),
        i.mask.contains(libc::SIGUSR2),
        stdin_is_foreground_terminal(),
    );
}

fn is_open(fd: i32) -> bool {
    // SAFETY: F_GETFD only reads the descriptor's flags; a number not open fails with EBADF.
    unsafe { libc::fcntl(fd, libc::F_GETFD) != -1 }
}

/// The descriptors open here without close-on-exec, which a child inherits unless closed.
fn inheritable() -> BTreeSet<i32> {
    // SAFETY: as in `is_open`.
    let flags = |fd| unsafe { libc::fcntl(fd, libc::F_GETFD) };
    (0..1024)
        .filter(|&fd| flags(fd) != -1 && flags(fd) & libc::FD_CLOEXEC == 0)
        .collect()
}

fn listed(fds: &BTreeSet<i32>) -> String {
    let fds: Vec<String> = fds.iter().map(i32::to_string).collect();
    format!("fds {}", fds.join(" "))
}

/// This process's descriptor table, and what descriptor 3 is.
fn fds() {
    let open: BTreeSet<i32> = (0..1024).filter(|&fd| is_open(fd)).collect();
    println!("helper: {}", listed(&open));
    if open.contains(&3) {
        // SAFETY: 3 is open, and nothing closes it while the borrow lives.
        let fd = unsafe { BorrowedFd::borrow_raw(3) };
        let ino = rustix::fs::fstat(fd).unwrap().st_ino;
        let writes = rustix::io::write(fd, b"x").is_ok();
        println!("helper: fd3 ino {ino} writes {writes}");
    }
}

/// The descriptor tables of two children, checked in a process of its own, where no other test
/// opens a descriptor meanwhile.
fn table() {
    let file = File::open(std::env::current_exe().unwrap()).unwrap();
    let ino = file.metadata().unwrap().ino();
    let stray = File::open(std::env::current_exe().unwrap()).unwrap();
    rustix::io::fcntl_setfd(&stray, rustix::io::FdFlags::empty()).unwrap();
    let helper = Helper::new("fds");
    let pass = [(3, file.as_fd()), (9, file.as_fd())];

    let closed = BTreeSet::from([0, 1, 2, 3, 9]);
    let (exit, lines) = helper.output(&pass, true);
    assert_eq!(exit, Exit::Code(0));
    assert_eq!(
        lines,
        [listed(&closed), format!("fd3 ino {ino} writes false")]
    );

    let mut kept = inheritable();
    kept.extend([0, 1, 2, 3, 9]);
    assert!(
        kept.contains(&stray.as_raw_fd()),
        "the stray descriptor is not inheritable"
    );
    let (_, lines) = helper.output(&pass, false);
    assert_eq!(lines.first(), Some(&listed(&kept)));
    println!("helper: table checked");
}

/// Started with dispositions set, starts the report helper and exits with its status.
fn relay() {
    let child = Child::spawn(&Helper::new("report").spec(&[], false, Group::Own)).unwrap();
    match wait(&child) {
        Exit::Code(code) => std::process::exit(code),
        Exit::Signal(sig) => panic!("the report helper ended by signal {sig}"),
    }
}

/// Started in a directory holding an executable `git`, looks `git` up over this process's PATH.
fn lookup() {
    let got = match Child::spawn(&spec("git", &[], &system_env(), &[])) {
        Ok(child) => format!("started {:?}", wait(&child)),
        Err(SpawnError::RelativePathEntry) => "relative".to_owned(),
        Err(e) => format!("{e:?}"),
    };
    println!("helper: {got}");
}

/// Started with SIGCHLD ignored, reports whether it still is, then starts a shell that exits 3
/// and reaps it. macOS clears the no-zombie flag on exec, so only Linux would reap such a child
/// itself.
fn reap() {
    // SAFETY: a zeroed sigaction is a valid value; a null new action only reads the current one.
    let ignored = unsafe {
        let mut old: libc::sigaction = std::mem::zeroed();
        libc::sigaction(libc::SIGCHLD, std::ptr::null(), &mut old);
        old.sa_sigaction == libc::SIG_IGN
    };
    println!("helper: sigchld ignored {ignored}");
    let args = os(&["-c", "exit 3"]);
    let child = Child::spawn(&spec("sh", &args, &system_env(), &[])).unwrap();
    let (exit, usage) = wait_usage(&child);
    let rss = usage.max_rss_kib.is_some_and(|kib| kib > 0);
    println!("helper: {exit:?} rss {rss}");
}

/// Touches 64 MiB and spins for 200 ms of CPU.
fn burn() {
    let mut touched = vec![0u8; 64 << 20];
    for page in touched.iter_mut().step_by(4096) {
        *page = 1;
    }
    let start = Instant::now();
    let mut n = 0u64;
    while start.elapsed() < Duration::from_millis(200) {
        n = std::hint::black_box(n.wrapping_add(1));
    }
    std::hint::black_box(&touched);
}

/// Started with a hold at 3: shields it, and starts one child without it and one with it.
fn shield() {
    let hold = shield_inherited_hold().expect("no hold shielded");
    // SAFETY: as in `is_open`.
    let flags = unsafe { libc::fcntl(3, libc::F_GETFD) };
    println!("helper: cloexec {}", flags & libc::FD_CLOEXEC != 0);
    let helper = Helper::new("fds");
    let (_, without) = helper.output(&[], false);
    let (_, with) = helper.output(&[(3, hold.as_fd())], false);
    let has3 = |lines: &[String]| lines.iter().any(|l| l.starts_with("fd3 "));
    println!("helper: without {} with {}", has3(&without), has3(&with));
    assert!(shield_inherited_hold().is_none(), "shielded twice");
}

fn os(s: &[&str]) -> Vec<OsString> {
    s.iter().map(OsString::from).collect()
}

fn spec<'a>(
    program: &'a str,
    args: &'a [OsString],
    env: &'a [(OsString, OsString)],
    pass: &'a [(i32, BorrowedFd<'a>)],
) -> SpawnSpec<'a> {
    SpawnSpec {
        program: OsStr::new(program),
        args,
        env,
        pass,
        group: Group::Own,
        close_others: false,
        search: Search::NoRelativeEntries,
    }
}

fn system_env() -> Vec<(OsString, OsString)> {
    vec![("PATH".into(), SYSTEM_PATH.into())]
}

fn wait(child: &Child) -> Exit {
    wait_usage(child).0
}

/// The child's exit and usage, polled; a child that has not exited in 20 s fails the test.
fn wait_usage(child: &Child) -> (Exit, Usage) {
    let start = Instant::now();
    loop {
        if let Some(reaped) = child.try_reap().unwrap() {
            return reaped;
        }
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "the child did not exit"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// This test executable as a helper in one mode, with this process's environment.
struct Helper {
    exe: OsString,
    args: Vec<OsString>,
    env: Vec<(OsString, OsString)>,
}

impl Helper {
    fn new(mode: &str) -> Helper {
        let mut env: Vec<_> = std::env::vars_os().filter(|(k, _)| k != MODE).collect();
        env.push((MODE.into(), mode.into()));
        let exe = std::env::current_exe().unwrap().into_os_string();
        Helper {
            exe,
            args: os(&HARNESS),
            env,
        }
    }

    fn spec<'a>(
        &'a self,
        pass: &'a [(i32, BorrowedFd<'a>)],
        close_others: bool,
        group: Group,
    ) -> SpawnSpec<'a> {
        SpawnSpec {
            program: &self.exe,
            args: &self.args,
            env: &self.env,
            pass,
            group,
            close_others,
            search: Search::NoRelativeEntries,
        }
    }

    /// Runs the helper with a pipe at 1 besides `pass`: its exit, and its lines after "helper: ".
    fn output(&self, pass: &[(i32, BorrowedFd<'_>)], close_others: bool) -> (Exit, Vec<String>) {
        capture(1, pass, |pass| {
            Child::spawn(&self.spec(pass, close_others, Group::Own))
        })
    }
}

/// Starts a child through `start` with a pipe at `at` added to `pass`, and returns its exit and
/// the lines it wrote there, those after "helper: " alone when it wrote any.
fn capture(
    at: i32,
    pass: &[(i32, BorrowedFd<'_>)],
    start: impl FnOnce(&[(i32, BorrowedFd<'_>)]) -> Result<Child, SpawnError>,
) -> (Exit, Vec<String>) {
    let (mut reader, writer) = std::io::pipe().unwrap();
    let mut all = vec![(at, writer.as_fd())];
    all.extend_from_slice(pass);
    let child = start(&all).unwrap();
    drop(all);
    drop(writer);
    let mut text = String::new();
    reader.read_to_string(&mut text).unwrap();
    let exit = wait(&child);
    let helper: Vec<String> = text
        .lines()
        .filter_map(|l| l.strip_prefix("helper: "))
        .map(str::to_owned)
        .collect();
    let lines = if helper.is_empty() {
        text.lines().map(str::to_owned).collect()
    } else {
        helper
    };
    (exit, lines)
}

/// The helper in `mode` started by std through `sh`, with `traps` run first; its output lines
/// after "helper: ".
fn through_shell(mode: &str, traps: &str, dir: Option<&std::path::Path>) -> Vec<String> {
    let exe = std::env::current_exe().unwrap();
    let mut sh = Command::new("/bin/sh");
    sh.arg("-c")
        .arg(format!("{traps} exec \"$0\" \"$@\""))
        .arg(&exe)
        .args(HARNESS)
        .env(MODE, mode);
    if let Some(dir) = dir {
        sh.current_dir(dir);
    }
    helper_lines(sh.output().unwrap())
}

/// The lines after "helper: " of a helper that exited successfully.
fn helper_lines(out: std::process::Output) -> Vec<String> {
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        out.status.success(),
        "{text}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let lines = text.lines().filter_map(|l| l.strip_prefix("helper: "));
    lines.map(str::to_owned).collect()
}

#[test]
fn the_descriptor_table_is_pass_and_0_to_2_or_the_callers_others() {
    assert_eq!(through_shell("table", "", None), ["table checked"]);
}

/// A parent that ignores SIGCHLD would have the kernel reap coreslot's child itself, with its
/// exit status and usage, unless coreslot sets SIGCHLD back to default.
#[test]
fn a_child_is_reaped_with_its_usage_when_coreslot_inherited_sigchld_ignored() {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(HARNESS).env(MODE, "reap");
    // SAFETY: between fork and exec the closure makes one async-signal-safe call.
    unsafe {
        cmd.pre_exec(|| {
            libc::signal(libc::SIGCHLD, libc::SIG_IGN);
            Ok(())
        })
    };
    assert_eq!(
        helper_lines(cmd.output().unwrap()),
        ["sigchld ignored false", "Code(3) rss true"]
    );
}

#[test]
fn a_planted_git_under_a_relative_or_empty_entry_is_not_run() {
    let dir = std::env::temp_dir().join(format!("coreslot-sys-spawn-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let git = dir.join("git");
    std::fs::write(&git, "#!/bin/sh\ntouch ran\n").unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&git, mode).unwrap();
    let dot = through_shell("lookup", "export PATH=.:/usr/bin;", Some(&dir));
    let empty = through_shell("lookup", "export PATH=:/usr/bin;", Some(&dir));
    let ran = dir.join("ran").exists();
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!([dot, empty].concat(), ["relative", "relative"]);
    assert!(!ran, "the planted git ran");
}

#[test]
fn a_child_keeps_sigint_ignored_when_coreslot_inherited_it_ignored() {
    let lines = through_shell("relay", "trap '' INT;", None);
    let [line] = lines.as_slice() else {
        panic!("{lines:?}")
    };
    assert!(line.contains(" sigint true "), "{line}");
}

#[test]
fn a_child_keeps_sigpipe_ignored_when_coreslot_inherited_it_ignored() {
    let lines = through_shell("relay", "trap '' PIPE;", None);
    let [line] = lines.as_slice() else {
        panic!("{lines:?}")
    };
    assert!(line.starts_with("sigpipe true "), "{line}");
}

/// `yes` writing into a closed pipe dies of SIGPIPE (status 141) when the signal is default in
/// it, and exits 1 on the write error when it is ignored.
#[test]
fn yes_into_head_ends_with_sigpipe_as_coreslot_inherited_it() {
    let env = system_env();
    let args = os(&["-c", "(yes; echo \"yes $?\" >&2) | head -1 >/dev/null"]);
    let (exit, lines) = capture(2, &[], |pass| Child::spawn(&spec("sh", &args, &env, pass)));
    assert_eq!(exit, Exit::Code(0));
    let want = if inherited().sigpipe_ignored {
        "yes 1"
    } else {
        "yes 141"
    };
    assert_eq!(lines.last().map(String::as_str), Some(want), "{lines:?}");
}

/// Started from a thread that blocks SIGUSR2, as coreslot's event loop blocks what it watches.
#[test]
fn a_child_gets_the_inherited_mask_and_the_group_it_was_given() {
    let usr2 = inherited().mask.contains(libc::SIGUSR2);
    let stdin = File::open(std::env::current_exe().unwrap()).unwrap();
    let pass = [(0, stdin.as_fd())];
    let helper = Helper::new("report");
    let lines = std::thread::scope(|s| {
        s.spawn(|| {
            let _events = coreslot_sys::event::EventLoop::new(&[libc::SIGUSR2]).unwrap();
            let own = capture(1, &pass, |pass| {
                Child::spawn(&helper.spec(pass, false, Group::Own))
            });
            let callers = capture(1, &pass, |pass| {
                Child::spawn(&helper.spec(pass, false, Group::Callers))
            });
            [own.1, callers.1].concat()
        })
        .join()
        .unwrap()
    });
    let sigint = inherited().ignored.contains(libc::SIGINT);
    let sigpipe = inherited().sigpipe_ignored;
    let line =
        |own| format!("sigpipe {sigpipe} sigint {sigint} usr2 {usr2} fg false own_group {own}");
    assert_eq!(lines, [line(true), line(false)]);
}

/// A fork that fails is the spawn's error, so no handle holds pid -1: its wait would reap any
/// child, and its signals would reach every process the user owns. The helper's fork fails on a
/// limit of one process. Mutation: take fork's -1 as the pid (the helper spawns pid -1).
#[test]
fn a_failed_fork_is_the_spawns_error() {
    let lines = through_shell("nofork", "", None);
    if lines != ["root"] {
        assert_eq!(lines, ["refused WouldBlock"]);
    }
}

#[test]
fn spawn_errors_say_what_went_wrong() {
    let env = system_env();
    let missing = Child::spawn(&spec("coreslot-test-no-such-program", &[], &env, &[]));
    assert!(matches!(missing, Err(SpawnError::NotFound)));
    let missing = Child::spawn(&spec("/nonexistent/coreslot-test", &[], &env, &[]));
    assert!(matches!(missing, Err(SpawnError::NotFound)));
    let not_executable = Child::spawn(&spec("/etc/hosts", &[], &env, &[]));
    assert!(matches!(not_executable, Err(SpawnError::NotExecutable)));
}

#[test]
fn signals_reach_the_child_until_it_is_reaped() {
    let env = system_env();
    let thirty = os(&["30"]);
    let sleep = || Child::spawn(&spec("sleep", &thirty, &env, &[])).unwrap();

    let child = sleep();
    assert!(child.pid() > 0);
    assert!(child.signal(libc::SIGTERM).unwrap());
    assert_eq!(wait(&child), Exit::Signal(libc::SIGTERM));
    assert!(!child.signal(libc::SIGTERM).unwrap());
    assert!(!child.signal_group(libc::SIGTERM).unwrap());
    let again = child.try_reap().unwrap().map(|(exit, _)| exit);
    assert_eq!(again, Some(Exit::Signal(libc::SIGTERM)));

    let child = sleep();
    assert!(child.signal_group(libc::SIGKILL).unwrap());
    assert_eq!(wait(&child), Exit::Signal(libc::SIGKILL));

    let mut in_callers = spec("sleep", &thirty, &env, &[]);
    in_callers.group = Group::Callers;
    let child = Child::spawn(&in_callers).unwrap();
    assert!(
        !child.signal_group(libc::SIGKILL).unwrap(),
        "signalled the caller's group"
    );
    assert!(child.signal(libc::SIGKILL).unwrap());
    assert_eq!(wait(&child), Exit::Signal(libc::SIGKILL));

    let three = os(&["-c", "exit 3"]);
    let child = Child::spawn(&spec("sh", &three, &env, &[])).unwrap();
    assert_eq!(wait(&child), Exit::Code(3));
}

#[test]
fn a_shielded_hold_reaches_only_a_child_it_is_passed_to() {
    let file = File::open(std::env::current_exe().unwrap()).unwrap();
    let mut helper = Helper::new("shield");
    helper.env.push(("CORESLOT_HOLD".into(), "1".into()));
    let (exit, lines) = capture(1, &[(3, file.as_fd())], |pass| {
        Child::spawn(&helper.spec(pass, true, Group::Own))
    });
    assert_eq!(exit, Exit::Code(0), "{lines:?}");
    assert_eq!(lines, ["cloexec true", "without false with true"]);
}

#[test]
fn the_reap_reports_the_childs_cpu_time_and_peak_memory() {
    let helper = Helper::new("burn");
    let child = Child::spawn(&helper.spec(&[], false, Group::Own)).unwrap();
    let (exit, usage) = wait_usage(&child);
    assert_eq!(exit, Exit::Code(0));
    assert!(usage.user_ns > 100_000_000, "{usage:?}");
    assert!(usage.max_rss_kib >= Some(64 << 10), "{usage:?}");
    assert!(usage.max_rss_kib < Some(1 << 20), "not KiB: {usage:?}");
}

fn sh(script: &str) -> Vec<OsString> {
    os(&["-c", script])
}

/// Whether `pid` is gone within 5 s: an orphan is reaped by the system once it ends.
fn gone(pid: i32) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        if rustix::process::test_kill_process(Pid::from_raw(pid).unwrap()).is_err() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

fn scratch_file(name: &str) -> (std::path::PathBuf, File) {
    let path = std::env::temp_dir().join(format!("coreslot-sys-{name}-{}", std::process::id()));
    let file = File::create(&path).unwrap();
    (path, file)
}

/// Bytes reach stdin while the output comes back, more than a pipe holds either way, and stderr
/// and the exit come back too. Mutation: leave stdin's pipe blocking, and a write waits on `cat`,
/// which waits on its full output.
#[test]
fn capture_feeds_stdin_and_returns_both_streams() {
    let input: Vec<u8> = (0..=255u8).cycle().take(1 << 18).collect();
    let script = sh("cat; echo done >&2; exit 3");
    let (out, env) = (Output::Captured, system_env());
    let deadline = Duration::from_secs(20);
    let got = capture_output(
        OsStr::new("/bin/sh"),
        &script,
        &env,
        Input::Bytes(&input),
        out,
        deadline,
        1 << 20,
    );
    let got = got.unwrap();
    assert_eq!(got.exit, Exit::Code(3));
    assert!(got.stdout == input, "{} bytes came back", got.stdout.len());
    assert_eq!(got.stderr, b"done\n");
}

#[test]
fn capture_writes_stdout_into_a_descriptor() {
    let (path, file) = scratch_file("capture-fd");
    let (script, env) = (sh("echo hi"), system_env());
    let deadline = Duration::from_secs(20);
    let got = capture_output(
        OsStr::new("/bin/sh"),
        &script,
        &env,
        Input::Null,
        Output::Fd(file.as_fd()),
        deadline,
        64,
    );
    let got = got.unwrap();
    assert_eq!((got.exit, got.stdout.len()), (Exit::Code(0), 0));
    assert_eq!(std::fs::read(&path).unwrap(), b"hi\n");
    std::fs::remove_file(&path).unwrap();
}

/// At the deadline the program's group is killed, its child with it. Mutation: kill the program
/// alone, and its `sleep` lives on.
#[test]
fn a_capture_deadline_kills_the_program_and_its_child() {
    let (path, file) = scratch_file("capture-deadline");
    let (script, env) = (sh("sleep 30 & echo $!; wait"), system_env());
    let deadline = Duration::from_secs(1);
    let got = capture_output(
        OsStr::new("/bin/sh"),
        &script,
        &env,
        Input::Null,
        Output::Fd(file.as_fd()),
        deadline,
        64,
    );
    assert_eq!(got.err().map(|e| e.kind()), Some(ErrorKind::TimedOut));
    let pid = std::fs::read_to_string(&path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    std::fs::remove_file(&path).unwrap();
    assert!(gone(pid), "the sleep outlived the deadline");
}

/// A captured stdout past the cap ends the program at once; stderr keeps its first `cap` bytes.
/// Mutation: no cap on stdout, and `yes` runs to the deadline.
#[test]
fn the_capture_cap_stops_reading() {
    let (env, deadline, start) = (system_env(), Duration::from_secs(30), Instant::now());
    let got = capture_output(
        OsStr::new("yes"),
        &[],
        &env,
        Input::Null,
        Output::Captured,
        deadline,
        4096,
    );
    assert_eq!(got.err().map(|e| e.kind()), Some(ErrorKind::FileTooLarge));
    assert!(start.elapsed() < Duration::from_secs(20));
    let script = sh("head -c 100000 /dev/zero >&2");
    let got = capture_output(
        OsStr::new("/bin/sh"),
        &script,
        &env,
        Input::Null,
        Output::Captured,
        deadline,
        100,
    );
    let got = got.unwrap();
    assert_eq!((got.exit, got.stderr.len()), (Exit::Code(0), 100));
}

/// A group whose leader has exited is still ended by its number, and one that is gone gives
/// false. Mutation: take ESRCH for sent, and the second call is true.
#[test]
fn kill_group_ends_a_group_whose_leader_has_exited() {
    let (script, env) = (sh("sleep 30 >/dev/null 2>&1 & echo $$ $!"), system_env());
    let deadline = Duration::from_secs(20);
    let got = capture_output(
        OsStr::new("/bin/sh"),
        &script,
        &env,
        Input::Null,
        Output::Captured,
        deadline,
        64,
    );
    let text = String::from_utf8(got.unwrap().stdout).unwrap();
    let (pgid, sleep) = text.trim().split_once(' ').unwrap();
    let (pgid, sleep) = (pgid.parse().unwrap(), sleep.parse().unwrap());
    assert!(kill_group(pgid, libc::SIGKILL).unwrap());
    assert!(gone(sleep), "the group's sleep lives on");
    assert!(!kill_group(pgid, libc::SIGKILL).unwrap());
}

/// The caller's own group is refused, and nothing is sent to it. Mutation: drop the refusal, and
/// SIGCONT, which stops nothing, reaches the group: true.
#[test]
fn kill_group_refuses_the_callers_group() {
    // SAFETY: getpgrp takes nothing and cannot fail.
    let own = unsafe { libc::getpgrp() };
    let err = kill_group(own, libc::SIGCONT).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
}

/// A child spawned in a session of its own leads it, and its group. Mutation: start it as
/// `Group::Own`, and its session is the caller's.
#[test]
fn a_child_in_a_session_of_its_own_leads_it() {
    let (args, env) = (os(&["10"]), system_env());
    let mut spec = spec("sleep", &args, &env, &[]);
    spec.group = Group::Session;
    let child = Child::spawn(&spec).unwrap();
    let pid = Pid::from_raw(child.pid()).unwrap();
    assert_eq!(rustix::process::getsid(Some(pid)).unwrap(), pid);
    assert!(child.signal_group(libc::SIGKILL).unwrap());
    assert_eq!(wait(&child), Exit::Signal(libc::SIGKILL));
}

#[cfg(feature = "testhooks")]
mod reap_lock {
    use std::sync::{Condvar, Mutex, PoisonError};
    use std::thread::ThreadId;
    use std::time::Duration;

    use coreslot_sys::event::{Event, EventLoop};
    use coreslot_sys::spawn::{Child, Exit};

    #[derive(PartialEq)]
    enum Gate {
        Open,
        Armed(ThreadId),
        Reached,
        Released,
    }

    static GATE: Mutex<Gate> = Mutex::new(Gate::Open);
    static TURN: Condvar = Condvar::new();

    /// Holds the armed thread at `reap.after-wait` until the test releases it.
    fn pause(name: &'static str) {
        let me = std::thread::current().id();
        let mut gate = GATE.lock().unwrap_or_else(PoisonError::into_inner);
        if name != "reap.after-wait" || *gate != Gate::Armed(me) {
            return;
        }
        *gate = Gate::Reached;
        TURN.notify_all();
        let wait = TURN.wait_while(gate, |g| *g != Gate::Released);
        drop(wait.unwrap_or_else(PoisonError::into_inner));
    }

    fn set(to: Gate) {
        *GATE.lock().unwrap_or_else(PoisonError::into_inner) = to;
        TURN.notify_all();
    }

    #[test]
    fn a_signal_waits_for_the_reap_and_then_sends_nothing() {
        coreslot_sys::testhook::set(pause);
        let env = super::system_env();
        let child = Child::spawn(&super::spec("true", &[], &env, &[])).unwrap();
        let mut events = EventLoop::new(&[]).unwrap();
        events.watch_child(child.pid()).unwrap();
        let exited = events.wait(Some(Duration::from_secs(10))).unwrap();
        assert!(matches!(exited, Some(Event::ChildExited)));

        std::thread::scope(|s| {
            let reap = s.spawn(|| {
                set(Gate::Armed(std::thread::current().id()));
                child.try_reap()
            });
            let gate = GATE.lock().unwrap_or_else(PoisonError::into_inner);
            let five = Duration::from_secs(5);
            let (gate, _) = TURN
                .wait_timeout_while(gate, five, |g| *g != Gate::Reached)
                .unwrap_or_else(PoisonError::into_inner);
            assert!(*gate == Gate::Reached, "the reap did not reach its hook");
            drop(gate);
            let signal = s.spawn(|| child.signal(libc::SIGTERM));
            let group = s.spawn(|| child.signal_group(libc::SIGTERM));
            std::thread::sleep(Duration::from_millis(300));
            let early = signal.is_finished() || group.is_finished();
            set(Gate::Released);
            assert!(!early, "a signal went out while the reap held the pid");
            let reaped = reap.join().unwrap().unwrap().map(|(exit, _)| exit);
            assert_eq!(reaped, Some(Exit::Code(0)));
            assert!(!signal.join().unwrap().unwrap());
            assert!(!group.join().unwrap().unwrap());
        });
    }
}
