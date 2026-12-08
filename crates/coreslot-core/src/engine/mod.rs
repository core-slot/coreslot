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
pub mod settings;
pub mod start;
pub mod stop;
pub mod ticket;
pub mod trim;
pub mod tunables;

use crate::config::{self, Config, Paths};
use crate::engine::classify::understood;
use crate::engine::errors::Open;
use crate::errors::StateError;
use crate::store::Store;

/// An opened state directory and the files beside it.
pub struct Engine {
    store: Store,
    paths: Paths,
}

impl Engine {
    /// Opens the state directory `config::paths()` names, creating what is missing of it. A
    /// `FORMAT` of another format is `Open::OtherFormat`; a malformed one is a state error.
    pub fn open() -> Result<Engine, Open> {
        Engine::with_paths(config::paths().map_err(Open::State)?)
    }

    /// Opens the state directory `config::paths()` names for a reader that must leave the
    /// machine as it found it (`status`, `doctor` and the verbs but `memory` with a value, the
    /// one verb that creates the directory): it creates nothing, not even the directory, and
    /// `None` is a machine where nothing has run. Another format opens too, as
    /// in the reference client: a snapshot reports it, a reset recreates the directory, and every
    /// write refuses it at its section entry (PROTOCOL.md section 15.2).
    pub fn open_read_only() -> Result<Option<Engine>, StateError> {
        let paths = config::paths()?;
        let store = Store::open_read_only(&paths.state_dir)?;
        Ok(store.map(|store| Engine { store, paths }))
    }

    pub(crate) fn with_paths(paths: Paths) -> Result<Engine, Open> {
        let store = Store::open(&paths.state_dir).map_err(Open::State)?;
        understood(store.read_format())?;
        Ok(Engine { store, paths })
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn paths(&self) -> &Paths {
        &self.paths
    }

    /// The configuration, read afresh as every attempt reads it, with this machine's settings
    /// applied over it key by key (PROTOCOL.md section 7.15), the values they replace kept in
    /// `configured`: every reader of the mode, the level and the reserve reads them here. An
    /// invalid configuration is a state error whatever the settings say.
    pub fn config(&self) -> Result<Config, StateError> {
        crate::store::count(crate::store::Count::Config);
        let mut c = config::read(&self.paths)?;
        let s = self.store.settings();
        if let Some(mode) = s.watch_mode {
            c.configured.watch_mode = Some(std::mem::replace(&mut c.mode, mode));
        }
        if let Some(level) = s.level {
            c.configured.level = Some(std::mem::replace(&mut c.level, level));
        }
        if let Some(reserve) = s.reserve {
            c.configured.reserve = Some(std::mem::replace(&mut c.reserve_extra, reserve));
        }
        Ok(c)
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
                    let format = e.snapshot(None, || clock).map(|s| s.format);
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

    /// Every read of the configuration reads the file afresh and applies each override of the
    /// settings over the file's value, keeping the file's in `configured`, and only for the keys
    /// overridden. Mutation: fill `configured` with the override's value, and the overridden rows
    /// redden.
    #[test]
    fn config_applies_every_override() {
        use crate::config::{Level, Settings};
        use crate::spec::Mib;
        let s = Scratch::new();
        let Ok(e) = Engine::with_paths(paths_in(&s)) else {
            panic!("the engine did not open");
        };
        let file = "[watch]\nmode = \"enforce\"\n[memory]\nlevel = \"medium\"\nreserve = 1\n";
        std::fs::write(&e.paths().config_file, file).unwrap();
        let over = Settings {
            watch_mode: Some(Mode::Observe),
            level: Some(Level::Light),
            reserve: Some(Mib(4096)),
        };
        let configured = Settings {
            watch_mode: Some(Mode::Enforce),
            level: Some(Level::Medium),
            reserve: Some(Mib(1024)),
        };
        let none = Settings::default();
        let rows: [(Settings, _, Settings); 4] = [
            (none, (Mode::Enforce, Level::Medium, Mib(1024)), none),
            (over, (Mode::Observe, Level::Light, Mib(4096)), configured),
            (
                Settings {
                    level: over.level,
                    ..none
                },
                (Mode::Enforce, Level::Light, Mib(1024)),
                Settings {
                    level: configured.level,
                    ..none
                },
            ),
            (none, (Mode::Enforce, Level::Medium, Mib(1024)), none),
        ];
        for (set, want, was) in rows {
            let section = entered(e.store().enter(Duration::from_secs(5)));
            section
                .update_settings(|s| *s = set)
                .unwrap_or_else(|e| panic!("{}", e.text()));
            drop(section);
            let c = e.config().unwrap_or_else(|e| panic!("{}", e.text()));
            let got = ((c.mode, c.level, c.reserve_extra), c.configured);
            assert_eq!(got, (want, was), "{set:?}");
        }
    }

    /// An invalid configuration stays a state error under a valid override of the very key.
    /// Mutation: take the defaults for an invalid file, and the override makes it valid.
    #[test]
    fn invalid_level_is_a_config_error_under_override() {
        let s = Scratch::new();
        let e = ticket::tests::engine(&s, "[memory]\nlevel = \"huge\"\n");
        std::fs::write(s.state().join("settings"), r#"{"level":"light"}"#).unwrap();
        assert!(e.config().is_err());
    }

    /// A configuration read again with the bytes it was last parsed from is not parsed again;
    /// changed bytes are, even of the same length, and an invalid file is refused at every read.
    /// Mutations: parse at every read, and the second and sixth rows count a parse; key the
    /// parse on the length, and the last row reads the old reserve.
    #[test]
    fn config_is_parsed_once_per_change_of_its_bytes() {
        let s = Scratch::new();
        let e = ticket::tests::engine(&s, "");
        let read = |body: &str| {
            std::fs::write(&e.paths().config_file, body).unwrap();
            let got = e.config().ok().map(|c| c.reserve_extra.0);
            (got, config::file::parses())
        };
        config::file::parses();
        let two = "[memory]\nreserve = \"2G\"\n";
        let (three, bad) = ("[memory]\nreserve = 3\n", "[memory]\nreserve = \"x\"\n");
        assert_eq!(read(two), (Some(2048), 1));
        assert_eq!(read(two), (Some(2048), 0));
        assert_eq!(read(three), (Some(3072), 1));
        assert_eq!(read(bad), (None, 1));
        assert_eq!(read(bad), (None, 1));
        assert_eq!(read(three), (Some(3072), 0));
        assert_eq!(read(two), (Some(2048), 1));
        assert_eq!(read(&two.replace('2', "3")), (Some(3072), 1));
    }
}
