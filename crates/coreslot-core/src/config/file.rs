//! `config.toml` (PROTOCOL.md section 5.3) and the machine's memory (section 5.1).

use std::cell::RefCell;
use std::ffi::OsStr;
use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use coreslot_sys::fs::{Dir, Kind, OpenHow};

use crate::config::Paths;
use crate::errors::{Op, StateError};
use crate::hooks;
use crate::memsample;
use crate::spec::{Mib, PoolName, parse_size};

/// The memory admission always keeps free beyond every job's need, at every level. Not
/// calibrated: a round value.
pub const MARGIN: Mib = Mib(1024);

/// `[memory] reserve` when absent: the extra kept free on top of the margin and the level's share.
pub const DEFAULT_RESERVE: Mib = Mib(0);

/// A configuration file: the keys that mean anything.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// `[memory] reserve`: the extra on top of the margin and the level's share.
    pub reserve_extra: Mib,
    /// `[memory] level`.
    pub level: Level,
    /// `[watch] mode`.
    pub mode: Mode,
    /// `[telemetry] enabled`: record the wait of every run and a sample of the machine.
    pub telemetry: bool,
    /// For each key this machine's settings override, the configuration's own value; `None`
    /// where the value above is the configuration's.
    pub configured: Settings,
}

/// This machine's runtime overrides of the configuration (PROTOCOL.md section 7.15); `None`
/// where a key is absent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    pub watch_mode: Option<Mode>,
    pub level: Option<Level>,
    pub reserve: Option<Mib>,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            reserve_extra: DEFAULT_RESERVE,
            level: Level::Max,
            mode: Mode::Enforce,
            telemetry: false,
            configured: Settings::default(),
        }
    }
}

impl Config {
    /// What memory admission keeps free beyond every need on a machine of `total`: the margin,
    /// the level's share and the extra, saturating. Every room, bound and admission report reads
    /// it.
    pub fn kept(&self, total: Mib) -> Mib {
        self.floor().saturating_add(self.share(total))
    }

    /// The level's share of `total`, rounded down.
    pub fn share(&self, total: Mib) -> Mib {
        let share = u128::from(total.0) * u128::from(self.level.share_pct()) / 100;
        Mib(u64::try_from(share).unwrap_or(u64::MAX))
    }

    /// What the watchdog defends: the margin and the extra, saturating, never the level's share,
    /// so moving the level never widens a stop round. Only the shortage reads it.
    pub fn floor(&self) -> Mib {
        MARGIN.saturating_add(self.reserve_extra)
    }
}

/// `[memory] level`: the share of the machine's memory admission keeps free besides the margin.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Level {
    #[default]
    Max,
    Medium,
    Light,
}

impl Level {
    /// Each level by its name in the configuration and the settings file.
    pub const ALL: [(&'static str, Level); 3] = [
        ("max", Level::Max),
        ("medium", Level::Medium),
        ("light", Level::Light),
    ];

    /// The level named `name`, which is lower-case.
    pub fn named(name: &str) -> Option<Level> {
        Level::ALL
            .into_iter()
            .find_map(|(n, l)| (n == name).then_some(l))
    }

    pub fn name(self) -> &'static str {
        match self {
            Level::Max => "max",
            Level::Medium => "medium",
            Level::Light => "light",
        }
    }

    /// The percentage of the machine's memory the level keeps free.
    pub fn share_pct(self) -> u64 {
        match self {
            Level::Max => 0,
            Level::Medium => 10,
            Level::Light => 25,
        }
    }
}

/// The watchdog's mode: `Observe` does everything but the stop.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Enforce,
    Observe,
}

/// What admission reads of the machine: its physical memory, and the memory the kernel can hand
/// out without paging anything anonymous out, `None` when that cannot be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Machine {
    pub total: Mib,
    pub headroom: Option<Mib>,
}

/// Reads the configuration afresh. A missing file, a dangling symlink included, is the defaults.
/// The real file is read through symbolic links with no owner or mode check; under the override
/// it is an entry of the state directory and is checked as one. A path that is not a regular file
/// (a directory, a FIFO, a device) is an invalid configuration, found without waiting on it.
/// Every table and key but those of `Config` is ignored; `[memory]` and `[watch]`, when
/// present, must be tables. The bytes this thread parsed last are not parsed again.
pub fn read(paths: &Paths) -> Result<Config, StateError> {
    let path = &paths.config_file;
    let invalid = |detail| StateError::Config {
        path: path.as_os_str().as_bytes().to_vec(),
        detail,
    };
    let data = if paths.config_in_state_dir() {
        read_entry(&paths.state_dir, path)?
    } else {
        read_followed(path).map_err(invalid)?
    };
    match data {
        None => Ok(Config::default()),
        Some(data) => parsed(data).map_err(invalid),
    }
}

thread_local! {
    static PARSED: RefCell<Option<(Vec<u8>, Config)>> = const { RefCell::new(None) };
    #[cfg(test)]
    static PARSES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// `parse`, except that the bytes this thread parsed last are not parsed again: as the parse
/// depends on the bytes alone, their configuration is taken instead.
fn parsed(data: Vec<u8>) -> Result<Config, String> {
    let same = |(bytes, c): &(Vec<u8>, Config)| (*bytes == data).then(|| c.clone());
    if let Some(c) = PARSED.with_borrow(|last| last.as_ref().and_then(same)) {
        return Ok(c);
    }
    let c = parse(&data)?;
    PARSED.set(Some((data, c.clone())));
    Ok(c)
}

/// The machine's memory; the test hook's headroom replaces the kernel's.
pub fn machine() -> Result<Machine, StateError> {
    let total = memsample::mem_total().ok_or_else(|| StateError::Machine {
        detail: "the physical memory cannot be read".into(),
    })?;
    let headroom = hooks::headroom_override().or_else(memsample::headroom);
    Ok(Machine { total, headroom })
}

const READ: OpenHow = OpenHow {
    write: false,
    create_excl: false,
    append: false,
    mode: 0,
};

/// The contents of `file`, opened non-blocking without following a link, once `check` passes
/// its metadata: `None` when nothing was there.
fn contents<E>(
    file: io::Result<File>,
    failed: impl Fn(io::Error) -> E,
    check: impl FnOnce(&Metadata) -> Result<(), E>,
) -> Result<Option<Vec<u8>>, E> {
    let mut file = match file {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        file => file.map_err(&failed)?,
    };
    check(&file.metadata().map_err(&failed)?)?;
    let mut data = Vec::new();
    file.read_to_end(&mut data).map_err(failed)?;
    Ok(Some(data))
}

/// The bytes of the file at `path`, read through symbolic links; `None` when nothing is there.
/// The final path is opened non-blocking and examined before any read.
fn read_followed(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let real = match std::fs::canonicalize(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        real => real.map_err(|e| e.to_string())?,
    };
    let not_regular = || "not a regular file".to_owned();
    let file = match (real.parent(), real.file_name()) {
        (Some(dir), Some(name)) => Dir::open(dir).and_then(|d| d.open_at(name, READ)),
        _ => return Err(not_regular()),
    };
    let regular = |m: &Metadata| m.is_file().then_some(()).ok_or_else(not_regular);
    contents(file, |e| e.to_string(), regular)
}

/// The bytes of `config.toml` in the state directory `dir`, checked as an entry of the layout:
/// a regular file, not a symlink, owned by the user and not group- or world-writable.
///
/// It stops another local user who can write that directory, or one above it, from choosing the
/// reserve or the watch mode; its anchor is the owner and mode `fstat` reads on the file opened
/// here without following a link, which that user cannot move because only the superuser can give
/// a file to another owner and only its owner can change its mode. That user can still remove the
/// file, which reads as the defaults, or link in one of this user's own files.
fn read_entry(dir: &Path, path: &Path) -> Result<Option<Vec<u8>>, StateError> {
    let shown = || path.as_os_str().as_bytes().to_vec();
    let unusable = |e: io::Error| Op::Open.at(path, e);
    let d = match Dir::open(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        d => d.map_err(unusable)?,
    };
    let name = OsStr::new("config.toml");
    if d.stat_at(name)
        .is_ok_and(|st| matches!(st.kind, Kind::Symlink))
    {
        return Err(StateError::Symlink { path: shown() });
    }
    let check = |m: &Metadata| {
        let (path, want, uid, mode) = (shown(), coreslot_sys::fs::real_uid(), m.uid(), m.mode());
        if !m.is_file() {
            let want_dir = false;
            return Err(StateError::WrongType {
                path,
                want_dir,
                mode,
            });
        }
        if uid != want {
            return Err(StateError::WrongOwner { path, uid, want });
        }
        let mode = mode & 0o7777;
        match mode & 0o022 {
            0 => Ok(()),
            _ => Err(StateError::Mode { path, mode }),
        }
    };
    contents(d.open_at(name, READ), unusable, check)
}

/// This thread's parses of a configuration since the last call.
#[cfg(test)]
pub(crate) fn parses() -> u32 {
    PARSES.with(|n| n.replace(0))
}

/// The configuration in `data`, or why it is invalid.
fn parse(data: &[u8]) -> Result<Config, String> {
    #[cfg(test)]
    PARSES.with(|n| n.set(n.get() + 1));
    let text = std::str::from_utf8(data).map_err(|_| "not UTF-8 text".to_owned())?;
    let raw: toml::Table = text.parse().map_err(|e: toml::de::Error| e.to_string())?;
    let mut c = Config::default();
    let memory = table(&raw, "memory")?;
    if let Some(v) = memory.and_then(|t| t.get("reserve")) {
        c.reserve_extra = reserve(v).map_err(|e| format!("[memory] {e}"))?;
    }
    if let Some(v) = memory.and_then(|t| t.get("level")) {
        let level = v.as_str().and_then(Level::named);
        let want = r#"want "max", "medium" or "light""#;
        c.level = level.ok_or_else(|| format!("[memory] level {v}: {want}"))?;
    }
    if let Some(v) = table(&raw, "watch")?.and_then(|t| t.get("mode")) {
        c.mode = match v.as_str() {
            Some("enforce") => Mode::Enforce,
            Some("observe") => Mode::Observe,
            _ => return Err(format!("[watch] mode {v}: want \"enforce\" or \"observe\"")),
        };
    }
    // The switch of an opt-in recorder must not make an admission fail: anything but a boolean
    // in a table reads as off.
    let telemetry = raw.get("telemetry").and_then(toml::Value::as_table);
    let enabled = telemetry.and_then(|t| t.get("enabled"));
    c.telemetry = enabled.and_then(toml::Value::as_bool).unwrap_or(false);
    Ok(c)
}

/// `[pool]`: this machine's name in the pool and the hosts a run may be offered to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pool {
    pub name: PoolName,
    /// Each host's name and what ssh is given, in name order: a tie between hosts goes by name.
    pub hosts: Vec<(PoolName, PoolName)>,
}

/// What a name or a host in `[pool]` must be.
const POOL_NAME: &str = "want a-z, 0-9, '.' and '-', starting with a letter or digit, at most 63";

/// `[pool]` of the configuration, read leniently and only by a run that may be offered: `None`
/// without one, else the pool or why it is invalid, which that run says once before it stays
/// here. It is never a state error, so that a typo cannot make every run fail.
pub fn pool(paths: &Paths) -> Result<Option<Pool>, String> {
    let data = if paths.config_in_state_dir() {
        read_entry(&paths.state_dir, &paths.config_file).map_err(|e| e.text())?
    } else {
        read_followed(&paths.config_file)?
    };
    let Some(data) = data else { return Ok(None) };
    let text = std::str::from_utf8(&data).map_err(|_| "not UTF-8 text".to_owned())?;
    let raw: toml::Table = text.parse().map_err(|e: toml::de::Error| e.to_string())?;
    let Some(pool) = table(&raw, "pool")? else {
        return Ok(None);
    };
    let name = match pool.get("name") {
        Some(v) => v.as_str().and_then(PoolName::new),
        None => coreslot_sys::host::hostname().and_then(|h| default_name(&h)),
    };
    let name = name.ok_or_else(|| format!("name: {POOL_NAME}"))?;
    let hosts = match pool.get("hosts") {
        None => Vec::new(),
        Some(toml::Value::Table(t)) => t.iter().collect(),
        Some(_) => return Err("[pool.hosts] is not a table".into()),
    };
    let host = |(k, v): (&String, &toml::Value)| {
        let pair = PoolName::new(k).zip(v.as_str().and_then(PoolName::new));
        pair.ok_or_else(|| format!("host {k:?} = {v}: {POOL_NAME}"))
    };
    let mut hosts = hosts.into_iter().map(host).collect::<Result<Vec<_>, _>>()?;
    hosts.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
    Ok(Some(Pool { name, hosts }))
}

/// The host name up to its first dot, lower-case, every other character `-`, at most 63 bytes;
/// `None` when that is no pool name.
fn default_name(host: &str) -> Option<PoolName> {
    let short = host
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let keep = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    let name: String = short
        .chars()
        .map(|c| if keep(c) { c } else { '-' })
        .take(63)
        .collect();
    PoolName::new(&name)
}

/// The table `name` of `raw`, which must be a table when present.
fn table<'a>(raw: &'a toml::Table, name: &str) -> Result<Option<&'a toml::Table>, String> {
    match raw.get(name) {
        None => Ok(None),
        Some(toml::Value::Table(t)) => Ok(Some(t)),
        Some(_) => Err(format!("[{name}] is not a table")),
    }
}

/// `reserve`: a size, or an integer of GiB; 0 is allowed.
fn reserve(v: &toml::Value) -> Result<Mib, String> {
    let text = match v {
        toml::Value::String(text) => text.clone(),
        toml::Value::Integer(n) => n.to_string(),
        other => {
            return Err(format!(
                "reserve {other}: want an integer of GiB or a size such as \"768M\""
            ));
        }
    };
    parse_size(text.as_bytes()).ok_or_else(|| {
        format!(
            "reserve: {text:?} is not a size: want a number of GiB, such as 3 or 2.5G, or of \
             MiB, such as 768M"
        )
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;
    use crate::config::tests::scratch;

    /// Paths whose configuration is `<dir>/config.toml`: under the override when `dir` is the
    /// state directory, else the real file beside it.
    fn at(dir: &Path, overridden: bool) -> Paths {
        let state_dir = dir.join(if overridden { "" } else { "state" });
        let state_dir = state_dir.components().collect();
        let (config_file, needs_file) = (dir.join("config.toml"), dir.join("needs.toml"));
        Paths {
            state_dir,
            config_file,
            needs_file,
        }
    }

    /// `read`, failing the test when it has not returned within 3 s: it must not block on a FIFO.
    fn read_within(paths: Paths) -> Result<Config, String> {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || tx.send(read(&paths).map_err(|e| e.text())));
        let got = rx.recv_timeout(Duration::from_secs(3));
        got.expect("read blocks on a file that is not regular")
    }

    /// The real file `<dir>/config.toml` holding `body`, and its directory.
    fn write_config(body: &[u8]) -> (PathBuf, PathBuf) {
        let dir = scratch("cfg");
        fs::write(dir.join("config.toml"), body).unwrap();
        (dir.join("config.toml"), dir)
    }

    fn load(body: &str) -> Result<Config, String> {
        read(&at(&write_config(body.as_bytes()).1, false)).map_err(|e| e.text())
    }

    fn mkfifo(path: &Path) {
        assert!(Command::new("mkfifo").arg(path).status().unwrap().success());
    }

    fn reserve(mib: u64) -> Config {
        let reserve_extra = Mib(mib);
        Config {
            reserve_extra,
            ..Config::default()
        }
    }

    /// An empty or missing file, and every table and key that means nothing, the removed ones
    /// included, read as the defaults.
    /// Mutation: refusing an unknown table, or still reading `[watch] floor`, reddens a row.
    #[test]
    fn unknown_and_removed_keys_are_ignored() {
        let missing = scratch("missing").join("absent");
        assert_eq!(read(&at(&missing, false)).ok(), Some(Config::default()));
        let bodies = [
            "",
            "[nonesuch]\nkey = 1\n",
            "[memory]\nfuture = 3\n",
            "[watch]\nfloor = \"lots\"\ncalm_s = -1\nsample_log = 1\n",
            "[watch]\ntrim_window_s = true\nyellow_points = 0\n",
            "[platform]\nwindows_warning = \"no\"\n",
            "platform = 3\ndocker = 1\n",
            "[docker]\nenabled = 1\n",
        ];
        for body in bodies {
            assert_eq!(load(body), Ok(Config::default()), "{body:?}");
        }
    }

    #[test]
    fn the_three_keys_are_read() {
        let body = "[memory]\nreserve = \"2G\"\nlevel = \"light\"\n[watch]\nmode = \"observe\"\n\
                    [telemetry]\nenabled = true\n[future-table]\nanything = 1\n";
        let (mode, telemetry) = (Mode::Observe, true);
        let want = Config {
            reserve_extra: Mib(2048),
            level: Level::Light,
            mode,
            telemetry,
            ..Config::default()
        };
        assert_eq!(load(body), Ok(want));
        let mode = load("[watch]\nmode = \"enforce\"\n").map(|c| c.mode);
        assert_eq!(mode, Ok(Mode::Enforce));
    }

    /// `reserve` is a size or an integer of GiB; 0 is allowed.
    /// Mutations: refusing 0, or reading an integer as MiB, reddens a row.
    #[test]
    fn reserve_is_a_size() {
        let sizes = [("\"768M\"", 768), ("2", 2048), ("\"1.5G\"", 1536), ("0", 0)];
        for (body, mib) in sizes.into_iter().chain([("\"0M\"", 0)]) {
            let got = load(&format!("[memory]\nreserve = {body}\n"));
            assert_eq!(got, Ok(reserve(mib)), "{body}");
        }
        for body in [
            "\"-2\"", "-2", "true", "4.5", "\"9GB\"", "\"lots\"", "1234567",
        ] {
            let got = load(&format!("[memory]\nreserve = {body}\n"));
            assert!(got.is_err(), "reserve = {body} accepted");
        }
    }

    /// An invalid configuration is a state error naming the file.
    /// Mutation: reading a `[watch]` that is no table as the defaults reddens "watch = 1".
    #[test]
    fn invalid_files_are_state_errors() {
        let bodies: [&[u8]; 8] = [
            b"[memory\nreserve = 1\n",
            b"[memory]\nreserve = 1\nreserve = 2\n",
            b"[memory]\nreserve = 2.5\n",
            b"memory = 3\n",
            b"watch = 1\n",
            b"[watch]\nmode = \"kill\"\n",
            b"[watch]\nmode = 1\n",
            b"[memory]\nreserve = \"\xff\"\n",
        ];
        for body in bodies {
            let (path, dir) = write_config(body);
            let err = read(&at(&dir, false)).err().map(|e| e.text());
            let want = format!("configuration {}: ", path.display());
            let err = err.unwrap_or_default();
            assert!(err.starts_with(&want), "{err}");
        }
    }

    /// The messages a person reads for `[memory]` and `[watch] mode`.
    #[test]
    fn messages() {
        let size = "want a number of GiB, such as 3 or 2.5G, or of MiB, such as 768M";
        let cases = [
            ("memory = 3", "[memory] is not a table".into()),
            (
                "[memory]\nreserve = \"no\"",
                format!("[memory] reserve: \"no\" is not a size: {size}"),
            ),
            (
                "[watch]\nmode = \"kill\"",
                r#"[watch] mode "kill": want "enforce" or "observe""#.into(),
            ),
        ];
        for (body, want) in cases {
            assert_eq!(parse(body.as_bytes()), Err(want), "{body:?}");
        }
    }

    /// `[telemetry] enabled` switches the recorder; anything that is no table, or an enabled that
    /// is no boolean, reads as off and is no error.
    /// Mutation: returning a message for a wrong type reddens the last two rows.
    #[test]
    fn telemetry_is_lenient() {
        let cases = [
            ("[telemetry]\nenabled = true\n", true),
            ("[telemetry]\nenabled = false\n", false),
            ("[telemetry]\n", false),
            ("[telemetry]\nenabled = \"yes\"\n", false),
            ("telemetry = 1\n", false),
        ];
        for (body, on) in cases {
            assert_eq!(load(body).map(|c| c.telemetry), Ok(on), "{body:?}");
        }
    }

    /// The real file is read through symbolic links; a dangling one is a missing file; a FIFO,
    /// behind a link or not, and a directory are invalid, found without blocking.
    /// Mutation: reading with a plain blocking open hangs on the FIFO and reddens it.
    #[test]
    fn the_real_file_follows_links_and_refuses_special_files() {
        let (dir, real) = (scratch("special"), scratch("real"));
        let (cfg, paths) = (dir.join("config.toml"), at(&dir, false));
        fs::write(real.join("x"), "[memory]\nreserve = \"384M\"\n").unwrap();
        symlink(real.join("x"), &cfg).unwrap();
        assert_eq!(read_within(paths.clone()), Ok(reserve(384)));
        fs::remove_file(&cfg).unwrap();
        symlink(real.join("nowhere"), &cfg).unwrap();
        assert_eq!(read_within(paths.clone()), Ok(Config::default()));
        mkfifo(&real.join("fifo"));
        fs::create_dir(real.join("dir")).unwrap();
        for target in ["fifo", "dir"] {
            fs::remove_file(&cfg).unwrap();
            symlink(real.join(target), &cfg).unwrap();
            let err = read_within(paths.clone()).unwrap_err();
            assert!(err.ends_with(": not a regular file"), "{target}: {err}");
        }
        fs::remove_file(&cfg).unwrap();
        mkfifo(&cfg);
        let err = read_within(paths).unwrap_err();
        assert!(err.ends_with(": not a regular file"), "{err}");
    }

    /// Under the override `config.toml` is an entry of the layout: a symlink, another type and a
    /// mode open to group or others are state errors, found without blocking; a regular 0600
    /// file is read and a missing one is the defaults. The owner check needs a second user.
    /// Mutations: following the link reddens "is a symlink"; dropping the 0o022 check reddens the
    /// mode.
    #[test]
    fn the_overridden_file_is_checked_as_a_layout_entry() {
        let dir = scratch("override");
        let (cfg, paths) = (dir.join("config.toml"), at(&dir, true));
        assert_eq!(read_within(paths.clone()), Ok(Config::default()));
        fs::write(&cfg, "[memory]\nreserve = \"512M\"\n").unwrap();
        fs::set_permissions(&cfg, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_within(paths.clone()), Ok(reserve(512)));
        fs::set_permissions(&cfg, fs::Permissions::from_mode(0o620)).unwrap();
        let err = read_within(paths.clone()).unwrap_err();
        assert!(
            err.ends_with("is group- or world-writable (mode 0620)"),
            "{err}"
        );

        fs::rename(&cfg, dir.join("real.toml")).unwrap();
        symlink(dir.join("real.toml"), &cfg).unwrap();
        let err = read_within(paths.clone()).unwrap_err();
        assert_eq!(err, format!("{} is a symlink", cfg.display()));
        fs::remove_file(&cfg).unwrap();
        mkfifo(&cfg);
        let err = read_within(paths.clone()).unwrap_err();
        assert_eq!(
            err,
            format!("{} is not a regular file (p---------)", cfg.display())
        );
        fs::remove_file(&cfg).unwrap();
        fs::create_dir(&cfg).unwrap();
        let err = err.replace("(p", "(d");
        assert_eq!(read_within(paths).unwrap_err(), err);
    }

    /// `level` is one of three lower-case names, `max` when absent.
    /// Mutation: matching the name without case reddens the "Max" row.
    #[test]
    fn level_values() {
        for (name, level) in Level::ALL {
            let got = load(&format!("[memory]\nlevel = \"{name}\"\n")).map(|c| c.level);
            assert_eq!(got, Ok(level), "{name}");
        }
        assert_eq!(load("[memory]\n").map(|c| c.level), Ok(Level::Max));
        for body in ["\"Max\"", "\"huge\"", "3"] {
            let err = parse(format!("[memory]\nlevel = {body}\n").as_bytes()).unwrap_err();
            assert!(err.starts_with("[memory] level "), "{body}: {err}");
        }
    }

    /// `reserve` is the extra on top of the margin and the share: absent, it is 0.
    /// Mutation: keeping `DEFAULT_RESERVE` at 1024 reddens the absent row.
    #[test]
    fn reserve_is_extra() {
        let extra = |body: &str| load(body).map(|c| c.reserve_extra);
        assert_eq!(extra("[memory]\nreserve = 4\n"), Ok(Mib(4096)));
        assert_eq!(extra(""), Ok(Mib(0)));
    }

    /// The memory kept free: the margin, the level's share of the machine, and the extra.
    /// Mutation: dropping the share from `kept` reddens the medium row.
    #[test]
    fn kept_per_level() {
        let total = Mib(32768);
        for extra in [0, 4096] {
            for (level, share) in [(Level::Max, 0), (Level::Medium, 3276), (Level::Light, 8192)] {
                let c = Config {
                    level,
                    reserve_extra: Mib(extra),
                    ..Config::default()
                };
                assert_eq!(
                    c.kept(total),
                    Mib(1024 + share + extra),
                    "{level:?} {extra}"
                );
                assert_eq!(c.share(total), Mib(share), "{level:?}");
            }
        }
    }

    /// With nothing configured admission keeps today's 1 GiB free.
    /// Mutation: a margin of 0 reddens it.
    #[test]
    fn defaults_keep_today() {
        assert_eq!(Config::default().kept(Mib(16384)), Mib(1024));
    }

    /// An extra above anything saturates instead of overflowing.
    #[test]
    fn kept_saturates() {
        let c = Config {
            level: Level::Light,
            reserve_extra: Mib(u64::MAX),
            ..Config::default()
        };
        assert_eq!(
            (c.kept(Mib(u64::MAX)), c.floor()),
            (Mib(u64::MAX), Mib(u64::MAX))
        );
    }

    /// The watchdog's floor is the margin and the extra at every level: the share never enters it.
    /// Mutation: adding the level's share percentage to `floor` reddens the medium row.
    #[test]
    fn short_ignores_the_level() {
        let total = Mib(16384);
        for (_, level) in Level::ALL {
            let c = Config {
                level,
                reserve_extra: Mib(512),
                ..Config::default()
            };
            assert_eq!(c.floor(), Mib(1536), "{level:?}");
        }
        let light = Config {
            level: Level::Light,
            reserve_extra: Mib(512),
            ..Config::default()
        };
        assert_eq!(light.kept(total), Mib(1536 + 4096));
    }

    /// `[pool]` reads leniently: nothing without it; its name and its hosts in name order; a
    /// table that is none, a host that is no name and a bad name each an error string, while the
    /// configuration still reads. Mutation: skipping the hosts' value check reddens `alpha = 1`.
    #[test]
    fn pool_config_is_lenient() {
        let read_pool = |body: &str| pool(&at(&write_config(body.as_bytes()).1, false));
        assert_eq!(read_pool(""), Ok(None));
        assert_eq!(read_pool("[memory]\nlevel = \"max\"\n"), Ok(None));
        let body = "[pool]\nname = \"examplemac\"\n[pool.hosts]\nbeta = \"beta.local\"\nalpha = \"alpha\"\n";
        let got = read_pool(body).unwrap().unwrap();
        let hosts: Vec<_> = got
            .hosts
            .iter()
            .map(|(n, h)| (n.as_str(), h.as_str()))
            .collect();
        assert_eq!(got.name.as_str(), "examplemac");
        assert_eq!(hosts, [("alpha", "alpha"), ("beta", "beta.local")]);
        for body in [
            "pool = 1",
            "[pool]\nhosts = 1",
            "[pool]\nname = \"examplemac\"\n[pool.hosts]\nalpha = 1",
            "[pool]\nname = \"Example Mac\"",
            "[pool]\nname = \"examplemac\"\n[pool.hosts]\n\"-x\" = \"alpha\"",
            "[pool]\nname = \"examplemac\"\n[pool.hosts]\nalpha = \"-oProxyCommand=x\"",
        ] {
            assert!(read_pool(body).is_err(), "{body}");
            assert!(load(body).is_ok(), "{body}");
        }
    }

    /// The default name is the host name up to its first dot, lower-case, every other character
    /// `-`, at most 63 bytes; none when that is no pool name. Mutation: keeping the domain
    /// reddens the first row.
    #[test]
    fn the_default_name_is_the_short_host_name() {
        let long = "a".repeat(70);
        let rows = [
            ("Example_Mac.local", Some("example-mac")),
            ("examplemac", Some("examplemac")),
            (long.as_str(), Some(&long[..63])),
            ("-lead.local", None),
            ("", None),
        ];
        for (host, want) in rows {
            let got = default_name(host);
            assert_eq!(got.as_ref().map(PoolName::as_str), want, "{host}");
        }
    }

    #[test]
    fn machine_reads_the_physical_memory() {
        assert!(machine().ok().unwrap().total > Mib(0));
    }

    /// The headroom hook replaces the kernel's headroom.
    /// Mutation: ignoring the hook reddens it.
    #[cfg(feature = "testhooks")]
    #[test]
    fn the_headroom_hook_replaces_the_kernels() {
        let hook = ("CORESLOT_TESTHOOK_HEADROOM_MIB", OsStr::new("4321"));
        let got = crate::config::tests::run_helper(&[], &[hook]);
        assert_eq!(got.last().unwrap(), "headroom=Some(4321)");
    }
}
