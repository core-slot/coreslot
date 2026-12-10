//! The waiting run's side of the pool on its home: one offer session per eligible peer, opened
//! from the run's waiting lines, with its beats, deadline and backoff; the confirm test that
//! grants a peer's `ready`, and the prediction of the likely taker.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, ErrorKind, PipeReader, PipeWriter, Read, Write};
use std::os::fd::AsFd;
use std::time::{Duration, Instant};

use coreslot_core::config::{Paths, file};
use coreslot_core::engine::report::Snapshot;
use coreslot_core::engine::ticket::Waiting;
use coreslot_core::needs::Where;
use coreslot_core::spec::{PoolName, Untrusted, WallNs};
use coreslot_core::wire::escape::escape_human;
use coreslot_core::wire::names::TicketName;
use coreslot_sys::event::EventLoop;
use coreslot_sys::spawn::{Child, Exit, Group, Search, SpawnSpec, set_nonblocking};
use serde_json::json;

use super::corner::class;
use super::send::{prepare_key, repo_id};
use super::wire::{MarkReader, OfferRequest, POOL, PeerEvent, nonce};
use crate::cli::{RunOpts, Where as Place};
use crate::cmd::run::request::{Asked, container_program};
use crate::cmd::run::wait::{Around, Taken};
use crate::support::RealClock;

/// Offers open only while the run is this far up its home's queue.
pub const OFFER_DEPTH: u32 = 8;
/// A peer that has not answered the offer by then is killed and backed off from.
pub const OFFER_DEADLINE: Duration = Duration::from_secs(15);
/// The lease beat, an empty line, once the request is out.
pub(super) const BEAT_EVERY: Duration = Duration::from_secs(5);
/// A failed peer is skipped this long by the run, doubled after each further failure.
const BACKOFF: Duration = Duration::from_secs(60);
const BACKOFF_MAX: Duration = Duration::from_secs(600);
const SIGKILL: i32 = 9;
/// What a line about `[pool]` starts with.
const IN_CONFIG: &str = "coreslot: [pool] in config.toml";
/// With its wait here unknown, a run goes to a peer only after waiting this long.
const FLOOR: Duration = Duration::from_secs(60);
/// What the wait here must exceed beyond the shipping and a longer run there, in seconds.
const MARGIN_S: i128 = 60;

/// Options that keep a user's `~/.ssh/config` multiplexing and forwarding out of a session.
const SSH_OPTIONS: [&str; 17] = [
    "-T",
    "-o",
    "BatchMode=yes",
    "-o",
    "ConnectTimeout=3",
    "-o",
    "ServerAliveInterval=10",
    "-o",
    "ServerAliveCountMax=3",
    "-o",
    "ForwardAgent=no",
    "-o",
    "ClearAllForwardings=yes",
    "-o",
    "ControlMaster=no",
    "-o",
    "ControlPath=none",
];
/// The login shell gives the owner's `PATH`; the README's install places follow as fallbacks.
const REMOTE: &str = r#"exec $SHELL -lc 'PATH="$PATH:/opt/homebrew/bin:/usr/local/bin:$HOME/.cargo/bin:$HOME/.local/bin" exec coreslot pool-serve'"#;

/// The ssh of a session to `host`: the program, its arguments, and an environment of exactly
/// `HOME`, `USER`, `PATH` and `SSH_AUTH_SOCK` from `remote_env`, absent ones omitted.
pub fn ssh_command(
    host: &str,
    remote_env: &[(OsString, OsString)],
) -> (OsString, Vec<OsString>, Vec<(OsString, OsString)>) {
    let mut args: Vec<OsString> = SSH_OPTIONS.iter().map(OsString::from).collect();
    args.extend([host.into(), REMOTE.into()]);
    // Adversary: an honest variable carried by ssh's `SendEnv`. Anchor: this vector, which
    // nothing a command or repository writes can reach.
    let kept = ["HOME", "USER", "PATH", "SSH_AUTH_SOCK"];
    let env = remote_env
        .iter()
        .filter(|(n, _)| kept.iter().any(|k| n == k));
    ("ssh".into(), args, env.cloned().collect())
}

/// What the confirm test weighs for one `ready`.
pub struct Ask {
    /// The run's expected wait here, when known.
    pub w_here: Option<Duration>,
    /// Since the run's first arrival.
    pub waited: Duration,
    /// The label's typical run time here and on the peer, in seconds.
    pub d_here: Option<u64>,
    pub d_there: Option<u64>,
    pub has_prepare: bool,
    pub prepared: bool,
    pub forced: bool,
}

/// Whether a peer's `ready` takes the run: it saves more than the difference of the run times,
/// the shipping and a margin, against the known wait here or, unknown, against what the run has
/// waited, at least 60 s. An unknown run time on either side makes the difference 0; the shipping
/// is 1 s, or 120 s for a `prepare` the peer has not done. A forced start always takes it.
pub fn confirm(a: &Ask) -> bool {
    let ship = if a.prepared || !a.has_prepare { 1 } else { 120 };
    let d = match (a.d_there, a.d_here) {
        (Some(there), Some(here)) => i128::from(there) - i128::from(here),
        _ => 0,
    };
    let bar = (d + ship + MARGIN_S) * 1_000_000_000;
    let ns = |w: Duration| i128::try_from(w.as_nanos()).unwrap_or(i128::MAX);
    a.forced
        || match a.w_here {
            Some(w) => ns(w) > bar,
            None => a.waited >= FLOOR && ns(a.waited) > bar,
        }
}

/// The least the run must have waited, since its first arrival, for [`confirm`] to take a peer's
/// `ready`: nothing when it takes it whatever the wait (forced, or a known wait here that passes),
/// `None` when no wait does (a known wait that fails), else at least 60 s and more than the bar.
/// The time an early `ready`'s peer is offered the run again; `due_agrees_with_confirm` holds the
/// two to one rule.
pub fn due(a: &Ask) -> Option<Duration> {
    let ship = if a.prepared || !a.has_prepare { 1 } else { 120 };
    let d = match (a.d_there, a.d_here) {
        (Some(there), Some(here)) => i128::from(there) - i128::from(here),
        _ => 0,
    };
    let bar = (d + ship + MARGIN_S) * 1_000_000_000;
    let ns = |w: Duration| i128::try_from(w.as_nanos()).unwrap_or(i128::MAX);
    let least = match a.w_here {
        _ if a.forced => 0,
        Some(w) if ns(w) > bar => 0,
        Some(_) => return None,
        None => (bar + 1).max(ns(FLOOR)),
    };
    let secs = u64::try_from(least / 1_000_000_000).ok()?;
    let nanos = u32::try_from(least % 1_000_000_000).ok()?;
    Some(Duration::new(secs, nanos))
}

/// Where the run is likely to start: the peer with the smallest expected wait (unknown ones last,
/// ties by name), or the home, `None`, when its own wait is known and smaller, or when there is
/// no peer.
pub fn predict(w_here: Option<Duration>, peers: &[(String, Option<u64>)]) -> Option<&str> {
    let best = peers.iter().min_by_key(|(n, exp)| (exp.is_none(), *exp, n));
    let (name, exp) = best?;
    let here = |w: Duration| exp.is_some_and(|e| w >= Duration::from_secs(e));
    w_here.is_none_or(here).then_some(name.as_str())
}

/// Whether a peer's `ready` that the run has not taken is worth a stage there: the confirm test
/// declines it now and would grant it later at this wait here. One it grants is not: the run goes
/// there and `go` prepares; nor one it never grants at this wait: the run starts here.
pub fn stages_on(a: &Ask) -> bool {
    !confirm(a) && due(a).is_some()
}

/// What a run's offers keep when its pool is rebuilt after a requeue.
#[derive(Default)]
pub struct Kept {
    /// Per host: skipped until, and the next skip.
    backoff: BTreeMap<String, (Instant, Duration)>,
    declined: BTreeSet<String>,
    /// Each peer staged once by this run, with the stage's commit once its child ended with 0.
    staged: BTreeMap<String, Option<String>>,
    /// The run's `--timeout` end, from its first pool: a requeue does not extend it.
    end: Option<Instant>,
}

impl Kept {
    /// Skips the host `name` for 60 s, doubled after each further failure up to 10 min.
    pub fn back_off(&mut self, name: &str, now: Instant) {
        let next = self.backoff.get(name).map_or(BACKOFF, |b| b.1);
        let skip = (now + next, (next * 2).min(BACKOFF_MAX));
        self.backoff.insert(name.to_owned(), skip);
    }

    /// Forgets the commit staged on the host `name`, which did not take the run: its later
    /// offers name what it has, and it is not staged again.
    pub fn unstage(&mut self, name: &str) {
        self.staged.insert(name.to_owned(), None);
    }
}

/// One offer session to a peer, from its waiting line to the end of the run's wait.
pub struct Session {
    pub(super) child: Child,
    pub(super) stdin: Option<PipeWriter>,
    out_buf: Vec<u8>,
    pub(super) stdout: Option<PipeReader>,
    pub(super) stderr: Option<PipeReader>,
    /// The request's, which marks what the peer says.
    pub(super) nonce: String,
    out: MarkReader,
    opened: Instant,
    /// Once the request is out, when the next beat is due.
    next_beat: Option<Instant>,
    answered: bool,
    pub bases: Vec<String>,
    pub prepared: bool,
    /// The proxy waits there: it said `queued`, with `exp_s` and its arrival there.
    queued: bool,
    pub exp_s: Option<u64>,
    arrival: Option<u64>,
    pub ready: Option<PeerEvent>,
}

/// What a session's turn ended with.
enum Turn {
    Open,
    /// It ended, was not answered in time, or could not be written: back off.
    Failed,
    /// The peer will not take this run, for the reason given.
    Declined(String),
}

impl Session {
    /// Writes what the pipe takes, queues a beat when one is due, reads stdout and stderr until
    /// they would wait, and applies what the peer said.
    fn turn(&mut self, now: Instant) -> Turn {
        self.flush();
        if self.out_buf.is_empty() && self.stdin.is_some() {
            let due = *self.next_beat.get_or_insert(now + BEAT_EVERY);
            if now >= due {
                self.out_buf.push(b'\n');
                self.next_beat = Some(now + BEAT_EVERY);
                self.flush();
            }
        }
        let mut said = Vec::new();
        let ended = drain(&mut self.stdout, |bytes| said.extend(self.out.feed(bytes)));
        drain(&mut self.stderr, |_| {});
        for event in said {
            match event {
                PeerEvent::Offer { missing, .. } if !missing.is_empty() => {
                    return Turn::Declined(format!("missing {}", missing.join(", ")));
                }
                PeerEvent::Offer {
                    bases, prepared, ..
                } => {
                    (self.answered, self.bases, self.prepared) = (true, bases, prepared);
                }
                PeerEvent::Queued { exp_s, arrival } => {
                    (self.exp_s, self.arrival, self.queued) = (exp_s, arrival, true);
                }
                ready @ PeerEvent::Ready { .. } => self.ready = Some(ready),
                PeerEvent::Withdrawn { why } => return Turn::Declined(format!("withdrawn: {why}")),
            }
        }
        let late = !self.answered && now.duration_since(self.opened) >= OFFER_DEADLINE;
        if ended || late {
            Turn::Failed
        } else {
            Turn::Open
        }
    }

    /// Writes the pending bytes until the pipe would wait; a pipe that fails is closed.
    fn flush(&mut self) {
        while let Some(stdin) = self.stdin.as_mut().filter(|_| !self.out_buf.is_empty()) {
            match stdin.write(&self.out_buf) {
                Ok(n) => _ = self.out_buf.drain(..n),
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => return,
                Err(_) => (self.stdin, self.out_buf) = (None, Vec::new()),
            }
        }
    }
}

/// Reads `stream` until a read would wait, handing each chunk to `each`: true once it has ended,
/// when it is closed.
pub(super) fn drain(stream: &mut Option<PipeReader>, mut each: impl FnMut(&[u8])) -> bool {
    let mut buf = [0u8; 16 << 10];
    while let Some(reader) = stream.as_mut() {
        match reader.read(&mut buf) {
            Ok(n @ 1..) => each(buf.get(..n).unwrap_or_default()),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock => return false,
            Ok(_) | Err(_) => *stream = None,
        }
    }
    true
}

impl Drop for Session {
    /// Closes stdin, kills ssh's group and reaps it, which takes a moment at most.
    fn drop(&mut self) {
        self.stdin = None;
        let _ = self.child.signal_group(SIGKILL);
        for _ in 0..1000 {
            if !matches!(self.child.try_reap(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

/// A waiting run's offers: around the run's own hooks, it opens a session to each eligible peer
/// at a waiting line within the offer depth, and serves them before each step.
pub struct Pool<'a> {
    inner: &'a mut dyn Around,
    /// Each eligible host's name and what ssh is given.
    hosts: Vec<(PoolName, PoolName)>,
    /// The request, but for its nonce, age and time left.
    offer: OfferRequest,
    end: Option<Instant>,
    env: Vec<(OsString, OsString)>,
    sessions: BTreeMap<String, Session>,
    /// Sessions opened since the loop last registered them.
    fresh: Vec<String>,
    kept: &'a mut Kept,
    /// Each running stage child: its host, and its stdout, where it names the commit it shipped.
    staging: Vec<(String, Child, PipeReader)>,
    /// Stage children started since the loop last watched them.
    fresh_stages: Vec<i32>,
    first_arrival: Option<WallNs>,
    /// The run's expected wait here, from its last step.
    w_here: Option<Duration>,
    /// The label's typical run time here.
    d_here: Option<u64>,
    /// Each host whose `ready` came too early, and when the run is offered to it again.
    again: BTreeMap<String, Instant>,
}

impl<'a> Pool<'a> {
    /// `None` when the run may not offer: no `[pool]` or an invalid one, not opted in (`where`
    /// or `--where auto`), `--where local`, `--no-wait`, `--from`, a container program, less
    /// than 1 s of `--timeout`, not sendable. The caller does not build one for a restart.
    pub fn new(
        inner: &'a mut dyn Around,
        opts: &RunOpts,
        asked: &Asked,
        (paths, kept): (&Paths, &'a mut Kept),
    ) -> Option<Pool<'a>> {
        let program = opts.argv.first()?.as_encoded_bytes();
        let short = opts.timeout.is_some_and(|t| t < Duration::from_secs(1));
        let here = opts.no_wait || opts.from.is_some() || short || container_program(program);
        // Opt-in is a default, not a control: its anchor is the user's configuration directory,
        // which a clone cannot write; an agent with a shell can ssh by itself.
        let where_ = match opts.place {
            Place::Auto => &Where::Anywhere,
            Place::Local => &Where::Never,
            Place::Default => &asked.entry.where_,
        };
        if here || *where_ == Where::Never {
            return None;
        }
        let pool = match file::pool(paths) {
            Ok(pool) => pool?,
            Err(e) => return say(&format!("{IN_CONFIG}: {e}; this run stays here")),
        };
        let mut hosts = pool.hosts;
        if let Where::Hosts(named) = where_ {
            hosts.retain(|(n, _)| named.contains(n));
            for n in named.iter().filter(|n| !hosts.iter().any(|(k, _)| k == *n)) {
                let n = n.as_str();
                say::<()>(&format!("{IN_CONFIG}: no host {n}; ignoring it"));
            }
        }
        if hosts.is_empty() {
            return None;
        }
        let dir = std::env::current_dir().ok()?;
        let (repo, subdir) = match repo_id(&dir) {
            Ok(id) => id,
            Err(e) => return say(&format!("coreslot: this run stays here: {}", e.0)),
        };
        let argv = opts.argv.iter().map(|a| a.to_str().map(str::to_owned));
        let restart = opts.restart == Some(true);
        let offer = OfferRequest {
            pool: POOL,
            nonce: String::new(),
            caller: pool.name.as_str().to_owned(),
            repo,
            label: String::from_utf8(asked.request.label.as_bytes().to_vec()).ok()?,
            argv: argv.collect::<Option<_>>()?,
            subdir,
            restart: String::from(if restart { "yes" } else { "no" }),
            mem_mib: opts.mem.map(|m| m.0),
            timeout_s: None,
            age_ms: 0,
            needs: asked.entry.needs.clone(),
            prepare: asked.entry.prepare.clone(),
            key: (asked.entry.prepare.as_deref().map(|p| class(Some(p))))
                .and_then(|class| prepare_key(&dir, &class, &asked.entry.prepare_key).ok()),
            stage: false,
            ahead_of: None,
        };
        let end = || opts.timeout.and_then(|t| Instant::now().checked_add(t));
        kept.end = kept.end.or_else(end);
        Some(Pool {
            inner,
            hosts,
            offer,
            end: kept.end,
            env: std::env::vars_os().collect(),
            sessions: BTreeMap::new(),
            fresh: Vec::new(),
            kept,
            staging: Vec::new(),
            fresh_stages: Vec::new(),
            first_arrival: None,
            w_here: None,
            d_here: Some(asked.request.typical_s).filter(|&s| s > 0),
            again: BTreeMap::new(),
        })
    }

    /// Opens a session to each host without one that has not declined and is not backed off;
    /// with `again`, only to a host whose early `ready` the confirm test would now pass.
    fn offer(&mut self, now: Instant, again: bool) {
        for (name, host) in self.hosts.clone() {
            let name = name.as_str().to_owned();
            let backed_off = self.kept.backoff.get(&name).is_some_and(|b| now < b.0);
            let declined = self.kept.declined.contains(&name);
            let due = self.again.get(&name).is_some_and(|&at| now >= at);
            if self.sessions.contains_key(&name) || declined || backed_off || (again && !due) {
                continue;
            }
            self.again.remove(&name);
            match self.open(host.as_str(), now) {
                Ok(s) => {
                    self.sessions.insert(name.clone(), s);
                    self.fresh.push(name);
                }
                Err(_) => self.kept.back_off(&name, now),
            }
        }
    }

    /// Starts ssh to `host` with the request queued, its age counted from the first arrival.
    fn open(&self, host: &str, now: Instant) -> io::Result<Session> {
        let (program, args, env) = ssh_command(host, &self.env);
        let ((in_r, in_w), (out_r, out_w), (err_r, err_w)) =
            (io::pipe()?, io::pipe()?, io::pipe()?);
        // One thread serves every session between the wait's steps: no session may block it.
        for end in [in_w.as_fd(), out_r.as_fd(), err_r.as_fd()] {
            set_nonblocking(end, true)?;
        }
        let child = Child::spawn(&SpawnSpec {
            program: &program,
            args: &args,
            env: &env,
            pass: &[(0, in_r.as_fd()), (1, out_w.as_fd()), (2, err_w.as_fd())],
            group: Group::Own,
            close_others: true,
            search: Search::NoRelativeEntries,
        });
        let child = child.map_err(|_| io::Error::from(ErrorKind::NotFound))?;
        let request = self.request(now);
        let mut out_buf = serde_json::to_vec(&request).map_err(io::Error::other)?;
        out_buf.push(b'\n');
        Ok(Session {
            child,
            stdin: Some(in_w),
            out_buf,
            stdout: Some(out_r),
            stderr: Some(err_r),
            out: MarkReader::new(&request.nonce),
            nonce: request.nonce,
            opened: now,
            next_beat: None,
            answered: false,
            bases: Vec::new(),
            prepared: false,
            queued: false,
            exp_s: None,
            arrival: None,
            ready: None,
        })
    }

    /// The request with a new nonce, its age counted from the first arrival and the time left.
    fn request(&self, now: Instant) -> OfferRequest {
        let wall = RealClock.now().wall.0;
        let age = wall.saturating_sub(self.first_arrival.map_or(wall, |a| a.0));
        OfferRequest {
            nonce: nonce(),
            age_ms: u64::try_from(age / 1_000_000).unwrap_or(0),
            timeout_s: self
                .end
                .map(|end| end.saturating_duration_since(now).as_secs().max(1)),
            ..self.offer.clone()
        }
    }

    /// Each session's turn: one that failed is closed and backed off from; one declined is closed
    /// and never offered again by this run, its reason said once.
    fn serve(&mut self, now: Instant) {
        let mut done = Vec::new();
        for (name, s) in &mut self.sessions {
            match s.turn(now) {
                Turn::Open if s.answered => _ = self.kept.backoff.remove(name),
                Turn::Open => {}
                turn => done.push((name.clone(), turn)),
            }
        }
        for (name, turn) in done {
            self.sessions.remove(&name);
            if let Turn::Declined(why) = turn {
                // Peer to home, a caller bug there and no adversary: its text is escaped.
                say::<()>(&format!("coreslot: waiting here; {name}: {why}"));
                self.kept.declined.insert(name);
            } else {
                self.kept.back_off(&name, now);
            }
        }
    }

    /// The predicted taker among the peers that said `queued`, or `ready` where the confirm test
    /// declines it (a wait of 0 there), when its offer said the run is not `prepared` there and
    /// this run has not staged it: once per peer per run. A `ready` that passes is not staged: the
    /// run goes there and `go` prepares.
    pub fn stage_due(&mut self) -> Option<&str> {
        let peers: Vec<_> = (self.sessions.iter())
            .filter_map(|(n, s)| match &s.ready {
                Some(ready) => self
                    .ask(ready)
                    .filter(stages_on)
                    .map(|_| (n.clone(), Some(0))),
                None => s.queued.then(|| (n.clone(), s.exp_s)),
            })
            .collect();
        let (host, s) = self.sessions.get_key_value(predict(self.w_here, &peers)?)?;
        if s.prepared || self.kept.staged.contains_key(host) {
            return None;
        }
        self.kept.staged.insert(host.clone(), None);
        Some(host)
    }

    /// What the confirm test weighs for the peer's `ready`, once the run has an arrival here.
    fn ask(&self, ready: &PeerEvent) -> Option<Ask> {
        let PeerEvent::Ready {
            d_s,
            prepared,
            forced,
        } = *ready
        else {
            return None;
        };
        let waited = RealClock.now().wall.0.saturating_sub(self.first_arrival?.0);
        Some(Ask {
            w_here: self.w_here,
            waited: Duration::from_nanos(u64::try_from(waited).unwrap_or(0)),
            d_here: self.d_here,
            d_there: d_s,
            has_prepare: self.offer.prepare.is_some(),
            prepared,
            forced,
        })
    }

    /// Starts `coreslot pool-stage` for the peer `name` in the run's directory: on its stdin the
    /// line `{host, request, bases}`, on its stdout the commit it shipped; its stderr goes nowhere,
    /// since `go` names the files a snapshot leaves here.
    fn stage(&mut self, name: &str, now: Instant) -> io::Result<()> {
        let host = self.hosts.iter().find(|(n, _)| n.as_str() == name);
        let host = host.ok_or(ErrorKind::NotFound)?.1.as_str();
        let session = self.sessions.get(name);
        let bases = session.map(|s| s.bases.clone()).unwrap_or_default();
        let ahead_of = session.and_then(|s| s.arrival);
        let request = OfferRequest {
            ahead_of,
            ..self.request(now)
        };
        let line = json!({"host": host, "request": request, "bases": bases});
        let mut line = serde_json::to_vec(&line)?;
        line.push(b'\n');
        let ((in_r, in_w), (out_r, out_w)) = (io::pipe()?, io::pipe()?);
        set_nonblocking(out_r.as_fd(), true)?;
        let (null, exe) = (File::create("/dev/null")?, std::env::current_exe()?);
        let child = Child::spawn(&SpawnSpec {
            program: exe.as_os_str(),
            args: &["pool-stage".into()],
            env: &self.env,
            pass: &[(0, in_r.as_fd()), (1, out_w.as_fd()), (2, null.as_fd())],
            group: Group::Own,
            close_others: true,
            search: Search::NoRelativeEntries,
        });
        let child = child.map_err(|_| io::Error::from(ErrorKind::NotFound))?;
        // Written whole once the child runs, which reads this line first: a long `prepare` makes it
        // more than a pipe holds. Without the read end here, a child gone gives EPIPE, not a wait.
        drop(in_r);
        let _ = (&in_w).write_all(&line);
        self.fresh_stages.push(child.pid());
        self.staging.push((name.to_owned(), child, out_r));
        Ok(())
    }

    /// Records the commit of each stage child that ended with 0; one that failed adds nothing.
    fn reap_stages(&mut self) {
        let staged = &mut self.kept.staged;
        self.staging.retain_mut(|(name, child, out)| {
            let done = child.try_reap();
            if let Ok(Some((Exit::Code(0), _))) = done {
                let mut commit = [0u8; 65];
                let n = out.read(&mut commit).unwrap_or(0);
                let commit = String::from_utf8_lossy(&commit[..n]);
                staged.insert(name.clone(), Some(commit.trim_end().to_owned()));
            }
            matches!(done, Ok(None))
        });
    }
}

impl Around for Pool<'_> {
    fn enqueued(&mut self, name: &TicketName) {
        self.inner.enqueued(name);
        // A ticket's order key is its arrival.
        let arrival = i64::try_from(name.id.order_key).unwrap_or(i64::MAX);
        self.first_arrival.get_or_insert(WallNs(arrival));
    }

    /// `wait` drops `Readable` events, which only wake it, so every session is served here.
    fn before_step(&mut self) {
        self.inner.before_step();
        self.serve(Instant::now());
    }

    /// After a step that left the run waiting, a peer whose early `ready` is now due is offered the
    /// run again, a stage child that ended is recorded, and the predicted peer is staged when it is
    /// due.
    fn stepped(&mut self, w: Option<&Waiting>) {
        self.inner.stepped(w);
        if let Some(w) = w {
            self.w_here = w.expected;
            if w.position <= OFFER_DEPTH {
                self.offer(Instant::now(), true);
            }
            self.reap_stages();
            if let Some(name) = self.stage_due().map(str::to_owned) {
                let _ = self.stage(&name, Instant::now());
            }
        }
    }

    /// At most one `ready` a call: failing the confirm test, its session closes (the peer
    /// releases) and the peer is offered the run again once the test would pass, or at a later
    /// line; passing it, the session leaves the pool with the run. Exactly one taker: adversary,
    /// races; anchor, this single-threaded wait, which returns the one taken run, withdraws its
    /// ticket before `go` is written, and drops every other session with the pool.
    fn taken(&mut self) -> Option<Taken> {
        let first_arrival = self.first_arrival?;
        let ready = self.sessions.iter().find(|(_, s)| s.ready.is_some());
        let host = ready?.0.clone();
        let mut session = self.sessions.remove(&host)?;
        let ask = self.ask(&session.ready.take()?)?;
        if !confirm(&ask) {
            if let Some(due) = due(&ask) {
                let at = Instant::now() + due.saturating_sub(ask.waited);
                self.again.insert(host, at);
            }
            return None;
        }
        // The commit a stage shipped there, once its child ended with 0.
        let staged = self.kept.staged.get(&host).cloned().flatten();
        Some(Taken {
            host,
            session,
            first_arrival,
            staged,
        })
    }

    fn line(&mut self, w: &Waiting, snap: Option<&Snapshot>) {
        self.inner.line(w, snap);
        if w.position <= OFFER_DEPTH {
            self.offer(Instant::now(), false);
        }
    }

    fn register(&mut self, events: &mut EventLoop) {
        self.inner.register(events);
        for pid in self.fresh_stages.drain(..) {
            // Its end wakes the wait, which records it.
            let _ = events.watch_child(pid);
        }
        for name in self.fresh.drain(..) {
            let Some(s) = self.sessions.get(&name) else {
                continue;
            };
            for reader in [&s.stdout, &s.stderr].into_iter().flatten() {
                // Its events only wake the wait, whatever their token.
                let _ = events.watch_read(reader.as_fd(), 0);
            }
        }
    }
}

/// Says `line` on stderr, escaped, for a run that has no other way to say it; nothing to return.
fn say<T>(line: &str) -> Option<T> {
    let line = escape_human(&Untrusted::new(line.as_bytes().to_vec()));
    let _ = writeln!(io::stderr(), "{line}");
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The confirm test's rows, `d` = `d_there − d_here`, unknown on either side 0: a peer ships in
    /// 1 s when prepared or with no `prepare`, else in 120 s; with `W_here` unknown the run must
    /// have waited 60 s; a forced start passes. Mutations: drop the 60 s floor (the 30 s row
    /// grants); a floor of 59 s (the 59 s row grants); a bar clamped at 0 (the known wait of 0
    /// against a peer 100 s faster declines).
    #[test]
    fn confirm_table() {
        // W_here, waited, d_here, d_there, has_prepare, prepared: whether it grants.
        let rows = [
            ((Some(62), 0, Some(10), Some(10), true, true), true),
            ((Some(60), 0, Some(10), Some(10), true, true), false),
            ((Some(181), 0, None, None, true, false), true),
            ((Some(180), 0, None, None, true, false), false),
            ((Some(62), 0, None, None, false, false), true),
            ((Some(62), 0, None, Some(500), false, false), true),
            ((None, 30, Some(130), Some(10), true, true), false),
            ((None, 60, Some(130), Some(10), true, true), true),
            ((None, 59, Some(130), Some(10), true, true), false),
            ((None, 62, Some(10), Some(10), true, true), true),
            ((None, 61, Some(10), Some(10), true, true), false),
            ((Some(0), 0, Some(300), Some(200), false, false), true),
        ];
        for (i, ((w, waited, d_here, d_there, has_prepare, prepared), want)) in
            rows.iter().enumerate()
        {
            let a = Ask {
                w_here: w.map(Duration::from_secs),
                waited: Duration::from_secs(*waited),
                d_here: *d_here,
                d_there: *d_there,
                has_prepare: *has_prepare,
                prepared: *prepared,
                forced: false,
            };
            assert_eq!(confirm(&a), *want, "row {i}");
            assert!(confirm(&Ask { forced: true, ..a }), "row {i} forced");
        }
    }

    /// `due` is the least wait `confirm` grants at, over a grid of known and unknown waits, run
    /// times on either side (a bar below 0 included) and shipping: `confirm` grants at `due` and
    /// not 1 ns before it, and with `due` `None` at no wait. Mutations: `due` without the 60 s
    /// floor, or with a bar clamped at 0, or met rather than passed, each fails a row.
    #[test]
    fn due_agrees_with_confirm() {
        let secs = [None, Some(0), Some(10), Some(130), Some(200), Some(300)];
        let waits = [
            None,
            Some(0),
            Some(60),
            Some(61),
            Some(62),
            Some(180),
            Some(181),
        ];
        let probes = [0, 1, 59, 60, 61, 62, 180, 181, 600, 1 << 20].map(Duration::from_secs);
        for a in grid(&waits, &secs) {
            let at = |waited| confirm(&Ask { waited, ..a });
            let row = format!(
                "{:?} {:?} {:?} {} {}",
                a.w_here, a.d_here, a.d_there, a.has_prepare, a.prepared
            );
            match due(&a) {
                Some(due) => {
                    assert!(at(due), "{row}: not at {due:?}");
                    let before = due.checked_sub(Duration::from_nanos(1));
                    assert!(before.is_none_or(|b| !at(b)), "{row}: before {due:?}");
                }
                None => assert!(probes.iter().all(|&p| !at(p)), "{row}: due None"),
            }
        }
    }

    /// An ask, not forced and with nothing waited, for every combination of a wait here, the two
    /// run times and the two `prepare` flags.
    /// Which `ready` a run stages on, with a `prepare` still to run there: one the confirm test
    /// declines now and would grant later at this wait here. Mutations: stage on every declined
    /// `ready`, and the short known wait here, which the run starts here, stages a peer it never
    /// takes; stage on a `ready` that passes, and the granted rows stage a peer `go` prepares.
    #[test]
    fn stages_on_table() {
        let s = |n| Some(Duration::from_secs(n));
        let ask = |w_here, waited, forced| Ask {
            w_here,
            waited: Duration::from_secs(waited),
            d_here: None,
            d_there: None,
            has_prepare: true,
            prepared: false,
            forced,
        };
        let rows = [
            (
                "no wait known here, early: declined now, granted at 181 s",
                ask(None, 1, false),
                true,
            ),
            (
                "a short wait known here: never granted at it, the run starts here",
                ask(s(10), 1, false),
                false,
            ),
            (
                "a granted ready is not staged: past the bar",
                ask(None, 200, false),
                false,
            ),
            (
                "a granted ready is not staged: a long wait known here",
                ask(s(600), 1, false),
                false,
            ),
            (
                "a granted ready is not staged: forced",
                ask(None, 1, true),
                false,
            ),
        ];
        for (name, a, want) in rows {
            assert_eq!(stages_on(&a), want, "{name}");
        }
    }

    fn grid(waits: &[Option<u64>], secs: &[Option<u64>]) -> Vec<Ask> {
        let mut asks = Vec::new();
        for &w in waits {
            for &d_here in secs {
                for &d_there in secs {
                    for (has_prepare, prepared) in [(false, false), (true, false), (true, true)] {
                        asks.push(Ask {
                            w_here: w.map(Duration::from_secs),
                            waited: Duration::ZERO,
                            d_here,
                            d_there,
                            has_prepare,
                            prepared,
                            forced: false,
                        });
                    }
                }
            }
        }
        asks
    }

    /// The likely taker: the peer with the smallest expected wait, unknown ones last, ties by
    /// name; the home when its own wait is known and smaller.
    #[test]
    fn predict_table() {
        let peers =
            |p: &[(&str, Option<u64>)]| p.iter().map(|(n, e)| (n.to_string(), *e)).collect();
        let three: Vec<_> = peers(&[("down", Some(40)), ("alpha", None), ("beta", Some(40))]);
        let unknown: Vec<_> = peers(&[("beta", None), ("alpha", None)]);
        let s = |n| Some(Duration::from_secs(n));
        assert_eq!(predict(None, &three), Some("beta"));
        assert_eq!(predict(s(40), &three), Some("beta"));
        assert_eq!(predict(s(39), &three), None);
        assert_eq!(predict(None, &unknown), Some("alpha"));
        assert_eq!(predict(s(9999), &unknown), None);
        assert_eq!(predict(None, &[]), None);
    }
}
