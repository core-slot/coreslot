//! Test hooks for the integration suite: pause points, a wall-clock offset, machine readings, a
//! memory headroom, a Docker socket, the getent substitutes and panic sites. They act only in a
//! build with the `testhooks` feature, which a release build does not enable.

use std::path::PathBuf;

use crate::spec::Mib;

/// The substitutes for the home directory's NSS fallback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GetentHook {
    /// The absolute path of a getent that replaces the system's; `None` keeps the system's.
    pub getent: Option<PathBuf>,
    /// The password-database lookup finds no record for the uid, so that the fallback runs on a
    /// host whose lookup would answer.
    pub passwd_miss: bool,
}

/// Writes each hook twice. With the feature it runs `$body`; without it, it is an empty inline
/// body that answers as if nothing were set. The build without the feature stops environment a
/// repository supplies from pausing, skewing or redirecting a real run; its anchor is this
/// expansion, which that environment cannot move because the hook code is compiled only under a
/// feature the release build does not enable.
macro_rules! hooks {
    ($($(#[$doc:meta])* pub fn $name:ident($($arg:ident: $t:ty),*) $(-> $r:ty)? = $body:expr;)*) => {$(
        $(#[$doc])*
        #[cfg(feature = "testhooks")]
        pub fn $name($($arg: $t),*) $(-> $r)? {
            $body
        }
        $(#[$doc])*
        #[cfg(not(feature = "testhooks"))]
        #[inline(always)]
        pub fn $name($(_: $t),*) $(-> $r)? {
            Default::default()
        }
    )*};
}

hooks! {
    /// Reads the environment and routes the kernel crate's pause points to `point`.
    pub fn install() = imp::install();
    /// Pauses at `name` when the environment lists it, until the test releases it.
    pub fn point(name: &'static str) = imp::hooks().point(name);
    /// The wall-clock offset in nanoseconds: the offset file's, else the environment's, else 0.
    pub fn realtime_offset_ns() -> i64 = imp::hooks().realtime_offset_ns();
    /// The memory headroom that replaces the kernel's.
    pub fn headroom_override() -> Option<Mib> = imp::hooks().headroom_override();
    /// The readings file's number for `name`, a Go field name of the machine readings.
    pub fn reading(name: &str) -> Option<i64> = imp::hooks().reading(name);
    /// The one Docker socket a run under a state directory override may read.
    pub fn docker_socket() -> Option<PathBuf> = imp::hooks().docker_socket.clone();
    /// The getent substitutes, when either is set.
    pub fn getent() -> Option<GetentHook> = imp::hooks().getent.clone();
    /// Panics when `site` is the one the environment names.
    pub fn panic_at(site: &'static str) = imp::hooks().panic_at(site);
    /// A wall-clock offset as the suite writes one, in nanoseconds: Go's `Duration.String()` of
    /// whole seconds (`-1h0m0s`) or a short form of it (`-90s`, `2h`), that is an optional `-`
    /// then `<digits>h`, `<digits>m` and `<digits>s` in that order, each optional but not all.
    /// `None` for any other spelling, and on overflow.
    pub fn parse_go_duration(s: &[u8]) -> Option<i64> = imp::parse_go_duration(s);
}

/// The hooks' environment, read once by the first call:
///
/// - `CORESLOT_TESTHOOK_DIR`: the directory of the pause handshake files and of the two files below.
/// - `CORESLOT_TESTHOOK_PAUSE`: comma-separated names of the points to pause at.
/// - `CORESLOT_TESTHOOK_REALTIME_OFFSET`: a Go duration added to the wall clock.
/// - `<dir>/realtime-offset`: while it exists, its Go duration replaces the variable's; it is
///   re-read whenever its size or mtime changes, so a test steps the wall clock of every running
///   process at once.
/// - `<dir>/readings`: while it exists, its "Name value" lines replace the machine readings of
///   those names, re-read as the offset file is. Besides the readings' Go field names, `CalmS`,
///   `PostKillS` and `TrimWindowS` carry what the suite once set in a configuration file,
///   `TailFloorS` and `TailDefaultS` the reservation window's floor and default, and
///   `FailListing` makes the next N listings fail.
/// - `CORESLOT_TESTHOOK_HEADROOM_MIB`: a decimal number of MiB that replaces the kernel's headroom.
/// - `CORESLOT_TESTHOOK_DOCKER_SOCKET`: the one Docker socket a run under a state directory
///   override may read.
/// - `CORESLOT_TESTHOOK_GETENT`, `CORESLOT_TESTHOOK_PASSWD_MISS`: the getent substitutes.
/// - `CORESLOT_TESTHOOK_PANIC`: the site at which `panic_at` panics.
#[cfg(feature = "testhooks")]
mod imp {
    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, OnceLock, PoisonError};
    use std::time::{Duration, SystemTime};

    use super::{GetentHook, Mib};

    pub(super) const OFFSET_FILE: &str = "realtime-offset";
    pub(super) const READINGS_FILE: &str = "readings";
    const POLL: Duration = Duration::from_millis(100);

    static HOOKS: OnceLock<Hooks> = OnceLock::new();

    pub(super) fn hooks() -> &'static Hooks {
        HOOKS.get_or_init(|| Hooks::from_env(|name| std::env::var_os(name)))
    }

    pub(super) fn install() {
        hooks();
        coreslot_sys::testhook::set(super::point);
    }

    pub(super) struct Hooks {
        dir: Option<PathBuf>,
        pause: Option<OsString>,
        offset: Option<OsString>,
        headroom: Option<OsString>,
        pub(super) docker_socket: Option<PathBuf>,
        pub(super) getent: Option<GetentHook>,
        panic: Option<OsString>,
        offset_file: FileCache<i64>,
        readings_file: FileCache<HashMap<Vec<u8>, i64>>,
    }

    impl Hooks {
        /// The hooks `var` names; an empty variable is an unset one.
        pub(super) fn from_env(var: impl Fn(&str) -> Option<OsString>) -> Hooks {
            let var = |name: &str| var(name).filter(|v| !v.is_empty());
            let getent = var("CORESLOT_TESTHOOK_GETENT").map(PathBuf::from);
            let passwd_miss = var("CORESLOT_TESTHOOK_PASSWD_MISS").is_some();
            Hooks {
                dir: var("CORESLOT_TESTHOOK_DIR").map(PathBuf::from),
                pause: var("CORESLOT_TESTHOOK_PAUSE"),
                offset: var("CORESLOT_TESTHOOK_REALTIME_OFFSET"),
                headroom: var("CORESLOT_TESTHOOK_HEADROOM_MIB"),
                docker_socket: var("CORESLOT_TESTHOOK_DOCKER_SOCKET").map(PathBuf::from),
                getent: (getent.is_some() || passwd_miss).then_some(GetentHook {
                    getent,
                    passwd_miss,
                }),
                panic: var("CORESLOT_TESTHOOK_PANIC"),
                offset_file: FileCache(Mutex::new(None)),
                readings_file: FileCache(Mutex::new(None)),
            }
        }

        /// When the directory is set and `name` is listed: creates `<dir>/<pid>.<name>.reached`
        /// (mode 0600), waits until `<dir>/<pid>.<name>.go` exists, polling every 100 ms, then
        /// removes both.
        pub(super) fn point(&self, name: &str) {
            let (Some(dir), Some(pause)) = (&self.dir, &self.pause) else {
                return;
            };
            if !pause
                .as_bytes()
                .split(|&b| b == b',')
                .any(|p| p == name.as_bytes())
            {
                return;
            }
            let [reached, go] =
                ["reached", "go"].map(|s| dir.join(format!("{}.{name}.{s}", std::process::id())));
            let mut options = fs::OpenOptions::new();
            options.write(true).create(true).truncate(true).mode(0o600);
            if let Err(e) = options.open(&reached) {
                panic!("testhooks: {e}");
            }
            while fs::metadata(&go).is_err() {
                std::thread::sleep(POLL);
            }
            for path in [&reached, &go] {
                if let Err(e) = fs::remove_file(path) {
                    panic!("testhooks: {e}");
                }
            }
        }

        pub(super) fn realtime_offset_ns(&self) -> i64 {
            let file = self.dir.as_ref().map(|dir| dir.join(OFFSET_FILE));
            if let Some(d) = file.and_then(|f| self.offset_file.load(&f, parse_go_duration, |d| *d))
            {
                return d;
            }
            self.offset.as_ref().map_or(0, |v| {
                let d = parse_go_duration(v.as_bytes());
                d.unwrap_or_else(|| {
                    panic!("testhooks: CORESLOT_TESTHOOK_REALTIME_OFFSET: invalid duration {v:?}")
                })
            })
        }

        /// A negative headroom is clamped to none at all, so that admission refuses every need.
        pub(super) fn headroom_override(&self) -> Option<Mib> {
            let v = self.headroom.as_ref()?;
            let n: Option<i64> = std::str::from_utf8(v.as_bytes())
                .ok()
                .and_then(|s| s.parse().ok());
            let n = n.unwrap_or_else(|| {
                panic!("testhooks: CORESLOT_TESTHOOK_HEADROOM_MIB: {v:?} is not a number")
            });
            Some(Mib(u64::try_from(n).unwrap_or(0)))
        }

        pub(super) fn reading(&self, name: &str) -> Option<i64> {
            let path = self.dir.as_ref()?.join(READINGS_FILE);
            self.readings_file.load(&path, parse_readings, |nums| {
                nums.get(name.as_bytes()).copied()
            })?
        }

        pub(super) fn panic_at(&self, site: &str) {
            if self
                .panic
                .as_ref()
                .is_some_and(|p| p.as_bytes() == site.as_bytes())
            {
                panic!("testhooks: panic at {site}");
            }
        }
    }

    /// A hook file's path, mtime and size.
    type FileKey = (PathBuf, SystemTime, u64);

    /// The last parse of a hook file, keyed by its `FileKey`.
    struct FileCache<T>(Mutex<Option<(FileKey, T)>>);

    impl<T> FileCache<T> {
        /// `get` of the parse of the file at `path`, parsed again only when its mtime or size
        /// changed; `None` when it does not exist. A file that does not parse panics.
        fn load<R>(
            &self,
            path: &Path,
            parse: fn(&[u8]) -> Option<T>,
            get: impl FnOnce(&T) -> R,
        ) -> Option<R> {
            let meta = fs::metadata(path).ok()?;
            let key = (path.to_path_buf(), meta.modified().ok()?, meta.len());
            let mut last = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            if last.as_ref().is_none_or(|(k, _)| *k != key) {
                // `None` when the file was removed between the stat and the read.
                let data = fs::read(path).ok()?;
                let Some(v) = parse(data.trim_ascii()) else {
                    panic!("testhooks: {}: malformed", path.display());
                };
                *last = Some((key, v));
            }
            last.as_ref().map(|(_, v)| get(v))
        }
    }

    /// The lines of a readings file, one "name value" each; an empty file holds none.
    fn parse_readings(text: &[u8]) -> Option<HashMap<Vec<u8>, i64>> {
        let mut nums = HashMap::new();
        for line in text.split(|&b| b == b'\n').filter(|_| !text.is_empty()) {
            let mut fields = line
                .split(u8::is_ascii_whitespace)
                .filter(|f| !f.is_empty());
            let (Some(name), Some(value), None) = (fields.next(), fields.next(), fields.next())
            else {
                return None;
            };
            nums.insert(
                name.to_vec(),
                std::str::from_utf8(value).ok()?.parse().ok()?,
            );
        }
        Some(nums)
    }

    pub(super) fn parse_go_duration(s: &[u8]) -> Option<i64> {
        let (neg, mut rest) = match s {
            [b'-', rest @ ..] => (true, rest),
            _ => (false, s),
        };
        let (mut total, mut any) = (0i64, false);
        for (unit, ns) in [
            (b'h', 3_600_000_000_000),
            (b'm', 60_000_000_000),
            (b's', 1_000_000_000),
        ] {
            let n = rest.iter().take_while(|b| b.is_ascii_digit()).count();
            let (digits, after) = rest.split_at(n);
            let (Some(&u), false) = (after.first(), digits.is_empty()) else {
                continue;
            };
            if u == unit {
                let v: i64 = std::str::from_utf8(digits).ok()?.parse().ok()?;
                total = total.checked_add(v.checked_mul(ns)?)?;
                (rest, any) = (after.get(1..)?, true);
            }
        }
        if !any || !rest.is_empty() {
            return None;
        }
        if neg {
            total.checked_neg()
        } else {
            Some(total)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::fs;
    use std::path::PathBuf;
    use std::process::{Child, Command, ExitStatus};
    use std::time::{Duration, Instant};

    const MODE: &str = "CORESLOT_HOOKS_TEST_HELPER";

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("coreslot-hooks-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Waits up to 10 s for `done`, and fails naming `what` when it does not come.
    fn wait(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "{what} not within 10s");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A helper process, killed when a failing test leaves it paused.
    struct Helper(Child);

    impl Drop for Helper {
        fn drop(&mut self) {
            let _ = self.0.kill();
        }
    }

    /// This test executable started again with `MODE` and `vars` set, running only `helper`.
    fn start_helper(vars: &[(&str, &OsStr)]) -> Helper {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "hooks::tests::helper", "--nocapture"])
            .env(MODE, "1");
        Helper(cmd.envs(vars.iter().copied()).spawn().unwrap())
    }

    fn exit(helper: &mut Helper) -> ExitStatus {
        let mut status = None;
        wait("the helper's exit", || {
            status = helper.0.try_wait().unwrap();
            status.is_some()
        });
        status.unwrap()
    }

    /// The helper's body; without `MODE` it does nothing. It installs the hooks, reaches the point
    /// `admit.after-enter` here and `reap.after-wait` in the kernel crate; without the feature it
    /// also checks that every hook answers as if nothing were set.
    #[test]
    fn helper() {
        if std::env::var_os(MODE).is_none() {
            return;
        }
        super::install();
        super::point("admit.after-enter");
        coreslot_sys::testhook::point("reap.after-wait");
        #[cfg(not(feature = "testhooks"))]
        {
            super::panic_at("sampler");
            assert_eq!(super::realtime_offset_ns(), 0);
            assert_eq!(super::headroom_override(), None);
            assert_eq!(super::reading("SwapFreeMiB"), None);
            assert_eq!(super::docker_socket(), None);
            assert_eq!(super::getent(), None);
            assert_eq!(super::parse_go_duration(b"1h"), None);
        }
    }

    /// Without the feature every hook is inert, whatever the environment says.
    /// Mutation: compile the hook bodies into the build without the feature, and the helper
    /// pauses at the listed point.
    #[cfg(not(feature = "testhooks"))]
    #[test]
    fn hooks_are_inert_without_the_feature() {
        let dir = scratch("inert");
        fs::write(dir.join("realtime-offset"), "1h").unwrap();
        fs::write(dir.join("readings"), "SwapFreeMiB 1\n").unwrap();
        let vars = [
            ("CORESLOT_TESTHOOK_DIR", dir.as_os_str()),
            ("CORESLOT_TESTHOOK_PAUSE", "admit.after-enter".as_ref()),
            ("CORESLOT_TESTHOOK_REALTIME_OFFSET", "-5m".as_ref()),
            ("CORESLOT_TESTHOOK_GETENT", "/tmp/fake-getent".as_ref()),
            ("CORESLOT_TESTHOOK_PASSWD_MISS", "1".as_ref()),
            ("CORESLOT_TESTHOOK_HEADROOM_MIB", "4096".as_ref()),
            (
                "CORESLOT_TESTHOOK_DOCKER_SOCKET",
                "/tmp/docker.sock".as_ref(),
            ),
            ("CORESLOT_TESTHOOK_PANIC", "sampler".as_ref()),
        ];
        let status = exit(&mut start_helper(&vars));
        assert!(status.success(), "a hook acted without the feature");
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            2,
            "a point created files"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(feature = "testhooks")]
    mod enabled {
        use std::ffi::{OsStr, OsString};
        use std::fs::{self, File};
        use std::os::unix::fs::PermissionsExt;
        use std::panic::{AssertUnwindSafe, catch_unwind};
        use std::path::Path;
        use std::time::{Duration, SystemTime};

        use super::super::imp::{Hooks, OFFSET_FILE, READINGS_FILE};
        use super::super::{GetentHook, parse_go_duration};
        use super::{exit, scratch, start_helper, wait};

        const S: i64 = 1_000_000_000;
        const H: i64 = 3_600 * S;
        const SEC: Duration = Duration::from_secs(1);

        fn hooks(vars: &[(&str, &str)]) -> Hooks {
            Hooks::from_env(|name| {
                vars.iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, v)| OsString::from(v))
            })
        }

        fn panics<R>(f: impl FnOnce() -> R) -> bool {
            catch_unwind(AssertUnwindSafe(f)).is_err()
        }

        /// Writes `v` with `mtime` at `path` through a rename, as a test steps a hook file.
        fn step(path: &Path, v: &str, mtime: SystemTime) {
            let tmp = path.with_extension("partial");
            fs::write(&tmp, v).unwrap();
            let file = File::options().write(true).open(&tmp).unwrap();
            file.set_modified(mtime).unwrap();
            fs::rename(&tmp, path).unwrap();
        }

        /// A point pauses until the test releases it, a point the environment does not list
        /// returns at once and leaves nothing behind, and a point reached inside the kernel crate
        /// gets there through the installed callback.
        /// Mutation: `install` does not call `testhook::set`, and no `.reached` file appears.
        /// Mutation: write `.reached` with `fs::write`, and its mode is not 0600.
        #[test]
        fn a_point_pauses_until_released_through_the_installed_callback() {
            let dir = scratch("point");
            let pause = OsStr::new("admit.before-enter,reap.after-wait");
            let mut child = start_helper(&[
                ("CORESLOT_TESTHOOK_DIR", dir.as_os_str()),
                ("CORESLOT_TESTHOOK_PAUSE", pause),
            ]);
            let pid = child.0.id();
            let [reached, go] =
                ["reached", "go"].map(|s| dir.join(format!("{pid}.reap.after-wait.{s}")));
            wait("the .reached file", || fs::metadata(&reached).is_ok());
            let entries = fs::read_dir(&dir).unwrap().count();
            assert_eq!(entries, 1, "an unlisted point created files");
            let mode = fs::metadata(&reached).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            std::thread::sleep(Duration::from_millis(300));
            assert!(
                child.0.try_wait().unwrap().is_none(),
                "the point returned before it was released"
            );
            fs::write(&go, b"").unwrap();
            assert!(exit(&mut child).success());
            assert_eq!(
                fs::read_dir(&dir).unwrap().count(),
                0,
                "the handshake files are left"
            );
            fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn realtime_offset_and_getent_enabled() {
            assert_eq!(
                (hooks(&[]).realtime_offset_ns(), hooks(&[]).getent),
                (0, None)
            );
            let fake = "/tmp/fake-getent";
            let h = hooks(&[
                ("CORESLOT_TESTHOOK_REALTIME_OFFSET", "-90s"),
                ("CORESLOT_TESTHOOK_GETENT", fake),
            ]);
            assert_eq!(h.realtime_offset_ns(), -90 * S);
            let want = GetentHook {
                getent: Some(fake.into()),
                passwd_miss: false,
            };
            assert_eq!(h.getent, Some(want));
            let h = hooks(&[("CORESLOT_TESTHOOK_PASSWD_MISS", "1")]);
            assert_eq!(
                h.getent,
                Some(GetentHook {
                    getent: None,
                    passwd_miss: true
                })
            );
        }

        /// The offset file replaces the environment's offset while it exists and is re-read
        /// whenever it changes, so a test can step a running process's wall clock.
        /// Mutation: key the cache on the size alone, and the step to "2h" is not seen.
        #[test]
        fn realtime_offset_file_steps() {
            let dir = scratch("offset");
            let h = hooks(&[
                ("CORESLOT_TESTHOOK_DIR", dir.to_str().unwrap()),
                ("CORESLOT_TESTHOOK_REALTIME_OFFSET", "-90s"),
            ]);
            let (path, t) = (dir.join(OFFSET_FILE), SystemTime::now());
            assert_eq!(
                h.realtime_offset_ns(),
                -90 * S,
                "without the file, the environment's"
            );
            step(&path, "1h\n", t);
            assert_eq!(h.realtime_offset_ns(), H);
            // A step to a value of the same size, distinguished by its mtime alone.
            step(&path, "2h\n", t + SEC);
            assert_eq!(h.realtime_offset_ns(), 2 * H);
            step(&path, "-1h\n", t + 2 * SEC);
            assert_eq!(h.realtime_offset_ns(), -H);
            fs::remove_file(&path).unwrap();
            assert_eq!(h.realtime_offset_ns(), -90 * S, "after the file is removed");
            step(&path, "nonsense", t + 3 * SEC);
            assert!(
                panics(|| h.realtime_offset_ns()),
                "a malformed offset file did not panic"
            );
            fs::remove_dir_all(&dir).unwrap();
        }

        /// The readings file gives its numbers while it exists and is re-read whenever it changes.
        /// Mutation: parse the file once, and the step to 200 is not seen.
        #[test]
        fn readings_file_steps() {
            let dir = scratch("readings");
            let h = hooks(&[("CORESLOT_TESTHOOK_DIR", dir.to_str().unwrap())]);
            let (path, t) = (dir.join(READINGS_FILE), SystemTime::now());
            assert_eq!(h.reading("SwapFreeMiB"), None, "without the file");
            step(&path, "SwapFreeMiB 100\nTrimWindowS -5\n", t);
            let got = (h.reading("SwapFreeMiB"), h.reading("TrimWindowS"));
            assert_eq!(got, (Some(100), Some(-5)));
            step(&path, "SwapFreeMiB 200\nTrimWindowS -5\n", t + SEC);
            assert_eq!(h.reading("SwapFreeMiB"), Some(200));
            step(&path, "SwapFreeMiB x\n", t + 2 * SEC);
            assert!(
                panics(|| h.reading("SwapFreeMiB")),
                "a malformed readings file did not panic"
            );
            fs::remove_dir_all(&dir).unwrap();
        }

        /// What the suite writes: `Duration.String()` of its whole-hour offsets.
        /// Mutation: drop the sign, and the negative rows turn red.
        #[test]
        fn parse_go_duration_reads_what_the_suite_writes() {
            for (s, want) in [
                ("-1h0m0s", -H),
                ("1h0m0s", H),
                ("-2h0m0s", -2 * H),
                ("2h0m0s", 2 * H),
            ] {
                assert_eq!(parse_go_duration(s.as_bytes()), Some(want), "{s}");
            }
            for s in [
                "",
                "-",
                "--1h",
                "0",
                "1.5s",
                "250ms",
                "1d",
                "1s1h",
                "1h ",
                "9223372037s",
            ] {
                assert_eq!(parse_go_duration(s.as_bytes()), None, "{s}");
            }
        }
    }
}
