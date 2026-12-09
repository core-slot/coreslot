//! What the tests of `coreslot run` share: a directory of its own for each test, the built
//! binary's environment with no coreslot context inherited, runs killed and reaped when a test
//! lets go of them, and polling with a deadline. A test signals only the runs it started.
#![allow(dead_code)]

use std::cell::RefCell;
use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use coreslot_core::spec::{HoldName, Label, Pid};
use coreslot_core::store::Store;
use coreslot_core::store::publish::HoldLock;
use coreslot_core::wire::bodies::Hold;
use coreslot_sys::spawn::{Child, Exit};

pub const BIN: &str = env!("CARGO_BIN_EXE_coreslot");
/// How long a test waits for anything before it fails.
pub const BOUND: Duration = Duration::from_secs(25);
/// A restart that needs no calm, and stop rounds with no pause between them.
const NO_PAUSE: &str = "CalmS 0\nPostKillS 0\nDecomp 0\nSwapIns 0\nHasPSI 0\n";

/// A calm machine with `used` MiB of swap in use, and one with no swap room left whose swap use
/// grew to `used`.
pub fn calm(used: u64) -> String {
    format!("{NO_PAUSE}SwapUsedMiB {used}\nSwapFreeMiB 1048576\nVMVolumeFreeMiB 1048576\n")
}
pub fn floor(used: u64) -> String {
    format!("{NO_PAUSE}SwapUsedMiB {used}\nSwapFreeMiB 0\nVMVolumeFreeMiB 0\nMemAvailableMiB 0\n")
}

/// A directory of its own for one test, removed when it ends: the state directory is `state`,
/// the test-hook files are in `hooks`.
pub struct Scratch(pub PathBuf);

impl Scratch {
    /// The directory of the test `name`, new and empty but for `hooks`; each test process has
    /// its own.
    pub fn new(name: &str) -> Scratch {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("coreslot-run-{name}-{pid}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("hooks")).unwrap();
        Scratch(dir)
    }

    pub fn state(&self) -> PathBuf {
        self.0.join("state")
    }

    /// Replaces the machine readings the readings hook gives.
    pub fn readings(&self, text: &str) {
        std::fs::write(self.0.join("hooks/readings"), text).unwrap();
    }

    pub fn store(&self) -> Store {
        Store::open(&self.state()).ok().unwrap()
    }

    /// The environment of a run on this directory: the test's, with no coreslot context.
    pub fn env(&self) -> Vec<(OsString, OsString)> {
        let mut env: Vec<(OsString, OsString)> = std::env::vars_os()
            .filter(|(n, _)| !n.as_bytes().starts_with(b"CORESLOT_"))
            .collect();
        env.push(("CORESLOT_STATE_DIR".into(), self.state().into()));
        env.push(("CORESLOT_TESTHOOK_DIR".into(), self.0.join("hooks").into()));
        env
    }

    /// The built binary with the environment of a run on this directory.
    pub fn command(&self) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.env_clear().envs(self.env());
        cmd
    }

    /// The live hold of `label`, its body as its run last wrote it; a torn read is none.
    pub fn hold_of(&self, label: &str) -> Option<(HoldName, Hold)> {
        self.holds_of(label).into_iter().next()
    }

    /// Every hold of `label` in `holds/`, as [`Scratch::hold_of`] reads one.
    pub fn holds_of(&self, label: &str) -> Vec<(HoldName, Hold)> {
        let dir = std::fs::read_dir(self.state().join("holds"));
        let of = |e: std::fs::DirEntry| {
            let name = HoldName::parse(e.file_name().as_bytes())?;
            let body = Hold::decode(&std::fs::read(e.path()).ok()?, &name).ok()?;
            (body.label.as_bytes() == label.as_bytes()).then_some((name, body))
        };
        dir.into_iter().flatten().flatten().filter_map(of).collect()
    }

    /// How many holds the state directory has.
    pub fn holds(&self) -> usize {
        let holds = std::fs::read_dir(self.state().join("holds"));
        holds.into_iter().flatten().count()
    }

    /// Publishes a hold of 1 MiB labelled `label`, as another client's grant owned by this test
    /// process until the lock goes: its name and its lock.
    pub fn publish_hold(&self, store: &Store, label: &[u8]) -> (HoldName, HoldLock) {
        let (now, pid) = (store.now_ns(), std::process::id());
        let name = HoldName::new(
            now,
            Pid::new(pid.into()).unwrap(),
            0,
            &Label::new(label.to_vec()).unwrap(),
        )
        .unwrap();
        let label = serde_json::to_string(&String::from_utf8_lossy(label)).unwrap();
        let body = format!(
            r#"{{"label":{label},"pid":{pid},"start_ns":{0},"arrival_ns":{0},"need_mib":1,"stops":0,"footprint_mib":0,"d_user_ns":0,"d_sys_ns":0,"d_page_wait_ns":0,"normal_share":0,"sampled_ns":0,"victim":false,"learned":false,"child_exited":false}}"#,
            now.0
        );
        let body = Hold::decode(body.as_bytes(), &name).ok().unwrap();
        let sec = store.enter(BOUND).ok().unwrap();
        sec.publish_hold(&body).ok().unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A run started through `std::process`, its stderr in the file `err`; killed and reaped when
/// the test lets go of it, the file `release`, which ends its command, written first.
pub struct Run {
    pub child: RefCell<std::process::Child>,
    pub err: PathBuf,
    pub release: PathBuf,
}

impl Run {
    /// Its exit code once it has ended within `within`; `None` while it still runs.
    pub fn exited(&self, within: Duration) -> Option<i32> {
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
    pub fn finish(&self) -> i32 {
        std::fs::write(&self.release, "").unwrap();
        self.exited(BOUND).expect("the run did not end")
    }

    pub fn stderr(&self) -> String {
        std::fs::read_to_string(&self.err).unwrap_or_default()
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.release, "");
        let _ = self.child.get_mut().kill();
        let _ = self.child.get_mut().wait();
    }
}

/// A child of the spawn primitive, killed and reaped when the test lets go of it.
pub struct Killed(pub Child);

impl Killed {
    /// Its exit code once it has ended; the test fails after the bound, or when a signal ended it.
    pub fn code(&self) -> i32 {
        let mut exit = None;
        until("the run's end", || {
            exit = self.0.try_reap().unwrap().map(|(e, _)| e);
            exit.is_some()
        });
        match exit {
            Some(Exit::Code(c)) => c,
            other => panic!("the run ended {other:?}"),
        }
    }
}

impl std::ops::Deref for Killed {
    type Target = Child;

    fn deref(&self) -> &Child {
        &self.0
    }
}

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.signal(9);
        let deadline = Instant::now() + BOUND;
        while matches!(self.0.try_reap(), Ok(None)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Polls `cond` every 20 ms until it holds; the test fails after the bound.
pub fn until(what: &str, cond: impl FnMut() -> bool) {
    within(BOUND, what, cond);
}

/// Polls `cond` every 20 ms until it holds; the test fails after `bound`.
pub fn within(bound: Duration, what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + bound;
    while !cond() {
        assert!(Instant::now() < deadline, "no {what} after {bound:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}
