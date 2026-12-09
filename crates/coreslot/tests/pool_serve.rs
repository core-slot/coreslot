//! A peer's `coreslot pool-serve` before `go`, driven over pipes through the built binary: the
//! proxy it starts for an offer, what the proxy reports as marked lines, and the lease that ends
//! it. Each session's proxy waits behind a hold of this test's, and every session is closed and
//! awaited when its test lets go of it, which ends its proxy.
#![cfg(feature = "testhooks")]

#[path = "support/home.rs"]
mod home;

use std::io::{Read, Write};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use home::{Home, SETTLE, until, within};
use serde_json::{Value, json};

/// A peer with a room of 1000 MiB in a headroom of 4096 MiB.
const PEER: &str = "[memory]\nreserve = \"2072M\"\n";
const NONCE: &str = "0123456789abcdef0123456789abcdef";

/// A `pool-serve` session: its stdin, and what it wrote on stdout and stderr so far.
struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    out: Arc<Mutex<Vec<u8>>>,
    err: Arc<Mutex<Vec<u8>>>,
}

/// A session on the peer `h` that offers the label `P`, which needs 1500 MiB, more than the room,
/// and has waited `age_ms` at its home.
fn session(h: &Home, age_ms: u64) -> Session {
    let mut cmd = h.s.command();
    cmd.arg("pool-serve")
        .env("CORESLOT_TESTHOOK_HEADROOM_MIB", "4096");
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let offer = json!({
        "pool": 2, "nonce": NONCE, "caller": "alpha", "repo": "examplemac", "label": "P",
        "argv": ["true"], "subdir": "", "restart": "no", "mem_mib": 1500, "timeout_s": null,
        "age_ms": age_ms, "needs": [], "prepare": null, "key": null, "stage": false,
    });
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "{offer}").unwrap();
    let (out, err) = (read(child.stdout.take()), read(child.stderr.take()));
    Session {
        child,
        stdin: Some(stdin),
        out,
        err,
    }
}

/// What `from` gives until its end, read on a thread.
fn read(from: Option<impl Read + Send + 'static>) -> Arc<Mutex<Vec<u8>>> {
    let got = Arc::new(Mutex::new(Vec::new()));
    let (into, mut from) = (Arc::clone(&got), from.unwrap());
    std::thread::spawn(move || {
        let mut buf = [0; 4096];
        while let Ok(n @ 1..) = from.read(&mut buf) {
            into.lock().unwrap().extend_from_slice(&buf[..n]);
        }
    });
    got
}

impl Session {
    fn stdout(&self) -> String {
        String::from_utf8_lossy(&self.out.lock().unwrap()).into_owned()
    }

    fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.err.lock().unwrap()).into_owned()
    }

    /// The events of the marked lines on stdout so far, in order.
    fn events(&self) -> Vec<Value> {
        let mark = format!("\x1ecoreslot-pool {NONCE} ");
        let out = self.stdout();
        let lines = out.lines().filter_map(|l| l.strip_prefix(&mark));
        lines.map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    /// The last event `ev`, once there is one; the test fails after the bound.
    fn next(&self, ev: &str) -> Value {
        let of = |e: &&Value| e["ev"] == ev;
        until(ev, || self.events().iter().any(|e| of(&e)));
        self.events().iter().rfind(of).unwrap().clone()
    }
}

impl Drop for Session {
    /// Ends the lease and waits for `pool-serve`, which ends its proxy; past the lease's own
    /// bound it is killed.
    fn drop(&mut self) {
        self.stdin = None;
        let deadline = Instant::now() + Duration::from_secs(40);
        while self.child.try_wait().unwrap().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The first waiting ticket of the peer's `status --json`.
fn ticket(h: &Home) -> Value {
    let out = h.s.command().args(["status", "--json"]).output().unwrap();
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    doc["tickets"][0].clone()
}

/// The answer, then `queued` while the proxy waits, its ticket from `alpha` at the home's
/// arrival, then `ready` once it is admitted, each marked with the nonce and in that order.
#[test]
fn offer_then_queued_then_ready() {
    let mut h = Home::new("serve-ready", PEER, "", true);
    let s = session(&h, 600_000);
    assert_eq!(s.next("queued")["exp_s"], Value::Null, "{}", s.stdout());
    let t = ticket(&h);
    let waited = t["waited_s"].as_f64().unwrap();
    assert!((600.0..660.0).contains(&waited), "{t}");
    assert_eq!(
        (&t["label"], &t["pool_from"]),
        (&json!("P"), &json!("alpha"))
    );
    h.hold = None;
    let ready = json!({"ev": "ready", "d_s": null, "prepared": false, "forced": false});
    assert_eq!(s.next("ready"), ready);
    let events = s.events();
    let offer =
        json!({"ev": "offer", "eligible": true, "missing": [], "bases": [], "prepared": false});
    assert_eq!((&events[0], events.last().unwrap()), (&offer, &ready));
    let middle = &events[1..events.len() - 1];
    assert!(
        !middle.is_empty() && middle.iter().all(|e| e["ev"] == "queued"),
        "{events:?}"
    );
}

/// The home's end of file while the proxy waits, and again once it is admitted, leaves no ticket
/// and no hold within 1.5 s, and no run-log line. Mutation: ignore the end of file before `go`.
#[test]
fn eof_before_go_leaves_nothing() {
    let mut h = Home::new("serve-eof", PEER, "", true);
    let mut s = session(&h, 0);
    s.next("queued");
    let at = Instant::now();
    s.stdin = None;
    until("the ticket's end", || h.tickets().is_empty());
    assert!(at.elapsed() < SETTLE, "{:?}", at.elapsed());
    h.hold = None;
    let mut s = session(&h, 0);
    s.next("ready");
    assert!(h.s.hold_of("P").is_some());
    let at = Instant::now();
    s.stdin = None;
    until("the hold's end", || h.s.hold_of("P").is_none());
    assert!(at.elapsed() < SETTLE, "{:?}", at.elapsed());
    let (runs, _) = h.s.store().read_runs().ok().unwrap();
    assert!(runs.is_empty(), "{runs:?}");
}

/// No byte from the home while the wall clock moves 31 s: the proxy is gone within 3 s.
/// Mutation: measure the lease with the monotonic clock.
#[test]
fn lease_lapse_withdraws_waiting_proxy() {
    let h = Home::new("serve-lapse", PEER, "", true);
    let s = session(&h, 0);
    s.next("queued");
    std::fs::write(h.s.0.join("hooks/realtime-offset"), "31s").unwrap();
    let lapse = Duration::from_secs(3);
    within(lapse, "the ticket's end", || h.tickets().is_empty());
}

/// `coreslot cancel` of the proxy's ticket there: `withdrawn` with the name its verdict gives.
#[test]
fn cancel_there_is_withdrawn() {
    let h = Home::new("serve-cancel", PEER, "", true);
    let s = session(&h, 0);
    s.next("queued");
    let cancel = h.s.command().args(["cancel", "--label", "P"]).output();
    assert!(cancel.unwrap().status.success());
    let withdrawn = json!({"ev": "withdrawn", "why": "cancelled"});
    assert_eq!(s.next("withdrawn"), withdrawn);
}

/// `coreslot start` of the proxy's ticket there: `ready` that says it was forced.
#[test]
fn force_there_is_forced_ready() {
    let h = Home::new("serve-force", PEER, "", true);
    let s = session(&h, 0);
    s.next("queued");
    let id = ticket(&h)["id"].as_str().unwrap().to_owned();
    let start = h.s.command().args(["start", &id]).output();
    assert!(start.unwrap().status.success());
    assert_eq!(s.next("ready")["forced"], true, "{}", s.stdout());
}

/// The proxy's notices before its start, its waiting line among them, reach neither the
/// session's stdout nor its stderr.
#[test]
fn proxy_notes_not_on_session() {
    let h = Home::new("serve-notes", PEER, "", true);
    let s = session(&h, 0);
    s.next("queued");
    std::thread::sleep(SETTLE);
    let out = s.stdout();
    assert!(out.lines().all(|l| l.starts_with('\x1e')), "{out}");
    assert_eq!(s.stderr(), "");
}
