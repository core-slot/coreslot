//! A run sent to a peer, through the built binary: the home's `coreslot run` waits behind a hold
//! of this test's, and its `ssh` is a stand-in that runs the real `pool-serve` on a second state
//! directory, the peer's, in a process group of its own as a remote one is. The pack, the
//! command's output and verdict, the losses after the pack, the requeues before it, the lease
//! while the pack is built, and staging ahead. Nothing touches the network.
#![cfg(feature = "testhooks")]

#[path = "support/home.rs"]
mod home;

use std::fs::DirBuilder;
use std::os::unix::fs::DirBuilderExt;
use std::time::Duration;

use home::run::{BIN, Scratch};
use home::{ALPHA, ANYWHERE, BOUND, Home, LINE, SETTLE, kill, lines, stdout, until, within};

/// A room of 1000 MiB in a headroom of 4096 MiB, on either side.
const ROOM: &str = "[memory]\nreserve = \"3096M\"\n";
/// A run that has waited 120 s, so that a `ready` passes the confirm test, and needs more than
/// the room: it starts only alone, never here beside the home's hold.
const OLD: [&str; 4] = ["--age", "120000", "--mem", "1500M"];
/// The stand-in `ssh` of `alpha`. Every byte of the session's stdin is appended to `<session>.stdin`
/// on its way to `pool-serve`, by a `tee` that ignores SIGPIPE and reads to the end after
/// `pool-serve` ends; only `pool-serve` holds the session's stdout and stderr, so its exit is the
/// end the home sees, and it runs in a process group of its own, so the home's SIGKILL to ssh's
/// group ends only the `tee`, which closes its stdin. It records its argv, its pid, and
/// `pool-serve`'s pid in `.serve`.
const SSH: &str = r#"#!/bin/sh
d='@SHIM@'
for a; do host=$last; last=$a; done
r="$d/$host.$(ls "$d" | grep -c "^$host\..*\.argv$")"
printf '%s\n' "$@" > "$r.argv"
echo $$ > "$r.pid"
trap '' PIPE
exec 3<&0
tee -a "$r.stdin" <&3 2>/dev/null |
  CORESLOT_STATE_DIR='@PEER@/state' CORESLOT_TESTHOOK_DIR='@PEER@/hooks' SHELL=/bin/sh \
  CORESLOT_TESTHOOK_HEADROOM_MIB=4096 perl -e 'setpgrp; open my $f, ">", shift; print $f "$$\n";
  close $f; exec @ARGV' "$r.serve" '@BIN@' pool-serve &
exec 0<&- 3<&- >/dev/null 2>&1
wait
"#;

/// A home whose label `t` has `needs`, and its peer `alpha`, whose `needs.toml` is `peer_needs`.
fn sent(name: &str, needs: &str, peer_needs: &str) -> (Home, Scratch) {
    let mut h = Home::new(name, &format!("{ALPHA}{ROOM}"), needs, true);
    h.env.push(("CORESLOT_TESTHOOK_HEADROOM_MIB", "4096"));
    let peer = Scratch(h.s.0.join("peer"));
    std::fs::create_dir_all(peer.0.join("hooks")).unwrap();
    DirBuilder::new().mode(0o700).create(peer.state()).unwrap();
    std::fs::write(peer.state().join("config.toml"), ROOM).unwrap();
    std::fs::write(peer.state().join("needs.toml"), peer_needs).unwrap();
    let ssh = SSH.replace("@SHIM@", h.shim.to_str().unwrap());
    let ssh = ssh.replace("@PEER@", peer.0.to_str().unwrap());
    h.script("ssh", &ssh.replace("@BIN@", BIN));
    (h, peer)
}

/// A `git` first on `PATH` that runs `then` before each `pack-objects` it passes on.
fn slow_git(h: &Home, then: &str) {
    let mut real = std::process::Command::new("/bin/sh");
    let real = real.args(["-c", "command -v git"]).output().unwrap();
    let real = String::from_utf8(real.stdout).unwrap();
    let at = |name: &str| h.s.0.join(name).to_str().unwrap().to_owned();
    let then = then.replace("AT", &at(""));
    let git = format!(
        "#!/bin/sh\ncase \" $* \" in *\" pack-objects \"*) {then};; esac\nexec '{}' \"$@\"\n",
        real.trim()
    );
    h.script("git", &git);
}

/// The bytes `alpha`'s session `n` read.
fn read(h: &Home, n: usize) -> String {
    let bytes = std::fs::read(h.shim.join(format!("alpha.{n}.stdin"))).unwrap_or_default();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// How many `go` lines the sessions read.
fn gos(h: &Home) -> usize {
    (0..h.sessions(Some("alpha")))
        .map(|n| read(h, n).matches("\ngo ").count())
        .sum()
}

/// How many sessions were stages: their request says `"stage":true`.
fn stages(h: &Home) -> usize {
    (0..h.sessions(Some("alpha")))
        .filter(|&n| read(h, n).contains("\"stage\":true"))
        .count()
}

/// The id of the peer's ticket of `label`, when it has one.
fn ticket(peer: &Scratch, label: &str) -> Option<String> {
    let out = peer.command().args(["status", "--json"]).output().unwrap();
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
    let tickets = doc["tickets"].as_array().cloned().unwrap_or_default();
    let ours = tickets.into_iter().find(|t| t["label"] == label)?;
    ours["id"].as_str().map(String::from)
}

/// A run whose command is `script`, `$0` the file `arg` of the test's directory.
fn shell(h: &Home, script: &str, arg: &str) -> home::Run {
    let arg = h.marker(arg).0;
    h.wait(
        "t",
        &[&OLD[..], &["--", "/bin/sh", "-c", script, &arg]].concat(),
    )
}

/// The command's own statuses, 75, 69 and 255 included, are the run's here, and the secret-looking
/// name left here is said, an ignored one not. Mutation: requeue on 75, and that run waits again.
#[test]
fn exit_passes_exactly() {
    let (h, _peer) = sent("send-exits", ANYWHERE, "");
    for (name, body) in [
        (".gitignore", ".env.ignored\n"),
        (".env.ignored", ""),
        (".env", ""),
    ] {
        std::fs::write(h.repo().join(name), body).unwrap();
    }
    for n in [0, 1, 75, 69, 255] {
        let run = shell(&h, &format!("exit {n}"), "x");
        assert_eq!(run.exited(BOUND), Some(n), "{}", run.stderr());
        assert!(run.stderr().contains("coreslot: sent to alpha (waited 2m"));
        assert!(
            run.stderr()
                .contains("coreslot: left on this machine: .env\n")
        );
    }
    assert_eq!(gos(&h), 5);
}

/// Output without a final newline, and a mark of another nonce, come back byte for byte.
#[test]
fn bytes_pass_exactly() {
    let (h, _peer) = sent("send-bytes", ANYWHERE, "");
    let forged = "\\n\\036coreslot-pool ffffffffffffffffffffffffffffffff exit=0\\n";
    let script = format!("printf 'a\\n\\nb{forged}z'; printf 'c{forged}' >&2");
    let run = shell(&h, &script, "x");
    assert_eq!(run.exited(BOUND), Some(0), "{}", run.stderr());
    let forged = "\n\x1ecoreslot-pool ffffffffffffffffffffffffffffffff exit=0\n";
    assert_eq!(stdout(&run), format!("a\n\nb{forged}z"));
    let err = run.stderr();
    assert!(err.ends_with(&format!(" here)\nc{forged}")), "{err:?}");
}

/// A command that leaves `sleep 60` holding the session's stderr: the run ends within 2 s of
/// its command. Mutation: wait for ssh's end after the marks.
#[test]
fn lingering_descendant() {
    let (h, _peer) = sent("send-linger", ANYWHERE, "");
    let run = shell(&h, "sleep 60 >&2 & echo $! > \"$0\"; echo done", "pid");
    until("done", || stdout(&run) == "done\n");
    let code = run.exited(Duration::from_secs(2));
    kill(
        "-KILL",
        &std::fs::read_to_string(h.marker("pid").0).unwrap(),
    );
    assert_eq!(code, Some(0), "{}", run.stderr());
}

/// `pool-serve` killed while the command runs: 69 and its line once the session ends, and the
/// command never runs here. Mutation: requeue a session that ended without its marks.
#[test]
fn lost_after_pack_is_69() {
    let (h, _peer) = sent("send-lost", ANYWHERE, "");
    let run = shell(&h, "echo started; sleep 2", "x");
    until("started", || stdout(&run).starts_with("started"));
    assert!(kill("-KILL", &h.record("alpha", 0, "serve")));
    assert_eq!(run.exited(BOUND), Some(69), "{}", run.stderr());
    assert!(run.stderr().contains("coreslot: alpha lost mid-run ("));
    assert_eq!((stdout(&run).as_str(), gos(&h)), ("started\n", 1));
}

/// The peer's `coreslot run` SIGKILLed mid-run: 69 and its line.
#[test]
fn worker_death_is_69() {
    let (h, peer) = sent("send-worker", ANYWHERE, "");
    let run = shell(&h, "echo started; sleep 60", "x");
    until("started", || stdout(&run).starts_with("started"));
    let proxy = peer.hold_of("t").unwrap().1.pid.get().to_string();
    assert!(kill("-KILL", &proxy));
    assert_eq!(run.exited(BOUND), Some(69), "{}", run.stderr());
    let line = "coreslot: coreslot on alpha died mid-run; the command's group was ended there";
    assert!(run.stderr().contains(line), "{}", run.stderr());
}

/// A run without `--restart` whose label is `no_restart`: its request says `no`, and the peer
/// runs it.
#[test]
fn no_restart_flag_sends_no() {
    let needs = "[needs.\"t\"]\nwhere = \"anywhere\"\nno_restart = true\n";
    let (h, _peer) = sent("send-no-restart", needs, "");
    let args = [&["run", "--label", "t"][..], &OLD, &["--", "true"]].concat();
    let run = h.spawn_in(&h.repo(), &args);
    assert_eq!(run.exited(BOUND), Some(0), "{}", run.stderr());
    assert!(read(&h, 0).contains(r#""restart":"no""#), "{}", read(&h, 0));
}

/// SIGINT to the sent run: 130, and the command's group there gone within 7 s.
#[test]
fn sigint_ends_remote_group() {
    let (h, _peer) = sent("send-sigint", ANYWHERE, "");
    let run = shell(&h, "sleep 60 & echo $$ $! > \"$0\"; wait", "pids");
    let pids = || std::fs::read_to_string(h.marker("pids").0).unwrap_or_default();
    until("the command's pids", || {
        pids().split_whitespace().count() == 2
    });
    assert!(kill("-INT", &run.child.borrow().id().to_string()));
    assert_eq!(run.exited(BOUND), Some(130), "{}", run.stderr());
    let gone = || pids().split_whitespace().all(|p| !kill("-0", p));
    within(Duration::from_secs(7), "the group's end", gone);
}

/// The sent run stopped while the peer's wall clock moves 31 s, then continued: 69 and the lease's
/// line.
#[test]
fn caller_stopped_loses_run() {
    let (h, peer) = sent("send-stopped", ANYWHERE, "");
    let run = shell(&h, "echo started; sleep 60", "x");
    until("started", || stdout(&run).starts_with("started"));
    let pid = run.child.borrow().id().to_string();
    assert!(kill("-STOP", &pid));
    std::fs::write(peer.0.join("hooks/realtime-offset"), "31s").unwrap();
    until("the lease's end there", || peer.hold_of("t").is_none());
    assert!(kill("-CONT", &pid));
    assert_eq!(run.exited(BOUND), Some(69), "{}", run.stderr());
    let line = "coreslot: alpha ended the run: no word from this machine for 30 s";
    assert!(run.stderr().contains(line), "{}", run.stderr());
}

/// Past the 60 s a refused peer is backed off for, and the bound.
const BACKED_OFF: Duration = Duration::from_secs(90);

/// A run sent once to seed the peer's store, then a second one whose `go` names that base after
/// the peer lost its store while the proxy waited there behind a hold, with a run `later`
/// published here meanwhile: the second run, its stdout and that later run.
fn refused_once(name: &str) -> (Home, Scratch, home::Run, home::Run) {
    let (h, peer) = sent(name, ANYWHERE, "");
    assert_eq!(h.wait("t", &OLD).exited(BOUND), Some(0));
    let held = peer.publish_hold(&peer.store(), b"holder").1;
    let run = h.wait("t", &[&OLD[..], &["--", "echo", "ran"]].concat());
    until("the proxy's ticket", || ticket(&peer, "t").is_some());
    // Moved out in one step, since a stage may be writing the store: it cannot fail on a write.
    let repos = peer.state().join("pool/repos");
    std::fs::rename(&repos, repos.with_extension("lost")).unwrap();
    let later = h.wait("later", &[]);
    until("the later run's line", || lines(&later) == 1);
    drop(held);
    (h, peer, run, later)
}

/// A `go` refused there: back in the queue ahead of a run published meanwhile, its first arrival
/// kept, and offered again from it once the backoff ends. Mutation: requeue with no arrival, and
/// it is behind that run.
#[test]
fn refused_requeues_at_first_arrival() {
    let (h, _peer, run, _later) = refused_once("send-refused");
    assert_eq!(run.exited(BACKED_OFF), Some(0), "{}", run.stderr());
    let err = run.stderr();
    let second = err.lines().filter(|l| l.starts_with(LINE)).nth(1).unwrap();
    assert!(second.contains(": position 1 "), "{err}");
    let age = |n| read(&h, n).split("\"age_ms\":").nth(1).unwrap()[..6].to_owned();
    assert!(age(2) >= age(1), "{} {}", age(1), age(2));
}

/// A `go` against a base the peer lacks: `refused`, the run back in the queue and offered again
/// once the backoff ends, now with a whole pack, and run there once.
#[test]
fn checkout_failure_requeues() {
    let (h, _peer, run, _later) = refused_once("send-checkout");
    assert_eq!(run.exited(BACKED_OFF), Some(0), "{}", run.stderr());
    let err = run.stderr();
    assert!(err.contains("coreslot: alpha did not take the run; back in the queue here"));
    assert_eq!((stdout(&run).as_str(), gos(&h)), ("ran\n", 3));
}

/// A stage, then the staged file edited, then `go`: the command reads the file as it is at `go`.
#[test]
fn edit_after_stage_runs_new_tree() {
    let (h, peer) = sent("send-edit", ANYWHERE, "");
    let held = peer.publish_hold(&peer.store(), b"holder").1;
    std::fs::write(h.repo().join("f"), "old").unwrap();
    let run = h.wait("t", &[&OLD[..], &["--", "cat", "f"]].concat());
    until("the stage", || read(&h, 1).contains("\npack "));
    until("the stage's end", || {
        !kill("-0", &h.record("alpha", 1, "pid"))
    });
    std::thread::sleep(SETTLE);
    std::fs::write(h.repo().join("f"), "new").unwrap();
    drop(held);
    assert_eq!(run.exited(BOUND), Some(0), "{}", run.stderr());
    assert_eq!(stdout(&run), "new");
}

/// `pack-objects` takes 20 s while the peer's wall clock moves 2 s a second: the lease is fed
/// throughout, one `go`, and the run ends 0. Mutation: start the beat after the pack, and the
/// peer has let go of the session before `go`.
#[test]
fn slow_pack_keeps_lease() {
    let (h, peer) = sent("send-slow-pack", ANYWHERE, "");
    slow_git(&h, "touch 'ATpack-started'; sleep 20; touch 'ATpack-done'");
    let run = h.wait("t", &OLD);
    until("the pack's start", || h.s.0.join("pack-started").exists());
    let mut offset = 0;
    while !h.s.0.join("pack-done").exists() {
        std::thread::sleep(Duration::from_secs(1));
        offset += 1;
        std::fs::write(peer.0.join("hooks/realtime-offset"), format!("{offset}s")).unwrap();
    }
    assert_eq!(run.exited(BOUND), Some(0), "{}", run.stderr());
    assert_eq!(gos(&h), 1);
}

/// `pack-objects` fails after 6 s: the peer's `pool-serve` sees the session end within 1.5 s, no
/// beat keeps it open, and the run says it failed here and goes back to the queue.
#[test]
fn pack_failure_stops_the_beat() {
    let (h, _peer) = sent("send-pack-fails", ANYWHERE, "");
    slow_git(&h, "sleep 6; touch 'ATpack-failed'; exit 1");
    let run = h.wait("t", &OLD);
    until("the pack's failure", || h.s.0.join("pack-failed").exists());
    let serve = h.record("alpha", 0, "serve");
    within(Duration::from_millis(1500), "pool-serve's end", || {
        !kill("-0", &serve)
    });
    let line = "coreslot: the run's snapshot or pack for alpha failed here; back in the queue here";
    until("its line", || run.stderr().contains(line));
}

/// A stage whose `prepare` ran to its stamp there while the proxy waited, then `go`: `prepare` ran
/// once, in the stage, and the command once. Its `prepare` is longer than a pipe holds, fits
/// beside the peer's hold where the run does not, is enqueued there after a pack of 2 s, and
/// prints on stdout and stderr before its mark, as `npm ci` does.
/// Mutations: write the stage's line into its pipe before the stage runs, and it is cut:
/// `prepare` runs at `go` instead; enqueue the stage's `prepare` at the run's age, behind its
/// proxy, and it does not start while the hold lives; give it a stdout or stderr it cannot write,
/// and it fails at its first line.
#[test]
fn staged_run_skips_prepare_end_to_end() {
    let (h, peer) = sent("send-staged", "", "[needs.\"t:prepare\"]\nmem = \"100M\"\n");
    let needs = format!(
        "[needs.\"t\"]\nwhere = \"anywhere\"\nprepare = \"echo out && echo err >&2 && echo >> '{}' # {}\"\n\
         prepare_key = [\"k.lock\"]\n",
        h.marker("prepared").0,
        "x".repeat(100 << 10)
    );
    std::fs::write(h.s.state().join("needs.toml"), needs).unwrap();
    std::fs::write(h.repo().join("k.lock"), "1").unwrap();
    slow_git(&h, "sleep 2");
    let held = peer.publish_hold(&peer.store(), b"holder").1;
    let run = shell(&h, "echo >> \"$0\"", "ran");
    // Ahead of the proxy in the peer's queue, the stage's `prepare` starts beside the hold.
    until("the stage's prepare", || {
        h.marker("prepared").1 == 1 && peer.hold_of("t:prepare").is_none()
    });
    std::thread::sleep(SETTLE);
    drop(held);
    assert_eq!(run.exited(BOUND), Some(0), "{}", run.stderr());
    assert_eq!((h.marker("prepared").1, h.marker("ran").1), (1, 1));
    assert_eq!(stages(&h), 1);
}

/// A peer with room says `ready` with a `prepare` still to run there, 11 s before the confirm
/// test's bar for one: the home declines it and stages there at once. The stage's `prepare`, which
/// prints on stdout and stderr before its mark, runs to its stamp as a run of its own on the peer,
/// the peer's next answer says `prepared`, which passes, and `go` runs no `prepare`. One stage.
/// Mutation: stage only on a peer that said `queued`, and the run is sent unprepared at the bar
/// and `go` runs `prepare`: the peer has no `t:prepare` run.
#[test]
fn ready_peer_staged_and_sent_prepared() {
    let (h, peer) = sent(
        "send-ready-staged",
        "",
        "[needs.\"t:prepare\"]\nmem = \"100M\"\n",
    );
    let needs = format!(
        "[needs.\"t\"]\nwhere = \"anywhere\"\nprepare = \"echo out && echo err >&2 && echo >> '{}'\"\n\
         prepare_key = [\"k.lock\"]\n",
        h.marker("prepared").0
    );
    std::fs::write(h.s.state().join("needs.toml"), needs).unwrap();
    std::fs::write(h.repo().join("k.lock"), "1").unwrap();
    let ran = h.marker("ran").0;
    let script = ["--", "/bin/sh", "-c", "echo >> \"$0\"", &ran];
    let run = h.wait(
        "t",
        &[&["--age", "170000", "--mem", "1500M"][..], &script].concat(),
    );
    assert_eq!(run.exited(BOUND), Some(0), "{}", run.stderr());
    let log = std::fs::read_to_string(peer.state().join("log/runs.jsonl")).unwrap_or_default();
    assert!(log.contains("\"label\":\"t:prepare\""), "{log}");
    assert_eq!((h.marker("prepared").1, h.marker("ran").1), (1, 1));
    assert_eq!(stages(&h), 1);
}

/// The home's `status` as text, and the `sent` of its document.
fn shown(h: &Home) -> (String, serde_json::Value) {
    let out = |args: &[&str]| h.s.command().args(args).output().unwrap().stdout;
    let doc: serde_json::Value = serde_json::from_slice(&out(&["status", "--json"])).unwrap();
    (
        String::from_utf8(out(&["status"])).unwrap(),
        doc["sent"].clone(),
    )
}

/// While its command runs there, until the release file, the run is listed as sent in the home's
/// `status`, as text and in the document; once it has ended, it is not.
#[test]
fn status_lists_sent_while_running() {
    let (h, _peer) = sent("send-status", ANYWHERE, "");
    let run = shell(
        &h,
        "echo started; while [ ! -e \"$0\" ]; do sleep 0.1; done",
        "release",
    );
    until("started", || stdout(&run).starts_with("started"));
    let (text, sent) = shown(&h);
    let line = text.lines().find(|l| l.starts_with("sent: "));
    assert!(line.is_some_and(|l| l.starts_with("sent: t to alpha (") && l.ends_with("s)")));
    let now = i64::try_from(std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos()).unwrap();
    let since = sent[0]["since_ns"].as_i64().unwrap_or(0);
    assert!(now - 60_000_000_000 < since && since <= now, "{sent}");
    let want = serde_json::json!([{"label": "t", "host": "alpha", "since_ns": since}]);
    assert_eq!(sent, want);
    assert_eq!(run.finish(), 0, "{}", run.stderr());
    let (text, sent) = shown(&h);
    assert!(!text.contains("\nsent: "), "{text}");
    assert_eq!(sent, serde_json::json!([]));
    let away = std::fs::read_dir(h.s.state().join("pool/away")).unwrap();
    assert_eq!(away.count(), 0);
}

/// The away file of a run killed while sent, its lock free: `status` does not list it, and the
/// next send removes it. Mutation: never remove one.
#[test]
fn stale_away_removed() {
    let (h, _peer) = sent("send-stale-away", ANYWHERE, "");
    let stale = h.s.state().join("pool/away/1-0");
    std::fs::create_dir_all(stale.parent().unwrap()).unwrap();
    std::fs::write(&stale, r#"{"label":"t","host":"alpha","since_ns":1}"#).unwrap();
    assert_eq!(shown(&h).1, serde_json::json!([]));
    assert_eq!(h.wait("t", &OLD).exited(BOUND), Some(0));
    assert!(!stale.exists());
}

/// A sent run is in the run log of the peer that ran it, never in the home's.
#[test]
fn stats_does_not_count_sent() {
    let (h, peer) = sent("send-stats", ANYWHERE, "");
    assert_eq!(h.wait("t", &OLD).exited(BOUND), Some(0));
    let stats = |s: &Scratch| {
        s.command()
            .args(["stats", "--label", "t"])
            .output()
            .unwrap()
    };
    let none = |s: &Scratch| String::from_utf8_lossy(&stats(s).stdout).contains("no runs recorded");
    until("the peer's run log", || !none(&peer));
    assert!(none(&h.s));
}
