//! A run another machine of the pool offered here, through the built binary on a temporary state
//! directory: its arrival moved back by `--age`, its reports on descriptor 3 and its start line on
//! 4 under `--await`, its `--lock`, and the `pgid` and `verdict` of its `--run-dir`. Every command
//! ends by itself within 60 s, every run is killed when its test lets go of it, and the tests
//! signal only the runs they started.
#![cfg(feature = "testhooks")]

#[path = "support/run.rs"]
mod support;

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{PipeWriter, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use coreslot_core::spec::PoolName;
use coreslot_core::wire::bodies::Ticket;
use coreslot_sys::spawn::{Child, Group, Search, SpawnSpec};
use serde_json::{Value, json};
use support::{BIN, Killed, Scratch, until};

/// A command that waits for the file named by its first argument, at most 60 s.
const WAIT: &str = "i=0; while [ ! -e \"$0\" ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done";
/// A restart that needs no calm, and stop rounds with no pause between them.
const NO_PAUSE: &str = "CalmS 0\nPostKillS 0\nDecomp 0\nSwapIns 0\nHasPSI 0\n";

/// A directory of its own for one test: a room of 1000 MiB in a headroom of 4096 MiB.
fn scratch(name: &str) -> Scratch {
    let s = Scratch::new(name);
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(s.state())
        .unwrap();
    std::fs::write(
        s.state().join("config.toml"),
        "[memory]\nreserve = \"3096M\"\n",
    )
    .unwrap();
    s
}

/// A run this test started: what it said on 3 and whether 3 ended, read on a thread, and the
/// write end of its 4. Its release file is written and the run killed when the test lets go.
struct Proxy {
    run: Killed,
    said: Arc<Mutex<(String, bool)>>,
    start: Option<PipeWriter>,
    err: PathBuf,
    release: PathBuf,
}

impl Proxy {
    fn said(&self) -> String {
        self.said.lock().unwrap().0.clone()
    }

    fn closed(&self) -> bool {
        self.said.lock().unwrap().1
    }

    fn stderr(&self) -> String {
        std::fs::read_to_string(&self.err).unwrap_or_default()
    }

    /// Writes the start line: the command runs in `dir` with `tmp` as its `TMPDIR`.
    fn begin(&mut self, dir: &Path, tmp: &Path) {
        let line = json!({"dir": dir, "tmpdir": tmp, "timeout_s": null}).to_string() + "\n";
        let start = self.start.as_mut().unwrap();
        start.write_all(line.as_bytes()).unwrap();
    }

    /// Sends `sig` (`STOP`, `CONT`) to the run itself.
    fn signal(&self, sig: &str) {
        let pid = self.run.pid().to_string();
        let sent = Command::new("kill")
            .args([&format!("-{sig}"), &pid])
            .status();
        assert!(sent.unwrap().success());
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.release, "");
    }
}

impl Scratch {
    /// `coreslot run --restart=yes --mem MEM --label LABEL FLAGS -- ARGV`, by default `/bin/sh -c
    /// WAIT RELEASE`, with no coreslot context inherited, its stdout and stderr in files, and
    /// pipes at 3 and 4.
    fn proxy(&self, label: &str, mem: &str, flags: &[&str], argv: &[&OsStr]) -> Proxy {
        let release = self.0.join(format!("{label}.release"));
        let wait = [
            OsStr::new("/bin/sh"),
            "-c".as_ref(),
            WAIT.as_ref(),
            release.as_ref(),
        ];
        let argv = if argv.is_empty() { &wait[..] } else { argv };
        let run = ["run", "--restart=yes", "--mem", mem, "--label", label];
        let args: Vec<OsString> = (run.iter().chain(flags).chain(&["--"]))
            .map(OsString::from)
            .chain(argv.iter().map(|a| a.to_os_string()))
            .collect();
        let mut env = self.env();
        env.push(("CORESLOT_TESTHOOK_HEADROOM_MIB".into(), "4096".into()));
        let ((r3, w3), (r4, w4)) = (std::io::pipe().unwrap(), std::io::pipe().unwrap());
        let err = self.0.join(label);
        let (null, out) = (
            File::open("/dev/null").unwrap(),
            self.0.join(format!("{label}.out")),
        );
        let (out, errs) = (File::create(out).unwrap(), File::create(&err).unwrap());
        let pass = [
            (0, null.as_fd()),
            (1, out.as_fd()),
            (2, errs.as_fd()),
            (3, w3.as_fd()),
            (4, r4.as_fd()),
        ];
        let spec = SpawnSpec {
            program: OsStr::new(BIN),
            args: &args,
            env: &env,
            pass: &pass,
            group: Group::Own,
            close_others: true,
            search: Search::NoRelativeEntries,
        };
        let run = Killed(Child::spawn(&spec).unwrap());
        let said = Arc::new(Mutex::new((String::new(), false)));
        let into = said.clone();
        std::thread::spawn(move || {
            let (mut r3, mut buf) = (r3, [0; 4096]);
            while let Ok(n @ 1..) = r3.read(&mut buf) {
                into.lock().unwrap().0 += &String::from_utf8_lossy(&buf[..n]);
            }
            into.lock().unwrap().1 = true;
        });
        Proxy {
            run,
            said,
            start: Some(w4),
            err,
            release,
        }
    }

    /// The waiting tickets of `status --json`: each label and position, in queue order.
    fn tickets(&self) -> Vec<(String, u64)> {
        let out = self.command().args(["status", "--json"]).output().unwrap();
        let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
        let tickets = doc["tickets"].as_array().cloned().unwrap_or_default();
        let each = |t: &Value| {
            (
                t["label"].as_str().unwrap().into(),
                t["position"].as_u64().unwrap(),
            )
        };
        tickets.iter().map(each).collect()
    }

    /// The text of `status`, and each hold's then each ticket's label and `pool_from` in
    /// `status --json`, `None` where the key is absent.
    fn froms(&self) -> (String, Vec<(String, Option<String>)>) {
        let text = self.command().arg("status").output().unwrap().stdout;
        let out = self.command().args(["status", "--json"]).output().unwrap();
        let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
        let rows = ["holds", "tickets"].map(|k| doc[k].as_array().cloned().unwrap_or_default());
        let each = |t: &Value| {
            let from = t.get("pool_from").map(|f| f.as_str().unwrap().into());
            (t["label"].as_str().unwrap().into(), from)
        };
        let rows = rows.iter().flatten().map(each).collect();
        (String::from_utf8(text).unwrap(), rows)
    }

    /// Waits until the run of `label` has ticked after `stops` stops: a stored sample lists as
    /// running the hold whose body counts that many.
    fn ticked(&self, label: &str, stops: u64) {
        until(&format!("{label} after {stops} stops in a sample"), || {
            let running = self.store().read_watch().holds;
            let mine = self.holds_of(label).into_iter();
            mine.filter(|h| h.1.stops == stops)
                .any(|h| running.iter().any(|r| r.name == h.0))
        });
    }

    /// The bodies of the queue's tickets labelled `label`.
    fn queued(&self, label: &str) -> Vec<Ticket> {
        let dir = std::fs::read_dir(self.state().join("queue"))
            .unwrap()
            .flatten();
        let body = |e: std::fs::DirEntry| Ticket::decode(&std::fs::read(e.path()).ok()?).ok();
        let mine = |t: &Ticket| t.label.as_bytes() == label.as_bytes();
        dir.filter_map(body).filter(mine).collect()
    }

    /// Whether the run log has a line of `label`.
    fn logged(&self, label: &str) -> bool {
        let (runs, _) = self.store().read_runs().ok().unwrap();
        runs.iter().any(|r| r.label.as_bytes() == label.as_bytes())
    }

    /// New directories under this one.
    fn dirs<const N: usize>(&self, names: [&str; N]) -> [PathBuf; N] {
        names.map(|n| {
            let d = self.0.join(n);
            std::fs::create_dir(&d).unwrap();
            d
        })
    }
}

/// A calm machine with `used` MiB of swap in use, and one with no swap room left whose swap use
/// grew to `used`.
fn calm(used: u64) -> String {
    format!("{NO_PAUSE}SwapUsedMiB {used}\nSwapFreeMiB 1048576\nVMVolumeFreeMiB 1048576\n")
}
fn floor(used: u64) -> String {
    format!("{NO_PAUSE}SwapUsedMiB {used}\nSwapFreeMiB 0\nVMVolumeFreeMiB 0\nMemAvailableMiB 0\n")
}

/// P, which arrives here 1 s after T but arrived 5 s ago at its home, waits ahead of T behind A.
/// Mutation: ignore `--age` (P sorts behind T).
#[test]
fn age_places_proxy_by_home_arrival() {
    let s = scratch("age");
    let _a = s.proxy("A", "900M", &[], &[]);
    until("A's hold", || s.hold_of("A").is_some());
    let _t = s.proxy("T", "500M", &[], &[]);
    until("T's ticket", || s.tickets().len() == 1);
    std::thread::sleep(Duration::from_secs(1));
    let flags = ["--from", "alpha", "--age", "5000"];
    let _p = s.proxy("P", "500M", &flags, &[]);
    until("P's ticket", || s.tickets().len() == 2);
    assert_eq!(s.tickets(), [("P".into(), 1), ("T".into(), 2)]);
    // Mutation: leave pool_from out of the ticket body, and P's line and row lose it.
    let (text, from) = s.froms();
    assert!(
        text.contains("1. P  from alpha  pid ") && text.contains("2. T  pid "),
        "{text}"
    );
    let alpha = Some("alpha".into());
    assert_eq!(
        from,
        [("A".into(), None), ("P".into(), alpha), ("T".into(), None)]
    );
}

/// Under `--await` the run says on 3, and not on stderr, that it waits and then that it is
/// admitted, and starts its command on the start line, in its directory with its `TMPDIR`.
/// Mutation: start the command without reading 4 (it runs where the test runs).
#[test]
fn await_reports_and_starts_on_start_line() {
    let s = scratch("await");
    let blocker = s.publish_hold(&s.store(), b"B");
    let [dir, tmp] = s.dirs(["work", "tmp"]);
    let shell = ["/bin/sh", "-c", "pwd; echo \"$TMPDIR\""].map(OsStr::new);
    let mut p = s.proxy("P", "1500M", &["--from", "alpha", "--await"], &shell);
    until("a wait line", || {
        p.said().lines().any(|l| l.starts_with("wait "))
    });
    drop(blocker);
    until("admitted", || p.said().ends_with("admitted - 0\n"));
    p.begin(&dir, &tmp);
    assert_eq!(p.run.code(), 0, "{}", p.stderr());
    let out = std::fs::read_to_string(s.0.join("P.out")).unwrap();
    let dir = dir.canonicalize().unwrap();
    assert_eq!(out, format!("{}\n{}\n", dir.display(), tmp.display()));
    assert_eq!(p.stderr(), "", "{}", p.said());
}

/// Under `--await`, the end of 4 after `admitted` releases the hold within 1.5 s and ends the run
/// with 0, its command never started and no run-log line written. Mutation: write the run-log
/// line.
#[test]
fn await_eof_releases_quietly() {
    let s = scratch("eof");
    let ran = s.0.join("ran");
    let touch = [OsStr::new("/usr/bin/touch"), ran.as_os_str()];
    let mut p = s.proxy("P", "100M", &["--from", "alpha", "--await"], &touch);
    until("admitted", || p.said().contains("admitted "));
    assert!(s.hold_of("P").is_some());
    let at = Instant::now();
    drop(p.start.take());
    until("the release", || s.holds() == 0);
    assert!(
        at.elapsed() < Duration::from_millis(1500),
        "{:?}",
        at.elapsed()
    );
    assert_eq!(p.run.code(), 0, "{}", p.said());
    assert!(!ran.exists() && !s.logged("P"));
}

/// A run offered here, started by its start line, comes back after a memory stop through this
/// machine's queue as any run does: its restart's ticket waits, is admitted and ends with its
/// command's status. 3 ended at the first start with nothing after `admitted`, the stop is said
/// on stderr, `pgid` names the second start's group, and there is no verdict. Mutation: refuse a
/// `--from` run after a stop (it ends 75).
#[test]
fn from_run_restarts_through_the_queue() {
    let s = scratch("restart");
    s.readings(&calm(0));
    let a = s.proxy("A", "300M", &[], &[]);
    s.ticked("A", 0);
    let [run, dir, tmp] = s.dirs(["run", "work", "tmp"]);
    let flags = [
        "--from",
        "alpha",
        "--await",
        "--run-dir",
        run.to_str().unwrap(),
    ];
    let mut b = s.proxy("B", "300M", &flags, &[]);
    until("admitted", || b.said().contains("admitted "));
    b.begin(&dir, &tmp);
    s.ticked("B", 0);
    // Mutation: drop pool_from from the hold's publication, and B's line and row lose it.
    let (text, from) = s.froms();
    assert!(
        text.contains("  B  from alpha  pid ") && text.contains("  A  pid "),
        "{text}"
    );
    assert_eq!(
        from,
        [("A".into(), None), ("B".into(), Some("alpha".into()))]
    );
    until("the end of 3", || b.closed());
    assert!(b.said().ends_with("admitted - 0\n"), "{}", b.said());
    let pgid = || std::fs::read_to_string(run.join("pgid")).unwrap();
    let first = pgid();
    s.readings(&floor(1024));
    until("B's stop", || b.stderr().contains("memory stop 1 of 3: "));
    until("B's restart", || s.queued("B").iter().any(|t| t.restart));
    // Mutation: queue the restart without the request's pool_from, and its ticket loses it.
    let alpha = PoolName::new("alpha");
    assert!(s.queued("B").iter().all(|t| t.pool_from == alpha));
    a.signal("STOP");
    s.readings(&calm(2048));
    s.ticked("B", 1);
    assert_ne!(pgid(), first);
    assert_eq!(s.hold_of("B").unwrap().1.pool_from, alpha);
    std::fs::write(&b.release, "").unwrap();
    assert_eq!(b.run.code(), 0, "{}", b.stderr());
    a.signal("CONT");
    assert!(!run.join("verdict").exists());
}

/// `--lock`, valid without `--from`: a lock another holds ends the admitted run with 0, its command
/// never started and no run-log line; a free one is the run's alone, so a child its command leaves
/// does not hold it once the run has exited. Mutation: open the lock without close-on-exec (the
/// leftover child keeps it).
#[test]
fn lock_busy_skips_quietly() {
    let s = scratch("lock");
    let (path, ran) = (s.0.join("ws.lock"), s.0.join("ran"));
    let held = File::create(&path).unwrap();
    held.try_lock().unwrap();
    let flags = ["--age", "5000", "--lock", path.to_str().unwrap()];
    let touch = [OsStr::new("/usr/bin/touch"), ran.as_os_str()];
    let p = s.proxy("L", "100M", &flags, &touch);
    assert_eq!(p.run.code(), 0, "{}", p.stderr());
    assert!(!ran.exists() && !s.logged("L"));
    drop(held);
    let leave = ["/bin/sh", "-c", "sleep 10 & touch \"$0\""].map(OsStr::new);
    let p = s.proxy(
        "M",
        "100M",
        &flags[2..],
        &[leave.as_slice(), &[ran.as_os_str()]].concat(),
    );
    assert_eq!(p.run.code(), 0, "{}", p.stderr());
    assert!(ran.exists());
    let lock = File::open(&path).unwrap();
    assert!(lock.try_lock().is_ok(), "the leftover child holds the lock");
}

/// A run offered here, `--run-dir` in a directory of its own, running `argv`: its exit code, its
/// verdict if any, and whether it wrote `pgid`.
fn verdict_of(s: &Scratch, argv: &[&OsStr]) -> (i32, Option<String>, bool) {
    let [run] = s.dirs(["run"]);
    let flags = ["--from", "alpha", "--run-dir", run.to_str().unwrap()];
    let p = s.proxy("P", "100M", &flags, argv);
    let code = p.run.code();
    let verdict = std::fs::read_to_string(run.join("verdict")).ok();
    (code, verdict, run.join("pgid").exists())
}

/// A run offered here that is refused before its command starts, here cancelled while it waits,
/// writes its verdict with its status and the refusal's name, and no `pgid`. Mutation: leave the
/// cancel out of the names (it reads `refused`).
#[test]
fn from_refusal_writes_verdict() {
    let s = scratch("refused");
    let _a = s.proxy("A", "950M", &[], &[]);
    until("A's hold", || s.hold_of("A").is_some());
    let cancel = std::thread::spawn({
        let mut cancel = s.command();
        cancel.args(["cancel", "--label", "P"]);
        move || {
            let deadline = Instant::now() + support::BOUND;
            while !cancel.status().unwrap().success() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    });
    let got = verdict_of(&s, &[]);
    cancel.join().unwrap();
    assert_eq!(got, (75, Some("refused 75 cancelled\n".into()), false));
}

/// A command of a run offered here that exits 75 itself is no refusal: no verdict, and `pgid`
/// names its group. Mutation: write the verdict whether or not the command started.
#[test]
fn own_75_is_no_verdict() {
    let s = scratch("own75");
    let exit = ["/bin/sh", "-c", "exit 75"].map(OsStr::new);
    assert_eq!(verdict_of(&s, &exit), (75, None, true));
}

#[test]
fn missing_program_writes_verdict() {
    let s = scratch("missing");
    let none = [OsStr::new("/nonexistent/program")];
    let want = (127, Some("refused 127 exec\n".into()), false);
    assert_eq!(verdict_of(&s, &none), want);
}
