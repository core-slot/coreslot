//! `coreslot memory` through the built binary on a temporary state directory, with the headroom
//! fixed by its hook: a reserve set while a run waits reaches that run at its next attempt, a
//! value that is no whole percent is a usage error, and the reserve is printed with no state
//! directory too. Every command ends by itself within 30 s.
#![cfg(feature = "testhooks")]

#[path = "support/run.rs"]
mod support;

use std::cell::RefCell;
use std::fs::File;
use std::process::Stdio;
use std::time::{Duration, Instant};

use support::{Run, Scratch, until};

/// What each run needs, and a headroom that holds both runs and 256 MiB more.
const NEED: &str = "512M";
const HEADROOM: &str = "1280";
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

/// 25 % keeps a quarter of the machine free, so B waits beside A, which runs on; back at 0 %,
/// B's next attempt admits it. Mutation: the verb skips the write, and B starts at once.
#[test]
fn memory_percent_then_zero_admits() {
    Scratch::new("percent").waits_then_starts(&["25%"], &["0%"]);
}

/// What is no whole percent from 0 to 100 written with `%` is a usage error that writes nothing.
#[test]
fn memory_values() {
    let s = Scratch::new("values");
    for arg in ["101%", "20", "max", "config", "-1%", "+5%", "--reserve=4G"] {
        let (code, out, err) = s.coreslot(&["memory", arg]);
        assert_eq!((code, out.as_str()), (64, ""), "{arg}: {err}");
        assert!(!s.state().exists(), "{arg}");
    }
}

/// With no state directory, `coreslot memory` prints the reserve and what everything outside
/// coreslot uses, and creates nothing; a setting creates the directory, as a run does, and writes
/// the percent, which the print then shows.
#[test]
fn memory_print_needs_no_state_dir() {
    let s = Scratch::new("fresh");
    let (code, out, err) = s.coreslot(&["memory"]);
    let (head, outside) = (
        "coreslot: memory reserve 0 % of ",
        " (0 MiB) kept free; everything outside coreslot uses ",
    );
    assert_eq!((code, err.as_str()), (0, ""), "{out}");
    assert!(out.starts_with(head) && out.contains(outside), "{out}");
    assert!(!s.state().exists());
    s.memory(&["20%"]);
    let settings = std::fs::read_to_string(s.state().join("settings")).unwrap();
    assert!(settings.contains(r#""reserve_pct":20"#), "{settings}");
    let (_, out, _) = s.coreslot(&["memory"]);
    assert!(
        out.starts_with("coreslot: memory reserve 20 % of "),
        "{out}"
    );
}
