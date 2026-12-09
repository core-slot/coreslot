//! A waiting run's grant to one peer, through the built binary with the canned `ssh` first on
//! `PATH`: exactly one `go` among sessions that answer `ready` together or late, none once the run
//! was admitted here, the place a refused run comes back to, and a forced start. Every run waits
//! behind a hold of this test's until the test lets go of it.
#![cfg(feature = "testhooks")]

#[path = "support/home.rs"]
mod home;

use std::time::{Duration, Instant};

use home::{ALPHA, ANYWHERE, BOUND, Home, LINE, POOL, SETTLE, kill, lines, settled, until, within};

/// A peer's answer that it is eligible.
const OFFER: &str = r#"{"ev":"offer","eligible":true,"missing":[],"bases":[],"prepared":false}"#;
/// A peer's answer that its proxy was admitted there.
const READY: &str = r#"{"ev":"ready","d_s":null,"prepared":false,"forced":false}"#;
/// A run that has waited 120 s: a `ready` passes the confirm test.
const OLD: [&str; 2] = ["--age", "120000"];

/// Whether `host`'s session `n` has ended: its ssh, the shim, is gone.
fn ended(h: &Home, host: &str, n: usize) -> bool {
    until("the session's pid", || !h.record(host, n, "pid").is_empty());
    !kill("-0", &h.record(host, n, "pid"))
}

/// Both peers answer `ready` in the same step: one `go` in all, and the other session ends within
/// 1 s of it, while the granted run still waits 2 s for its end mark. Mutation: leak the other
/// sessions (`mem::forget` instead of drop), and the other stays open past the run.
#[test]
fn one_grant_under_two_ready() {
    let h = Home::new("two-ready", POOL, ANYWHERE, true);
    for host in ["alpha", "beta"] {
        h.set(host, "answer", &format!("{OFFER}\n{READY}"));
        h.set(host, "hold", "2");
    }
    let run = h.wait("t", &OLD);
    until("a go", || h.gos() == 1);
    let other = || ended(&h, "alpha", 0) || ended(&h, "beta", 0);
    within(Duration::from_secs(1), "the other session's end", other);
    assert_eq!(run.exited(Duration::ZERO), None, "{}", run.stderr());
    assert_eq!(run.exited(BOUND), Some(0), "{}", run.stderr());
    assert_eq!(h.gos(), 1);
}

/// A `ready` that would come after the grant: its session is closed within 1 s of the `go`, and
/// no second `go` is written.
#[test]
fn second_ready_after_grant_is_closed() {
    let h = Home::new("late-ready", POOL, ANYWHERE, true);
    h.set("alpha", "answer", &format!("{OFFER}\n{READY}"));
    h.set("beta", "answer", &format!("{OFFER}\nsync\n{READY}"));
    let run = h.wait("t", &OLD);
    until("a go", || h.gos() == 1);
    h.set("beta", "sync", "");
    within(Duration::from_secs(1), "beta's end", || {
        ended(&h, "beta", 0)
    });
    assert_eq!(run.exited(BOUND), Some(0), "{}", run.stderr());
    assert_eq!((h.gos(), h.sessions(Some("beta"))), (1, 1));
}

/// The step that admits the run here also reads a pending `ready`: the run, stopped while it is
/// started by hand and the peer says `ready`, wakes to both, runs here, every session ends within
/// 1 s, and no `go` is written. Mutation: ask for the taken run before the step's result, and a
/// `go` is written.
#[test]
fn local_admission_races_ready() {
    let h = Home::new("local-race", ALPHA, ANYWHERE, true);
    h.set("alpha", "answer", &format!("{OFFER}\nsync\n{READY}"));
    let run = h.wait("t", &OLD);
    h.first("alpha", "req");
    let pid = run.child.borrow().id().to_string();
    assert!(kill("-STOP", &pid));
    let out = h.s.command().args(["status", "--json"]).output().unwrap();
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let id = doc["tickets"][0]["id"].as_str().unwrap().to_owned();
    // `start` waits for the run to start; its request is what the run's next step reads.
    let mut start = h.s.command().args(["start", &id]).spawn().unwrap();
    let requests = || std::fs::read_dir(h.s.state().join("start")).map(Iterator::count);
    until("the start request", || requests().unwrap_or(0) == 1);
    h.set("alpha", "sync", "");
    until("the ready", || {
        h.record("alpha", 0, "said").contains("ready")
    });
    assert!(kill("-CONT", &pid));
    within(Duration::from_secs(1), "the session's end", || {
        ended(&h, "alpha", 0)
    });
    assert!(start.wait().unwrap().success());
    assert_eq!(run.exited(BOUND), Some(0), "{}", run.stderr());
    assert_eq!(h.gos(), 0, "{}", run.stderr());
}

/// The first `go` is refused there: the run comes back ahead of a run published meanwhile, its
/// first arrival kept, and alpha, backed off, is offered nothing at that line or the next, so one
/// pack in all. Mutations: requeue with no arrival, and it comes back behind that run; no backoff
/// on `refused`, and alpha is offered the run again at once.
#[test]
fn requeue_keeps_first_arrival() {
    let h = Home::new("requeue-place", ALPHA, ANYWHERE, true);
    h.set("alpha", "answer", &format!("{OFFER}\nsync\n{READY}"));
    h.set("alpha", "verdict", "refused");
    let run = h.wait("t", &OLD);
    h.first("alpha", "req");
    let later = h.wait("later", &[]);
    until("the later run's line", || lines(&later) == 1);
    h.set("alpha", "sync", "");
    until("the second wait's line", || lines(&run) == 2);
    let err = run.stderr();
    let second = err.lines().filter(|l| l.starts_with(LINE)).nth(1).unwrap();
    assert!(second.contains(": position 1 "), "{err}");
    assert!(
        err.contains("alpha did not take the run; back in the queue here"),
        "{err}"
    );
    std::thread::sleep(SETTLE);
    assert_eq!(h.sessions(Some("alpha")), 1, "{err}");
    settled(&run, 3);
    assert_eq!((h.sessions(Some("alpha")), h.gos()), (1, 1));
}

/// A forced start there, 1 s after the run's arrival here, is granted without the confirm test.
#[test]
fn forced_ready_skips_test() {
    let h = Home::new("forced", ALPHA, ANYWHERE, true);
    let forced = r#"{"ev":"ready","d_s":null,"prepared":false,"forced":true}"#;
    h.set("alpha", "answer", &format!("{OFFER}\n{forced}"));
    let at = Instant::now();
    let run = h.wait("t", &[]);
    until("a go", || h.gos() == 1);
    assert!(at.elapsed() < Duration::from_secs(5), "{:?}", at.elapsed());
    assert_eq!(run.exited(BOUND), Some(0), "{}", run.stderr());
}
