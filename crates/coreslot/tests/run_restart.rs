//! A stopped run's return to the queue and its record, through the built binary on a temporary
//! state directory with the machine readings stepped through the readings hook: a run stopped once
//! comes back at its first arrival and finishes, with a run-log line per attempt and its events in
//! order; one stopped three times gives up; one stopped under `--no-wait` is refused; a fail-open
//! run leaves its line; an admitted line gives the budget and the gate; a waiting run's record
//! reads the holds only for its line. Every command ends by itself within 60 s, every run is
//! killed when its test lets go of it, and the tests signal only the runs they started.
#![cfg(feature = "testhooks")]

#[path = "support/run.rs"]
mod support;

use std::cell::RefCell;
use std::fs::File;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use coreslot_core::spec::{Label, Mib};
use coreslot_core::store::watch::WatchState;
use coreslot_core::wire::bodies::{Hold, Ticket};
use serde_json::Value;
use support::{BOUND, Run, Scratch, until};

/// A command that waits for the file named by its first argument, at most 60 s.
const WAIT: &str = "i=0; while [ ! -e \"$0\" ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done";
/// A room of 1000 MiB in a headroom of 4096 MiB, an extra of 2072 MiB beside the 1 GiB margin,
/// and telemetry on.
const CONFIG: &str = "[memory]\nreserve = \"2072M\"\n[telemetry]\nenabled = true\n";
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

/// A directory of its own for one test, its configuration `CONFIG`.
fn scratch(name: &str) -> Scratch {
    let s = Scratch::new(name);
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(s.state())
        .unwrap();
    std::fs::write(s.state().join("config.toml"), CONFIG).unwrap();
    s
}

impl Scratch {
    /// `coreslot run --restart=yes --mem MEM --label LABEL FLAGS -- /bin/sh -c WAIT RELEASE`, with
    /// no coreslot context inherited, its stderr in a file; the file `RELEASE` ends the command.
    fn start(&self, label: &str, mem: &str, flags: &[&str]) -> Run {
        self.start_with(label, mem, flags, &[])
    }

    /// [`Scratch::start`], the run's environment with `vars` besides.
    fn start_with(&self, label: &str, mem: &str, flags: &[&str], vars: &[(&str, &str)]) -> Run {
        let mut cmd = self.command();
        cmd.env("CORESLOT_TESTHOOK_HEADROOM_MIB", "4096");
        cmd.envs(vars.iter().copied());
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

    /// Waits until the run of `label` has ticked in its attempt after `stops` stops: a stored
    /// sample lists as running the hold whose body counts that many. A stopped attempt's hold can
    /// stay in `holds/`, and in the last sample, until reconciliation and the next tick.
    fn ticked(&self, label: &str, stops: u64) -> Hold {
        let mut found = None;
        until(&format!("{label} after {stops} stops in a sample"), || {
            let running = self.store().read_watch().holds;
            found = self
                .holds_of(label)
                .into_iter()
                .find(|h| h.1.stops == stops && running.iter().any(|r| r.name == h.0));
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

impl Run {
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
    let s = scratch("once");
    s.readings(&calm(0));
    let a = s.start("A", "300M", &[]);
    s.ticked("A", 0);
    let b = s.start("B", "300M", &[]);
    let first = s.ticked("B", 0).arrival_ns;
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
    let again = s.ticked("B", 1);
    assert_eq!(again.arrival_ns, first, "{}", b.stderr());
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
    let s = scratch("thrice");
    s.readings(&calm(0));
    let a = s.start("A", "100M", &[]);
    s.ticked("A", 0);
    let b = s.start("B", "100M", &[]);
    for k in 1..=3u64 {
        s.ticked("B", k - 1);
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
    let s = scratch("nowait");
    s.readings(&calm(0));
    let a = s.start("A", "100M", &[]);
    s.ticked("A", 0);
    let b = s.start("B", "100M", &["--no-wait"]);
    s.ticked("B", 0);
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
    let s = scratch("failopen");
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

/// A run admitted beside a live hold of 1 MiB writes in its `admitted` line the budget and the
/// gate as its admission left them: the headroom, the reserve, the room once both holds count, and
/// the gate of a fresh sample. Mutation: leave the live holds out of the room (it says 1000).
#[test]
fn the_admitted_line_gives_the_budget_and_the_gate() {
    let s = scratch("admitted");
    let st = s.store();
    let _a = s.publish_hold(&st, b"A");
    let sampled_ns = st.now_ns();
    let watch = WatchState {
        sampled_ns,
        ..WatchState::default()
    };
    st.enter(BOUND)
        .ok()
        .unwrap()
        .write_watch(&watch)
        .ok()
        .unwrap();
    let c = s.start("C", "300M", &[]);
    assert_eq!(c.finish(), 0, "{}", c.stderr());
    let events = s.events("C");
    let line = events.iter().find(|e| e["e"] == "admitted");
    let keys = [
        "headroom_mib",
        "headroom_ok",
        "reserve_mib",
        "room_mib",
        "watch_gate",
    ];
    let got = line.map(|l| keys.map(|k| l[k].to_string()));
    let want = ["4096", "true", "3096", "699", "\"checked\""].map(String::from);
    assert_eq!(got, Some(want), "{events:#?}");
}

/// A waiting run's record reads nothing at its steps, and its `waiting` line nothing beyond the
/// snapshot of the line a person reads; with telemetry off, the record reads nothing. Each read of
/// the holds probes a dead one, where B's test build pauses: B waits behind C, paused before its
/// section entry, so B never enters, and probes once, for its first line, over three refreshes of
/// its ticket. Every pause of B's is released at once. Mutations: read the budget in the step's
/// record (a probe per step); read it for the `waiting` line, with telemetry on or off (2).
#[test]
fn a_waiting_run_reads_the_holds_only_for_its_line() {
    for on in [true, false] {
        let s = scratch(if on { "steps-on" } else { "steps-off" });
        if !on {
            let cfg = "[memory]\nreserve = \"2072M\"\n";
            std::fs::write(s.state().join("config.toml"), cfg).unwrap();
        }
        let st = s.store();
        st.enter(BOUND).ok().unwrap().reconcile().ok().unwrap(); // not due again for 30 s
        let _a = s.publish_hold(&st, b"A");
        drop(s.publish_hold(&st, b"D"));
        let point = |pid: u32, p: &str, end: &str| s.0.join(format!("hooks/{pid}.{p}.{end}"));
        let pause = [("CORESLOT_TESTHOOK_PAUSE", "admit.before-enter")];
        let c = s.start_with("C", "1000M", &[], &pause);
        let c_pid = c.child.borrow().id();
        until("C's pause", || {
            point(c_pid, "admit.before-enter", "reached").exists()
        });
        let pause = [("CORESLOT_TESTHOOK_PAUSE", "probe.locked,ticket.refreshed")];
        let b = s.start_with("B", "1000M", &[], &pause);
        let pid = b.child.borrow().id();
        let mut n = [0, 0];
        until("B's third refresh", || {
            for (i, p) in ["probe.locked", "ticket.refreshed"].into_iter().enumerate() {
                if point(pid, p, "reached").exists() && !point(pid, p, "go").exists() {
                    n[i] += 1;
                    File::create(point(pid, p, "go")).unwrap();
                }
            }
            n[1] >= 3
        });
        assert_eq!(n[0], 1, "B's probes, telemetry {on}: {}", b.stderr());
    }
}

/// The `enqueue` line names the run's own ticket without reading the queue: beside a dead ticket,
/// the run takes its first probe of a queue entry, where a test build pauses, only once the line
/// is written. Every pause is released at once. Mutation: find the name in a snapshot of the
/// queue (1 probe before the line).
#[test]
fn the_enqueue_line_reads_no_queue() {
    let s = scratch("enqueue");
    let st = s.store();
    let sec = st.enter(BOUND).ok().unwrap();
    sec.reconcile().ok().unwrap();
    let label = Label::new(b"D".to_vec()).unwrap();
    let (need, created_ns) = (Mib(1), st.now_ns());
    let dead = Ticket {
        label,
        need,
        created_ns,
        restart: false,
        pool_from: None,
    };
    let (dead, _) = st.publish_ticket(&dead, 1).ok().unwrap();
    drop(sec);
    let pause = [("CORESLOT_TESTHOOK_PAUSE", "probe.locked")];
    let b = s.start_with("B", "100M", &[], &pause);
    let pid = b.child.borrow().id();
    let point = |end: &str| s.0.join(format!("hooks/{pid}.probe.locked.{end}"));
    let enqueue = || s.events("B").into_iter().find(|e| e["e"] == "enqueue");
    let (mut before, mut probes) = (0, 0);
    let deadline = Instant::now() + Duration::from_secs(60);
    while s.events("B").iter().all(|e| e["e"] != "admitted") {
        assert!(Instant::now() < deadline, "B was not admitted");
        if point("reached").exists() && !point("go").exists() {
            (before, probes) = (before + u32::from(enqueue().is_none()), probes + 1);
            File::create(point("go")).unwrap();
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        (before, probes > 0),
        (0, true),
        "probes before the line, and any"
    );
    let ticket = enqueue().map(|e| e["ticket"].as_str().unwrap_or_default().to_owned());
    assert!(
        ticket.is_some_and(|t| t.ends_with("-B")),
        "{:?}",
        s.events("B")
    );
    std::fs::remove_file(s.0.join("state/queue").join(dead.format())).unwrap();
    assert_eq!(b.finish(), 0, "{}", b.stderr());
}

/// An ordinary run's `enqueue` says why an inherited `CORESLOT_HOLD` did not make it a
/// pass-through, here a name that is not a hold's, and has no `nested_miss` without one.
/// Mutation: leave `nested_miss` out of `enqueue` (M's line lacks it).
#[test]
fn enqueue_says_why_an_inherited_hold_did_not_count() {
    let s = scratch("miss");
    let m = s.start_with("M", "100M", &[], &[("CORESLOT_HOLD", "not-a-hold")]);
    let n = s.start("N", "100M", &[]);
    assert_eq!(m.finish(), 0, "{}", m.stderr());
    assert_eq!(n.finish(), 0, "{}", n.stderr());
    let enqueue = |label| s.events(label).into_iter().find(|e| e["e"] == "enqueue");
    let (m, n) = (enqueue("M").unwrap(), enqueue("N").unwrap());
    assert_eq!(m["nested_miss"], "malformed", "{m}");
    assert!(n.get("nested_miss").is_none(), "{n}");
}
