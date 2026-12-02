//! A stopped run's return to the queue and its record, through the built binary on a temporary
//! state directory with the machine readings stepped through the readings hook: a run stopped once
//! comes back at its first arrival and finishes, with a run-log line per attempt; one stopped
//! three times gives up. Every command ends by itself within 30 s, every run is
//! killed when its test lets go of it, and the tests signal only the runs they started.
#![cfg(feature = "testhooks")]

use std::cell::RefCell;
use std::fs::File;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use coreslot_core::spec::HoldName;
use coreslot_core::store::Store;
use coreslot_core::wire::bodies::Hold;

const BIN: &str = env!("CARGO_BIN_EXE_coreslot");
const BOUND: Duration = Duration::from_secs(25);
/// A command that waits for the file named by its first argument, at most 30 s.
const WAIT: &str = "i=0; while [ ! -e \"$0\" ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done";
/// A room of 1000 MiB beside the reserve of a headroom of 4096 MiB.
const CONFIG: &str = "[memory]\nreserve = \"3096M\"\n";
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

    /// `coreslot run --restart=yes --mem MEM --label LABEL -- /bin/sh -c WAIT RELEASE`, with no
    /// coreslot context inherited, its stderr in a file; the file `RELEASE` ends the command.
    fn start(&self, label: &str, mem: &str) -> Run {
        let mut cmd = Command::new(BIN);
        for (name, _) in std::env::vars_os().filter(|(n, _)| n.as_bytes().starts_with(b"CORESLOT_"))
        {
            cmd.env_remove(name);
        }
        cmd.env("CORESLOT_STATE_DIR", self.0.join("state"))
            .env("CORESLOT_TESTHOOK_DIR", self.0.join("hooks"))
            .env("CORESLOT_TESTHOOK_HEADROOM_MIB", "4096");
        let (release, err) = (self.0.join(format!("{label}.release")), self.0.join(label));
        cmd.args(["run", "--restart=yes", "--mem", mem, "--label", label]);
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
/// in the finished one. Mutations: return to the queue at the time of the stop (B's ticket sorts
/// behind C's); no tick of the wait's own (B never starts again); log the stopped attempt with no
/// stop.
#[test]
fn a_run_stopped_once_returns_at_its_first_arrival_and_finishes() {
    let s = Scratch::new("once");
    s.readings(&calm(0));
    let a = s.start("A", "300M");
    s.ticked("A");
    let b = s.start("B", "300M");
    let first = s.ticked("B").arrival_ns;
    let c = s.start("C", "500M");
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
}

/// B stopped a third time gives up: two restart notices, then the marker line first in the
/// give-up, each stop's reason and the ask to free memory outside coreslot, with the refusal code.
/// Mutation: give up after the fourth stop (B waits on).
#[test]
fn a_run_stopped_three_times_gives_up() {
    let s = Scratch::new("thrice");
    s.readings(&calm(0));
    let a = s.start("A", "100M");
    s.ticked("A");
    let b = s.start("B", "100M");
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
    let ask = "` alone, or narrow it; the whole machine ran out of memory (swap nearly full); free memory outside coreslot (close something)\n";
    assert!(block.ends_with(ask), "{block}");
    assert_eq!(a.finish(), 0, "{}", a.stderr());
}
