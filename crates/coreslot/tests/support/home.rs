//! A home for the pool's tests: a state directory with `config.toml` and `needs.toml`, a
//! repository with one commit, a canned `ssh` first on `PATH` that plays the peers, and a hold of
//! this test's that a run of `wait` waits behind until the test lets go of the home. A test file
//! includes it alone, `#[path = "support/home.rs"] mod home;`: it brings `run.rs`.
#![allow(dead_code)]

#[path = "run.rs"]
pub mod run;

use std::cell::RefCell;
use std::fs::{DirEntry, File};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use coreslot_core::store::publish::HoldLock;
pub use run::{BOUND, Run, Scratch, until, within};

/// A peer's answers that it is eligible, and that its proxy was admitted there.
pub const OFFER: &str = r#"{"ev":"offer","missing":[],"bases":[],"prepared":false}"#;
pub const READY: &str = r#"{"ev":"ready","d_s":null,"prepared":false,"forced":false}"#;
/// A pool of the peers `alpha` and `beta`.
pub const POOL: &str =
    "[pool]\nname = \"examplemac\"\n[pool.hosts]\nalpha = \"alpha\"\nbeta = \"beta\"\n";
/// A pool of `alpha` alone.
pub const ALPHA: &str = "[pool]\nname = \"examplemac\"\n[pool.hosts]\nalpha = \"alpha\"\n";
/// The label `t` may be offered to every peer.
pub const ANYWHERE: &str = "[needs.\"t\"]\nwhere = \"anywhere\"\n";
/// What a run's waiting line starts with: one comes every 30 s.
pub const LINE: &str = "coreslot: waiting for mem";
/// Long enough for a run to have stepped a few times past what a test waited for.
pub const SETTLE: Duration = Duration::from_millis(1500);
/// The canned `ssh`: a `/bin/sh` script that plays the peer named by the argument before the
/// remote command. `down` exits 255; `alpha` and `beta` answer the request line with canned lines
/// marked with its nonce, an eligible offer or the JSON lines of `<host>.answer` in `DIR`, the
/// shim's directory, after `<host>.delay` seconds when that file is there; an answer line `sync`
/// waits for the file `<host>.sync` instead. Then they read stdin to its end: after a `go` line,
/// its pack's bytes, then, `<host>.hold` seconds later when that file is there, the end mark and
/// the trailer `exit=0`, or the one `<host>.verdict` holds, which it then removes. Each session
/// records its environment, argv, pid, request, the answer lines it said, and each later stdin
/// line with the second it came, `go` lines included; nothing touches the network.
const SSH: &str = r#"#!/bin/sh
d='DIR'
for a; do host=$last; last=$a; done
r="$d/$host.$(ls "$d" | grep -c "^$host\..*\.argv$")"
env > "$r.env"
printf '%s\n' "$@" > "$r.argv"
echo $$ > "$r.pid"
[ "$host" = down ] && exit 255
[ -f "$d/$host.delay" ] && sleep "$(cat "$d/$host.delay")"
IFS= read -r req || exit 0
printf '%s\n' "$req" > "$r.req"
nonce=$(printf '%s\n' "$req" | sed -n 's/.*"nonce":"\([0-9a-f]*\)".*/\1/p')
answer='{"ev":"offer","missing":[],"bases":[],"prepared":false}'
[ -f "$d/$host.answer" ] && answer=$(cat "$d/$host.answer")
m="$(printf '\036')coreslot-pool $nonce"
printf '%s\n' "$answer" | while IFS= read -r l; do
  [ "$l" != sync ] && printf '%s %s\n' "$m" "$l" | tee -a "$r.said"
  while [ "$l" = sync ] && [ ! -e "$d/$host.sync" ]; do sleep 0.01; done
done
while IFS= read -r line; do
  printf '%s %s\n' "$(date +%s)" "$line" >> "$r.stdin"
  case $line in go\ *)
    dd bs=1 count="${line##* }" >/dev/null 2>&1
    v=exit=0; [ -f "$d/$host.verdict" ] && v=$(cat "$d/$host.verdict") && rm "$d/$host.verdict"
    [ -f "$d/$host.hold" ] && sleep "$(cat "$d/$host.hold")"
    printf '\n%s end\n' "$m"; printf '\n%s %s\n' "$m" "$v" >&2;;
  esac
done
echo eof >> "$r.stdin"
"#;
/// The repository: one empty commit.
const GIT: &str = "git init -q repo && git -C repo -c user.name=t -c user.email=t@example.com \
                   -c commit.gpgsign=false commit -q --allow-empty -m a";

/// The home of one test, removed when the test lets go of it.
pub struct Home {
    pub s: Scratch,
    /// The canned `ssh`'s directory, with the records of its sessions; to play the peers
    /// otherwise, write another `ssh` there.
    pub shim: PathBuf,
    /// Given to every run besides the shim's `PATH`.
    pub env: Vec<(&'static str, &'static str)>,
    /// The hold a run of `wait` waits behind; set to `None`, the run is admitted.
    pub hold: Option<HoldLock>,
}

impl Home {
    /// The home of the test `name` with `config` and `needs`; with `hold`, the hold of 1 MiB
    /// that a run of `wait` waits behind, since its need is more than the machine has.
    pub fn new(name: &str, config: &str, needs: &str, hold: bool) -> Home {
        let s = Scratch::new(name);
        let builder = std::fs::DirBuilder::new().mode(0o700).create(s.state());
        builder.unwrap();
        std::fs::write(s.state().join("config.toml"), config).unwrap();
        std::fs::write(s.state().join("needs.toml"), needs).unwrap();
        let mut git = Command::new("/bin/sh");
        let st = git.args(["-c", GIT]).current_dir(&s.0).status();
        assert!(st.unwrap().success(), "{GIT}");
        let shim = s.0.join("shim");
        std::fs::create_dir_all(&shim).unwrap();
        let hold = hold.then(|| s.publish_hold(&s.store(), b"holder").1);
        let h = Home {
            s,
            shim,
            env: Vec::new(),
            hold,
        };
        h.script("ssh", &SSH.replace("DIR", h.shim.to_str().unwrap()));
        h
    }

    /// Writes the executable `name` in the shim's directory, first on the runs' `PATH`.
    pub fn script(&self, name: &str, text: &str) {
        std::fs::write(self.shim.join(name), text).unwrap();
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(self.shim.join(name), mode).unwrap();
    }

    /// The path of the file `name` in the test's directory, and how many lines it has.
    pub fn marker(&self, name: &str) -> (String, usize) {
        let path = self.s.0.join(name);
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        (path.to_str().unwrap().to_owned(), text.lines().count())
    }

    /// Whether `host`'s session `n` has ended: its ssh, the shim, is gone.
    pub fn ended(&self, host: &str, n: usize) -> bool {
        until("the session's pid", || {
            !self.record(host, n, "pid").is_empty()
        });
        !kill("-0", &self.record(host, n, "pid"))
    }

    pub fn repo(&self) -> PathBuf {
        self.s.0.join("repo")
    }

    /// `coreslot run --restart=yes --mem 999999G --label LABEL FLAGS -- true` in `dir`, with the
    /// shim first on `PATH` and `env` besides: it waits as long as the hold lives. FLAGS that end
    /// in `-- CMD` run CMD instead of `true`, and an option in FLAGS overrides the same one here,
    /// as the last given wins. Every run of the home ends its command when one is dropped.
    pub fn wait_in(&self, dir: &Path, label: &str, flags: &[&str]) -> Run {
        let args = ["run", "--restart=yes", "--mem", "999999G", "--label", label];
        let true_ = if flags.contains(&"--") {
            &[][..]
        } else {
            &["--", "true"]
        };
        self.spawn_in(dir, &[&args[..], flags, true_].concat())
    }

    /// `coreslot ARGS` in `dir`, as [`Home::wait_in`] starts a run; its stdout is read with
    /// [`stdout`].
    pub fn spawn_in(&self, dir: &Path, args: &[&str]) -> Run {
        static RUNS: AtomicU32 = AtomicU32::new(0);
        let n = RUNS.fetch_add(1, Ordering::Relaxed);
        let err = self.s.0.join(format!("stderr-{n}"));
        let release = self.s.0.join("release");
        let mut cmd = self.s.command();
        let path = std::env::var_os("PATH").unwrap_or_default();
        let paths = std::iter::once(self.shim.clone()).chain(std::env::split_paths(&path));
        cmd.env("PATH", std::env::join_paths(paths).unwrap());
        cmd.envs(self.env.iter().copied());
        cmd.args(args).current_dir(dir).stdin(Stdio::null());
        cmd.stdout(File::create(self.s.0.join(format!("stdout-{n}"))).unwrap());
        cmd.stderr(File::create(&err).unwrap());
        Run {
            child: RefCell::new(cmd.spawn().unwrap()),
            err,
            release,
        }
    }

    /// [`Home::wait_in`] the repository.
    pub fn wait(&self, label: &str, flags: &[&str]) -> Run {
        self.wait_in(&self.repo(), label, flags)
    }

    /// Makes `host`'s file `what` (`answer` or `delay`) hold `text`.
    pub fn set(&self, host: &str, what: &str, text: &str) {
        std::fs::write(self.shim.join(format!("{host}.{what}")), text).unwrap();
    }

    /// How many sessions `host` has had; `None` counts every host's.
    pub fn sessions(&self, host: Option<&str>) -> usize {
        let names = std::fs::read_dir(&self.shim).unwrap().flatten();
        let names = names.map(|e| e.file_name().to_string_lossy().into_owned());
        let of = |n: &String| host.is_none_or(|h| n.starts_with(&format!("{h}.")));
        names.filter(|n| n.ends_with(".argv") && of(n)).count()
    }

    /// The record `what` (`env`, `argv`, `pid`, `req`, `said` or `stdin`) of `host`'s session `n`,
    /// counted from 0; empty while there is none.
    pub fn record(&self, host: &str, n: usize, what: &str) -> String {
        std::fs::read_to_string(self.shim.join(format!("{host}.{n}.{what}"))).unwrap_or_default()
    }

    /// How many of `host`'s sessions were stages: their request says `"stage":true`, in this
    /// shim's `req` record or in the `stdin` of a shim that records it whole, a pack's bytes after.
    pub fn stages(&self, host: &str) -> usize {
        let has = |n, what| {
            let (bytes, said) = (
                std::fs::read(self.shim.join(format!("{host}.{n}.{what}"))),
                b"\"stage\":true",
            );
            bytes.is_ok_and(|b| b.windows(said.len()).any(|w| w == said))
        };
        let stage = |n| has(n, "req") || has(n, "stdin");
        (0..self.sessions(Some(host))).filter(|&n| stage(n)).count()
    }

    /// The record `what` of `host`'s first session, once it has one; the test fails after the
    /// bound.
    pub fn first(&self, host: &str, what: &str) -> String {
        until(what, || !self.record(host, 0, what).is_empty());
        self.record(host, 0, what)
    }

    /// How many `go` lines the sessions of every host have received.
    pub fn gos(&self) -> usize {
        let records = std::fs::read_dir(&self.shim).unwrap().flatten();
        let stdin = records.filter(|e| e.file_name().to_string_lossy().ends_with(".stdin"));
        let text = stdin.map(|e| std::fs::read_to_string(e.path()).unwrap_or_default());
        text.map(|t| {
            t.lines()
                .filter(|l| l.split(' ').nth(1) == Some("go"))
                .count()
        })
        .sum()
    }

    /// The tickets in the queue.
    pub fn tickets(&self) -> Vec<DirEntry> {
        let queue = std::fs::read_dir(self.s.state().join("queue"));
        let ticket = |e: &DirEntry| e.file_name().as_encoded_bytes()[0].is_ascii_digit();
        let entries = queue.into_iter().flatten().flatten();
        entries.filter(ticket).collect()
    }

    /// How long ago the ticket of `label` was last refreshed.
    pub fn ticket_age(&self, label: &str) -> Duration {
        let suffix = format!("-{label}");
        let ours = |e: &DirEntry| e.file_name().to_string_lossy().ends_with(&suffix);
        let ticket = self.tickets().into_iter().find(ours);
        let modified = ticket.unwrap().metadata().unwrap().modified().unwrap();
        modified.elapsed().unwrap_or_default()
    }
}

/// What `run` has printed on its stdout.
pub fn stdout(run: &Run) -> String {
    let name = run
        .err
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .replace("stderr", "stdout");
    std::fs::read_to_string(run.err.with_file_name(name)).unwrap_or_default()
}

/// How many waiting lines `run` has printed.
pub fn lines(run: &Run) -> usize {
    run.stderr().matches(LINE).count()
}

/// Its stderr once `run` has printed `n` waiting lines and stepped a while past the last: the
/// first comes within the bound, a later one within 40 s.
pub fn settled(run: &Run, n: usize) -> String {
    let later = Duration::from_secs(40);
    let bound = if n == 1 { BOUND } else { later };
    within(bound, "the waiting lines", || lines(run) == n);
    std::thread::sleep(SETTLE);
    run.stderr()
}

/// `kill SIG -- PID`: whether it found the process. `--` ends the options, so a negative pid names
/// a group: procps before 4.0.5 reads `-<n>` without `--` by its first digit, and kill(-1) is
/// every process of the user.
pub fn kill(sig: &str, pid: &str) -> bool {
    let mut kill = Command::new("/bin/kill");
    kill.args([sig, "--", pid.trim()]).stderr(Stdio::null());
    kill.status().unwrap().success()
}
