//! A waiting run's offers to the peers of its pool, through the built binary with a canned `ssh`
//! first on `PATH`: who is offered, when sessions open and close, their beats, deadline and
//! backoff, and the environment ssh gets. Every run waits behind a hold of this test's, in a
//! repository of its own, and is killed when its test lets go of it.
#![cfg(feature = "testhooks")]

#[path = "support/home.rs"]
mod home;

use std::collections::BTreeSet;
use std::path::Path;
use std::time::{Duration, Instant};

use home::{ALPHA, ANYWHERE, BOUND, Home, LINE, POOL, SETTLE, kill, lines, settled, until, within};

/// What a run outside git says.
const NOT_GIT: &str = "coreslot: this run stays here: not in a git work tree";
/// What a run says of an invalid `[pool]`.
const BAD_POOL: &str = "coreslot: [pool] in config.toml: [pool] is not a table";
/// A command that lasts until its run is finished or dropped: `$0` is the release file.
const HELD: &str = "while [ ! -e \"$0\" ]; do sleep 0.1; done";
/// A peer's answer that it is eligible.
const OFFER: &str = r#"{"ev":"offer","eligible":true,"missing":[],"bases":[],"prepared":false}"#;
/// A peer's answer that its proxy was admitted there.
const READY: &str = r#"{"ev":"ready","d_s":null,"prepared":false,"forced":false}"#;

/// Without `[pool]` an opted-in run waits as today: no ssh, no `pool/`, nothing said but its
/// notice and its waiting line. Mutation: offer to `where`'s hosts when there is no `[pool]`.
#[test]
fn no_pool_runs_no_ssh() {
    let h = Home::new("no-pool", "", "[needs.\"t\"]\nwhere = [\"alpha\"]\n", true);
    let run = h.wait("t", &[]);
    let err = settled(&run, 1);
    assert_eq!(h.sessions(None), 0, "{err}");
    assert_eq!(err.lines().count(), 2, "{err}");
    assert!(!h.s.state().join("pool").exists());
}

/// A label without `where` is never offered; with it, its first waiting line opens a session to
/// each host. Mutation: read an absent `where` as anywhere, and the plain label is offered.
#[test]
fn where_opts_in() {
    let h = Home::new("where", POOL, ANYWHERE, true);
    let plain = h.wait("plain", &[]);
    settled(&plain, 1);
    assert_eq!(h.sessions(None), 0);
    let run = h.wait("t", &[]);
    let both = || h.sessions(Some("alpha")) == 1 && h.sessions(Some("beta")) == 1;
    until("a session to each host", both);
    assert_eq!(lines(&run), 1, "{}", run.stderr());
}

/// An opted-in run is never offered under `--no-wait`, `--where local`, `--from`, with less than
/// 1 s of `--timeout`, as a container command, which still waits, outside git, with an invalid
/// `[pool]`, which it says once, or in a restart's attempt. Mutation: drop any one of these
/// checks, and its row opens a session.
#[test]
fn never_offers() {
    let h = Home::new("never", POOL, ANYWHERE, true);
    let repo = h.repo();
    let rows: [(&[&str], &Path, Option<&str>); 7] = [
        (&["--no-wait"], &repo, None),
        (&["--where", "local"], &repo, None),
        (&["--from", "examplemac"], &repo, None),
        (&["--timeout", "0.5s"], &repo, None),
        (&["--", "docker", "ps"], &repo, Some(LINE)),
        (&[], &h.s.0, Some(NOT_GIT)),
        (&[], &repo, Some(BAD_POOL)),
    ];
    for (i, (flags, dir, said)) in rows.into_iter().enumerate() {
        if i == 6 {
            std::fs::write(h.s.state().join("config.toml"), "pool = 1\n").unwrap();
        }
        let run = h.wait_in(dir, "t", flags);
        let seen = || lines(&run) == 1 || run.exited(Duration::ZERO).is_some();
        until("the line or the end", seen);
        std::thread::sleep(SETTLE);
        let err = run.stderr();
        assert_eq!(h.sessions(None), 0, "row {i}: {err}");
        if let Some(said) = said {
            assert_eq!(err.matches(said).count(), 1, "row {i}: {err}");
        }
    }

    // A restart: t, admitted beside an older run, is stopped at the floor and waits again.
    let config = format!("[memory]\nreserve = \"3096M\"\n{POOL}");
    let mut r = Home::new("never-restart", &config, ANYWHERE, false);
    r.env.push(("CORESLOT_TESTHOOK_HEADROOM_MIB", "4096"));
    let quiet = "CalmS 0\nPostKillS 0\nDecomp 0\nSwapIns 0\nHasPSI 0\n";
    let roomy = "SwapFreeMiB 1048576\nVMVolumeFreeMiB 1048576\n";
    r.s.readings(&format!("{quiet}{roomy}"));
    let release = r.s.0.join("release");
    let release = release.to_str().unwrap();
    let flags = ["--mem", "300M", "--", "/bin/sh", "-c", HELD, release];
    let start = |label| {
        let run = r.wait(label, &flags);
        until("the run in a sample", || {
            let running = r.s.store().read_watch().holds;
            let ours = r.s.hold_of(label);
            ours.is_some_and(|(name, _)| running.iter().any(|h| h.name == name))
        });
        run
    };
    let (older, run) = (start("a"), start("t"));
    let floor = "SwapUsedMiB 1024\nSwapFreeMiB 0\nVMVolumeFreeMiB 0\nMemAvailableMiB 0\n";
    r.s.readings(&format!("{quiet}{floor}"));
    let err = settled(&run, 1);
    assert_eq!(r.sessions(None), 0, "{err}");
    // Ended here, while the release file exists: a run killed on drop leaves its command polling
    // for a file that the home's removal takes away.
    r.s.readings(&format!("{quiet}{roomy}"));
    older.finish();
    run.finish();
}

/// Offers open only at a line where the run is within the first 8 of its queue: at 9 nothing,
/// once one ahead leaves a session to each host at its next line, and pushed back to 9 the open
/// sessions stay. Mutations: drop the depth check (sessions at 9); close sessions at a line past
/// the depth (EOF at the last line).
#[test]
fn offers_open_only_within_depth() {
    let h = Home::new("depth", POOL, ANYWHERE, true);
    let ahead: Vec<_> = (0..8).map(|_| h.wait("a", &[])).collect();
    until("eight tickets", || h.tickets().len() == 8);
    let run = h.wait("t", &[]);
    until("the line at 9", || run.stderr().contains("position 9 ("));
    std::thread::sleep(SETTLE);
    assert_eq!(h.sessions(None), 0);
    assert!(kill("-INT", &ahead[0].child.borrow().id().to_string()));
    let both = || h.sessions(Some("alpha")) == 1 && h.sessions(Some("beta")) == 1;
    within(Duration::from_secs(40), "a session to each host", both);
    assert!(run.stderr().contains("position 8 ("), "{}", run.stderr());
    let _behind = h.wait("a", &["--age", "3600000"]);
    let again = || run.stderr().matches("position 9 (").count() == 2;
    within(Duration::from_secs(40), "the next line at 9", again);
    std::thread::sleep(SETTLE);
    let eof = |host| h.record(host, 0, "stdin").contains("eof");
    assert!(both() && !eof("alpha") && !eof("beta"));
}

/// An unreachable peer is offered once, then not at the next line, then again at the first line
/// 60 s after. Takes 60 to 92 s. Mutation: no backoff, and the 30 s line opens a second session.
#[test]
fn unreachable_peer_backs_off() {
    let config = "[pool]\nname = \"examplemac\"\n[pool.hosts]\ndown = \"down\"\n";
    let h = Home::new("down", config, ANYWHERE, true);
    let run = h.wait("t", &[]);
    until("the first session", || h.sessions(Some("down")) == 1);
    let first = Instant::now();
    settled(&run, 2);
    assert_eq!(h.sessions(Some("down")), 1);
    let second = || h.sessions(Some("down")) == 2;
    within(Duration::from_secs(70), "the second session", second);
    let took = first.elapsed();
    assert!(took >= Duration::from_secs(59), "{took:?}");
}

/// A peer that does not answer is killed at the offer deadline, and the wait went on stepping
/// meanwhile. Mutation: no deadline, and the shim sleeps on.
#[test]
fn offer_deadline_kills_session() {
    let h = Home::new("deadline", ALPHA, ANYWHERE, true);
    h.set("alpha", "delay", "60");
    let run = h.wait("t", &[]);
    let pid = h.first("alpha", "pid");
    let opened = Instant::now();
    until("the shim's end", || !kill("-0", &pid));
    let took = opened.elapsed();
    let (min, max) = (Duration::from_secs(14), Duration::from_secs(17));
    assert!(took > min && took < max, "{took:?}");
    assert!(h.ticket_age("t") < Duration::from_secs(2));
    assert_eq!(run.exited(Duration::ZERO), None, "{}", run.stderr());
}

/// A peer that lacks a need is named once, its names escaped, and never offered again by this
/// run. Mutation: not marking the host declined, and the 30 s line opens a second session and
/// says it again.
#[test]
fn missing_line_once() {
    let h = Home::new("missing", ALPHA, ANYWHERE, true);
    let answer = r#"{"ev":"offer","eligible":false,"missing":["node","x\u001b[2J"],"bases":[],"prepared":false}"#;
    h.set("alpha", "answer", answer);
    let run = h.wait("t", &[]);
    let want = "coreslot: waiting here; alpha: missing node, x\\x1b[2J\n";
    until("the missing line", || run.stderr().contains(want));
    let err = settled(&run, 2);
    assert_eq!(h.sessions(None), 1, "{err}");
    assert_eq!(err.matches(want).count(), 1, "{err}");
}

/// While the run waits, the session gets an empty line at most 6 s after the last.
/// Mutation: a beat every 10 s.
#[test]
fn beats_every_five_seconds() {
    let h = Home::new("beats", ALPHA, ANYWHERE, true);
    let _run = h.wait("t", &[]);
    h.first("alpha", "req");
    std::thread::sleep(Duration::from_secs(16));
    let stdin = h.record("alpha", 0, "stdin");
    let beat = |l: &str| l.strip_suffix(' ').unwrap().parse::<u64>().unwrap();
    let beats: Vec<u64> = stdin.lines().map(beat).collect();
    assert!(beats.len() >= 3, "{stdin}");
    assert!(beats.windows(2).all(|w| w[1] - w[0] <= 6), "{stdin}");
}

/// A request of 900 KiB to a peer that reads nothing for 3 s does not stop the wait: its ticket
/// is refreshed meanwhile. The peer then reads the whole request before the first beat.
/// Mutation: write the request blocking, and no refresh comes until the peer reads.
#[test]
fn big_request_does_not_block() {
    let needs = format!("{ANYWHERE}prepare = \"{}\"\n", "x".repeat(900 << 10));
    let h = Home::new("big", ALPHA, &needs, true);
    h.set("alpha", "delay", "3");
    let _run = h.wait("t", &[]);
    until("the session", || h.sessions(Some("alpha")) == 1);
    std::thread::sleep(Duration::from_millis(2500));
    assert!(h.ticket_age("t") < Duration::from_millis(1500));
    let early = h.record("alpha", 0, "req");
    assert!(early.is_empty(), "the peer read early");
    let first = h.first("alpha", "stdin");
    let req: serde_json::Value = serde_json::from_str(&h.record("alpha", 0, "req")).unwrap();
    assert_eq!(req["prepare"].as_str().map(str::len), Some(900 << 10));
    assert!(first.lines().next().unwrap().ends_with(' '), "{first}");
}

/// ssh gets only `HOME`, `USER`, `PATH` and `SSH_AUTH_SOCK` of the run's environment, and the
/// options that keep a user's multiplexing out of the session. Mutation: pass the run's
/// environment, and `LANG` and the marker reach the shim.
#[test]
fn ssh_env_is_cleared() {
    let mut h = Home::new("env", ALPHA, ANYWHERE, true);
    h.env = vec![
        ("LANG", "xx_PROBE.UTF-8"),
        ("PROBE_MARK", "1"),
        ("SSH_AUTH_SOCK", "/nowhere/agent"),
        ("USER", "examplemac"),
        ("HOME", "/nowhere"),
    ];
    let _run = h.wait("t", &[]);
    h.first("alpha", "req");
    let recorded = h.record("alpha", 0, "env");
    let shells = ["PWD", "SHLVL", "_", "OLDPWD"];
    let pairs = recorded.lines().filter_map(|l| l.split_once('='));
    let names: BTreeSet<&str> = pairs.map(|p| p.0).filter(|n| !shells.contains(n)).collect();
    let want = BTreeSet::from(["HOME", "PATH", "SSH_AUTH_SOCK", "USER"]);
    assert_eq!(names, want, "{recorded}");
    let argv = h.record("alpha", 0, "argv");
    let has = |arg| argv.lines().any(|a| a == arg);
    assert!(has("ControlPath=none") && has("alpha"), "{argv}");
    assert!(argv.contains("pool-serve"), "{argv}");
}

/// Whether `host`'s first session has ended: its ssh, the shim, is gone.
fn ended(h: &Home, host: &str) -> bool {
    !kill("-0", &h.first(host, "pid"))
}

/// A `ready` that fails the confirm test (the run arrived 1 s ago) closes its session, and the
/// next waiting line offers the run to that peer again. Mutation: decline the peer for the run,
/// and the next line opens no session.
#[test]
fn declined_ready_reoffered_later() {
    let h = Home::new("declined", ALPHA, ANYWHERE, true);
    h.set("alpha", "answer", &format!("{OFFER}\n{READY}"));
    let run = h.wait("t", &[]);
    until("the declined session's end", || ended(&h, "alpha"));
    assert_eq!(lines(&run), 1, "{}", run.stderr());
    let err = settled(&run, 2);
    assert_eq!(h.sessions(Some("alpha")), 2, "{err}");
}

/// A peer whose proxy was cancelled there is not offered the run again, and the run still ends,
/// here. Mutation: re-offer it at a later line as a declined `ready`, and the next line opens a
/// second session.
#[test]
fn withdrawn_stops_offers_to_peer() {
    let mut h = Home::new("withdrawn", ALPHA, ANYWHERE, true);
    let withdrawn = r#"{"ev":"withdrawn","why":"cancelled"}"#;
    h.set("alpha", "answer", &format!("{OFFER}\n{withdrawn}"));
    let run = h.wait("t", &[]);
    let err = settled(&run, 2);
    assert_eq!(h.sessions(Some("alpha")), 1, "{err}");
    assert!(err.contains("alpha: withdrawn: cancelled"), "{err}");
    h.hold = None;
    assert_eq!(run.exited(BOUND), Some(0), "{}", run.stderr());
}

/// SIGINT while two sessions are open ends the run with 130, and both sessions within 1 s.
#[test]
fn interrupt_closes_sessions() {
    let h = Home::new("interrupt", POOL, ANYWHERE, true);
    let run = h.wait("t", &[]);
    h.first("alpha", "req");
    h.first("beta", "req");
    assert!(kill("-INT", &run.child.borrow().id().to_string()));
    let both = || ended(&h, "alpha") && ended(&h, "beta");
    within(Duration::from_secs(1), "both sessions' end", both);
    assert_eq!(run.exited(BOUND), Some(130), "{}", run.stderr());
}

/// One of two peers answers a `ready` that passes the confirm test (the run arrived 120 s ago),
/// after 2 s, and refuses its `go`: the other session ends within 1 s of the grant, and the run,
/// back in the queue, offers to it again under its first `--timeout` end, at least 2 s less.
/// Mutations: leak the other sessions (`mem::forget` instead of drop), and it stays open; count
/// the end from the pool's rebuild, and the second offer has as much time left as the first.
#[test]
fn granted_session_leaves_the_pool() {
    let h = Home::new("granted", POOL, ANYWHERE, true);
    h.set("alpha", "answer", &format!("{OFFER}\n{READY}"));
    h.set("alpha", "delay", "2");
    h.set("alpha", "verdict", "refused");
    let _run = h.wait("t", &["--age", "120000", "--timeout", "600s"]);
    until("the go", || h.record("alpha", 0, "stdin").contains(" go "));
    let other = || ended(&h, "beta");
    within(Duration::from_secs(1), "the other session's end", other);
    let requeued = || !h.record("beta", 1, "req").is_empty();
    until("the offer after the requeue", requeued);
    let left = |n| {
        let req: serde_json::Value = serde_json::from_str(&h.record("beta", n, "req")).unwrap();
        req["timeout_s"].as_u64().unwrap()
    };
    let (first, second) = (left(0), left(1));
    assert!(second + 2 <= first, "{first} {second}");
}
