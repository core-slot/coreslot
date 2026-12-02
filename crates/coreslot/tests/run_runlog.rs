//! The run log as a run reads it, through the built binary on a temporary state directory: the
//! tick starts from what the request read. The command ends by itself within 5 s, and the run is
//! killed when the test lets go of it.
#![cfg(feature = "testhooks")]

#[path = "support/run.rs"]
mod support;

use std::cell::RefCell;
use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::process::Stdio;

use support::{Run, Scratch, until};

/// Replaces the run log of `s` with 10 counted runs of `t` whose tick share is `share`.
fn log_share(s: &Scratch, share: f64) {
    let line = format!(r#"{{"label":"t","tick_share":{share}}}"#);
    let tmp = s.0.join("runs");
    std::fs::write(&tmp, format!("{line}\n").repeat(10)).unwrap();
    std::fs::set_permissions(&tmp, Permissions::from_mode(0o600)).unwrap();
    std::fs::rename(tmp, s.state().join("log/runs.jsonl")).unwrap();
}

/// The tick starts from the label's runs as the request read them, as the reference client's
/// does: a log written anew while the run waits to start its command is not read again. Mutation:
/// read the log again at the tick's start, and the hold says the new log's share.
#[test]
fn the_tick_starts_from_what_the_request_read() {
    let (s, log) = (Scratch::new("runlog-once"), Permissions::from_mode(0o700));
    drop(s.store());
    std::fs::create_dir(s.state().join("log")).unwrap();
    std::fs::set_permissions(s.state().join("log"), log).unwrap();
    log_share(&s, 0.25);
    let (release, err) = (s.0.join("release"), s.0.join("err"));
    let mut cmd = s.command();
    cmd.env("CORESLOT_TESTHOOK_PAUSE", "run.before-start");
    cmd.args(["run", "--restart=yes", "--mem", "1M", "--label", "t"]);
    cmd.args(["--", "/bin/sleep", "5"]);
    let child = RefCell::new(cmd.stdin(Stdio::null()).spawn().unwrap());
    let run = Run {
        child,
        err,
        release,
    };
    let pid = run.child.borrow().id();
    let hook = |end| s.0.join(format!("hooks/{pid}.run.before-start.{end}"));
    until("the pause before the start", || hook("reached").exists());
    log_share(&s, 0.75);
    std::fs::write(hook("go"), "").unwrap();
    until("the tick's first hold", || {
        s.hold_of("t").is_some_and(|h| h.1.learned)
    });
    assert_eq!(s.hold_of("t").map(|h| h.1.normal_share), Some(0.25));
    assert_eq!(run.finish(), 0);
}
