//! The protocol's transitions over one opened state directory (PROTOCOL.md sections 10 to 18):
//! enqueue, waiting and election, cancellation and withdrawal, admission, the verbs, and the
//! decision of a nested run. It never prints, never chooses an exit status and never decides on
//! its own to run outside the budget: its refusals and errors go to the caller.

pub mod cancel;
pub mod classify;
pub mod confirm;
pub mod decide;
pub mod env;
pub mod errors;
pub mod failopen;
pub mod gate;
pub mod grant;
pub mod holder;
pub mod marks;
pub mod nested;
pub mod order;
pub mod report;
pub mod reserve;
pub mod reset;
pub mod start;
pub mod stop;
pub mod ticket;
pub mod trim;
pub mod tunables;
pub mod watchmode;

use std::io::ErrorKind::NotFound;
use std::os::unix::fs::MetadataExt;
use std::sync::{Mutex, PoisonError};

use crate::config::{self, Config, Paths};
use crate::engine::classify::understood;
use crate::engine::errors::Open;
use crate::errors::StateError;
use crate::store::{Count, Store, count};

/// An opened state directory and the files beside it.
pub struct Engine {
    store: Store,
    paths: Paths,
    /// The configuration as last read, with the stamp of the file it was read from.
    config: Mutex<Option<(Stamp, Config)>>,
}

/// What says that `config.toml` changed: its device, inode, mtime and ctime (s and ns each) and
/// size; zeros where none is.
type Stamp = (u64, u64, [i64; 4], u64);

impl Engine {
    /// Opens the state directory `config::paths()` names, creating what is missing of it. A
    /// `FORMAT` of another format is `Open::OtherFormat`; a malformed one is a state error.
    pub fn open() -> Result<Engine, Open> {
        Engine::with_paths(config::paths().map_err(Open::State)?)
    }

    /// Opens the state directory `config::paths()` names for a reader that must leave the
    /// machine as it found it (`status`, `doctor` and the verbs): it creates nothing, not even
    /// the directory, and `None` is a machine where nothing has run. Another format opens too, as
    /// in the reference client: a snapshot reports it, a reset recreates the directory, and every
    /// write refuses it at its section entry (PROTOCOL.md section 15.2).
    pub fn open_read_only() -> Result<Option<Engine>, StateError> {
        let paths = config::paths()?;
        let store = Store::open_read_only(&paths.state_dir)?;
        Ok(store.map(|store| Engine::new(store, paths)))
    }

    pub(crate) fn with_paths(paths: Paths) -> Result<Engine, Open> {
        let store = Store::open(&paths.state_dir).map_err(Open::State)?;
        understood(store.read_format())?;
        Ok(Engine::new(store, paths))
    }

    pub(crate) fn new(store: Store, paths: Paths) -> Engine {
        let config = Mutex::new(None);
        Engine {
            store,
            paths,
            config,
        }
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn paths(&self) -> &Paths {
        &self.paths
    }

    /// The configuration, read again only once its file changed, with this machine's override
    /// of the watchdog's mode applied (PROTOCOL.md section 7.15): every reader of the mode reads
    /// it here. An invalid configuration is a state error, read again at every call.
    pub fn config(&self) -> Result<Config, StateError> {
        let stamp = stamp(&self.paths);
        let mut kept = self.config.lock().unwrap_or_else(PoisonError::into_inner);
        let mut c = match kept.as_ref() {
            Some((s, c)) if Some(*s) == stamp => c.clone(),
            _ => {
                count(Count::Config);
                let c = config::read(&self.paths)?;
                *kept = stamp.map(|s| (s, c.clone()));
                c
            }
        };
        if let Some(mode) = self.store.watch_mode() {
            c.mode = mode;
        }
        Ok(c)
    }
}

/// The stamp of the configuration file of `paths`, through symlinks but under the override, where
/// a symlink is refused; `None` when it cannot be read, and then nothing is kept.
fn stamp(paths: &Paths) -> Option<Stamp> {
    let p = &paths.config_file;
    let m = match paths.config_in_state_dir() {
        true => p.symlink_metadata(),
        false => p.metadata(),
    };
    match m {
        Ok(m) => Some((
            m.dev(),
            m.ino(),
            [m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec()],
            m.size(),
        )),
        Err(e) if e.kind() == NotFound => Some((0, 0, [0; 4], 0)),
        Err(_) => None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub(crate) mod tests {
    use std::ffi::OsStr;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use super::*;
    use crate::config::Mode;
    use crate::store::format::FormatState;
    use crate::store::policy::tests::Scratch;
    use crate::store::section::tests::entered;
    use crate::wire::files::Format;

    const MODE: &str = "CORESLOT_ENGINE_TEST_HELPER";

    /// Runs the helper `what` in a new process of this test executable, with `remove` taken out of
    /// its environment and `vars` set, and returns the lines it printed after `@`. A process of
    /// its own, because the environment and the hooks it reads are process-wide. It is killed
    /// and the test fails when it has not ended within 10 s.
    pub(crate) fn run_helper(what: &str, remove: &[&str], vars: &[(&str, &OsStr)]) -> Vec<String> {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "engine::tests::helper", "--nocapture"]);
        remove.iter().for_each(|name| _ = cmd.env_remove(name));
        cmd.env(MODE, what).envs(vars.iter().copied());
        let mut child = cmd.stdout(Stdio::piped()).spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the helper {what} still runs after 10 s");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "the helper {what} failed: {out:?}");
        let text = String::from_utf8(out.stdout).unwrap();
        let lines = text.lines().filter_map(|l| l.strip_prefix('@'));
        lines.map(str::to_owned).collect()
    }

    /// The helper's body; without `MODE` it does nothing.
    #[test]
    fn helper() {
        let Some(what) = std::env::var_os(MODE) else {
            return;
        };
        if what == "open" {
            match Engine::open() {
                Ok(e) => println!("@open {}", e.store().path().display()),
                Err(Open::OtherFormat(n)) => println!("@other {n}"),
                Err(Open::State(e)) => println!("@state {}", e.text()),
            }
        } else if what == "read-only" {
            let clock = crate::engine::ticket::tests::at(0);
            match Engine::open_read_only() {
                Ok(None) => println!("@nothing has run"),
                Ok(Some(e)) => {
                    let format = e.snapshot(None, clock).map(|s| s.format);
                    let other = matches!(format, Ok(FormatState::Other(9)));
                    let reset = e.reset().is_ok();
                    let ours = matches!(e.store().read_format(), FormatState::Ours);
                    println!("@format 9 shown {other}, reset {reset}, format now ours {ours}");
                }
                Err(e) => println!("@state {}", e.text()),
            }
        } else if what == "tunables" {
            use tunables::{calm_s, post_kill_s, trim_window_s};
            println!("@{} {} {}", calm_s(), post_kill_s(), trim_window_s());
        }
    }

    pub(crate) fn paths_in(s: &Scratch) -> Paths {
        Paths {
            state_dir: s.state(),
            config_file: s.state().join("config.toml"),
            needs_file: s.state().join("needs.toml"),
        }
    }

    /// `open` takes the state directory from `CORESLOT_STATE_DIR` and creates it; another format
    /// is no state error, and a relative directory is one. Mutation: read nothing of `FORMAT`,
    /// and the second line opens.
    #[test]
    fn open_follows_the_override_and_refuses_another_format() {
        let s = Scratch::new();
        let dir = s.state();
        let over = |d: &OsStr| run_helper("open", &[], &[("CORESLOT_STATE_DIR", d)]);
        assert_eq!(over(dir.as_os_str()), [format!("open {}", dir.display())]);
        std::fs::write(dir.join("FORMAT"), Format { n: 9 }.encode()).unwrap();
        assert_eq!(over(dir.as_os_str()), ["other 9"]);
        let relative = r#"state CORESLOT_STATE_DIR="state" is not an absolute path"#;
        assert_eq!(over(OsStr::new("state")), [relative]);
    }

    /// The read-only open creates nothing where nothing has run, and opens a directory of
    /// another format, which its snapshot shows and its reset recreates. Mutations: open with
    /// `Store::open`, and the first row finds the directory created; refuse another format, and
    /// the second row reads a refusal.
    #[test]
    fn the_read_only_open_creates_nothing_and_opens_another_format() {
        let s = Scratch::new();
        let dir = s.state();
        let over = |d: &OsStr| run_helper("read-only", &[], &[("CORESLOT_STATE_DIR", d)]);
        assert_eq!(over(dir.as_os_str()), ["nothing has run"]);
        assert!(
            !dir.exists(),
            "the read-only open created {}",
            dir.display()
        );
        drop(Engine::with_paths(paths_in(&s)).ok().unwrap());
        std::fs::write(dir.join("FORMAT"), Format { n: 9 }.encode()).unwrap();
        let reset = "format 9 shown true, reset true, format now ours true";
        assert_eq!(over(dir.as_os_str()), [reset]);
    }

    /// A read of the configuration reads the file again once it changed, though its size did
    /// not, and applies the mode's override while one is set. Mutations: ignore the override, and
    /// the last two rows read the file's mode; stamp the file by its size alone, and the second
    /// row reads the first's mode.
    #[test]
    fn config_is_read_again_once_changed_with_the_mode_override() {
        let s = Scratch::new();
        let Ok(e) = Engine::with_paths(paths_in(&s)) else {
            panic!("the engine did not open");
        };
        let rows = [
            (Mode::Enforce, None, Mode::Enforce),
            (Mode::Observe, None, Mode::Observe),
            (Mode::Enforce, Some(Mode::Observe), Mode::Observe),
            (Mode::Observe, Some(Mode::Enforce), Mode::Enforce),
        ];
        for (i, (file, over, want)) in rows.into_iter().enumerate() {
            let mode = if file == Mode::Observe {
                "observe"
            } else {
                "enforce"
            };
            let path = &e.paths().config_file;
            std::fs::write(path, format!("[watch]\nmode = \"{mode}\"\n")).unwrap();
            // A clock whose steps are coarser than two writes cannot hide the change.
            let at = std::time::UNIX_EPOCH + Duration::from_secs(1_000 + i as u64);
            std::fs::File::options()
                .write(true)
                .open(path)
                .and_then(|f| f.set_modified(at))
                .unwrap();
            let section = entered(e.store().enter(Duration::from_secs(5)));
            section
                .set_watch_mode(over)
                .unwrap_or_else(|e| panic!("{}", e.text()));
            drop(section);
            let got = e.config().map(|c| c.mode).map_err(|e| e.text());
            assert_eq!(got, Ok(want), "file {file:?}, override {over:?}");
        }
    }
}
