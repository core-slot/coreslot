//! The waiting run's side of the pool on its home: one offer session per eligible peer, opened
//! from the run's waiting lines, with its beats, deadline and backoff.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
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
use coreslot_sys::spawn::{Child, Group, Search, SpawnSpec, set_nonblocking};

use super::send::repo_id;
use super::wire::{MarkReader, OfferRequest, POOL, PeerEvent, nonce};
use crate::cli::{RunOpts, Where as Place};
use crate::cmd::run::request::{Asked, container_program};
use crate::cmd::run::wait::Around;
use crate::support::RealClock;

/// Offers open only while the run is this far up its home's queue.
pub const OFFER_DEPTH: u32 = 8;
/// A peer that has not answered the offer by then is killed and backed off from.
pub const OFFER_DEADLINE: Duration = Duration::from_secs(15);
/// The lease beat, an empty line, once the request is out.
const BEAT_EVERY: Duration = Duration::from_secs(5);
/// A failed peer is skipped this long by the run, doubled after each further failure.
const BACKOFF: Duration = Duration::from_secs(60);
const BACKOFF_MAX: Duration = Duration::from_secs(600);
const SIGKILL: i32 = 9;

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

/// One offer session to a peer, from its waiting line to the end of the run's wait.
#[allow(dead_code)] // The grant reads what the peer said.
pub struct Session {
    pub host: String,
    child: Child,
    stdin: Option<PipeWriter>,
    out_buf: Vec<u8>,
    stdout: Option<PipeReader>,
    stderr: Option<PipeReader>,
    out: MarkReader,
    opened: Instant,
    /// Once the request is out, when the next beat is due.
    next_beat: Option<Instant>,
    answered: bool,
    pub bases: Vec<String>,
    pub prepared: bool,
    pub exp_s: Option<u64>,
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
                PeerEvent::Offer {
                    eligible: false,
                    missing,
                    ..
                } => return Turn::Declined(format!("missing {}", missing.join(", "))),
                PeerEvent::Offer {
                    bases, prepared, ..
                } => {
                    (self.answered, self.bases, self.prepared) = (true, bases, prepared);
                }
                PeerEvent::Queued { exp_s } => self.exp_s = exp_s,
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
fn drain(stream: &mut Option<PipeReader>, mut each: impl FnMut(&[u8])) -> bool {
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
    hosts: Vec<(String, String)>,
    /// The request, but for its nonce, age and time left.
    offer: OfferRequest,
    end: Option<Instant>,
    env: Vec<(OsString, OsString)>,
    sessions: BTreeMap<String, Session>,
    /// Sessions opened since the loop last registered them.
    fresh: Vec<String>,
    /// Per host: skipped until, and the next skip.
    backoff: BTreeMap<String, (Instant, Duration)>,
    declined: BTreeSet<String>,
    first_arrival: Option<WallNs>,
}

impl<'a> Pool<'a> {
    /// `None` when the run may not offer: no `[pool]` or an invalid one, not opted in (`where`
    /// or `--where auto`), `--where local`, `--no-wait`, `--from`, a container program, less
    /// than 1 s of `--timeout`, not sendable. The caller does not build one for a restart.
    pub fn new(
        inner: &'a mut dyn Around,
        opts: &RunOpts,
        asked: &Asked,
        paths: &Paths,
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
            Err(e) => {
                return say(&format!(
                    "coreslot: [pool] in config.toml: {}; this run stays here",
                    escaped(&e)
                ));
            }
        };
        let named = |n: &PoolName| match where_ {
            Where::Hosts(hosts) => hosts.contains(n),
            _ => true,
        };
        if let Where::Hosts(named) = where_ {
            for n in named
                .iter()
                .filter(|n| !pool.hosts.iter().any(|(k, _)| k == *n))
            {
                say::<()>(&format!(
                    "coreslot: [pool] in config.toml: no host {}; ignoring it",
                    n.as_str()
                ));
            }
        }
        let hosts = pool.hosts.iter().filter(|(n, _)| named(n));
        let hosts: Vec<_> = hosts
            .map(|(n, h)| (n.as_str().to_owned(), h.as_str().to_owned()))
            .collect();
        if hosts.is_empty() {
            return None;
        }
        let (repo, subdir) = match repo_id(&std::env::current_dir().ok()?) {
            Ok(id) => id,
            Err(e) => return say(&format!("coreslot: this run stays here: {}", e.0)),
        };
        let label = String::from_utf8(asked.request.label.as_bytes().to_vec()).ok()?;
        let argv = opts.argv.iter().map(|a| a.to_str().map(str::to_owned));
        let e = &asked.entry;
        let offer = OfferRequest {
            pool: POOL,
            nonce: String::new(),
            caller: pool.name.as_str().to_owned(),
            repo,
            label,
            argv: argv.collect::<Option<_>>()?,
            subdir,
            restart: if opts.restart == Some(true) {
                "yes"
            } else {
                "no"
            }
            .into(),
            mem_mib: opts.mem.map(|m| m.0),
            timeout_s: None,
            age_ms: 0,
            needs: e.needs.clone(),
            prepare: e.prepare.clone(),
            key: None,
            stage: false,
        };
        Some(Pool {
            inner,
            hosts,
            offer,
            end: opts.timeout.and_then(|t| Instant::now().checked_add(t)),
            env: std::env::vars_os().collect(),
            sessions: BTreeMap::new(),
            fresh: Vec::new(),
            backoff: BTreeMap::new(),
            declined: BTreeSet::new(),
            first_arrival: None,
        })
    }

    /// Opens a session to each host without one that has not declined and is not backed off.
    fn offer(&mut self, now: Instant) {
        for (name, host) in self.hosts.clone() {
            let backed_off = self.backoff.get(&name).is_some_and(|b| now < b.0);
            if self.sessions.contains_key(&name) || self.declined.contains(&name) || backed_off {
                continue;
            }
            match self.open(&name, &host, now) {
                Ok(s) => {
                    self.sessions.insert(name.clone(), s);
                    self.fresh.push(name);
                }
                Err(_) => self.back_off(&name, now),
            }
        }
    }

    /// Starts ssh to `host` with the request queued, its age counted from the first arrival.
    fn open(&self, name: &str, host: &str, now: Instant) -> io::Result<Session> {
        let (program, args, env) = ssh_command(host, &self.env);
        let ((in_r, in_w), (out_r, out_w), (err_r, err_w)) =
            (io::pipe()?, io::pipe()?, io::pipe()?);
        // One thread serves every session between the wait's steps: no session may block it.
        for end in [in_w.as_fd(), out_r.as_fd(), err_r.as_fd()] {
            set_nonblocking(end)?;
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
        let wall = RealClock.now().wall.0;
        let age = wall.saturating_sub(self.first_arrival.map_or(wall, |a| a.0));
        let request = OfferRequest {
            nonce: nonce(),
            age_ms: u64::try_from(age / 1_000_000).unwrap_or(0),
            timeout_s: self
                .end
                .map(|end| end.saturating_duration_since(now).as_secs().max(1)),
            ..self.offer.clone()
        };
        let mut out_buf = serde_json::to_vec(&request).map_err(io::Error::other)?;
        out_buf.push(b'\n');
        Ok(Session {
            host: name.to_owned(),
            child,
            stdin: Some(in_w),
            out_buf,
            stdout: Some(out_r),
            stderr: Some(err_r),
            out: MarkReader::new(&request.nonce),
            opened: now,
            next_beat: None,
            answered: false,
            bases: Vec::new(),
            prepared: false,
            exp_s: None,
            ready: None,
        })
    }

    /// Each session's turn: one that failed is closed and backed off from; one declined is closed
    /// and never offered again by this run, its reason said once.
    fn serve(&mut self, now: Instant) {
        let mut done = Vec::new();
        for (name, s) in &mut self.sessions {
            match s.turn(now) {
                Turn::Open if s.answered => _ = self.backoff.remove(name),
                Turn::Open => {}
                turn => done.push((name.clone(), turn)),
            }
        }
        for (name, turn) in done {
            self.sessions.remove(&name);
            if let Turn::Declined(why) = turn {
                // Peer to home, a caller bug there and no adversary: its text is escaped.
                say::<()>(&format!(
                    "coreslot: waiting here; {name}: {}",
                    escaped(&why)
                ));
                self.declined.insert(name);
            } else {
                self.back_off(&name, now);
            }
        }
    }

    fn back_off(&mut self, name: &str, now: Instant) {
        let next = self.backoff.get(name).map_or(BACKOFF, |b| b.1);
        self.backoff
            .insert(name.to_owned(), (now + next, (next * 2).min(BACKOFF_MAX)));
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

    fn stepped(&mut self, w: Option<&Waiting>) {
        self.inner.stepped(w);
    }

    fn line(&mut self, w: &Waiting, snap: Option<&Snapshot>) {
        self.inner.line(w, snap);
        if w.position <= OFFER_DEPTH {
            self.offer(Instant::now());
        }
    }

    fn register(&mut self, events: &mut EventLoop) {
        self.inner.register(events);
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

/// Says `line` on stderr, for a run that has no other way to say it; nothing to return.
fn say<T>(line: &str) -> Option<T> {
    let _ = writeln!(io::stderr(), "{line}");
    None
}

fn escaped(text: &str) -> String {
    escape_human(&Untrusted::new(text.as_bytes().to_vec()))
}
