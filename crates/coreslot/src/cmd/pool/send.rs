//! The granted run sent: its snapshot and pack, then the command's output and verdict.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, BufRead, PipeWriter, Read, Seek, Write};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::Thread;
use std::time::{Duration, Instant, SystemTime};

use coreslot_core::config;
use coreslot_core::engine::report::SentRun;
use coreslot_core::spec::{Label, PoolName, Untrusted};
use coreslot_core::wire::escape::escape_human;
use coreslot_sys::event::{Event, EventLoop};
use coreslot_sys::spawn::{Captured, Exit, Input, Output, capture, set_nonblocking};
use serde::Deserialize;

use super::caller::{BEAT_EVERY, Session, drain, ssh_command};
use super::corner::fnv1a;
use super::wire::{LINE_MAX, OfferRequest, StreamFilter, Verdict, go_line, nonce, valid_commit};
use crate::cmd::run::label::repo_name;
use crate::cmd::run::signals;
use crate::cmd::run::wait::Taken;
use crate::exit::{ExitStatus, Io};
use crate::support::RealClock;
use crate::text::duration_text;

/// The longest the sendability check's `git` may take, in all.
const GIT_DEADLINE: Duration = Duration::from_secs(2);
/// The longest one `git` building a snapshot or a pack may take.
const BUILD_DEADLINE: Duration = Duration::from_secs(600);
/// More than any line git prints here.
const GIT_MAX: usize = 64 << 10;
/// The secret-looking names a snapshot leaves out, at any depth.
const SECRETS: [&str; 7] = [
    ".env*", ".npmrc", ".netrc", "*.pem", "*.key", "id_*", "*.p12",
];
/// A file this old in `out/` is a killed run's.
const STALE: Duration = Duration::from_secs(3600);
/// Whether this run has named the files its snapshots leave here.
static LEFT_SAID: AtomicBool = AtomicBool::new(false);
/// A pack over this many bytes is named in the `sent to` line, since untracked files travel unless
/// ignored: this repository packs to about 8 MB, with its build directory unignored to 124 MB.
const BIG_PACK: u64 = 50_000_000;
/// The snapshot's identity and date: one tree on one `HEAD` is one commit.
const IDENTITY: [(&str, &str); 6] = [
    ("GIT_AUTHOR_NAME", "coreslot"),
    ("GIT_AUTHOR_EMAIL", "coreslot@localhost"),
    ("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z"),
    ("GIT_COMMITTER_NAME", "coreslot"),
    ("GIT_COMMITTER_EMAIL", "coreslot@localhost"),
    ("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z"),
];

/// The caller's working tree as a commit on top of its `HEAD`, the directory's prefix in it, and
/// the untracked files it left here.
pub struct Snapshot {
    pub commit: String,
    pub left_out: Vec<String>,
}

/// Why a run cannot go to another machine, which it says once before it stays here.
#[derive(Clone, Copy, Debug)]
pub struct NotSendable(pub &'static str);

/// The repository id of the work tree at `dir`, and `dir`'s prefix in it: the repository's name
/// in the pool name grammar, `-`, and the first 12 hex of its oldest root commit, which linked
/// worktrees share. A tree another machine could not rebuild without credentials or history is
/// not sendable: outside a work tree, shallow, an unborn `HEAD`, submodules or LFS at the top.
pub fn repo_id(dir: &Path) -> Result<(String, String), NotSendable> {
    let end = Instant::now() + GIT_DEADLINE;
    let flags = [
        "--is-shallow-repository",
        "--show-toplevel",
        "--show-prefix",
        "--git-common-dir",
    ];
    let parsed = git(
        dir,
        &[&["rev-parse"][..], &flags, &["--verify", "HEAD"]].concat(),
        end,
    );
    let parsed = parsed.ok_or(NotSendable("not in a git work tree with a commit"))?;
    let [shallow, top, prefix, common, _head] = parsed.lines().collect::<Vec<_>>()[..] else {
        return Err(NotSendable("not in a git work tree with a commit"));
    };
    if shallow != "false" {
        return Err(NotSendable("a shallow repository"));
    }
    let top = Path::new(top);
    if top.join(".gitmodules").exists() {
        return Err(NotSendable("submodules at the top of the repository"));
    }
    let attributes = std::fs::read_to_string(top.join(".gitattributes")).unwrap_or_default();
    if attributes.contains("filter=lfs") {
        return Err(NotSendable("an LFS filter at the top of the repository"));
    }
    let roots = git(dir, &["rev-list", "--max-parents=0", "HEAD"], end);
    let root = roots
        .as_deref()
        .and_then(|r| r.lines().last())
        .and_then(|r| r.get(..12));
    let root = root.ok_or(NotSendable("its history cannot be read"))?;
    let name = repo_name(dir, common.as_bytes()).unwrap_or_default();
    let name = String::from_utf8_lossy(&name).to_ascii_lowercase();
    let keep = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '-';
    let name: String = name
        .chars()
        .map(|c| if keep(c) { c } else { '-' })
        .collect();
    // A pool name starts with a letter or a digit, and the id is at most 63 bytes.
    let name: String = name
        .trim_start_matches(['.', '-'])
        .chars()
        .take(50)
        .collect();
    let id = if name.is_empty() {
        root.to_owned()
    } else {
        format!("{name}-{root}")
    };
    Ok((id, prefix.to_owned()))
}

/// The working tree at `dir` as a commit on `HEAD`, built through a copy of the index in
/// `corner/out/`, removed after; ignored files and the secret-looking names stay here. The user's
/// index, stash and `HEAD` are untouched. Not sendable as [`repo_id`] says, or when git fails.
pub fn snapshot(dir: &Path, corner: &Path) -> Result<Snapshot, NotSendable> {
    repo_id(dir)?;
    let failed = NotSendable("its snapshot could not be made");
    let end = Instant::now() + BUILD_DEADLINE;
    let real = git(dir, &["rev-parse", "--git-path", "index"], end).ok_or(failed)?;
    let out = out_dir(corner).map_err(|_| failed)?;
    let index = out.join(format!("{}.index", std::process::id()));
    if let Err(e) = fs::copy(dir.join(real.trim_end()), &index) {
        // Without an index yet, `add` starts from none.
        (e.kind() == io::ErrorKind::NotFound)
            .then_some(())
            .ok_or(failed)?;
    }
    let env = [("GIT_INDEX_FILE", index.as_os_str())];
    // Secret-name filter: warns, never refuses; adversary, an honest unignored secret file;
    // anchor, this temporary index; a committed secret passes it.
    let names = SECRETS.map(|name| format!(":(top,glob)**/{name}"));
    let excludes = SECRETS.map(|name| format!(":(top,exclude,glob)**/{name}"));
    let add = [
        &["add", "-A", "--", ":/"][..],
        &excludes.each_ref().map(String::as_str),
    ];
    let others = "ls-files -z --others --exclude-standard --full-name --";
    let others: Vec<_> = others.split(' ').collect();
    let others = [&others[..], &names.each_ref().map(String::as_str)];
    let built = git_with(dir, &add.concat(), &env, end)
        .and_then(|_| git_with(dir, &others.concat(), &env, end))
        .zip(git_with(dir, &["write-tree"], &env, end));
    let _ = fs::remove_file(&index);
    let (left_out, tree) = built.ok_or(failed)?;
    let identity = IDENTITY.map(|(name, value)| (name, OsStr::new(value)));
    let args = format!(
        "commit-tree --no-gpg-sign {} -p HEAD -m coreslot",
        tree.trim_end()
    );
    let args: Vec<_> = args.split(' ').collect();
    let commit = git_with(dir, &args, &identity, end).ok_or(failed)?;
    Ok(Snapshot {
        commit: commit.trim_end().to_owned(),
        left_out: left_out.split_terminator('\0').map(String::from).collect(),
    })
}

/// A thin pack of `commit` without what the `bases` this repository has hold, in an unlinked
/// file in `corner/out/`, at its start, and its length: 0 when `commit` is a base.
pub fn pack(dir: &Path, corner: &Path, commit: &str, bases: &[String]) -> io::Result<(File, u64)> {
    let mut file = unlinked(&out_dir(corner)?)?;
    if bases.iter().any(|b| b == commit) {
        return Ok((file, 0));
    }
    let end = Instant::now() + BUILD_DEADLINE;
    // Peer to home: a base that is no commit id never reaches git as an option.
    let known = bases.iter().filter(|b| valid_commit(b));
    let known =
        known.filter(|b| git(dir, &["cat-file", "-e", &format!("{b}^{{commit}}")], end).is_some());
    let revs: String = known.map(|b| format!("^{b}\n")).collect();
    let revs = format!("{commit}\n{revs}");
    let args = ["pack-objects", "--revs", "--thin", "--stdout", "-q"];
    let (input, output) = (Input::Bytes(revs.as_bytes()), Output::Fd(file.as_fd()));
    let out = run_git(dir, &args, &[], (input, output), end)?;
    if out.exit != Exit::Code(0) {
        return Err(io::Error::other(
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ));
    }
    let n = file.stream_position()?;
    file.rewind()?;
    Ok((file, n))
}

/// The `prepare` key of the label of `class` in the work tree at `dir`: 64 hex of the class and
/// the blob ids `git hash-object` gives `files`, paths from the top, as the working tree has
/// them; four 64-bit FNV-1a lanes, each started with its number.
pub fn prepare_key(dir: &Path, class: &str, files: &[String]) -> io::Result<String> {
    let end = Instant::now() + GIT_DEADLINE;
    let failed = || io::Error::other("git hash-object failed");
    let up = git(dir, &["rev-parse", "--show-cdup"], end).ok_or_else(failed)?;
    let args = [
        &["hash-object", "--"][..],
        &files.iter().map(String::as_str).collect::<Vec<_>>(),
    ];
    let ids = git(&dir.join(up.trim_end()), &args.concat(), end).ok_or_else(failed)?;
    let text = format!("{class}\n{ids}");
    let lane = |i: u8| fnv1a([i].iter().chain(text.as_bytes()));
    Ok((0..4).map(|i| format!("{:016x}", lane(i))).collect())
}

/// What a stage child reads on its stdin.
#[derive(Deserialize)]
struct Stage {
    host: String,
    request: OfferRequest,
    bases: Vec<String>,
}

/// `coreslot pool-stage` (hidden): reads one line `{host, request, bases}`, takes a snapshot of
/// its working directory and ships the request, `pack <commit> <n>` and the thin pack from one
/// unlinked file in `pool/out/` as ssh's stdin, its stdout and stderr nowhere. Its status is
/// ssh's, and after ssh's 0 its stdout names the commit; one that cannot ship says why on
/// stderr, 70.
pub fn stage_main(io: &mut Io) -> ExitStatus {
    match stage(io) {
        Ok(Exit::Code(code)) => ExitStatus::Child(code),
        Ok(Exit::Signal(sig)) => ExitStatus::ChildSignal(sig),
        Err(e) => {
            let said = io.err(&format!("coreslot: pool-stage: {e}"));
            said.map_or_else(|s| s, |()| ExitStatus::Internal)
        }
    }
}

fn stage(io: &mut Io) -> Result<Exit, String> {
    let mut line = Vec::new();
    let mut stdin = io::stdin().lock().take(LINE_MAX as u64);
    stdin
        .read_until(b'\n', &mut line)
        .map_err(|e| e.to_string())?;
    let Stage {
        host,
        mut request,
        bases,
    } = serde_json::from_slice(&line).map_err(|e| e.to_string())?;
    let host = PoolName::new(&host).ok_or("the host is no pool name")?;
    let corner = config::paths()
        .map_err(|_| "no state directory")?
        .state_dir
        .join("pool");
    let dir = std::env::current_dir().map_err(|e| e.to_string())?;
    let snap = snapshot(&dir, &corner).map_err(|e| e.0)?;
    say_left_out(io, &snap.left_out);
    let shipped = (|| {
        let (mut pack, n) = pack(&dir, &corner, &snap.commit, &bases)?;
        (request.nonce, request.stage) = (nonce(), true);
        let mut file = unlinked(&out_dir(&corner)?)?;
        serde_json::to_writer(&mut file, &request)?;
        write!(file, "\npack {} {n}\n", snap.commit)?;
        io::copy(&mut pack, &mut file)?;
        file.rewind()?;
        let env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
        let (program, args, env) = ssh_command(host.as_str(), &env);
        let null = File::options().write(true).open("/dev/null")?;
        let input = Input::Fd(file.as_fd());
        capture(
            &program,
            &args,
            &env,
            input,
            Output::Fd(null.as_fd()),
            Duration::MAX,
            0,
        )
    })();
    let exit = shipped.map(|out| out.exit).map_err(|e| e.to_string())?;
    if exit == Exit::Code(0) {
        let _ = io.out(&snap.commit);
    }
    Ok(exit)
}

/// Names the files a snapshot left on this machine, escaped, in one line.
fn say_left_out(io: &mut Io, left_out: &[String]) {
    if !left_out.is_empty() {
        let line = format!("coreslot: left on this machine: {}", left_out.join(", "));
        let _ = io.err(&escape_human(&Untrusted::new(line.into_bytes())));
    }
}

/// How a run sent to a peer ended there.
pub enum Sent {
    Exit(ExitStatus),
    /// Lost before its command started there, refused, or its snapshot or pack failed here: back
    /// in the queue at its first arrival, the host backed off.
    Requeue,
}

/// Sends the run `t` took. Its snapshot and the thin pack against the peer's bases and the
/// staged commit are built while a thread beats the lease, stopped and joined before `go` is
/// written. Then `go` and the pack, and the command's output and verdict, relayed until both
/// marks are in. A failure before the pack's last byte, or `refused`, puts the run back in the
/// queue; after it a loss is 69, said in a line; a signal that ends a wait closes the session.
/// From the pack's last byte until it returns, an away file shows the run sent, of `label`.
pub fn go(mut t: Taken, label: &Label, corner: &Path, events: &mut EventLoop, io: &mut Io) -> Sent {
    let Some(stdin) = t.session.stdin.take() else {
        return requeue(io, &t.host, false);
    };
    let mut bases = std::mem::take(&mut t.session.bases);
    bases.extend(t.staged.take());
    let stop = AtomicBool::new(false);
    // The lease is never silent at `go`: the thread beats at once and every 5 s on a borrowed
    // descriptor, and the guard stops it when the build ends, however it ends.
    let built = std::thread::scope(|scope| {
        let beat = scope.spawn(|| beats(&stdin, &stop));
        let _stop = StopBeat(&stop, beat.thread());
        let dir = std::env::current_dir().ok()?;
        let snap = snapshot(&dir, corner).ok()?;
        let (pack, n) = pack(&dir, corner, &snap.commit, &bases).ok()?;
        Some((snap, pack, n))
    });
    let Some((snap, mut pack, n)) = built else {
        return requeue(io, &t.host, true);
    };
    if !LEFT_SAID.swap(true, Ordering::Relaxed) {
        say_left_out(io, &snap.left_out);
    }
    let mut to = &stdin;
    let written = set_nonblocking(stdin.as_fd(), false)
        .and_then(|()| to.write_all(&go_line(&snap.commit, n)))
        .and_then(|()| io::copy(&mut pack, &mut to));
    if written.is_err() {
        return requeue(io, &t.host, false);
    }
    let now = RealClock.now().wall.0;
    let waited = now.saturating_sub(t.first_arrival.0);
    let waited = duration_text(Duration::from_nanos(u64::try_from(waited).unwrap_or(0)));
    let host = t.host.as_str();
    let _away = Away::publish(
        corner,
        &SentRun {
            label: String::from_utf8_lossy(label.as_bytes()).into_owned(),
            host: host.to_owned(),
            since_ns: now,
        },
    );
    let _ = io.err(&sent_line(host, &waited, n));
    let lost = |io: &mut Io, why: String| {
        let _ = io.err(&format!("coreslot: {why}"));
        Sent::Exit(ExitStatus::Unavailable)
    };
    match relay(&mut t.session, &stdin, events, io) {
        Err(sig) => Sent::Exit(ExitStatus::ChildSignal(sig)),
        Ok(Some(Verdict::Exit(n))) => Sent::Exit(ExitStatus::Child(n)),
        Ok(Some(Verdict::Refused)) => requeue(io, host, false),
        Ok(Some(Verdict::LostLease)) => lost(
            io,
            format!("{host} ended the run: no word from this machine for 30 s"),
        ),
        Ok(Some(Verdict::LostWorker)) => lost(
            io,
            format!("coreslot on {host} died mid-run; the command's group was ended there"),
        ),
        Ok(Some(Verdict::LostPrepare(n))) => {
            lost(io, format!("prepare failed on {host} (exit {n})"))
        }
        Ok(None) => {
            let why = match t.session.child.try_reap() {
                Ok(Some((Exit::Code(n), _))) => format!("ssh exited {n}"),
                Ok(Some((Exit::Signal(n), _))) => format!("ssh ended by signal {n}"),
                _ => "its streams ended".into(),
            };
            lost(
                io,
                format!(
                    "{host} lost mid-run ({why}); it may still be running there: up to 35 s \
                     while that machine is awake, longer if it sleeps"
                ),
            )
        }
    }
}

/// The file `corner/away/<pid>-<seq>` of a run sent, locked while it lives, removed when it is
/// dropped. A file in `away/` whose lock is free, and that has a body, is a killed run's: the
/// next one made removes it. An empty one may be another run's, made and not yet locked.
struct Away(PathBuf, File);

impl Away {
    fn publish(corner: &Path, run: &SentRun) -> Option<Away> {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let away = corner.join("away");
        fs::create_dir_all(&away).ok()?;
        for entry in fs::read_dir(&away).ok()?.flatten() {
            let file = File::open(entry.path());
            let had = |f: &File| f.metadata().is_ok_and(|m| m.len() > 0);
            if file.is_ok_and(|f| had(&f) && f.try_lock().is_ok()) {
                let _ = fs::remove_file(entry.path());
            }
        }
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = away.join(format!("{}-{seq}", std::process::id()));
        let file = File::options()
            .write(true)
            .create_new(true)
            .open(&path)
            .ok()?;
        let away = Away(path, file);
        away.1.lock().ok()?;
        serde_json::to_writer(&away.1, run).ok()?;
        Some(away)
    }
}

impl Drop for Away {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// The line of a run back in the queue: its snapshot or pack failed `here`, or `host` did not
/// take it.
fn requeue(io: &mut Io, host: &str, here: bool) -> Sent {
    let why = match here {
        true => format!("the run's snapshot or pack for {host} failed here"),
        false => format!("{host} did not take the run"),
    };
    let _ = io.err(&format!("coreslot: {why}; back in the queue here"));
    Sent::Requeue
}

/// Writes an empty line on `to` at once and then every 5 s until `stop`; a failed write ends it.
fn beats(mut to: &PipeWriter, stop: &AtomicBool) {
    while !stop.load(Ordering::Acquire) && to.write(b"\n").is_ok() {
        let due = Instant::now() + BEAT_EVERY;
        while !stop.load(Ordering::Acquire)
            && let Some(left) = due.checked_duration_since(Instant::now())
        {
            std::thread::park_timeout(left);
        }
    }
}

/// Stops the beat thread when it is dropped: the flag set, the thread woken.
struct StopBeat<'a>(&'a AtomicBool, &'a Thread);

impl Drop for StopBeat<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
        self.1.unpark();
    }
}

/// Passes the session's stdout and stderr on, each through its filter, beating the lease every
/// 5 s on a 1 s timer, until both marks are in or both streams have ended: the trailer's verdict,
/// `None` without both marks; a signal that ends a wait ends it with that signal.
fn relay(
    s: &mut Session,
    stdin: &PipeWriter,
    events: &mut EventLoop,
    io: &mut Io,
) -> Result<Option<Verdict>, i32> {
    let streams = [s.stdout.take(), s.stderr.take()];
    let mut streams = streams.map(|r| (r, StreamFilter::new(&s.nonce), None));
    for reader in streams.iter().filter_map(|s| s.0.as_ref()) {
        // Already watched for the wait on Linux, where a second watch fails and is not needed.
        let _ = events.watch_read(reader.as_fd(), 0);
    }
    let _ = events.arm_timer(Duration::from_secs(1));
    let mut next_beat = Instant::now() + BEAT_EVERY;
    let ended = loop {
        let mut over = true;
        for (i, (stream, filter, mark)) in streams.iter_mut().enumerate() {
            let gone = drain(stream, |bytes| {
                let (out, got) = filter.feed(bytes);
                let _ = io.raw(i == 1, &out);
                *mark = mark.take().or(got);
            });
            over &= gone || mark.is_some();
        }
        if over {
            break Ok(());
        }
        match events.wait(None) {
            Ok(Some(Event::Signal(sig))) if signals::between_steps(sig) => break Err(sig),
            Ok(Some(Event::Timer)) if Instant::now() >= next_beat => {
                let _ = (&*stdin).write(b"\n");
                next_beat = Instant::now() + BEAT_EVERY;
            }
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
            _ => {}
        }
    };
    let _ = events.disarm_timer();
    ended?;
    let [(_, out, end), (_, err, trailer)] = streams;
    for (i, filter, marked) in [(false, out, end.is_some()), (true, err, trailer.is_some())] {
        if !marked {
            // A stream that ended without its mark: what was held back for one.
            let _ = io.raw(i, &filter.finish());
        }
    }
    let verdict = trailer.and_then(|t| Verdict::parse_trailer(&t, &s.nonce));
    Ok(verdict.filter(|_| end.is_some()))
}

/// `corner/out/`, made when absent, every file in it older than an hour removed first.
fn out_dir(corner: &Path) -> io::Result<std::path::PathBuf> {
    let out = corner.join("out");
    fs::create_dir_all(&out)?;
    let now = SystemTime::now();
    for entry in fs::read_dir(&out)?.flatten() {
        let modified = entry.metadata().and_then(|m| m.modified()).unwrap_or(now);
        if now.duration_since(modified).unwrap_or_default() > STALE {
            let _ = fs::remove_file(entry.path());
        }
    }
    Ok(out)
}

/// A new file in `out`, removed from it at once: a killed run leaves nothing.
fn unlinked(out: &Path) -> io::Result<File> {
    let path = out.join(nonce());
    let file = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)?;
    fs::remove_file(&path)?;
    Ok(file)
}

/// What `git -C dir ARGS` prints, when it ends with 0 before `end`; a `git` found through a
/// relative or empty `PATH` entry is not run.
fn git(dir: &Path, args: &[&str], end: Instant) -> Option<String> {
    git_with(dir, args, &[], end)
}

/// [`git`] with `env` added to this process's environment.
fn git_with(dir: &Path, args: &[&str], env: &[(&str, &OsStr)], end: Instant) -> Option<String> {
    let out = run_git(dir, args, env, (Input::Null, Output::Captured), end).ok();
    let out = out.filter(|o| o.exit == Exit::Code(0))?;
    String::from_utf8(out.stdout).ok()
}

/// `git -C dir ARGS` to its end or `end`, with `env` added to this process's environment.
fn run_git(
    dir: &Path,
    args: &[&str],
    env: &[(&str, &OsStr)],
    (input, output): (Input<'_>, Output<'_>),
    end: Instant,
) -> io::Result<Captured> {
    let mut argv: Vec<OsString> = vec!["-C".into(), dir.into()];
    argv.extend(args.iter().map(OsString::from));
    let mut all: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    all.extend(env.iter().map(|(n, v)| (n.into(), v.into())));
    let left = end.saturating_duration_since(Instant::now());
    capture(OsStr::new("git"), &argv, &all, input, output, left, GIT_MAX)
}

/// The line that says the run left, with its pack's size when that is over `BIG_PACK`.
fn sent_line(host: &str, waited: &str, n: u64) -> String {
    let big = if n > BIG_PACK {
        format!(
            "; {} MB sent: untracked files travel unless ignored",
            n / 1_000_000
        )
    } else {
        String::new()
    };
    format!("coreslot: sent to {host} (waited {waited} here{big})")
}

#[cfg(test)]
mod tests {
    /// A pack over 50 MB is named, one at 50 MB is not. Mutation: never name it.
    #[test]
    fn a_big_pack_is_named() {
        let line = |n| super::sent_line("alpha", "2m00s", n);
        assert_eq!(
            line(50_000_000),
            "coreslot: sent to alpha (waited 2m00s here)"
        );
        assert_eq!(
            line(124_000_000),
            "coreslot: sent to alpha (waited 2m00s here; 124 MB sent: untracked files travel \
             unless ignored)"
        );
    }
}
