//! A peer's `coreslot pool-serve`, driven over pipes through the built binary: the proxy it starts
//! for an offer, what the proxy reports as marked lines, and the lease that ends it; after `go`,
//! the pack, the workspace, the command's output and the marks with the verdict. Each session's
//! proxy runs beside, or waits behind, a hold of this test's, and every session is closed and
//! awaited when its test lets go of it, which ends its proxy and its command's group.
#![cfg(feature = "testhooks")]

#[path = "support/home.rs"]
mod home;
#[path = "support/pool.rs"]
mod pool;

use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use coreslot_sys::spawn::kill_group;
use home::{Home, SETTLE, kill, until, within};
use serde_json::{Value, json};

/// A peer with a room of 1000 MiB in a headroom of 4096 MiB.
const PEER: &str = "[memory]\nreserve = \"3096M\"\n";
const NONCE: &str = "0123456789abcdef0123456789abcdef";
/// How long after the lease's end, or the proxy's death, the command's group is gone: the 5 s
/// between SIGTERM and SIGKILL, and some.
const GROUP_END: Duration = Duration::from_secs(7);
/// A restart that needs no calm, and stop rounds with no pause between them.
const NO_PAUSE: &str = "CalmS 0\nPostKillS 0\nDecomp 0\nSwapIns 0\nHasPSI 0\n";
/// The peer's own sizing of a stage's `prepare`, a run of the label `P:prepare` without `--mem`.
const NEEDS: &str = "[needs.\"P:prepare\"]\nmem = \"100M\"\n";
/// Two `prepare` keys: 64 lowercase hex, as the home's digest of `prepare`'s inputs is.
const KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const OTHER: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
const SIGHUP: i32 = 1;

/// A `pool-serve` session: its stdin, what it wrote on stdout and stderr so far, and where its
/// stdout was when `go` was sent.
struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    out: Arc<Mutex<Vec<u8>>>,
    err: Arc<Mutex<Vec<u8>>>,
    at: usize,
}

/// The offer of the label `P` from `alpha`, which needs `mem_mib` MiB and has waited `age_ms` at
/// its home, its command `argv` in the snapshot's root.
fn offer(mem_mib: u64, age_ms: u64, argv: &[&str]) -> Value {
    json!({
        "pool": 2, "nonce": NONCE, "caller": "alpha", "repo": "examplemac", "label": "P",
        "argv": argv, "subdir": "", "restart": "no", "mem_mib": mem_mib, "timeout_s": null,
        "age_ms": age_ms, "needs": [], "prepare": null, "key": null, "stage": false,
    })
}

/// A session on the peer `h` that offers `P`, which needs 1500 MiB, more than the room, and has
/// waited `age_ms` at its home.
fn session(h: &Home, age_ms: u64) -> Session {
    open(h, &offer(1500, age_ms, &["true"]), b"")
}

/// `coreslot pool-serve` on the peer `h`, its three streams piped, `$SHELL` `/bin/sh`.
fn serve(h: &Home) -> Command {
    let mut cmd = h.s.command();
    cmd.arg("pool-serve")
        .env("CORESLOT_TESTHOOK_HEADROOM_MIB", "4096")
        .env("SHELL", "/bin/sh");
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

/// A session on the peer `h` that sends `offer` and then `then` in one write.
fn open(h: &Home, offer: &Value, then: &[u8]) -> Session {
    let mut child = serve(h).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let request = format!("{offer}\n").into_bytes();
    stdin
        .write_all(&[request.as_slice(), then].concat())
        .unwrap();
    let (out, err) = (read(child.stdout.take()), read(child.stderr.take()));
    Session {
        child,
        stdin: Some(stdin),
        out,
        err,
        at: 0,
    }
}

/// `go` and a whole pack of a snapshot of the home's repository with `files`.
fn go(h: &Home, files: &[(&str, &str)]) -> Vec<u8> {
    let repo = pool::Repo(h.repo());
    let commit = repo.snapshot(files);
    pack(&repo, &commit, &[])
}

/// `go <commit> <n>` and the `n` bytes of a pack of `commit` without what `bases` have.
fn pack(repo: &pool::Repo, commit: &str, bases: &[&str]) -> Vec<u8> {
    let (mut file, n) = repo.pack(commit, bases);
    let mut bytes = format!("go {commit} {n}\n").into_bytes();
    file.read_to_end(&mut bytes).unwrap();
    bytes
}

/// The mark of this test's nonce that ends a stream with `what`, and its newlines.
fn mark(what: &str) -> String {
    format!("\n\x1ecoreslot-pool {NONCE} {what}\n")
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

    /// Sends `bytes` in one write, `go` and its pack, after what stdout has so far.
    fn send(&mut self, bytes: &[u8]) {
        self.at = self.stdout().len();
        self.stdin.as_mut().unwrap().write_all(bytes).unwrap();
    }

    /// What stdout has had since `go` was sent.
    fn after(&self) -> String {
        self.stdout()[self.at..].to_owned()
    }

    /// The trailer's verdict, once it and the end mark have come; the test fails after the bound.
    fn verdict(&self) -> String {
        let head = format!("\n\x1ecoreslot-pool {NONCE} ");
        until("the marks", || {
            let err = self.stderr();
            self.stdout().ends_with(&mark("end")) && err.contains(&head) && err.ends_with('\n')
        });
        let err = self.stderr();
        err[err.rfind(&head).unwrap() + head.len()..]
            .trim_end()
            .to_owned()
    }
}

/// A session whose command, `script` with the file `pids` as `$0`, has written its pids there.
fn group(h: &Home, script: &str) -> (Session, Vec<String>) {
    let pids = h.s.0.join("pids");
    let argv = ["/bin/sh", "-c", script, pids.to_str().unwrap()];
    let s = open(h, &offer(100, 0, &argv), &go(h, &[("f", "x")]));
    let read = || std::fs::read_to_string(&pids).unwrap_or_default();
    until("the command's pids", || {
        read().split_whitespace().count() == 2
    });
    (s, read().split_whitespace().map(String::from).collect())
}

/// Whether none of `pids` is left.
fn gone(pids: &[String]) -> bool {
    pids.iter().all(|p| !kill("-0", p))
}

/// A session whose command printed `one`, was stopped for memory once, and waits to restart
/// through the peer's queue; started again, it prints `two`.
fn restarting(h: &Home) -> Session {
    h.s.readings(&format!(
        "{NO_PAUSE}SwapUsedMiB 0\nSwapFreeMiB 1048576\nVMVolumeFreeMiB 1048576\n"
    ));
    let marker = h.s.0.join("marker");
    let script = "if [ -e \"$0\" ]; then echo two; else touch \"$0\"; echo one; sleep 60; fi";
    let mut offer = offer(300, 0, &["/bin/sh", "-c", script, marker.to_str().unwrap()]);
    offer["restart"] = json!("yes");
    let mut s = open(h, &offer, b"");
    s.next("ready");
    s.send(&go(h, &[("f", "x")]));
    until("one", || s.after() == "one\n");
    until("P in a sample", || {
        let running = h.s.store().read_watch().holds;
        let held = h.s.hold_of("P");
        held.is_some_and(|(n, _)| running.iter().any(|r| r.name == n))
    });
    h.s.readings(&format!(
        "{NO_PAUSE}SwapUsedMiB 1024\nSwapFreeMiB 0\nVMVolumeFreeMiB 0\nMemAvailableMiB 0\n"
    ));
    until("the stop", || s.stderr().contains("memory stop 1 of 3: "));
    until("the restart's ticket", || h.tickets().len() == 1);
    s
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

/// The request, two beats, `go` and the pack in one write: the command's output byte for byte on
/// each stream, then one newline and the mark; `exit=0`, and the run's line in the peer's run log.
#[test]
fn serve_runs_and_marks() {
    let h = Home::new("serve-marks", PEER, "", true);
    let argv = ["/bin/sh", "-c", "printf 'a\\n\\nb'; printf 'c\\n' >&2"];
    let then = [b"\n\n".as_slice(), &go(&h, &[("f", "x")])].concat();
    let s = open(&h, &offer(100, 0, &argv), &then);
    assert_eq!(s.verdict(), "exit=0");
    let out = s.stdout();
    let before = out.strip_suffix(&format!("a\n\nb{}", mark("end")));
    let marked = before.is_some_and(|b| b.lines().all(|l| l.starts_with('\x1e')));
    assert!(marked, "{out:?}");
    assert_eq!(s.stderr(), format!("c\n{}", mark("exit=0")));
    let (runs, _) = h.s.store().read_runs().ok().unwrap();
    assert!(runs.iter().any(|r| r.label.as_bytes() == b"P"), "{runs:?}");
}

/// The command's own 75, 69, 255 and death by SIGKILL pass as its status, never as `refused` or
/// `lost=worker`. Mutation: map 75 to `refused`.
#[test]
fn own_statuses_pass() {
    let h = Home::new("serve-statuses", PEER, "", true);
    let go = go(&h, &[("f", "x")]);
    let rows = [
        ("exit 75", "exit=75"),
        ("exit 69", "exit=69"),
        ("exit 255", "exit=255"),
        ("kill -9 $$", "exit=137"),
    ];
    for (script, want) in rows {
        let s = open(&h, &offer(100, 0, &["/bin/sh", "-c", script]), &go);
        assert_eq!(s.verdict(), want, "{script}");
    }
}

/// The home's end of file mid-run: the command and its child gone within `GROUP_END`,
/// `lost=lease`. Mutation: ignore the end of file after `go`.
#[test]
fn lease_eof_ends_group() {
    let h = Home::new("serve-lease-eof", PEER, "", true);
    let (mut s, pids) = group(&h, "sleep 60 & echo $$ $! > \"$0\"; wait");
    s.stdin = None;
    within(GROUP_END, "the group's end", || gone(&pids));
    assert_eq!(s.verdict(), "lost=lease");
}

/// The leader dies of the lease's SIGTERM and the proxy exits 143, and its child that ignores
/// SIGTERM is still gone within `GROUP_END`. Mutation: signal only the proxy.
#[test]
fn lease_kills_after_leader_reaped() {
    let h = Home::new("serve-lease-reaped", PEER, "", true);
    let script = "sh -c 'trap \"\" TERM; sleep 60' & echo $$ $! > \"$0\"; wait";
    let (mut s, pids) = group(&h, script);
    s.stdin = None;
    within(GROUP_END, "the group's end", || gone(&pids));
    assert_eq!(s.verdict(), "lost=lease");
}

/// No byte from the home while the wall clock moves 31 s: the group is gone, `lost=lease`.
/// Mutation: measure the lease with the monotonic clock.
#[test]
fn lease_lapse_uses_wall_clock() {
    let h = Home::new("serve-lease-lapse", PEER, "", true);
    let (s, pids) = group(&h, "sleep 60 & echo $$ $! > \"$0\"; wait");
    std::fs::write(h.s.0.join("hooks/realtime-offset"), "31s").unwrap();
    within(GROUP_END, "the group's end", || gone(&pids));
    assert_eq!(s.verdict(), "lost=lease");
}

/// The home's end of file while the run waits to restart: its ticket is withdrawn within 1.5 s,
/// no restart starts, `lost=lease`. Mutation: signal only the command's group, not the proxy.
#[test]
fn lease_during_restart_wait() {
    let h = Home::new("serve-lease-restart", PEER, "", true);
    let mut s = restarting(&h);
    s.stdin = None;
    within(SETTLE, "the ticket's end", || h.tickets().is_empty());
    assert_eq!(s.verdict(), "lost=lease");
    assert_eq!(s.after(), format!("one\n{}", mark("end")));
}

/// SIGKILL to the proxy, its pid from its hold, while its command runs: the command's group is
/// gone within `GROUP_END`, `lost=worker`. Mutation: report the proxy's death as `exit=137`.
#[test]
fn worker_run_killed_ends_group() {
    let h = Home::new("serve-worker-killed", PEER, "", true);
    let (s, pids) = group(&h, "sleep 60 & echo $$ $! > \"$0\"; wait");
    let proxy = h.s.hold_of("P").unwrap().1.pid.get().to_string();
    assert!(kill("-KILL", &proxy));
    within(GROUP_END, "the group's end", || gone(&pids));
    assert_eq!(s.verdict(), "lost=worker");
}

/// A command that exits 0 leaving a child: `exit=0` at once, and the child lives on, as a local
/// run leaves it.
#[test]
fn normal_exit_leaves_descendants() {
    let h = Home::new("serve-descendants", PEER, "", true);
    let at = Instant::now();
    let (s, pids) = group(&h, "sleep 30 >/dev/null 2>&1 & echo $$ $! > \"$0\"");
    assert_eq!(s.verdict(), "exit=0");
    assert!(at.elapsed() < Duration::from_secs(4), "{:?}", at.elapsed());
    assert!(kill("-0", &pids[1]));
    kill("-KILL", &pids[1]);
}

/// The command prints an end mark and a trailer of another nonce: both kept in its output.
#[test]
fn forged_mark_passes() {
    let h = Home::new("serve-forged", PEER, "", true);
    let forged = "\x1ecoreslot-pool ffffffffffffffffffffffffffffffff";
    let script = format!("printf '\\n{forged} end\\n'; printf '\\n{forged} exit=0\\n' >&2; exit 3");
    let s = open(
        &h,
        &offer(100, 0, &["/bin/sh", "-c", &script]),
        &go(&h, &[]),
    );
    assert_eq!(s.verdict(), "exit=3");
    let end = format!("\n{forged} end\n{}", mark("end"));
    assert!(s.stdout().ends_with(&end), "{:?}", s.stdout());
    let trailer = format!("\n{forged} exit=0\n{}", mark("exit=3"));
    assert_eq!(s.stderr(), trailer);
}

/// A `go` whose commit is `-x`, not a commit id, or with no pack one the store lacks, or whose
/// length is not a number: `refused`, and the command never ran.
#[test]
fn serve_rejects_bad_input() {
    let h = Home::new("serve-bad-go", PEER, "", true);
    let ran = h.s.0.join("ran");
    let commit = pool::Repo(h.repo()).snapshot(&[]);
    let argv = ["/usr/bin/touch", ran.to_str().unwrap()];
    let unknown = format!("go {} 0\n", "0".repeat(40));
    for bad in [
        "go -x 0\n",
        "go ABC 0\n",
        &format!("go {commit} x\n"),
        &unknown,
    ] {
        let s = open(&h, &offer(100, 0, &argv), bad.as_bytes());
        assert_eq!(s.verdict(), "refused", "{bad}");
    }
    assert!(!ran.exists());
}

/// `pool/` removed between two sessions: the second, with a whole pack, runs.
#[test]
fn serve_recreates_corner() {
    let h = Home::new("serve-corner", PEER, "", true);
    let go = go(&h, &[("f", "x")]);
    let s = open(&h, &offer(100, 0, &["true"]), &go);
    assert_eq!(s.verdict(), "exit=0");
    drop(s);
    std::fs::remove_dir_all(h.s.state().join("pool")).unwrap();
    let s = open(&h, &offer(100, 0, &["true"]), &go);
    assert_eq!(s.verdict(), "exit=0");
}

/// A thin pack against a base the store lacks, its file a delta of the base's: `refused`.
#[test]
fn pack_with_missing_base_refused() {
    let h = Home::new("serve-missing-base", PEER, "", true);
    let repo = pool::Repo(h.repo());
    let body = "line\n".repeat(2000);
    let base = repo.snapshot(&[("f", &body)]);
    let tree = repo.snapshot(&[("f", &format!("{body}more\n"))]) + "^{tree}";
    // A snapshot has no parent; only a child of the base makes git send a delta against it.
    let tip = pool::git(&repo.0, &["commit-tree", "-p", &base, &tree, "-m", "tip"]);
    let go = pack(&repo, &tip, &[&base]);
    let s = open(&h, &offer(100, 0, &["true"]), &go);
    assert_eq!(s.verdict(), "refused");
}

/// `go` after `ready`: the command runs in the workspace's checkout at the offer's `subdir`.
#[test]
fn go_after_admission_starts_in_workspace() {
    let h = Home::new("serve-workspace", PEER, "", true);
    let mut offer = offer(100, 0, &["/bin/pwd", "-P"]);
    offer["subdir"] = json!("sub");
    let mut s = open(&h, &offer, b"");
    s.next("ready");
    s.send(&go(&h, &[("sub/f", "x")]));
    assert_eq!(s.verdict(), "exit=0");
    let ws = h.s.state().join("pool/ws/examplemac/plain-1/sub");
    let ws = std::fs::canonicalize(ws).unwrap();
    let want = format!("{}\n{}", ws.display(), mark("end"));
    assert_eq!(s.after(), want);
}

/// A memory stop after `go`: the run restarts through the peer's queue and its command's output
/// goes on in the same stream, `one`, `two`, then the end mark; the stop's notice is plain text
/// on stderr, and the verdict is the second attempt's. Mutation: keep relaying the proxy's 3 as
/// marked lines after `go`.
#[test]
fn restart_after_go_keeps_stream() {
    let h = Home::new("serve-restart", PEER, "", true);
    let s = restarting(&h);
    h.s.readings(&format!(
        "{NO_PAUSE}SwapUsedMiB 2048\nSwapFreeMiB 1048576\nVMVolumeFreeMiB 1048576\n"
    ));
    assert_eq!(s.verdict(), "exit=0");
    assert_eq!(s.after(), format!("one\ntwo\n{}", mark("end")));
    let err = s.stderr();
    let notices = err.strip_suffix(&mark("exit=0")).unwrap_or_default();
    assert!(notices.contains("memory stop 1 of 3: "), "{err:?}");
    assert!(!notices.contains('\x1e'), "{err:?}");
}

/// The offer of `P` with `prepare` and its `key`, which needs 100 MiB, its command `argv`.
fn prepared(prepare: &str, key: &str, argv: &[&str]) -> Value {
    let mut offer = offer(100, 0, argv);
    offer["prepare"] = json!(prepare);
    offer["key"] = json!(key);
    offer
}

/// A stage of `offer` on the peer `h`, as the home's stage child sends it: the request, then `go`
/// (`go <commit> <n>` and the pack) with `pack` for `go`, then the end of stdin. `pool-serve`
/// exits 0 having said nothing, and its group is then hung up, as the end of an ssh session does.
fn stage(h: &Home, offer: &Value, go: &[u8]) {
    let mut request = offer.clone();
    request["stage"] = json!(true);
    let pack = [format!("{request}\npack").as_bytes(), &go[2..]].concat();
    let mut child = serve(h).process_group(0).spawn().unwrap();
    child.stdin.take().unwrap().write_all(&pack).unwrap();
    let group = i32::try_from(child.id()).unwrap();
    let out = child.wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!((out.status.code(), out.stdout.len()), (Some(0), 0), "{err}");
    // Not `/bin/kill -HUP -<group>`: procps before 4.0.5 reads only the first digit of a negative
    // pid, so a group that starts with 1 hangs up every process of the user.
    let _ = kill_group(group, SIGHUP);
}

/// The path of the file `name` in the test's directory.
fn marker(h: &Home, name: &str) -> String {
    h.s.0.join(name).to_str().unwrap().to_owned()
}

/// How many lines the file `name` has: one for each `prepare` or command that wrote it.
fn count(h: &Home, name: &str) -> usize {
    let text = std::fs::read_to_string(marker(h, name)).unwrap_or_default();
    text.lines().count()
}

/// The stamps of the peer's workspaces, each as it reads.
fn stamps(h: &Home) -> Vec<String> {
    let dir = std::fs::read_dir(h.s.state().join("pool/ws/examplemac"));
    let paths = dir.into_iter().flatten().flatten().map(|e| e.path());
    let stamps = paths.filter(|p| p.extension().is_some_and(|e| e == "stamp"));
    stamps
        .map(|p| std::fs::read_to_string(p).unwrap())
        .collect()
}

/// A stage whose session ends right after the pack, its group then hung up: the `prepare` still
/// runs to exit 0, and the workspace's stamp then has the key. Mutation: start the `prepare` in
/// `pool-serve`'s group.
#[test]
fn stage_outlives_home_and_stamps() {
    let h = Home::new("serve-stage-outlives", PEER, NEEDS, false);
    let prepare = format!("sleep 1; echo >> '{}'", marker(&h, "prepared"));
    let offer = prepared(&prepare, KEY, &["true"]);
    stage(&h, &offer, &go(&h, &[("f", "x")]));
    until("the stamp", || stamps(&h) == [format!("{KEY}\n")]);
    assert_eq!(count(&h, "prepared"), 1);
}

/// A stage, then `go` of the same commit and key while a lower workspace of the class is free: one
/// `prepare` and one command in all. Mutations: `take` ignores the key (two `prepare`s); `go`
/// runs the stage's wrapper (no command); a pack of 0 bytes is indexed (`refused`).
#[test]
fn staged_workspace_reused_at_go() {
    let h = Home::new("serve-staged-reused", PEER, NEEDS, false);
    let (prepare, ran) = (
        format!("echo >> '{}'", marker(&h, "prepared")),
        marker(&h, "ran"),
    );
    let offer = prepared(&prepare, KEY, &["/bin/sh", "-c", "echo >> \"$0\"", &ran]);
    // Workspace 1 of the class, held through the stage, which then takes workspace 2.
    let fnv = |h: u64, b: u8| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    let class = format!("{:016x}", prepare.bytes().fold(0xcbf2_9ce4_8422_2325, fnv));
    let ws = h.s.state().join("pool/ws/examplemac");
    std::fs::create_dir_all(&ws).unwrap();
    let held = File::create(ws.join(format!("{class}-1.lock"))).unwrap();
    held.lock().unwrap();
    let repo = pool::Repo(h.repo());
    let commit = repo.snapshot(&[("f", "x")]);
    stage(&h, &offer, &pack(&repo, &commit, &[]));
    until("the stamp", || stamps(&h) == [format!("{KEY}\n")]);
    drop(held);
    // The commit is a base now: `go` and a second stage send no pack, and nothing prepares again.
    let zero = format!("go {commit} 0\n");
    let s = open(&h, &offer, zero.as_bytes());
    assert_eq!(s.verdict(), "exit=0");
    stage(&h, &offer, zero.as_bytes());
    assert_eq!((count(&h, "prepared"), count(&h, "ran")), (1, 1));
}

/// `go` 1 s after a stage whose `prepare` takes 20 s: the run starts at once in another
/// workspace, its `prepare` run there inside the reservation. Mutation: block on the staged
/// workspace's lock.
#[test]
fn go_never_waits_for_stage() {
    let h = Home::new("serve-stage-busy", PEER, NEEDS, false);
    let fast = marker(&h, "fast");
    // The stage's `prepare` finds no `fast` and sleeps; the one at `go` finds it.
    let prepare = format!(
        "echo >> '{}'; [ -e '{fast}' ] || sleep 20",
        marker(&h, "prepared")
    );
    let offer = prepared(&prepare, KEY, &["true"]);
    stage(&h, &offer, &go(&h, &[("f", "x")]));
    until("the stage's prepare", || count(&h, "prepared") == 1);
    std::fs::write(&fast, "").unwrap();
    std::thread::sleep(Duration::from_secs(1));
    let at = Instant::now();
    let s = open(&h, &offer, &go(&h, &[("f", "x")]));
    assert_eq!(s.verdict(), "exit=0");
    assert!(at.elapsed() < Duration::from_secs(3), "{:?}", at.elapsed());
    assert_eq!(count(&h, "prepared"), 2);
    let staged = h.s.hold_of("P:prepare").unwrap().1.pid.get().to_string();
    assert!(kill("-TERM", &staged));
    until("the stage's end", || h.s.hold_of("P:prepare").is_none());
}

/// A stage whose `prepare` exits 1 leaves no stamp; at `go` the wrapper runs it again in the
/// reservation, and its second failure is `lost=prepare exit=1`, the command never run.
#[test]
fn failed_stage_prepare_reruns_in_reservation() {
    let h = Home::new("serve-stage-fails", PEER, NEEDS, false);
    let (prepare, ran) = (
        format!("echo >> '{}'; exit 1", marker(&h, "prepared")),
        marker(&h, "ran"),
    );
    let offer = prepared(&prepare, KEY, &["/usr/bin/touch", &ran]);
    stage(&h, &offer, &go(&h, &[("f", "x")]));
    until("the stage's end", || {
        count(&h, "prepared") == 1 && h.s.hold_of("P:prepare").is_none()
    });
    assert!(stamps(&h).is_empty());
    let s = open(&h, &offer, &go(&h, &[("f", "x")]));
    assert_eq!(s.verdict(), "lost=prepare exit=1");
    assert_eq!((count(&h, "prepared"), count(&h, "ran")), (2, 0));
}

/// Key A prepared; key B's `prepare` killed midway by the lease; key A then prepares again, since
/// B had begun to replace what A's left. Mutation: remove the stamp after `prepare`.
#[test]
fn stamp_removed_before_prepare() {
    let h = Home::new("serve-stamp", PEER, NEEDS, false);
    let hang = marker(&h, "hang");
    let prepare = format!(
        "echo >> '{}'; [ ! -e '{hang}' ] || sleep 60",
        marker(&h, "prepared")
    );
    let run = |key| {
        open(
            &h,
            &prepared(&prepare, key, &["true"]),
            &go(&h, &[("f", "x")]),
        )
    };
    assert_eq!(run(KEY).verdict(), "exit=0");
    assert_eq!(stamps(&h), [format!("{KEY}\n")]);
    std::fs::write(&hang, "").unwrap();
    let b = run(OTHER);
    until("B's prepare", || count(&h, "prepared") == 2);
    drop(b);
    assert_eq!(stamps(&h), Vec::<String>::new());
    std::fs::remove_file(&hang).unwrap();
    assert_eq!(run(KEY).verdict(), "exit=0");
    assert_eq!(count(&h, "prepared"), 3);
}
