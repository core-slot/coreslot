//! What a process inherits. The helper is this test executable started again with `MODE` set,
//! running only the test `helper`, which prints what it found and exits.

use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Duration;

use coreslot_sys::event::{Event, EventLoop};
use coreslot_sys::signal::{inherited, stop_self};

const MODE: &str = "CORESLOT_SYS_TEST_HELPER";
const JOB_CONTROL: [(i32, &str); 4] = [
    (libc::SIGTSTP, "TSTP"),
    (libc::SIGTTIN, "TTIN"),
    (libc::SIGTTOU, "TTOU"),
    (libc::SIGCONT, "CONT"),
];

/// The helper's body; without `MODE` it does nothing.
#[test]
fn helper() {
    let Some(mode) = std::env::var_os(MODE) else {
        return;
    };
    if mode == "inherited" {
        let i = inherited();
        let sigint = i.ignored.contains(libc::SIGINT);
        let stops = JOB_CONTROL.map(|(s, _)| i.ignored.contains(s).to_string());
        let stops = stops.join(" ");
        println!(
            "helper: sigpipe {} sigint {sigint} stops {stops}",
            i.sigpipe_ignored
        );
    } else if mode == "stop" {
        stop_self().unwrap();
        println!("helper: continued");
    } else {
        let mut events = EventLoop::new(&[libc::SIGTERM]).unwrap();
        println!("helper: ready");
        if let Some(Event::Signal(s)) = events.wait(Some(Duration::from_secs(10))).unwrap() {
            println!("helper: signal {s}");
        }
    }
}

/// The helper in `mode`, started through `sh -c` when `traps` sets dispositions first.
fn helper_command(mode: &str, traps: &str) -> Command {
    let exe = std::env::current_exe().unwrap();
    let mut cmd = if traps.is_empty() {
        Command::new(&exe)
    } else {
        let mut sh = Command::new("/bin/sh");
        sh.arg("-c")
            .arg(format!("{traps} exec \"$0\" \"$@\""))
            .arg(&exe);
        sh
    };
    cmd.args([
        "--exact",
        "helper",
        "--nocapture",
        "--test-threads=1",
        "--quiet",
    ]);
    cmd.env(MODE, mode).stdout(Stdio::piped());
    cmd
}

/// What the helper reports, started with `traps` run first.
fn inherited_report(traps: &str) -> String {
    let out = helper_command("inherited", traps).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    let line = text.lines().find_map(|l| l.strip_prefix("helper: "));
    line.expect("the helper printed no report").to_owned()
}

#[test]
fn sigpipe_started_default_is_reported_default() {
    // The helper inherits this process's SIGINT, which the shell that ran the tests may ignore.
    let i = inherited();
    let sigint = i.ignored.contains(libc::SIGINT);
    let stops = JOB_CONTROL.map(|(s, _)| i.ignored.contains(s).to_string());
    let want = format!("sigpipe false sigint {sigint} stops {}", stops.join(" "));
    assert_eq!(inherited_report(""), want);
}

#[test]
fn sigpipe_started_ignored_is_reported_ignored() {
    let report = inherited_report("trap '' PIPE;");
    assert!(report.starts_with("sigpipe true "), "{report}");
}

#[test]
fn sigint_started_ignored_is_reported_ignored() {
    let report = inherited_report("trap '' INT;");
    assert!(report.contains(" sigint true "), "{report}");
}

/// Each of SIGTSTP, SIGTTIN, SIGTTOU and SIGCONT started ignored is reported ignored, and only
/// it. Mutation: record only the four signals a run relays (every row reads false).
#[test]
fn each_job_control_signal_started_ignored_is_reported_ignored() {
    let inherited = inherited();
    for (n, (_, name)) in JOB_CONTROL.into_iter().enumerate() {
        let report = inherited_report(&format!("trap '' {name};"));
        let stops = JOB_CONTROL.iter().enumerate();
        let want = stops.map(|(m, (s, _))| (m == n || inherited.ignored.contains(*s)).to_string());
        let want = want.collect::<Vec<_>>().join(" ");
        assert!(
            report.ends_with(&format!(" stops {want}")),
            "SIG{name}: {report}"
        );
    }
}

/// `stop_self` stops the process, and returns once it is continued. Mutation: return without
/// sending SIGSTOP (the helper says it continued before anything continued it).
#[test]
fn stop_self_stops_until_continued() {
    let mut child = helper_command("stop", "").spawn().unwrap();
    let pid = child.id().to_string();
    let state = || {
        let ps = Command::new("ps")
            .args(["-o", "stat=", "-p", &pid])
            .output();
        String::from_utf8(ps.unwrap().stdout).unwrap()
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !state().trim_start().starts_with('T') {
        assert!(
            std::time::Instant::now() < deadline,
            "not stopped: {}",
            state()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let out = BufReader::new(child.stdout.take().unwrap());
    assert!(
        Command::new("kill")
            .args(["-CONT", &pid])
            .status()
            .unwrap()
            .success()
    );
    let mut lines = out.lines().map(Result::unwrap);
    assert_eq!(
        lines.find(|l| l.starts_with("helper: ")).as_deref(),
        Some("helper: continued")
    );
    assert!(child.wait().unwrap().success());
}

#[test]
fn a_sigterm_to_the_process_arrives_as_an_event() {
    let mut cmd = helper_command("loop", "");
    // The helper's test runs on a thread of the test harness. Blocked before exec, SIGTERM is
    // blocked in every thread of the helper, as it is in coreslot's only thread.
    // SAFETY: between fork and exec the closure makes only async-signal-safe calls on a set
    // that lives on its own stack.
    unsafe {
        cmd.pre_exec(|| {
            let mut set = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
            libc::sigemptyset(set.as_mut_ptr());
            libc::sigaddset(set.as_mut_ptr(), libc::SIGTERM);
            libc::sigprocmask(libc::SIG_BLOCK, set.as_ptr(), std::ptr::null_mut());
            Ok(())
        })
    };
    let mut child = cmd.spawn().unwrap();
    let out = BufReader::new(child.stdout.take().unwrap());
    let mut lines = out.lines().map(Result::unwrap);
    assert!(lines.any(|l| l == "helper: ready"));
    let pid = child.id().to_string();
    assert!(
        Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    let want = format!("helper: signal {}", libc::SIGTERM);
    assert_eq!(lines.find(|l| l.starts_with("helper: ")), Some(want));
    assert!(child.wait().unwrap().success());
}
