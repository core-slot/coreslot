//! `coreslot memory` through the built binary on a temporary state directory, with the headroom
//! fixed by its hook: a level or an extra set while a run waits reaches that run at its next
//! attempt, an extra above the machine leaves only the idle rule, and the setting is printed with
//! where it comes from, with no state directory too. Every command ends by itself within 30 s.
#![cfg(feature = "testhooks")]

#[path = "support/run.rs"]
mod support;

use std::cell::RefCell;
use std::fs::File;
use std::process::Stdio;
use std::time::{Duration, Instant};

use support::{Run, Scratch, until};

/// What each run needs, and a headroom that holds the margin, both runs and 256 MiB more.
const NEED: &str = "512M";
const HEADROOM: &str = "2304";
/// A command that touches `$0.started` and waits for the file `$0`, at most 30 s.
const WAIT: &str = "touch \"$0.started\"; i=0; while [ ! -e \"$0\" ] && [ $i -lt 300 ]; do \
                    sleep 0.1; i=$((i+1)); done";

impl Scratch {
    /// `coreslot run --mem 512M --label LABEL -- /bin/sh -c WAIT LABEL.release` under the
    /// headroom hook, its stderr in a file.
    fn job(&self, label: &str) -> Run {
        let (release, err) = (self.0.join(format!("{label}.release")), self.0.join(label));
        let mut cmd = self.command();
        cmd.env("CORESLOT_TESTHOOK_HEADROOM_MIB", HEADROOM);
        cmd.args(["run", "--restart=no", "--mem", NEED, "--label", label]);
        cmd.args(["--", "/bin/sh", "-c", WAIT]).arg(&release);
        cmd.stdin(Stdio::null()).stdout(Stdio::null());
        let child = cmd.stderr(File::create(&err).unwrap()).spawn().unwrap();
        Run {
            child: RefCell::new(child),
            err,
            release,
        }
    }

    /// Whether the command of the run of `label` has started.
    fn started(&self, label: &str) -> bool {
        self.0.join(format!("{label}.release.started")).exists()
    }

    /// `coreslot ARGS` to its end: its exit code, stdout and stderr.
    fn coreslot(&self, args: &[&str]) -> (i32, String, String) {
        let out = self.command().args(args).output().unwrap();
        let text = |b: Vec<u8>| String::from_utf8(b).unwrap();
        (
            out.status.code().unwrap(),
            text(out.stdout),
            text(out.stderr),
        )
    }

    /// Sets the memory with `args` and checks that it said so.
    fn memory(&self, args: &[&str]) {
        let (code, out, err) = self.coreslot(&[&["memory"], args].concat());
        assert_eq!((code, err.as_str()), (0, ""), "{args:?}: {out}");
    }

    /// Whether a ticket waits in `queue/`.
    fn waiting(&self) -> bool {
        let queue = std::fs::read_dir(self.state().join("queue"));
        queue.into_iter().flatten().count() > 0
    }

    /// A holding, then B waiting under `hold` for 3 s with its ticket queued, then B starting
    /// within 1.5 s of `free`.
    fn waits_then_starts(&self, hold: &[&str], free: &[&str]) {
        let a = self.job("A");
        until("A's command", || self.started("A"));
        self.memory(hold);
        let b = self.job("B");
        let end = Instant::now() + Duration::from_secs(3);
        while Instant::now() < end {
            assert!(
                !self.started("B"),
                "B started under {hold:?}: {}",
                b.stderr()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(self.waiting(), "B's ticket is not waiting: {}", b.stderr());
        self.memory(free);
        let end = Instant::now() + Duration::from_millis(1500);
        while !self.started("B") {
            assert!(Instant::now() < end, "B still waits after {free:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!((a.finish(), b.finish()), (0, 0), "{}", b.stderr());
    }
}

/// Light keeps a quarter of the machine free, so B waits beside A; back at max, B's next attempt
/// admits it. Mutation: read the level from `config.toml` alone, and B starts at once under light.
#[test]
fn memory_light_then_max_admits() {
    Scratch::new("light").waits_then_starts(&["light"], &["max"]);
}

/// An extra of B's need keeps B waiting beside A, and `memory config` lets it start.
#[test]
fn memory_reserve_sets_extra() {
    let s = Scratch::new("extra");
    s.waits_then_starts(&["--reserve", NEED], &["config"]);
    assert!(!s.state().join("settings").exists());
    s.memory(&["--reserve", "4G"]);
    let settings = std::fs::read_to_string(s.state().join("settings")).unwrap();
    assert!(settings.contains(r#""reserve_mib":4096"#), "{settings}");
}

/// An extra above anything a machine has leaves no room: B waits while A runs and starts by the
/// idle rule once A ends, and `status` prints the setting.
#[test]
fn reserve_above_machine_waits_idle_starts() {
    let s = Scratch::new("above");
    let a = s.job("A");
    until("A's command", || s.started("A"));
    s.memory(&["--reserve", "999999G"]);
    let b = s.job("B");
    until("B's ticket", || s.waiting());
    std::thread::sleep(Duration::from_secs(1));
    assert!(!s.started("B"), "{}", b.stderr());
    assert_eq!(a.finish(), 0);
    until("B's command", || s.started("B"));
    let (code, out, _) = s.coreslot(&["status"]);
    let line = "\nmemory: max (set by hand): 0 MiB + 999999 GiB + 1 GiB margin kept free\n";
    assert_eq!(code, 0, "{out}");
    assert!(out.contains(line), "{out}");
    assert_eq!(b.finish(), 0);
}

/// `coreslot memory` alone prints the setting in force and where it comes from.
#[test]
fn memory_print_says_the_source() {
    let s = Scratch::new("print");
    s.memory(&["medium"]);
    let (code, out, _) = s.coreslot(&["memory"]);
    assert_eq!(code, 0);
    let head = "coreslot: memory medium (set by hand): keeps 10 % of ";
    assert!(
        out.starts_with(head) && out.contains("and the 1 GiB margin"),
        "{out}"
    );
}

/// With no state directory, `coreslot memory` prints the configuration's setting and creates
/// nothing; a setting form creates the directory, as a run does, and writes the level.
#[test]
fn memory_print_needs_no_state_dir() {
    let s = Scratch::new("fresh");
    let (code, out, err) = s.coreslot(&["memory"]);
    let head = "coreslot: memory max (from the configuration): keeps 0 % of ";
    assert_eq!((code, err.as_str()), (0, ""), "{out}");
    assert!(out.starts_with(head), "{out}");
    assert!(!s.state().exists());
    s.memory(&["light"]);
    let settings = std::fs::read_to_string(s.state().join("settings")).unwrap();
    assert!(settings.contains(r#""level":"light""#), "{settings}");
}
