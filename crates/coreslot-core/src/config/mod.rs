//! Where coreslot keeps its state and its configuration, what the configuration says, and the
//! machine's memory (PROTOCOL.md sections 4.1 and 5).
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]

pub mod file;
pub mod paths;

pub use file::{Config, Level, Machine, Mode, Settings, machine, read};
pub use paths::{Paths, paths};

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
pub(crate) mod tests {
    use std::ffi::OsStr;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::atomic::{AtomicU32, Ordering};

    const MODE: &str = "CORESLOT_CONFIG_TEST_HELPER";

    /// A new empty directory of its own for one test.
    pub(crate) fn scratch(tag: &str) -> PathBuf {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let name = format!("coreslot-config-{tag}-{}-{n}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Runs `helper` in a new process of this test executable, with `remove` taken out of its
    /// environment and `vars` set, and returns the lines it printed after `@`, without the `@`.
    /// A process of its own, because the environment and the hooks it reads are process-wide.
    pub(crate) fn run_helper(remove: &[&str], vars: &[(&str, &OsStr)]) -> Vec<String> {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "config::tests::helper", "--nocapture"]);
        remove.iter().for_each(|name| _ = cmd.env_remove(name));
        cmd.env(MODE, "1").envs(vars.iter().copied());
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "the helper failed: {out:?}");
        let text = String::from_utf8(out.stdout).unwrap();
        let lines = text.lines().filter_map(|l| l.strip_prefix('@'));
        lines.map(str::to_owned).collect()
    }

    /// The helper's body; without `MODE` it does nothing. It prints what `paths()` and `machine()`
    /// return.
    #[test]
    fn helper() {
        if std::env::var_os(MODE).is_none() {
            return;
        }
        match super::paths() {
            Ok(p) => {
                let (dir, cfg) = (p.state_dir.display(), p.config_file.display());
                println!("@dir={dir}\n@config={cfg}");
            }
            Err(e) => println!("@error={}", e.text()),
        }
        match super::machine() {
            Ok(m) => println!("@headroom={:?}", m.headroom.map(|h| h.0)),
            Err(e) => println!("@error={}", e.text()),
        }
    }
}
