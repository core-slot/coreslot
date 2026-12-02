//! A stopped run's return to the queue and its record, through the built binary on a temporary
//! state directory with the machine readings stepped through the readings hook: a run stopped once
//! comes back at its first arrival and finishes, with a run-log line per attempt and its events in
//! order; one stopped three times gives up; one stopped under `--no-wait` is refused; a fail-open
//! run leaves its line; the record lists processes only at an admission. Every command ends by
//! itself within 60 s, every run is killed when its test lets go of it, and the tests signal only
//! the runs they started.
#![cfg(feature = "testhooks")]

use std::cell::RefCell;
use std::fs::File;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::atomic::{AtomicBool, AtomicU32};
use std::time::{Duration, Instant};

use coreslot_core::spec::HoldName;
use coreslot_core::store::Store;
use coreslot_core::wire::bodies::Hold;
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_coreslot");
const BOUND: Duration = Duration::from_secs(25);
/// A command that waits for the file named by its first argument, at most 60 s.
const WAIT: &str = "i=0; while [ ! -e \"$0\" ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done";
/// A room of 1000 MiB beside the reserve of a headroom of 4096 MiB, and telemetry on.
const CONFIG: &str = "[memory]\nreserve = \"3096M\"\n[telemetry]\nenabled = true\n";
/// The ask after a floor stop.
const ASK: &str = "the whole machine ran out of memory (swap nearly full); free memory outside coreslot (close something)\n";
/// A restart that needs no calm, and stop rounds with no pause between them.
const NO_PAUSE: &str = "CalmS 0\nPostKillS 0\nDecomp 0\nSwapIns 0\nHasPSI 0\n";

/// A calm machine with `used` MiB of swap in use, and one with no swap room left whose swap use
/// grew to `used`.
fn calm(used: u64) -> String {
    format!("{NO_PAUSE}SwapUsedMiB {used}\nSwapFreeMiB 1048576\nVMVolumeFreeMiB 1048576\n")
}
fn floor(used: u64) -> String {
    format!("{NO_PAUSE}SwapUsedMiB {used}\nSwapFreeMiB 0\nVMVolumeFreeMiB 0\nMemAvailableMiB 0\n")
}

/// A directory of its own for one test, removed when it ends: the state directory is `state`,
/// the hook files are in `hooks`.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir =
            std::env::temp_dir().join(format!("coreslot-restart-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("hooks")).unwrap();
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(dir.join("state"))
            .unwrap();
        std::fs::write(dir.join("state/config.toml"), CONFIG).unwrap();
        Scratch(dir)
    }

    fn readings(&self, text: &str) {
        std::fs::write(self.0.join("hooks/readings"), text).unwrap();
    }

    /// `coreslot run --restart=yes --mem MEM --label LABEL FLAGS -- /bin/sh -c WAIT RELEASE`, with
    /// no coreslot context inherited, its stderr in a file; the file `RELEASE` ends the command.
    fn start(&self, label: &str, mem: &str, flags: &[&str]) -> Run {
        self.start_pausing(label, mem, flags, "")
    }

    /// [`Scratch::start`], the run pausing at the test-hook point `pause`.
    fn start_pausing(&self, label: &str, mem: &str, flags: &[&str], pause: &str) -> Run {
        let mut cmd = Command::new(BIN);
        for (name, _) in std::env::vars_os().filter(|(n, _)| n.as_bytes().starts_with(b"CORESLOT_"))
        {
            cmd.env_remove(name);
        }
        cmd.env("CORESLOT_STATE_DIR", self.0.join("state"))
            .env("CORESLOT_TESTHOOK_DIR", self.0.join("hooks"))
            .env("CORESLOT_TESTHOOK_HEADROOM_MIB", "4096")
            .env("CORESLOT_TESTHOOK_PAUSE", pause);
        let (release, err) = (self.0.join(format!("{label}.release")), self.0.join(label));
        cmd.args(["run", "--restart=yes", "--mem", mem, "--label", label]);
        cmd.args(flags);
        cmd.args(["--", "/bin/sh", "-c", WAIT]).arg(&release);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(&err).unwrap());
        let child = RefCell::new(cmd.spawn().unwrap());
        Run {
            child,
            err,
            release,
        }
    }

    fn store(&self) -> Store {
        Store::open(&self.0.join("state")).ok().unwrap()
    }

    /// The live hold of `label`, its body as its run last wrote it; a torn read is none.
    fn hold(&self, label: &str) -> Option<(HoldName, Hold)> {
        let dir = std::fs::read_dir(self.0.join("state/holds")).ok()?;
        dir.flatten().find_map(|e| {
            let name = HoldName::parse(e.file_name().as_bytes())?;
            let body = Hold::decode(&std::fs::read(e.path()).ok()?, &name).ok()?;
            (body.label.as_bytes() == label.as_bytes()).then_some((name, body))
        })
    }

    /// Waits until the run of `label` has ticked and a stored sample lists its hold as running.
    fn ticked(&self, label: &str) -> Hold {
        let mut found = None;
        until(&format!("{label} in a sample"), || {
            let running = self.store().read_watch().holds;
            found = self
                .hold(label)
                .filter(|h| running.iter().any(|r| r.name == h.0));
            found.is_some()
        });
        found.unwrap().1
    }

    /// The labels of the queue's tickets, in queue order.
    fn queue(&self) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(self.0.join("state/queue"))
            .unwrap()
            .flatten()
            .collect();
        names.retain(|e| {
            e.file_name()
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_digit)
        });
        names.sort_by_key(std::fs::DirEntry::file_name);
        let label = |e: &std::fs::DirEntry| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.rsplit('-').next().unwrap_or_default().to_owned()
        };
        names.iter().map(label).collect()
    }

    /// The events of the run labelled `label`, in file order.
    fn events(&self, label: &str) -> Vec<Value> {
        let text = std::fs::read_to_string(self.0.join("state/telemetry/events.jsonl"));
        let lines = text.unwrap_or_default();
        let all = lines
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap());
        all.filter(|e| e["label"] == label).collect()
    }
}

/// The names of `events`, each with its attempt, waiting lines left out, space separated.
fn names(events: &[Value]) -> String {
    let named = events.iter().filter(|e| e["e"] != "waiting");
    let name = |e: &Value| format!("{}{}", e["e"].as_str().unwrap(), e["attempt"]);
    named.map(name).collect::<Vec<_>>().join(" ")
}

/// Fails unless every event of `events` has the keys the event documents.
fn keyed(events: &[Value]) {
    let wait = ["waited_s", "reason_s", "last_reason"];
    for e in events {
        let more: &[&str] = match e["e"].as_str().unwrap() {
            "enqueue" => &["ticket", "need_source", "oversized", "mode", "watch_config"],
            "waiting" => &[
                "reason",
                "reason_s",
                "evals",
                "max_gap_ms",
                "room_mib",
                "holders",
            ],
            "admitted" => &["hold", "reason_s", "headroom_ok", "room_mib", "watch_gate"],
            "stopped" => &["round", "observe", "level", "excess", "list_pos"],
            "outside" => &["kind", "reason", "need_mib"],
            "live" => &["footprint_mib"],
            "ended" => &["record"],
            _ => &wait,
        };
        let common = [
            "v", "time_ns", "up_ns", "awake_ns", "lost", "run", "attempt", "n",
        ];
        let lacks: Vec<_> = common
            .iter()
            .chain(more)
            .filter(|k| e.get(k).is_none())
            .collect();
        assert!(lacks.is_empty(), "{e} lacks {lacks:?}");
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A run this test started; killed and reaped when the test lets go of it.
struct Run {
    child: RefCell<std::process::Child>,
    err: PathBuf,
    release: PathBuf,
}

impl Run {
    /// Its exit code once it has ended within `within`; `None` while it still runs.
    fn exited(&self, within: Duration) -> Option<i32> {
        let deadline = Instant::now() + within;
        loop {
            match self.child.borrow_mut().try_wait().unwrap() {
                Some(status) => return Some(status.code().expect("the run was killed")),
                None if Instant::now() > deadline => return None,
                None => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    /// Ends its command and returns the run's exit code; the test fails after the bound.
    fn finish(&self) -> i32 {
        std::fs::write(&self.release, "").unwrap();
        self.exited(BOUND).expect("the run did not end")
    }

    fn stderr(&self) -> String {
        std::fs::read_to_string(&self.err).unwrap_or_default()
    }

    /// Sends `sig` (`STOP`, `CONT`) to the run itself.
    fn signal(&self, sig: &str) {
        let pid = self.child.borrow().id().to_string();
        assert!(
            Command::new("kill")
                .args([&format!("-{sig}"), &pid])
                .status()
                .unwrap()
                .success()
        );
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.release, "");
        let _ = self.child.get_mut().kill();
        let _ = self.child.get_mut().wait();
    }
}

/// Polls `cond` every 20 ms until it holds; the test fails after the bound.
fn until(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + BOUND;
    while !cond() {
        assert!(Instant::now() < deadline, "no {what} after {BOUND:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// B, stopped at the floor, returns to the queue at its first arrival: ahead of C, which arrived
/// after it and waits for room. With A's run paused, no command's run ticks: B's wait takes its
/// own part in the tick, sees the machine calm and starts B again, under a new hold that keeps
/// B's arrival and counts its stop, while C still waits. B's run then ends as its command did, and
/// leaves a run-log line for each attempt, the stopped one with its stop and every documented key
/// in the finished one, and its events, joined by its run, in the order of a stop and a restart,
/// each with its keys. Mutations: return to the queue at the time of the stop (B's ticket sorts
/// behind C's); no tick of the wait's own (B never starts again); log the stopped attempt with no
/// stop; write `admitted` before `enqueue`; no `reason_s`.
#[test]
fn a_run_stopped_once_returns_at_its_first_arrival_and_finishes() {
    let s = Scratch::new("once");
    s.readings(&calm(0));
    let a = s.start("A", "300M", &[]);
    s.ticked("A");
    let b = s.start("B", "300M", &[]);
    let first = s.ticked("B").arrival_ns;
    let c = s.start("C", "500M", &[]);
    until("C's ticket", || s.queue() == ["C"]);
    s.readings(&floor(1024));
    until("B's stop", || b.stderr().contains("memory stop 1 of 3: "));
    until("B's ticket", || s.queue().len() == 2);
    assert_eq!(
        s.queue(),
        ["B", "C"],
        "B's ticket sorts at its first arrival"
    );
    a.signal("STOP");
    s.readings(&calm(2048));
    let again = s.ticked("B");
    assert_eq!(
        (again.arrival_ns, again.stops),
        (first, 1),
        "{}",
        b.stderr()
    );
    assert_eq!(s.queue(), ["C"], "C still waits");
    assert_eq!(b.finish(), 0, "{}", b.stderr());
    a.signal("CONT");
    assert_eq!(a.finish(), 0, "{}", a.stderr());
    assert_eq!(c.finish(), 0, "{}", c.stderr());
    let (runs, _) = s.store().read_runs().ok().unwrap();
    let runs: Vec<_> = runs.iter().filter(|r| r.label.as_bytes() == b"B").collect();
    let got: Vec<_> = runs.iter().map(|r| (r.exit, r.stops)).collect();
    assert_eq!(got, [(137, 1), (0, 0)], "{runs:?}");
    let last = runs[1];
    let known = [last.user_s, last.sys_s, last.mem_window_s].map(|v| v.is_some());
    let more = [
        last.mem_peak_kib.is_some(),
        last.ran_s > 0.0,
        last.waited_s > 0.0,
    ];
    let again = last.time_ns > runs[0].time_ns;
    assert_eq!(
        (known, more, again),
        ([true; 3], [true; 3], true),
        "{runs:?}"
    );
    let events = s.events("B");
    let want = "enqueue1 admitted1 stopped1 ended1 enqueue2 admitted2 ended2";
    assert_eq!(names(&events), want, "{events:#?}");
    let one = events.windows(2).all(|w| w[0]["run"] == w[1]["run"]);
    let n = |e: &Value| e["n"].as_u64();
    assert!(one && events.windows(2).all(|w| n(&w[0]) < n(&w[1])));
    keyed(&events);
    let of = |name: &str| events.iter().find(|e| e["e"] == name).unwrap();
    let got = [&of("stopped")["round"], &of("ended")["stopped_by"]];
    assert_eq!(got, ["floor", "watchdog_floor"], "{events:#?}");
    assert_eq!(events.last().unwrap()["record"]["exit"], 0);
    assert_eq!(of("admitted")["headroom_mib"], 4096, "{events:#?}");
}

/// B stopped a third time gives up: two restart notices, then the marker line first in the
/// give-up, each stop's reason and the ask to free memory outside coreslot, with the refusal code.
/// Mutation: give up after the fourth stop (B waits on).
#[test]
fn a_run_stopped_three_times_gives_up() {
    let s = Scratch::new("thrice");
    s.readings(&calm(0));
    let a = s.start("A", "100M", &[]);
    s.ticked("A");
    let b = s.start("B", "100M", &[]);
    for k in 1..=3u64 {
        assert_eq!(s.ticked("B").stops, k - 1);
        s.readings(&floor(2048 * (k - 1) + 1024));
        if k < 3 {
            until("B's stop", || {
                b.stderr().contains(&format!("memory stop {k} of 3: "))
            });
            s.readings(&calm(2048 * k));
        }
    }
    assert_eq!(b.exited(BOUND), Some(75), "{}", b.stderr());
    let err = b.stderr();
    let marker = err
        .find("coreslot: gave up after 3 memory stops (run ")
        .expect(&err);
    assert_eq!(err.matches("restarts it by itself").count(), 2, "{err}");
    assert!(err.rfind("restarts it by itself") < Some(marker), "{err}");
    let block = &err[marker..];
    for want in [
        "\ncoreslot: stop 1: swap room under the floor, at ",
        "\ncoreslot: stop 3: ",
        "\ncoreslot: run `",
    ] {
        assert!(block.contains(want), "{block}");
    }
    let ask = format!("` alone, or narrow it; {ASK}");
    assert!(block.ends_with(&ask), "{block}");
    assert_eq!(a.finish(), 0, "{}", a.stderr());
}

/// B, stopped at the floor under `--no-wait`, does not come back: the refusal printer says why,
/// with the ask, and B exits with the refusal code after its one attempt's events. Mutation: the
/// stop's floor not passed to the refusal (no ask).
#[test]
fn a_run_stopped_under_no_wait_is_refused() {
    let s = Scratch::new("nowait");
    s.readings(&calm(0));
    let a = s.start("A", "100M", &[]);
    s.ticked("A");
    let b = s.start("B", "100M", &["--no-wait"]);
    s.ticked("B");
    s.readings(&floor(1024));
    assert_eq!(b.exited(BOUND), Some(75), "{}", b.stderr());
    let err = b.stderr();
    let line = err.lines().last().unwrap_or_default().to_owned() + "\n";
    let why = ") and not restarted because of --no-wait; ";
    assert!(line.starts_with("coreslot: `/bin/sh -c ") && line.ends_with(&format!("{why}{ASK}")));
    let events = s.events("B");
    assert_eq!(names(&events), "enqueue1 admitted1 stopped1 ended1");
    assert_eq!(a.finish(), 0, "{}", a.stderr());
}

/// R, whose ticket cannot be published into a queue it may not write, runs outside the budget
/// under its unbudgeted hold, which no sample sees: after 30 s it writes a `live` event, and at its
/// end its run-log line with the reason, and its `outside` and `ended` events. Mutations: no
/// run-log line for a run outside the budget; no `live` event.
#[test]
fn a_fail_open_run_leaves_its_line_and_events() {
    let s = Scratch::new("failopen");
    let setup = s.start("setup", "100M", &[]);
    assert_eq!(setup.finish(), 0, "{}", setup.stderr());
    let queue = s.0.join("state/queue");
    let mode = |m| std::fs::set_permissions(&queue, PermissionsExt::from_mode(m)).unwrap();
    mode(0o500);
    if File::create(queue.join("probe")).is_ok() {
        return mode(0o700); // root writes into it anyway
    }
    let r = s.start("R", "100M", &[]);
    let deadline = Instant::now() + Duration::from_secs(45);
    while !s.events("R").iter().any(|e| e["e"] == "live") {
        assert!(Instant::now() < deadline, "no live event");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(r.finish(), 0, "{}", r.stderr());
    mode(0o700);
    assert!(r.stderr().contains("(fail-open)"), "{}", r.stderr());
    let (runs, _) = s.store().read_runs().ok().unwrap();
    let line = runs.iter().find(|l| l.label.as_bytes() == b"R");
    assert!(
        line.is_some_and(|l| !l.fail_open.is_empty() && l.exit == 0),
        "{runs:?}"
    );
    let events = s.events("R");
    assert_eq!(names(&events), "outside1 live1 ended1", "{events:#?}");
    assert!(events[1]["footprint_mib"].is_u64(), "{events:#?}");
    keyed(&events);
    let got = [
        &events[0]["kind"],
        &events[0]["reason"],
        &events[2]["fail_open"],
    ];
    assert_eq!(got, ["fail_open", "state_error", "state_error"]);
    assert_eq!(events[2]["record"]["fail_open"], "");
}

/// The record lists the process table of its own only at a waiting run's admission, however
/// often the wait steps before it: its waiting lines, at the start of the wait and 30 s later,
/// take the snapshot of the line a person reads; with telemetry off, never. Each listing is
/// counted at its pause point, which the test releases at once. Mutations: list for the record at
/// every step; list for each waiting line (3).
#[test]
fn the_record_lists_processes_only_at_admission() {
    for on in [true, false] {
        let s = Scratch::new(if on { "listed-on" } else { "listed-off" });
        if !on {
            std::fs::write(
                s.0.join("state/config.toml"),
                "[memory]\nreserve = \"3096M\"\n",
            )
            .unwrap();
        }
        s.readings(&calm(0));
        let a = s.start("A", "600M", &[]);
        s.ticked("A");
        let b = s.start_pausing("B", "500M", &[], "run.record-snapshot");
        let (done, n) = (AtomicBool::new(false), AtomicU32::new(0));
        let pid = b.child.borrow().id();
        let point = |end: &str| s.0.join(format!("hooks/{pid}.run.record-snapshot.{end}"));
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(90);
                while !done.load(Relaxed) && Instant::now() < deadline {
                    if point("reached").exists() && !point("go").exists() {
                        n.fetch_add(1, Relaxed);
                        File::create(point("go")).unwrap();
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            });
            until("B's ticket", || s.queue() == ["B"]);
            if on {
                let waiting = || s.events("B").into_iter().filter(|e| e["e"] == "waiting");
                let deadline = Instant::now() + Duration::from_secs(45);
                while waiting().count() < 2 {
                    assert!(Instant::now() < deadline, "no second waiting line");
                    std::thread::sleep(Duration::from_millis(100));
                }
                let evals = waiting().nth(1).map(|e| e["evals"].as_u64());
                assert!(
                    evals.flatten() > Some(2),
                    "{evals:?}: too few steps to tell"
                );
            } else {
                std::thread::sleep(Duration::from_secs(4));
            }
            assert_eq!(a.finish(), 0, "{}", a.stderr());
            assert_eq!(b.finish(), 0, "{}", b.stderr());
            done.store(true, Relaxed);
        });
        assert_eq!(n.load(Relaxed), u32::from(on), "telemetry {on}");
    }
}
