//! `coreslot pool-serve`: the peer's end of an offer or stage session. An offer it can take
//! starts the run's proxy, which waits in this machine's queue, and what the proxy reports goes
//! back as marked lines until it ends, the home's lease does, or the home sends `go`. After `go`
//! the session carries the command's output, then the end mark and the trailer with the verdict.
//! A stage session checks a snapshot out and leaves its `prepare` running on its own.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, PipeReader, PipeWriter, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use coreslot_core::config;
use coreslot_sys::event::{Event, EventLoop};
use coreslot_sys::spawn::{Child, Exit, Group, Search, SpawnSpec, kill_group};
use serde_json::{Value, json};

use super::corner::{Corner, RunDir, Want, Workspace, class};
use super::offer::answer_offer;
use super::wire::{LINE_MAX, OfferRequest, POOL, PeerEvent, Verdict, end_mark, marked, valid_id};
use crate::cmd::run::signals::SIGTERM;
use crate::exit::{ExitStatus, Io};
use crate::support::RealClock;

/// A request that stops this long between two bytes ends the session; so does a home this long
/// silent on the wall clock, which goes on while the machine sleeps: the lease.
const SILENCE: Duration = Duration::from_secs(30);
/// How long after the lease's SIGTERM the command's group gets SIGKILL.
const GRACE: Duration = Duration::from_secs(5);
const SIGKILL: i32 = 9;
/// The argv before the command of a label with `prepare`, fixed when the offer is answered. It
/// reads what `go` wrote in the run directory, named by `CORESLOT_POOL_RUN_DIR`, which is set for
/// it alone and unset before anything runs. Unless the workspace's stamp has the key, it removes
/// the stamp, runs `prepare` (a failure is written to `prepare-failed` and is its exit) and
/// stamps after exit 0; then it `exec`s the command.
const GO_WRAPPER: &str = r#"r=$CORESLOT_POOL_RUN_DIR; unset CORESLOT_POOL_RUN_DIR
k=$(cat "$r/key") s=$(cat "$r/stamp")
if [ -z "$k" ] || [ "$(cat "$s" 2>/dev/null)" != "$k" ]; then
  rm -f "$s"
  "${SHELL:-/bin/sh}" -c "$(cat "$r/prepare")" || { e=$?; echo $e > "$r/prepare-failed"; exit $e; }
  echo "$k" > "$s"
fi
exec "$@""#;
/// The command of a stage's `prepare`, given the key, the stamp's path and `prepare`, in the tree
/// staged at `CORESLOT_POOL_TREE`. Unless a `go` has since moved the tree or stamped it, it
/// removes the stamp, runs `prepare` and stamps after exit 0. It runs no command.
const STAGE_WRAPPER: &str = r#"t=$CORESLOT_POOL_TREE; unset CORESLOT_POOL_TREE
[ "$(git rev-parse -q --verify 'HEAD^{tree}')" = "$t" ] && [ "$(cat "$2" 2>/dev/null)" != "$1" ] || exit 0
rm -f "$2"
"${SHELL:-/bin/sh}" -c "$3" && echo "$1" > "$2""#;

/// Reads the request, evicts what has aged in the corner, and answers in one line marked with
/// the request's nonce; an offer with nothing missing goes on with its proxy. A request without
/// a nonce cannot be answered: that is said on stderr, 64. A stage answers nothing marked: it exits 0
/// once staged, else says why on stderr, 70.
pub fn run(io: &mut Io) -> ExitStatus {
    let got = Input::new().and_then(|mut input| Ok((input.request()?, input)));
    let (line, mut input) = match got {
        Ok(got) => got,
        Err(e) => return usage(io, &e.to_string()),
    };
    let value: Value = serde_json::from_slice(&line).unwrap_or_default();
    let Some(nonce) = value["nonce"].as_str().map(String::from) else {
        return usage(io, "the request has no nonce");
    };
    let Ok(paths) = config::paths() else {
        return say(io, &nonce, &withdrawn("state"));
    };
    let corner = Corner::new(&paths.state_dir);
    if let Err(e) = corner.evict(SystemTime::now()) {
        let _ = io.err(&format!("coreslot: pool-serve: eviction: {e}"));
    }
    let (event, req) = answer(value, &corner);
    if let Some(req) = req.as_ref().filter(|req| req.stage) {
        let Err(e) = stage((req, &corner), &event, &mut input) else {
            return ExitStatus::Ok;
        };
        let said = io.err(&format!("coreslot: pool-serve: stage: {e}"));
        return said.map_or_else(|s| s, |()| ExitStatus::Internal);
    }
    match (say(io, &nonce, &event), event, req) {
        (ExitStatus::Ok, PeerEvent::Offer { missing, .. }, Some(req)) if missing.is_empty() => {
            offered(io, &nonce, (&req, &corner), &mut input)
        }
        (said, ..) => said,
    }
}

/// A request that cannot be answered, said on stderr: 64.
fn usage(io: &mut Io, why: &str) -> ExitStatus {
    let said = io.err(&format!("coreslot: pool-serve: {why}"));
    said.map_or_else(|s| s, |()| ExitStatus::Usage)
}

/// The pool number first, so that a request of another protocol is told so whatever its keys.
fn answer(value: Value, corner: &Corner) -> (PeerEvent, Option<OfferRequest>) {
    if value["pool"] != POOL {
        return (withdrawn("protocol"), None);
    }
    match serde_json::from_value::<OfferRequest>(value) {
        Err(_) => (withdrawn("invalid"), None),
        Ok(req) => (answer_offer(&req, corner), Some(req)),
    }
}

fn withdrawn(why: &str) -> PeerEvent {
    PeerEvent::Withdrawn { why: why.into() }
}

/// `event` in one line marked with `nonce`.
fn say(io: &mut Io, nonce: &str, event: &PeerEvent) -> ExitStatus {
    let json = serde_json::to_vec(event).unwrap_or_default();
    let line = String::from_utf8_lossy(&marked(nonce, &json)).into_owned();
    io.out(line.trim_end())
        .map_or_else(|s| s, |()| ExitStatus::Ok)
}

/// Starts the proxy of `req` in a run directory of its own and relays its reports until `go`.
/// When it exits before `go` it is `withdrawn`, by the name its verdict gives; when the lease
/// ends first, the proxy and its group are ended and nothing more is said.
fn offered(
    io: &mut Io,
    nonce: &str,
    (req, corner): (&OfferRequest, &Corner),
    input: &mut Input,
) -> ExitStatus {
    let (run, offered) = (corner.run_dir(), Instant::now());
    let started = run.and_then(|run| Ok((proxy(req, &run.path)?, run)));
    let Ok(((child, from, to), run)) = started else {
        return say(io, nonce, &withdrawn("state"));
    };
    let key = req.key.as_deref();
    let class = class(req.prepare.as_deref());
    let prepared = || key.is_some_and(|key| corner.prepared(&req.repo, &class, key));
    let mut reports = Reports {
        from: Some(from),
        line: Vec::new(),
    };
    let end = watch(io, nonce, &child, (&mut reports, &prepared), (input, false));
    if let Ok(End::Go(go)) = end {
        // The proxy closes its 3 at the start; nothing it says there is relayed after `go`.
        drop(reports);
        let left = req
            .timeout_s
            .map(|s| s.saturating_sub(offered.elapsed().as_secs()).max(1));
        let start = setup((req, corner), input, &go, (left, &run.path));
        return went(io, nonce, (&child, to, run), input, start);
    }
    let lapsed = !matches!(end, Ok(End::Exited));
    // Before a start the proxy releases its hold quietly at the end of its 4.
    drop(to);
    let killed = matches!(child.try_reap(), Ok(Some((Exit::Signal(_), _))));
    if lapsed || killed {
        end_group(&child, &run.path);
    }
    if lapsed {
        return ExitStatus::Ok;
    }
    while reports.from.is_some() {
        reports.read(io, nonce, &prepared);
    }
    let verdict = std::fs::read_to_string(run.path.join("verdict")).unwrap_or_default();
    let why = verdict.split_whitespace().nth(2).unwrap_or("state");
    say(io, nonce, &withdrawn(why))
}

/// What `go <commit> <n>` asks: the workspace of `workspace`, what `GO_WRAPPER` reads in the run
/// directory `run`, and the start line for the proxy's 4, which gives the command `left` of the
/// home's `--timeout`.
fn setup(
    (req, corner): (&OfferRequest, &Corner),
    input: &mut Input,
    go: &[u8],
    (left, run): (Option<u64>, &Path),
) -> io::Result<(Workspace, Vec<u8>)> {
    let (ws, _) = workspace((req, corner), input, go)?;
    if let Some(prepare) = &req.prepare {
        // None of it is secret: the key is a digest of `prepare`'s inputs.
        std::fs::write(run.join("prepare"), prepare)?;
        std::fs::write(run.join("key"), req.key.as_deref().unwrap_or_default())?;
        std::fs::write(run.join("stamp"), ws.stamp.as_os_str().as_bytes())?;
    }
    let dir = serde_json::to_value(ws.tree.join(&req.subdir))?;
    let tmp = serde_json::to_value(&ws.tmp)?;
    let line = json!({"dir": dir, "tmpdir": tmp, "timeout_s": left});
    Ok((ws, format!("{line}\n").into_bytes()))
}

/// For `<commit> <n>`, the pack of its `n` bytes in the store, and a workspace of the run's class
/// checked out at the commit, the one `take` prefers for the key and the commit's tree; and the
/// tree.
fn workspace(
    (req, corner): (&OfferRequest, &Corner),
    input: &mut Input,
    words: &[u8],
) -> io::Result<(Workspace, String)> {
    let words = String::from_utf8_lossy(words);
    let (commit, n) = match words.split(' ').collect::<Vec<_>>()[..] {
        [commit, n] if valid_id(commit) => (commit, n.parse().map_err(io::Error::other)?),
        _ => return Err(io::ErrorKind::InvalidInput.into()),
    };
    let store = corner.store(&req.repo)?;
    store.add_pack(input, n, &req.caller, commit)?;
    let tree = store.tree(commit)?;
    let want = Want {
        key: req.key.as_deref(),
        tree: Some(&tree),
    };
    let ws = corner.take(&req.repo, &class(req.prepare.as_deref()), want)?;
    ws.checkout(&store, commit)?;
    Ok((ws, tree))
}

/// A stage of an offer this machine can take: `pack <commit> <n>` and the pack, a workspace
/// checked out at the commit and let go; then, unless its stamp has the key, `prepare` started
/// as a budgeted run, just ahead of its run's proxy here, that takes the workspace's lock without
/// waiting once admitted (busy, it skips), in the tree, in a session of its own with no
/// descriptor of this one: it outlives the session and the home, and nothing waits for it.
fn stage(
    (req, corner): (&OfferRequest, &Corner),
    event: &PeerEvent,
    input: &mut Input,
) -> io::Result<()> {
    if !matches!(event, PeerEvent::Offer { missing, .. } if missing.is_empty()) {
        return Err(io::Error::other(format!("not taken here: {event:?}")));
    }
    let line = input.request()?;
    let words = line
        .strip_prefix(b"pack ")
        .ok_or(io::ErrorKind::InvalidInput)?;
    let (ws, tree) = workspace((req, corner), input, words)?;
    let due = req
        .key
        .as_ref()
        .filter(|&key| ws.stamp_key().as_ref() != Some(key));
    let (dir, stamp) = (ws.tree.clone(), ws.stamp.clone());
    drop(ws);
    let (Some(prepare), Some(key)) = (&req.prepare, due) else {
        return Ok(());
    };
    let mut lock = dir.clone().into_os_string();
    lock.push(".lock");
    // Ahead of the proxy, which waits for what it prepares; the home is no adversary here, its
    // key login runs anything. The label last, as a word of its own: it may hold a space.
    let at = match req.ahead_of {
        Some(proxy) => format!("--arrival={}", proxy.saturating_sub(1)),
        None => format!("--age={}", req.age_ms),
    };
    let head = format!("run {at} --restart=yes --timeout=30m --label");
    let mut args: Vec<OsString> = head.split(' ').map(OsString::from).collect();
    let label = format!("{}:prepare", req.label);
    args.extend([label.into(), "--lock".into(), lock, "--".into()]);
    args.extend(["/bin/sh", "-c", STAGE_WRAPPER, "sh", key].map(OsString::from));
    args.extend([stamp.into_os_string(), prepare.into()]);
    let mut env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    env.push(("CORESLOT_POOL_TREE".into(), tree.into()));
    std::env::set_current_dir(&dir)?;
    // Written to as well: a `prepare` that prints would fail at its first line.
    let null = File::options().read(true).write(true).open("/dev/null")?;
    let exe = std::env::current_exe()?;
    let child = Child::spawn(&SpawnSpec {
        program: exe.as_os_str(),
        args: &args,
        env: &env,
        pass: &[(0, null.as_fd()), (1, null.as_fd()), (2, null.as_fd())],
        group: Group::Session,
        close_others: true,
        search: Search::NoRelativeEntries,
    });
    child.map(drop).map_err(|_| io::ErrorKind::NotFound.into())
}

/// After `go`: the start line on the proxy's 4, or on a failure of `start` its 4 closed and the
/// run `refused`. No marked line follows until the end: the command's output, and a restart's
/// notices, reach the session from the proxy itself. Once the proxy has exited, or the lease or
/// its death has ended its group, the verdict is read with the workspace still held; then the
/// workspace and the run directory go, and the end mark and the trailer end the two streams,
/// each in one write.
fn went(
    io: &mut Io,
    nonce: &str,
    (child, mut to, run): (&Child, PipeWriter, RunDir),
    input: &mut Input,
    start: io::Result<(Workspace, Vec<u8>)>,
) -> ExitStatus {
    let ws = start.and_then(|(ws, line)| to.write_all(&line).map(|()| ws));
    drop(to);
    let mut none = Reports {
        from: None,
        line: Vec::new(),
    };
    let end = watch(io, nonce, child, (&mut none, &|| false), (input, true));
    let lapsed = !matches!(end, Ok(End::Exited));
    if lapsed || !matches!(child.try_reap(), Ok(Some((Exit::Code(_), _)))) {
        end_group(child, &run.path);
    }
    let failed = std::fs::read_to_string(run.path.join("prepare-failed")).ok();
    let verdict = match child.try_reap() {
        _ if lapsed => Verdict::LostLease,
        Ok(Some((Exit::Code(n), _))) => match failed {
            Some(failed) => Verdict::LostPrepare(failed.trim().parse().unwrap_or(n)),
            None if ws.is_err() || run.path.join("verdict").exists() => Verdict::Refused,
            None => Verdict::Exit(n),
        },
        _ => Verdict::LostWorker,
    };
    drop((ws, run));
    let text = |mark: Vec<u8>| String::from_utf8_lossy(&mark).trim_end().to_owned();
    let _ = io.out(&text(end_mark(nonce)));
    let _ = io.err(&text(verdict.trailer(nonce)));
    ExitStatus::Ok
}

/// Starts `coreslot run` as the proxy of `req`, waiting here at the home's arrival, in a group of
/// its own, with stdin `/dev/null`, the session's stdout and stderr, and this environment: the
/// pipe from its 3, what it reports, and the pipe to its 4, the start line's.
fn proxy(req: &OfferRequest, run: &Path) -> io::Result<(Child, PipeReader, PipeWriter)> {
    // Each word as `answer_offer` checked it: a name of the pool's grammar, a number, `yes` or `no`.
    let (from, age, restart) = (&req.caller, req.age_ms, &req.restart);
    let head = format!("run --from={from} --age={age} --await --strict --restart={restart}");
    let mut args: Vec<OsString> = head.split(' ').map(OsString::from).collect();
    args.extend(["--run-dir".into(), run.into()]);
    args.extend(req.mem_mib.map(|n| format!("--mem={n}M").into()));
    args.extend(req.timeout_s.map(|s| format!("--timeout={s}s").into()));
    args.extend(["--label", &req.label, "--"].map(OsString::from));
    let mut env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    if req.prepare.is_some() {
        args.extend(["/bin/sh", "-c", GO_WRAPPER, "sh"].map(OsString::from));
        env.push(("CORESLOT_POOL_RUN_DIR".into(), run.into()));
    }
    args.extend(req.argv.iter().map(OsString::from));
    let ((from, to_3), (from_4, to)) = (io::pipe()?, io::pipe()?);
    let (null, exe) = (File::open("/dev/null")?, std::env::current_exe()?);
    let (out, err) = (io::stdout(), io::stderr());
    let child = Child::spawn(&SpawnSpec {
        program: exe.as_os_str(),
        args: &args,
        env: &env,
        pass: &[
            (0, null.as_fd()),
            (1, out.as_fd()),
            (2, err.as_fd()),
            (3, to_3.as_fd()),
            (4, from_4.as_fd()),
        ],
        group: Group::Own,
        close_others: true,
        search: Search::NoRelativeEntries,
    });
    let child = child.map_err(|_| io::Error::from(io::ErrorKind::NotFound))?;
    Ok((child, from, to))
}

/// How a wait of `watch` ended.
enum End {
    /// The lease: the end of stdin, or `SILENCE` of wall clock since its last byte.
    Lapsed,
    Exited,
    /// What follows `go ` on its line.
    Go(Vec<u8>),
}

/// Relays the proxy's reports until it exits, the lease ends, or, unless `went`, `go` comes.
fn watch(
    io: &mut Io,
    nonce: &str,
    child: &Child,
    (reports, prepared): (&mut Reports, &dyn Fn() -> bool),
    (input, went): (&mut Input, bool),
) -> io::Result<End> {
    let mut events = EventLoop::new(&[])?;
    events.watch_read(input.file.as_fd(), 0)?;
    if let Some(from) = &reports.from {
        events.watch_read(from.as_fd(), 1)?;
    }
    events.watch_child(child.pid())?;
    events.arm_timer(Duration::from_secs(1))?;
    let wall = || RealClock.now().wall.0;
    let mut last = wall();
    loop {
        // `go` may have come in the same read as the request or a beat.
        if let Some(go) = input.go()
            && !went
        {
            return Ok(End::Go(go));
        }
        match events.wait(None)? {
            Some(Event::Readable(0)) => match input.fill() {
                Ok(0) | Err(_) => return Ok(End::Lapsed),
                Ok(_) => last = wall(),
            },
            Some(Event::Readable(1)) => reports.read(io, nonce, prepared),
            Some(Event::ChildExited) => return Ok(End::Exited),
            Some(Event::Timer) => {
                let silent = u64::try_from(wall().saturating_sub(last)).unwrap_or(0);
                if Duration::from_nanos(silent) > SILENCE {
                    return Ok(End::Lapsed);
                }
            }
            _ => {}
        }
    }
}

/// What the proxy reports on its 3, a line at a time.
struct Reports {
    from: Option<PipeReader>,
    line: Vec<u8>,
}

impl Reports {
    /// Reads once, and says the event of each whole line: `wait` as `queued`, with the proxy's
    /// arrival, `admitted` as `ready`; another line is dropped. At its end the pipe is closed.
    fn read(&mut self, io: &mut Io, nonce: &str, prepared: &dyn Fn() -> bool) {
        let Some(from) = &mut self.from else {
            return;
        };
        let mut buf = [0u8; 4096];
        let n = from.read(&mut buf).unwrap_or(0);
        if n == 0 {
            self.from = None;
        }
        self.line.extend_from_slice(&buf[..n]);
        while let Some(line) = line(&mut self.line) {
            let text = String::from_utf8_lossy(&line);
            let mut words = text.split_whitespace();
            let (what, n) = (words.next(), words.next().and_then(|w| w.parse().ok()));
            let event = match what {
                Some("wait") => PeerEvent::Queued {
                    exp_s: n,
                    arrival: words.next().and_then(|w| w.parse().ok()),
                },
                Some("admitted") => PeerEvent::Ready {
                    d_s: n,
                    prepared: prepared(),
                    forced: words.next() == Some("1"),
                },
                _ => continue,
            };
            let _ = say(io, nonce, &event);
        }
        if self.line.len() > LINE_MAX {
            self.line.clear();
        }
    }
}

/// Ends the proxy and its command's group, named in the run directory: SIGTERM to both, then
/// SIGKILL to that group `GRACE` later, whether or not its leader or the proxy is gone by then;
/// the proxy is reaped.
fn end_group(child: &Child, run: &Path) {
    let pgid = std::fs::read_to_string(run.join("pgid")).ok();
    let group = pgid.and_then(|p| p.trim().parse::<i32>().ok());
    let _ = child.signal(SIGTERM);
    if let Some(group) = group {
        let _ = kill_group(group, SIGTERM);
    }
    let end = Instant::now() + GRACE;
    while Instant::now() < end && (group.is_some() || matches!(child.try_reap(), Ok(None))) {
        std::thread::sleep(Duration::from_millis(20));
    }
    if let Some(group) = group {
        let _ = kill_group(group, SIGKILL);
    }
    let _ = child.signal(SIGKILL);
    while matches!(child.try_reap(), Ok(None)) {
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The session's stdin through one buffer, so that each step takes only its own bytes: the
/// request line, the beats, `go` and the pack. Each read waits at most `SILENCE`.
struct Input {
    file: File,
    events: EventLoop,
    buf: Vec<u8>,
}

impl Input {
    fn new() -> io::Result<Input> {
        let file = File::from(io::stdin().as_fd().try_clone_to_owned()?);
        let mut events = EventLoop::new(&[])?;
        events.watch_read(file.as_fd(), 0)?;
        Ok(Input {
            file,
            events,
            buf: Vec::new(),
        })
    }

    /// Adds what one read gives: 0 at the end of stdin.
    fn fill(&mut self) -> io::Result<usize> {
        if self.events.wait(Some(SILENCE))?.is_none() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let mut chunk = [0u8; 4096];
        let n = self.file.read(&mut chunk)?;
        self.buf.extend_from_slice(&chunk[..n]);
        Ok(n)
    }

    /// The request: one line of at most `LINE_MAX` bytes.
    fn request(&mut self) -> io::Result<Vec<u8>> {
        loop {
            if let Some(line) = line(&mut self.buf) {
                return Ok(line);
            }
            if self.fill()? == 0 || self.buf.len() > LINE_MAX {
                let why = "the request ends before its newline or passes 1 MiB";
                return Err(io::Error::new(io::ErrorKind::InvalidData, why));
            }
        }
    }

    /// What follows `go ` on the first `go` line read; the lines before it, beats, are dropped.
    fn go(&mut self) -> Option<Vec<u8>> {
        while let Some(line) = line(&mut self.buf) {
            if let Some(go) = line.strip_prefix(b"go ") {
                return Some(go.to_vec());
            }
        }
        if self.buf.len() > LINE_MAX {
            self.buf.clear();
        }
        None
    }
}

/// The next whole line in `buf`, taken out of it without its newline.
fn line(buf: &mut Vec<u8>) -> Option<Vec<u8>> {
    let end = buf.iter().position(|&b| b == b'\n')?;
    let mut line: Vec<u8> = buf.drain(..=end).collect();
    line.pop();
    Some(line)
}

impl Read for Input {
    /// What was read past the last line taken first, then stdin.
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.buf.is_empty() {
            self.fill()?;
        }
        let n = out.len().min(self.buf.len());
        out[..n].copy_from_slice(&self.buf[..n]);
        self.buf.drain(..n);
        Ok(n)
    }
}
