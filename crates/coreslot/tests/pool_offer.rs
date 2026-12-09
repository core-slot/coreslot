//! A waiting run's offers to the peers of its pool, through the built binary with a canned `ssh`
//! first on `PATH`: who is offered, when sessions open and close, their beats, deadline and
//! backoff, and the environment ssh gets. Every run waits behind a hold of this test's, in a
//! repository of its own, and is killed when its test lets go of it.
#![cfg(feature = "testhooks")]

#[path = "support/canned_shim.rs"]
mod canned_shim;
#[path = "support/run.rs"]
mod support;

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::fs::File;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime};

use canned_shim::Shim;
use coreslot_core::store::Store;
use coreslot_core::store::publish::HoldLock;
use support::{Run, Scratch, until};

const POOL: &str =
    "[pool]\nname = \"examplemac\"\n[pool.hosts]\nalpha = \"alpha\"\nbeta = \"beta\"\n";
const ALPHA: &str = "[pool]\nname = \"examplemac\"\n[pool.hosts]\nalpha = \"alpha\"\n";
const ANYWHERE: &str = "[needs.\"t\"]\nwhere = \"anywhere\"\n";
const LINE: &str = "coreslot: waiting for mem";
/// Long enough for a run to have stepped a few times past what a test waited for.
const SETTLE: Duration = Duration::from_millis(1500);

/// A home: its state directory with `config.toml` and `needs.toml`, a repository with one
/// commit, the shim, and the hold every run waits behind, when it has one.
struct Home {
    s: Scratch,
    shim: Shim,
    _holder: Option<(Store, HoldLock)>,
}

fn home(name: &str, config: &str, needs: &str, hold: bool) -> Home {
    let s = Scratch::new(name);
    let builder = std::fs::DirBuilder::new().mode(0o700).create(s.state());
    builder.unwrap();
    std::fs::write(s.state().join("config.toml"), config).unwrap();
    std::fs::write(s.state().join("needs.toml"), needs).unwrap();
    let git = |args: &[&str]| {
        let st = Command::new("git").args(args).current_dir(&s.0).status();
        assert!(st.unwrap().success(), "git {args:?}");
    };
    git(&["init", "-q", "repo"]);
    let identity = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
    let commit = [
        "-c",
        "commit.gpgsign=false",
        "-C",
        "repo",
        "commit",
        "-q",
        "--allow-empty",
    ];
    git(&[&identity[..], &commit, &["-m", "a"]].concat());
    let shim = Shim::new(&s.0.join("shim"));
    let holder = hold.then(|| {
        let store = s.store();
        let lock = s.publish_hold(&store, b"holder").1;
        (store, lock)
    });
    Home {
        s,
        shim,
        _holder: holder,
    }
}

impl Home {
    /// `coreslot run ARGS` in `dir`, with the shim first on `PATH` and `env` besides.
    fn start(&self, args: &[&str], dir: &Path, env: &[(&str, &str)]) -> Run {
        static RUNS: AtomicU32 = AtomicU32::new(0);
        let n = RUNS.fetch_add(1, Ordering::Relaxed);
        let (err, release) = (
            self.s.0.join(format!("stderr-{n}")),
            self.s.0.join("release"),
        );
        let mut cmd = self.s.command();
        cmd.env("PATH", self.shim.path()).envs(env.iter().copied());
        cmd.arg("run")
            .args(args)
            .current_dir(dir)
            .stdin(Stdio::null());
        let cmd = cmd
            .stdout(Stdio::null())
            .stderr(File::create(&err).unwrap());
        let child = RefCell::new(cmd.spawn().unwrap());
        Run {
            child,
            err,
            release,
        }
    }

    fn repo(&self) -> PathBuf {
        self.s.0.join("repo")
    }

    /// A run of `label` in the repository that waits as long as the hold lives, with `flags`.
    fn wait(&self, label: &str, flags: &[&str]) -> Run {
        let args = ["--restart=yes", "--mem", "999999G", "--label", label];
        let args = [&args[..], flags, &["--", "true"]].concat();
        self.start(&args, &self.repo(), &[])
    }

    /// How long ago the ticket of `label` was last refreshed.
    fn ticket_age(&self, label: &str) -> Duration {
        let queue = std::fs::read_dir(self.s.state().join("queue"))
            .unwrap()
            .flatten();
        let mut ours = queue.filter(|e| {
            e.file_name()
                .to_string_lossy()
                .ends_with(&format!("-{label}"))
        });
        let modified = ours.next().unwrap().metadata().unwrap().modified().unwrap();
        SystemTime::now()
            .duration_since(modified)
            .unwrap_or_default()
    }
}

/// How many waiting lines `run` has printed.
fn lines(run: &Run) -> usize {
    run.stderr().matches(LINE).count()
}

/// Polls `cond` every 20 ms until it holds; the test fails after `bound`.
fn within(bound: Duration, what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + bound;
    while !cond() {
        assert!(Instant::now() < deadline, "no {what} after {bound:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn alive(pid: &str) -> bool {
    let mut kill = Command::new("/bin/kill");
    kill.args(["-0", pid.trim()]).stderr(Stdio::null());
    kill.status().unwrap().success()
}

/// Without `[pool]` an opted-in run waits as today: no ssh, no `pool/`, nothing said but its
/// notice and its waiting line. Mutation: offer to `where`'s hosts when there is no `[pool]`.
#[test]
fn no_pool_runs_no_ssh() {
    let h = home("no-pool", "", "[needs.\"t\"]\nwhere = [\"alpha\"]\n", true);
    let run = h.wait("t", &[]);
    until("the waiting line", || lines(&run) == 1);
    std::thread::sleep(SETTLE);
    let err = run.stderr();
    assert_eq!(
        (h.shim.sessions(None), err.lines().count()),
        (0, 2),
        "{err}"
    );
    assert!(!h.s.state().join("pool").exists());
}

/// A label without `where` is never offered; with it, its first waiting line opens a session to
/// each host. Mutation: read an absent `where` as anywhere, and the plain label is offered.
#[test]
fn where_opts_in() {
    let h = home("where", POOL, ANYWHERE, true);
    let plain = h.wait("plain", &[]);
    until("the plain waiting line", || lines(&plain) == 1);
    std::thread::sleep(SETTLE);
    assert_eq!(h.shim.sessions(None), 0);
    let run = h.wait("t", &[]);
    until("a session to each host", || {
        h.shim.sessions(Some("alpha")) == 1 && h.shim.sessions(Some("beta")) == 1
    });
    assert_eq!(lines(&run), 1, "{}", run.stderr());
}

/// An opted-in run is never offered under `--no-wait`, `--where local`, `--from`, as a container
/// command, with less than 1 s of `--timeout`, outside git, with an invalid `[pool]`, which it
/// says once, or in a restart's attempt. Mutation: drop any one of these checks, and its row
/// opens a session.
#[test]
fn never_offers() {
    let h = home("never", POOL, ANYWHERE, true);
    let repo = h.repo();
    let rows: [(&[&str], &Path, Option<&str>); 6] = [
        (&["--no-wait"], &repo, None),
        (&["--where", "local"], &repo, None),
        (&["--from", "examplemac"], &repo, None),
        (&["--timeout", "0.5s"], &repo, None),
        (
            &[],
            &h.s.0,
            Some("coreslot: this run stays here: not in a git work tree"),
        ),
        (
            &[],
            &repo,
            Some("coreslot: [pool] in config.toml: [pool] is not a table"),
        ),
    ];
    for (i, (flags, dir, said)) in rows.into_iter().enumerate() {
        if i == 5 {
            std::fs::write(h.s.state().join("config.toml"), "pool = 1\n").unwrap();
        }
        let args = [
            &["--restart=yes", "--mem", "999999G", "--label", "t"][..],
            flags,
        ];
        let run = h.start(&[&args.concat()[..], &["--", "true"]].concat(), dir, &[]);
        until("the line or the end", || {
            lines(&run) == 1 || run.exited(Duration::ZERO).is_some()
        });
        std::thread::sleep(SETTLE);
        let err = run.stderr();
        assert_eq!(h.shim.sessions(None), 0, "row {i}: {err}");
        if let Some(said) = said {
            assert_eq!(err.matches(said).count(), 1, "row {i}: {err}");
        }
    }
    std::fs::write(h.s.state().join("config.toml"), POOL).unwrap();
    let docker = [
        "--restart=yes",
        "--mem",
        "999999G",
        "--label",
        "t",
        "--",
        "docker",
        "ps",
    ];
    let run = h.start(&docker, &repo, &[]);
    until("the docker run's line", || lines(&run) == 1);
    std::thread::sleep(SETTLE);
    assert_eq!(h.shim.sessions(None), 0, "{}", run.stderr());
    drop((run, h));

    // A restart: t, admitted beside an older run, is stopped at the floor and waits again.
    let config = format!("[memory]\nreserve = \"2072M\"\n{POOL}");
    let r = home("never-restart", &config, ANYWHERE, false);
    let quiet = "CalmS 0\nPostKillS 0\nDecomp 0\nSwapIns 0\nHasPSI 0\n";
    r.s.readings(&format!(
        "{quiet}SwapFreeMiB 1048576\nVMVolumeFreeMiB 1048576\n"
    ));
    let wait = "while [ ! -e \"$0\" ]; do sleep 0.1; done";
    let release = r.s.0.join("release");
    let start = |label| {
        let args = [
            "--restart=yes",
            "--mem",
            "300M",
            "--label",
            label,
            "--",
            "/bin/sh",
            "-c",
        ];
        let args = [&args[..], &[wait, release.to_str().unwrap()]].concat();
        let run = r.start(
            &args,
            &r.repo(),
            &[("CORESLOT_TESTHOOK_HEADROOM_MIB", "4096")],
        );
        until("the run in a sample", || {
            let running = r.s.store().read_watch().holds;
            let ours = r.s.hold_of(label);
            ours.is_some_and(|(name, _)| running.iter().any(|h| h.name == name))
        });
        run
    };
    let (_older, run) = (start("a"), start("t"));
    let floor = "SwapUsedMiB 1024\nSwapFreeMiB 0\nVMVolumeFreeMiB 0\nMemAvailableMiB 0\n";
    r.s.readings(&format!("{quiet}{floor}"));
    until("the restart's waiting line", || lines(&run) == 1);
    std::thread::sleep(SETTLE);
    assert_eq!(r.shim.sessions(None), 0, "{}", run.stderr());
}

/// Offers open only at a line where the run is within the first 8 of its queue: at 9 nothing,
/// once one ahead leaves a session to each host at its next line, and pushed back to 9 the open
/// sessions stay. Mutations: drop the depth check (sessions at 9); close sessions at a line past
/// the depth (EOF at the last line).
#[test]
fn offers_open_only_within_depth() {
    let h = home("depth", POOL, ANYWHERE, true);
    let ahead: Vec<Run> = (0..8).map(|_| h.wait("a", &[])).collect();
    let queued = || {
        let names = std::fs::read_dir(h.s.state().join("queue"))
            .into_iter()
            .flatten();
        let tickets = names
            .flatten()
            .filter(|e| e.file_name().as_encoded_bytes()[0].is_ascii_digit());
        tickets.count()
    };
    until("eight tickets", || queued() == 8);
    let run = h.wait("t", &[]);
    until("the line at 9", || run.stderr().contains("position 9 ("));
    std::thread::sleep(SETTLE);
    assert_eq!(h.shim.sessions(None), 0);
    let pid = ahead[0].child.borrow().id().to_string();
    assert!(
        Command::new("/bin/kill")
            .args(["-INT", &pid])
            .status()
            .unwrap()
            .success()
    );
    let both = || h.shim.sessions(Some("alpha")) == 1 && h.shim.sessions(Some("beta")) == 1;
    within(Duration::from_secs(40), "a session to each host", both);
    assert!(run.stderr().contains("position 8 ("), "{}", run.stderr());
    let _behind = h.wait("a", &["--age", "3600000"]);
    let again = || run.stderr().matches("position 9 (").count() == 2;
    within(Duration::from_secs(40), "the next line at 9", again);
    std::thread::sleep(SETTLE);
    let eof = |host| h.shim.record(host, 0, "stdin").contains("eof");
    assert!(both() && !eof("alpha") && !eof("beta"));
}

/// An unreachable peer is offered once, then not at the next line, then again at the first line
/// 60 s after. Takes 60 to 92 s. Mutation: no backoff, and the 30 s line opens a second session.
#[test]
fn unreachable_peer_backs_off() {
    let config = "[pool]\nname = \"examplemac\"\n[pool.hosts]\ndown = \"down\"\n";
    let h = home("down", config, ANYWHERE, true);
    let run = h.wait("t", &[]);
    until("the first session", || h.shim.sessions(Some("down")) == 1);
    let first = Instant::now();
    within(Duration::from_secs(40), "the second line", || {
        lines(&run) == 2
    });
    std::thread::sleep(SETTLE);
    assert_eq!(h.shim.sessions(Some("down")), 1);
    let second = || h.shim.sessions(Some("down")) == 2;
    within(Duration::from_secs(70), "the second session", second);
    assert!(
        first.elapsed() >= Duration::from_secs(59),
        "{:?}",
        first.elapsed()
    );
}

/// A peer that does not answer is killed at the offer deadline, and the wait went on stepping
/// meanwhile. Mutation: no deadline, and the shim sleeps on.
#[test]
fn offer_deadline_kills_session() {
    let h = home("deadline", ALPHA, ANYWHERE, true);
    h.shim.set("alpha", "delay", "60");
    let run = h.wait("t", &[]);
    until("the session", || {
        !h.shim.record("alpha", 0, "pid").is_empty()
    });
    let (opened, pid) = (Instant::now(), h.shim.record("alpha", 0, "pid"));
    within(Duration::from_secs(20), "the shim's end", || !alive(&pid));
    let took = opened.elapsed();
    assert!(
        took > Duration::from_secs(14) && took < Duration::from_secs(17),
        "{took:?}"
    );
    assert!(h.ticket_age("t") < Duration::from_secs(2));
    assert_eq!(run.exited(Duration::ZERO), None, "{}", run.stderr());
}

/// A peer that lacks a need is named once, its names escaped, and never offered again by this
/// run. Mutation: not marking the host declined, and the 30 s line opens a second session and
/// says it again.
#[test]
fn missing_line_once() {
    let h = home("missing", ALPHA, ANYWHERE, true);
    let answer = r#"{"ev":"offer","eligible":false,"missing":["node","x\u001b[2J"],"bases":[],"prepared":false}"#;
    h.shim.set("alpha", "answer", answer);
    let run = h.wait("t", &[]);
    let want = "coreslot: waiting here; alpha: missing node, x\\x1b[2J\n";
    until("the missing line", || run.stderr().contains(want));
    within(Duration::from_secs(40), "the second line", || {
        lines(&run) == 2
    });
    std::thread::sleep(SETTLE);
    let err = run.stderr();
    assert_eq!(
        (h.shim.sessions(None), err.matches(want).count()),
        (1, 1),
        "{err}"
    );
}

/// While the run waits, the session gets an empty line at most 6 s after the last.
/// Mutation: a beat every 10 s.
#[test]
fn beats_every_five_seconds() {
    let h = home("beats", ALPHA, ANYWHERE, true);
    let _run = h.wait("t", &[]);
    until("the request", || {
        !h.shim.record("alpha", 0, "req").is_empty()
    });
    std::thread::sleep(Duration::from_secs(16));
    let stdin = h.shim.record("alpha", 0, "stdin");
    let beats: Vec<u64> = stdin
        .lines()
        .map(|l| l.strip_suffix(' ').unwrap().parse().unwrap())
        .collect();
    assert!(beats.len() >= 3, "{stdin}");
    assert!(beats.windows(2).all(|w| w[1] - w[0] <= 6), "{stdin}");
}

/// A request of 900 KiB to a peer that reads nothing for 3 s does not stop the wait: its ticket
/// is refreshed meanwhile. The peer then reads the whole request before the first beat.
/// Mutation: write the request blocking, and no refresh comes until the peer reads.
#[test]
fn big_request_does_not_block() {
    let prepare = "x".repeat(900 << 10);
    let needs = format!("{ANYWHERE}prepare = \"{prepare}\"\n");
    let h = home("big", ALPHA, &needs, true);
    h.shim.set("alpha", "delay", "3");
    let _run = h.wait("t", &[]);
    until("the session", || h.shim.sessions(Some("alpha")) == 1);
    std::thread::sleep(Duration::from_millis(2500));
    assert!(h.ticket_age("t") < Duration::from_millis(1500));
    assert!(
        h.shim.record("alpha", 0, "req").is_empty(),
        "the peer read early"
    );
    until("the first beat", || {
        !h.shim.record("alpha", 0, "stdin").is_empty()
    });
    let req: serde_json::Value = serde_json::from_str(&h.shim.record("alpha", 0, "req")).unwrap();
    assert_eq!(req["prepare"].as_str().map(str::len), Some(900 << 10));
    let first = h.shim.record("alpha", 0, "stdin");
    assert!(first.lines().next().unwrap().ends_with(' '), "{first}");
}

/// ssh gets only `HOME`, `USER`, `PATH` and `SSH_AUTH_SOCK` of the run's environment, and the
/// options that keep a user's multiplexing out of the session. Mutation: pass the run's
/// environment, and `LANG` and the marker reach the shim.
#[test]
fn ssh_env_is_cleared() {
    let h = home("env", ALPHA, ANYWHERE, true);
    let args = [
        "--restart=yes",
        "--mem",
        "999999G",
        "--label",
        "t",
        "--",
        "true",
    ];
    let env = [
        ("LANG", "xx_PROBE.UTF-8"),
        ("PROBE_MARK", "1"),
        ("SSH_AUTH_SOCK", "/nowhere/agent"),
        ("USER", "examplemac"),
        ("HOME", "/nowhere"),
    ];
    let _run = h.start(&args, &h.repo(), &env);
    until("the request", || {
        !h.shim.record("alpha", 0, "req").is_empty()
    });
    let recorded = h.shim.record("alpha", 0, "env");
    let shells = ["PWD", "SHLVL", "_", "OLDPWD"];
    let names: BTreeSet<&str> = recorded
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|p| p.0)
        .collect();
    let names: Vec<&str> = names.into_iter().filter(|n| !shells.contains(n)).collect();
    assert_eq!(
        names,
        ["HOME", "PATH", "SSH_AUTH_SOCK", "USER"],
        "{recorded}"
    );
    let argv = h.shim.record("alpha", 0, "argv");
    assert!(argv.lines().any(|a| a == "ControlPath=none"), "{argv}");
    assert!(
        argv.lines().any(|a| a == "alpha") && argv.contains("pool-serve"),
        "{argv}"
    );
}
