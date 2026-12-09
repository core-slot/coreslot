//! A run's tick and watchdog through the built binary on a temporary state directory, with the
//! machine readings stepped through the readings hook: a floor round stops the newest victim and
//! nothing else, spares no running hold for an oldest run that is starved and lists a victim that
//! wrote its sample while another run waited to tick, observe mode and a
//! do-not-stop mark stop nothing, a failed listing is written as the holder writes it, a panic in
//! the sample leaves the command its status, a learned run follows its use and a kept run says so.
//! Every command ends by itself within 30 s, every run is killed when its test lets go of it, and
//! the tests signal only the runs they started.
#![cfg(feature = "testhooks")]

#[path = "support/run.rs"]
mod support;

use std::cell::RefCell;
use std::fs::File;
use std::process::{Command, Stdio};
use std::time::Duration;

use coreslot_core::config::Mode;
use coreslot_core::spec::HoldName;
use coreslot_core::store::layout::Entry;
use coreslot_core::store::side::hold_id;
use support::{BOUND, Run, Scratch, until};

/// A command that waits for the file named by its first argument, at most 30 s.
const WAIT: &str = "i=0; while [ ! -e \"$0\" ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done";
/// The readings of a calm machine, and of one with no swap room left whose swap used grew.
const CALM: &str = "SwapUsedMiB 1000\n";
const FLOOR: &str = "SwapUsedMiB 2000\nSwapFreeMiB 0\nVMVolumeFreeMiB 0\nMemAvailableMiB 0\n";

impl Scratch {
    /// `coreslot run --mem 1M --label LABEL FLAGS -- /bin/sh -c SCRIPT RELEASE` with no coreslot
    /// context inherited but `env`, its stderr in a file; the file `RELEASE` ends the command.
    fn start(&self, label: &str, flags: &[&str], script: &str, env: &[(&str, &str)]) -> Run {
        self.start_learned(label, &[&["--mem", "1M"], flags].concat(), script, env)
    }

    /// [`Scratch::start`] with no `--mem` of its own: the need is the label's, or `flags`'s.
    fn start_learned(
        &self,
        label: &str,
        flags: &[&str],
        script: &str,
        env: &[(&str, &str)],
    ) -> Run {
        self.start_with(label, flags, script, env, |_| {})
    }

    /// [`Scratch::start_learned`] with `cmd`, the run's command, set up by `set` before it starts.
    fn start_with(
        &self,
        label: &str,
        flags: &[&str],
        script: &str,
        env: &[(&str, &str)],
        set: impl FnOnce(&mut Command),
    ) -> Run {
        let mut cmd = self.command();
        cmd.envs(env.iter().copied());
        let (release, err) = (self.0.join(format!("{label}.release")), self.0.join(label));
        cmd.args(["run", "--label", label]).args(flags);
        cmd.args(["--", "/bin/sh", "-c", script]).arg(&release);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(&err).unwrap());
        set(&mut cmd);
        let child = RefCell::new(cmd.spawn().unwrap());
        Run {
            child,
            err,
            release,
        }
    }

    /// Waits until the run of `label` has ticked and a stored sample lists its hold as running.
    fn ticked(&self, label: &str) -> HoldName {
        let mut found = None;
        until(&format!("{label} in a sample"), || {
            let running = self.store().read_watch().holds;
            found = self.hold_of(label).map(|h| h.0);
            found
                .as_ref()
                .is_some_and(|n| running.iter().any(|h| h.name == *n))
        });
        found.unwrap()
    }
}

/// Runs A, then B with `flags`, both ticking, and with `before` done puts the machine at the
/// floor until a round is written: the round lists B alone when B is a victim, never A, the
/// oldest. When it lists B, B's verdict on it is awaited within the bound: B's exit, or the line
/// saying it would stop B and then B's next tick, which a kill would have ended. It returns
/// whether the round listed B, B's exit code, `None` when B's command still ran, and B's stderr;
/// A finishes with 0.
fn floor_round(
    name: &str,
    flags: &[&str],
    before: impl FnOnce(&Scratch, &HoldName),
) -> (bool, Option<i32>, String) {
    let s = Scratch::new(name);
    s.readings(CALM);
    let a = s.start("A", &["--restart=no"], WAIT, &[]);
    s.ticked("A");
    let b = s.start("B", flags, WAIT, &[]);
    let hold = s.ticked("B");
    before(&s, &hold);
    s.readings(FLOOR);
    let mut stop = Vec::new();
    until("a round", || {
        let d = s.store().read_watch().detector;
        stop = d.stop;
        d.last_round_ns.is_some()
    });
    let listed = stop.contains(&hold.format().unwrap());
    let mut ended = false;
    if listed {
        until("B's verdict", || {
            b.exited(Duration::ZERO).is_some() || b.stderr().contains("coreslot: would stop B (")
        });
        let after = s.store().now_ns();
        until("B's tick after its verdict", || match s.hold_of("B") {
            Some((_, h)) if !h.child_exited => h.sampled_ns > after,
            _ => {
                ended = true;
                true
            }
        });
    }
    let got = b.exited(if ended { BOUND } else { Duration::ZERO });
    let got = got.or_else(|| (b.finish() != 0).then_some(-1));
    assert_eq!(a.finish(), 0, "A: {}", a.stderr());
    (listed, got, b.stderr())
}

/// Go's watchdog table, the stop row: a floor round kills the newest victim's command group, and
/// the run, which `--no-wait` keeps from coming back, refuses naming the stop; the oldest run is
/// never listed. Mutation: send signal 0 in place of the kill, and B's command lives.
#[test]
fn a_floor_round_stops_the_newest_victim() {
    let (listed, b, err) = floor_round("stop", &["--restart=yes", "--no-wait"], |_, _| {});
    assert!(listed, "{err}");
    assert_eq!(b, Some(75), "{err}");
    assert!(
        err.contains("was stopped for memory (swap room under the floor, at "),
        "{err}"
    );
}

/// A, the oldest, is held at the start of its own tick until its sample is over 6 s old, so it is
/// live but no running hold, while B, a victim, ticks on: the first floor round lists B, then
/// every run ends. Mutation: take the oldest from the running holds again, and the round spares B,
/// the oldest running hold, and lists nothing.
#[test]
fn a_floor_round_spares_no_running_hold_for_a_starved_oldest() {
    const POINT: &str = "tick.before-write";
    let s = Scratch::new("starved");
    s.readings(CALM);
    let pause = [("CORESLOT_TESTHOOK_PAUSE", POINT)];
    let a = s.start("A", &["--restart=no"], WAIT, &pause);
    let pid = a.child.borrow().id();
    let point = |end: &str| s.0.join(format!("hooks/{pid}.{POINT}.{end}"));
    let held = || point("reached").exists() && !point("go").exists();
    until("A's first tick", held);
    std::fs::write(point("go"), "").unwrap();
    let a_hold = s.ticked("A");
    until("A held at its second tick", held);
    let b = s.start("B", &["--restart=yes", "--no-wait"], WAIT, &[]);
    let b_hold = s.ticked("B");
    until("A live and not running", || {
        let w = s.store().read_watch();
        w.live.contains(&a_hold) && !w.holds.iter().any(|h| h.name == a_hold)
    });
    s.readings(FLOOR);
    let mut stop = Vec::new();
    until("a round", || {
        let d = s.store().read_watch().detector;
        stop = d.stop;
        d.last_round_ns.is_some()
    });
    assert_eq!(stop, [b_hold.format().unwrap()], "{}", b.stderr());
    assert_eq!(b.exited(BOUND), Some(75), "{}", b.stderr());
    std::fs::write(&a.release, "").unwrap();
    until("A's end", || {
        if held() {
            std::fs::write(point("go"), "").unwrap();
        }
        a.exited(Duration::ZERO).is_some()
    });
    assert_eq!(a.exited(Duration::ZERO), Some(0), "{}", a.stderr());
}

/// A has written its hold and is held before its part in the shared tick while B, a victim,
/// writes a later sample, and a sample stored after A's write, and is held in turn. At the floor
/// A's tick runs the round, which lists B, and B's command is stopped. Mutation: time the running
/// holds at A's write, before the listing, and B's sample lies after it, so B is no running hold
/// and the round lists nobody.
#[test]
fn a_victim_sampled_while_a_tick_waits_is_listed() {
    const POINT: &str = "tick.before-shared";
    let s = Scratch::new("later");
    s.readings(CALM);
    let pause = [("CORESLOT_TESTHOOK_PAUSE", POINT)];
    let a = s.start("A", &["--restart=no"], WAIT, &pause);
    until("A's hold, the oldest", || s.hold_of("A").is_some());
    let b = s.start("B", &["--restart=yes", "--no-wait"], WAIT, &pause);
    let point = |r: &Run, end: &str| {
        let pid = r.child.borrow().id();
        s.0.join(format!("hooks/{pid}.{POINT}.{end}"))
    };
    let held = |r: &Run| point(r, "reached").exists() && !point(r, "go").exists();
    let go = |r: &Run| std::fs::write(point(r, "go"), "").unwrap();
    let sampled = |label: &str| s.hold_of(label).map(|(_, h)| h.sampled_ns);
    until("both live in a sample", || {
        [&a, &b].into_iter().filter(|r| held(r)).for_each(go);
        s.store().read_watch().live.len() == 2
    });
    until("A held", || held(&a));
    let at = sampled("A");
    until("B held, its sample and a stored one after A's", || {
        let later = sampled("B") > at && Some(s.store().read_watch().sampled_ns) > at;
        if held(&b) && !later {
            go(&b);
        }
        held(&b) && later
    });
    // A tick that finds the stored sample under 1.5 s old takes none.
    let old = s.store().read_watch().sampled_ns.0 + 1_600_000_000;
    until("the stored sample 1.5 s old", || s.store().now_ns().0 > old);
    s.readings(FLOOR);
    go(&a);
    let mut stop = Vec::new();
    until("a round", || {
        let d = s.store().read_watch().detector;
        stop = d.stop;
        d.last_round_ns.is_some()
    });
    let b_hold = s.hold_of("B").unwrap().0;
    let w = s.store().read_watch();
    assert_eq!(stop, [b_hold.format().unwrap()], "{w:?}");
    until("B's end", || {
        if held(&b) {
            go(&b);
        }
        b.exited(Duration::ZERO).is_some()
    });
    assert_eq!(b.exited(Duration::ZERO), Some(75), "{}", b.stderr());
    std::fs::write(&a.release, "").unwrap();
    until("A's end", || {
        if held(&a) {
            go(&a);
        }
        a.exited(Duration::ZERO).is_some()
    });
    assert_eq!(a.exited(Duration::ZERO), Some(0), "{}", a.stderr());
}

/// The rows that stop nothing: `--restart=no` and a do-not-stop mark, which the round does not
/// list, and observe mode, which lists B and says what it would stop. A stop under
/// `--restart=yes` restarts the command, which then ends with 0, so each row also checks that no
/// line says the command was stopped. Mutations: ignore the mark (the marked hold stays a
/// victim); kill in observe mode, or make every run stoppable (that row's command is killed).
#[test]
fn restart_no_a_mark_and_observe_stop_nothing() {
    let (listed, b, err) = floor_round("no", &["--restart=no"], |_, _| {});
    assert_eq!((listed, b), (false, None), "--restart=no: {err}");
    assert!(!err.contains("was stopped"), "--restart=no: {err}");
    let mark = |s: &Scratch, h: &HoldName| {
        let store = s.store();
        let sec = store.enter(BOUND).ok().unwrap();
        assert!(sec.mark(Entry::NoStop, &hold_id(h).unwrap()).is_ok());
        drop(sec);
        until("victim false", || {
            s.hold_of("B").is_some_and(|h| !h.1.victim)
        });
    };
    let (listed, b, err) = floor_round("mark", &["--restart=yes"], mark);
    assert_eq!((listed, b), (false, None), "marked: {err}");
    assert!(!err.contains("was stopped"), "marked: {err}");
    let observe = |s: &Scratch, _: &HoldName| {
        let store = s.store();
        let sec = store.enter(BOUND).ok().unwrap();
        assert!(
            sec.update_settings(|s| s.watch_mode = Some(Mode::Observe))
                .is_ok()
        );
    };
    let (listed, b, err) = floor_round("observe", &["--restart=yes"], observe);
    assert_eq!((listed, b), (true, None), "observe: {err}");
    assert!(!err.contains("was stopped"), "observe: {err}");
    assert!(
        err.contains("coreslot: would stop B (swap room under the floor, at "),
        "{err}"
    );
}

/// The watchdog's shortage reads its own floor of 1 GiB, never the reserve: at 25 % with the
/// headroom between the floor and what the reserve keeps, a second run waits and a tick of the
/// first writes no shortage; at 0 % with 512 MiB of headroom, the tick writes 512. Mutation: read
/// `kept` for the shortage in the tick, and both rows redden.
#[test]
fn stop_floor_is_its_own() {
    let short_at = |name, pct: u8, headroom: &str| {
        let s = Scratch::new(name);
        s.readings(CALM);
        let env = [("CORESLOT_TESTHOOK_HEADROOM_MIB", headroom)];
        let a = s.start("A", &["--restart=no"], WAIT, &env);
        s.ticked("A");
        let store = s.store();
        let sec = store.enter(BOUND).ok().unwrap();
        assert!(sec.update_settings(|x| x.reserve_pct = pct).is_ok());
        drop(sec);
        if pct > 0 {
            let b = s.start("B", &["--restart=yes", "--no-wait"], WAIT, &env);
            assert_eq!(b.exited(BOUND), Some(75), "{}", b.stderr());
        }
        let after = s.store().now_ns();
        until("a tick after the reserve", || {
            s.store().read_watch().sampled_ns > after
        });
        let short = s.store().read_watch().short.0;
        assert_eq!(a.finish(), 0, "{}", a.stderr());
        short
    };
    assert_eq!(short_at("floor25", 25, "1536"), 0);
    assert_eq!(short_at("floor0", 0, "512"), 512);
}

/// A run started at a terminal, in its foreground group, starts its command in that group, which
/// it never kills as a group: its hold is never a victim, whatever `--restart` says. Mutation: drop
/// the own-group rule, and the hold is written a victim.
#[test]
fn a_run_at_a_terminal_is_never_a_victim() {
    let s = Scratch::new("terminal");
    s.readings(CALM);
    let mut master = None;
    let set =
        |cmd: &mut Command| master = Some(coreslot_sys::testhook::on_new_terminal(cmd).unwrap());
    let r = s.start_with("T", &["--mem", "1M", "--restart=yes"], WAIT, &[], set);
    s.ticked("T");
    let victim = s.hold_of("T").map(|h| h.1.victim);
    assert_eq!(victim, Some(false), "{}", r.stderr());
    assert_eq!(r.finish(), 0, "{}", r.stderr());
    drop(master);
}

/// With every listing failing, the hold is written as the engine's holder writes a tree it could
/// not read: sampled, at 0 MiB with no time; once listings read again, the command's CPU time
/// comes in. Mutation: write nothing on a failed listing, and no sample is written.
#[test]
fn a_failed_listing_is_written_as_the_holder_says() {
    let s = Scratch::new("fail");
    s.readings("FailListing 1000000\n");
    // Busy until released, at most 30 s by `date`: dash, Linux's `/bin/sh`, has no `$SECONDS`.
    let busy = "end=$(($(date +%s) + 30)); while [ ! -e \"$0\" ] && [ $(date +%s) -lt $end ]; \
                do i=0; while [ $i -lt 20000 ]; do i=$((i+1)); done; done";
    let r = s.start("F", &["--restart=yes"], busy, &[]);
    let mut body = None;
    until("a sampled hold", || {
        body = s.hold_of("F").map(|h| h.1).filter(|b| b.sampled_ns.0 > 0);
        body.is_some()
    });
    let b = body.unwrap();
    let times = (b.footprint.0, b.d_user_ns.0, b.d_sys_ns.0, b.cpu_ns.0);
    assert_eq!(times, (0, 0, 0, 0), "{b:?}");
    s.readings("FailListing 0\n");
    until("CPU time", || {
        s.hold_of("F").is_some_and(|h| h.1.cpu_ns.0 > 0)
    });
    assert_eq!(r.finish(), 0, "{}", r.stderr());
}

/// A panic in the sample is caught at the run's boundary: the run says so, supervises its command
/// to the end and exits with its status, its hold released. Mutation: let the panic end the run,
/// and it exits 101 with its hold left behind.
#[test]
fn a_panic_in_the_sample_leaves_the_command_its_status() {
    let s = Scratch::new("panic");
    let script = "sleep 3; exit 7";
    let r = s.start(
        "P",
        &["--restart=yes"],
        script,
        &[("CORESLOT_TESTHOOK_PANIC", "sampler")],
    );
    let exit = r.exited(BOUND);
    let err = r.stderr();
    assert_eq!(exit, Some(7), "{err}");
    assert!(
        err.contains("coreslot: the watchdog stopped on an internal error"),
        "{err}"
    );
    assert!(s.hold_of("P").is_none(), "the hold was left");
}

/// With telemetry on, the shared sample lists every live hold in `watch.json` and its line in
/// `samples.jsonl` names the running hold with its label. Mutation: write no live hold (the wait
/// for it runs out).
#[test]
fn the_sample_lists_the_live_holds_and_is_recorded() {
    use std::os::unix::fs::DirBuilderExt;
    let s = Scratch::new("live");
    let state = s.0.join("state");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&state)
        .unwrap();
    std::fs::write(state.join("config.toml"), "[telemetry]\nenabled = true\n").unwrap();
    s.readings(CALM);
    let r = s.start("L", &["--restart=no"], WAIT, &[]);
    let hold = s.ticked("L");
    until("L live", || s.store().read_watch().live.contains(&hold));
    let job = format!(r#""hold":"{}","label":"L""#, hold.format().unwrap());
    let samples = || std::fs::read_to_string(state.join("telemetry/samples.jsonl"));
    until("L in a sample line", || {
        samples().is_ok_and(|l| l.contains(&job))
    });
    assert_eq!(r.finish(), 0, "{}", r.stderr());
}

/// A learned run whose command uses far less than its need follows what it uses once its label's
/// window has passed. The readings hook lowers the window's floor to 1 s and its default to 2 s,
/// as in the reference client's test build, and three lines of the label carrying a window of 1 s
/// make it 2 s. Mutation: ignore `TailFloorS`, and the window of 120 s keeps the need it asked.
#[test]
fn a_learned_run_follows_its_use_once_its_window_has_passed() {
    use coreslot_core::spec::{Kib, Label};
    use coreslot_core::store::runlog::RunRecord;
    use std::os::unix::fs::DirBuilderExt;
    let s = Scratch::new("follow");
    let state = s.0.join("state");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&state)
        .unwrap();
    std::fs::write(state.join("config.toml"), "[memory]\nreserve = \"1000M\"\n").unwrap();
    s.readings("TailFloorS 1\nTailDefaultS 2\n");
    let store = s.store();
    for _ in 0..3 {
        let r = RunRecord {
            time_ns: store.now_ns(),
            label: Label::new(b"big".to_vec()).unwrap(),
            waited_s: 0.0,
            ran_s: 1.0,
            user_s: None,
            sys_s: None,
            tick_share: None,
            mem_peak_kib: Some(Kib(4 << 20)),
            mem_sustained_kib: None,
            mem_window_s: Some(1.0),
            stops: 0,
            exit: 0,
            fail_open: String::new(),
            container: false,
        };
        assert!(store.append_run(&r).is_ok());
    }
    let headroom = [("CORESLOT_TESTHOOK_HEADROOM_MIB", "8024")];
    let r = s.start_learned("big", &["--restart=no"], WAIT, &headroom);
    until("a need below the one asked", || {
        s.hold_of("big")
            .is_some_and(|h| h.1.asked.0 == 4096 && h.1.need.0 < 4096)
    });
    assert_eq!(r.finish(), 0, "{}", r.stderr());
}

/// A run whose hold the last red round kept says so once, with the round's estimate: the record
/// reaches the line from `watch.json` as the reference client writes it, a detector with no stop
/// list spelled `null`. Mutation: refuse `null` for the list, and the record is read as the empty
/// state, which says nothing.
#[test]
fn a_kept_run_says_so_once() {
    let s = Scratch::new("kept");
    s.readings(CALM);
    let r = s.start("K", &["--restart=no"], WAIT, &[]);
    let hold = s.ticked("K").format().unwrap();
    let store = s.store();
    let sec = store.enter(BOUND).ok().unwrap();
    let path = s.0.join("state/watch.json");
    let mut w: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let round = w["sample"]["host"]["wall_ns"].as_u64().unwrap();
    let kept = serde_json::json!({"deadline_ns": round + 9_000_000_000, "left_s": 9, "done": 0.8,
        "round_ns": round});
    let d = &mut w["detector"];
    (d["last_round_ns"], d["stop"]) = (round.into(), serde_json::Value::Null);
    d["kept"] = serde_json::json!({ hold: kept });
    std::fs::write(&path, w.to_string()).unwrap();
    drop(sec);
    let said = "coreslot: kept `/bin/sh -c ";
    let why = " running (memory red, about 9 s left, 80% done, until ";
    until("the kept line", || {
        let err = r.stderr();
        err.contains(said) && err.contains(why)
    });
    assert_eq!(r.finish(), 0, "{}", r.stderr());
    assert_eq!(
        r.stderr().matches("coreslot: kept ").count(),
        1,
        "{}",
        r.stderr()
    );
}
