//! A ticket's life (PROTOCOL.md sections 10, 12.1 and 13): its enqueue, its refreshes, its
//! election once per second, its admission attempts inside the section, and its cancellation or
//! withdrawal. The decision itself is `decide`'s: a step reads what it needs and acts on it.

use std::ffi::{OsStr, OsString};
use std::io::ErrorKind::NotFound;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::time::Duration;

use coreslot_sys::fs::{Dir, touch};

use crate::config;
use crate::engine::Engine;
use crate::engine::confirm::{Confirm, confirm_room};
use crate::engine::decide::{
    Clock, Decision, History, How, Observer, STALL_AFTER_NS, decide, held_back, reads,
};
use crate::engine::errors::Refusal;
use crate::engine::gate::{AdmissionPath, Gate, calm_left, machine_gate};
use crate::engine::grant::Grant;
use crate::engine::report::{READ, Snapshot, TicketView, WaitReason, hold_view, mem_view};
use crate::errors::{Op, StateError};
use crate::hooks::{self, point};
use crate::memsample::Sampler;
use crate::spec::{Mib, MonoNs, Ns, Pid, Request, TicketId, Untrusted, WallNs};
use crate::store::holds::{LiveHold, probe};
use crate::store::layout::{Entry, read_names};
use crate::store::policy::Stray;
use crate::store::publish::TicketLock;
use crate::store::section::{Busy, Section};
use crate::store::side::{Job, hold_id};
use crate::store::watch::WatchState;
use crate::store::{Count, Store, count};
use crate::wire::bodies::{Hold, Ticket as Body};
use crate::wire::files::Cancel;
use crate::wire::names::{TicketName, order_key};
use crate::wire::strict::MAX_BODY_BYTES;

/// The longest a waiter goes between two refreshes of its ticket. A step refreshes once half of
/// it has passed, and the head again before an entry that may wait once a quarter has.
const REFRESH_EVERY: Duration = Duration::from_secs(2);
/// How often a waiter holds the election.
const ELECT_EVERY: Duration = Duration::from_secs(1);
/// The head's admission retry backs off from the first up to the second.
const HEAD_FIRST_BACKOFF: Duration = Duration::from_millis(250);
const HEAD_MAX_BACKOFF: Duration = Duration::from_millis(500);
/// The longest a step waits to enter the section, a quarter of `REFRESH_EVERY`, so that its
/// waiter keeps refreshing while another client holds the section.
const SECTION_WAIT: Duration = Duration::from_millis(500);

/// A request waiting in the queue: its ticket's lock, which keeps it live, and what its waiter
/// has observed.
pub struct Ticket<'e> {
    engine: &'e Engine,
    /// `None` once the ticket left the queue.
    lock: Option<TicketLock>,
    name: TicketName,
    request: Request,
    arrival: WallNs,
    history: History,
    /// The clocks of the last refresh.
    refreshed: (MonoNs, WallNs),
    /// A refresh gap above the stall time is owed a `gen` bump.
    need_bump: bool,
    next_election: MonoNs,
    backoff: Duration,
    /// The monotonic clock of the last step, from which `due` counts.
    stepped: MonoNs,
    /// Why the last attempt, or the election that made none, left the ticket waiting, and the
    /// head's expected wait when the passing rule knew it.
    last: (WaitReason, Option<Duration>),
    /// The queue as its last listing found it, in queue order, and the `gen` read before the
    /// election that listed it.
    queue: Vec<Listed>,
    listed: Option<u64>,
}

/// A ticket of the waiter's last listing: its name, its body, read once, since a body never
/// changes once published, and its effective order key.
struct Listed {
    name: TicketName,
    body: Body,
    order_key: u64,
}

impl Listed {
    /// The ticket as the decision sees it before it is read: unrefreshed, and live.
    fn view(&self) -> TicketView {
        let b = &self.body;
        TicketView {
            name: self.name.clone(),
            label: Untrusted::new(b.label.as_bytes().to_vec()),
            need: b.need,
            created_ns: b.created_ns,
            order_key: self.order_key,
            refreshed_ns: 0,
            position: 1,
            restart: b.restart,
            pool_from: b.pool_from.clone(),
            quiet: false,
            no_stop: false,
            expected_wait: None,
        }
    }
}

/// A ticket still waiting: its position by its last election, why its last step did not admit
/// it, and the head's expected wait when the passing rule knew it. The holders are not listed: a
/// caller that shows them reads `Engine::snapshot`.
pub struct Waiting {
    pub position: u32,
    pub reason: WaitReason,
    pub expected: Option<Duration>,
}

pub enum Step<'e> {
    Admitted(Grant<'e>),
    Waiting(Waiting),
}

impl Engine {
    /// Publishes a ticket for `req` (PROTOCOL.md section 10.1): in the section, entered within
    /// `bound`, it reconciles when that is due, reads `clock`, publishes the ticket arriving at
    /// `req`'s first arrival or else at the wall time read there, keeps its lock, and bumps `gen`.
    /// A section held for the whole bound refuses, and so does another format, having published
    /// nothing.
    pub fn enqueue(
        &self,
        req: &Request,
        clock: &mut dyn FnMut() -> Clock,
        bound: Duration,
    ) -> Result<Ticket<'_>, Refusal> {
        let sec = self.store().enter(bound)?;
        sec.reconcile().map_err(Refusal::Strict)?;
        let clock = clock();
        let arrival = WallNs(req.arrival.unwrap_or(clock.wall).0.max(0));
        let body = Body {
            label: req.label.clone(),
            need: req.need,
            created_ns: arrival,
            restart: req.restart,
            pool_from: req.pool_from.clone(),
        };
        let published = self.store().publish_ticket(&body, order_key(arrival));
        let (name, lock) = published.map_err(Refusal::Strict)?;
        // A failed bump drops the lock: the ticket is dead at once, for reconciliation.
        sec.bump_gen().map_err(Refusal::Strict)?;
        Ok(Ticket {
            engine: self,
            lock: Some(lock),
            name,
            request: req.clone(),
            arrival,
            history: History::default(),
            refreshed: (clock.mono, arrival),
            need_bump: false,
            next_election: MonoNs(0),
            backoff: Duration::ZERO,
            stepped: clock.mono,
            last: (WaitReason::BehindTicket, None),
            queue: Vec::new(),
            listed: None,
        })
    }
}

impl<'e> Ticket<'e> {
    /// One step of waiting (PROTOCOL.md section 10), reading `clock` once for its election and
    /// again once inside the section. It refreshes the ticket when half of `REFRESH_EVERY` has
    /// passed, bumping `gen` after a gap above the stall time, and reads the queue. A
    /// well-formed cancel request refuses; a start request enters the section for a forced
    /// start. Otherwise, once its election is due, it elects; a waiter behind a live ticket
    /// without a typical run time or a container request waits a second, and any other enters
    /// the section and attempts admission there: the head within `SECTION_WAIT`, backing off from
    /// 0.25 s to 0.5 s while it is not admitted, a waiter that may pass it once per election, at
    /// once. Once the ticket left the queue every step refuses as cancelled.
    pub fn step(
        &mut self,
        clock: &mut dyn FnMut() -> Clock,
        sampler: &mut Sampler,
    ) -> Result<Step<'e>, Refusal> {
        let now = clock();
        self.stepped = now.mono;
        if self.lock.is_none() {
            return Err(Refusal::Cancelled);
        }
        if since(now.mono, self.refreshed.0) >= REFRESH_EVERY / 2 {
            self.refresh(now)?;
            if self.need_bump {
                self.bump()?;
            }
        }
        let (st, id) = (self.engine.store(), self.name.id);
        let cancelled = requested(st, Entry::Cancel, &id).map_err(Refusal::Strict)?;
        let forced = requested(st, Entry::Start, &id).map_err(Refusal::Strict)?;
        if !forced && !cancelled && now.mono < self.next_election {
            return Ok(Step::Waiting(self.waiting()));
        }
        let snap = self.queue(now, false, (cancelled, forced));
        let snap = snap.map_err(Refusal::Strict)?;
        let obs = observer(&snap, self.name.id, &self.request, forced, None);
        let (d, history) = decide(&snap, &obs, std::mem::take(&mut self.history));
        self.history = history;
        let head = !forced && self.history.position() == 1;
        if !head && !forced {
            self.backoff = Duration::ZERO;
            self.next_election = after(now.mono, ELECT_EVERY);
        }
        match d {
            Decision::Cancelled => return Err(self.cancelled(None)),
            Decision::Wait(WaitReason::BehindTicket, w) => {
                self.last = (WaitReason::BehindTicket, w);
                return Ok(Step::Waiting(self.waiting()));
            }
            _ => {}
        }
        if head && since(now.mono, self.refreshed.0) >= REFRESH_EVERY / 4 {
            self.refresh(now)?;
        }
        let busy = if head {
            WaitReason::SectionBusy
        } else {
            WaitReason::BehindTicket
        };
        self.last = (busy, None);
        let (st, bound) = (
            self.engine.store(),
            SECTION_WAIT * u32::from(head || forced),
        );
        let entered = if forced {
            st.enter(bound)
        } else {
            st.enter_to_admit(bound)
        };
        match entered {
            Ok(sec) => {
                let inside = clock();
                self.stepped = inside.mono;
                if let Some(g) = self.attempt(&sec, forced, inside, sampler)? {
                    return Ok(Step::Admitted(g));
                }
            }
            Err(Busy::Held) => {}
            Err(b) => return Err(Refusal::from(b)),
        }
        if head {
            self.backoff = (self.backoff * 2).clamp(HEAD_FIRST_BACKOFF, HEAD_MAX_BACKOFF);
            self.next_election = after(now.mono, self.backoff);
        }
        Ok(Step::Waiting(self.waiting()))
    }

    /// The ticket's name in the queue.
    pub fn name(&self) -> &TicketName {
        &self.name
    }

    /// How long after the last step's clock the ticket next has work due: its next election or
    /// head attempt, or its next refresh, whichever comes first; 0 before its first step and once
    /// it left the queue.
    pub fn due(&self) -> Duration {
        if self.lock.is_none() {
            return Duration::ZERO;
        }
        let refresh = after(self.refreshed.0, REFRESH_EVERY / 2);
        since(self.next_election.min(refresh), self.stepped)
    }

    /// Withdraws the ticket (PROTOCOL.md section 13.2): it drops the lock, so that the ticket is
    /// dead at once, and leaves as a cancelled ticket does in a section entered at once; a held
    /// section leaves it to reconciliation. Withdrawing a ticket that left the queue does nothing.
    pub fn withdraw(mut self) -> Result<(), StateError> {
        self.close()
    }

    /// The attempt in the section `sec` (PROTOCOL.md section 12.1) at `clock`: a cancel request
    /// found refuses it first; but for a forced start, the configuration, the machine and the live
    /// holds, where steps 1c to 4 may stop it; then the queue read there, but by a container
    /// request with a hold live, which takes no step 5; the decision, with the room confirmed only
    /// once it would admit where the reference client measures; then step 7 when it admits.
    fn attempt(
        &mut self,
        sec: &Section<'_>,
        forced: bool,
        clock: Clock,
        sampler: &mut Sampler,
    ) -> Result<Option<Grant<'e>>, Refusal> {
        let id = self.name.id;
        if requested(self.engine.store(), Entry::Cancel, &id).map_err(Refusal::Strict)? {
            return Err(self.cancelled(Some(sec)));
        }
        let mut snap = Snapshot::queue_only(Vec::new(), clock);
        if !forced {
            // An invalid configuration or an unknown memory is the attempt's state error.
            let reading = self
                .engine
                .config()
                .and_then(|c| Ok((c, config::machine()?)));
            let (cfg, m) = reading.map_err(Refusal::Strict)?;
            let live = sec.live_holds().map_err(Refusal::Strict)?.0;
            let quiet = self.engine.store().marks(Entry::Quiet);
            let quiet = quiet.map_err(Refusal::Strict)?;
            let view = |h: &LiveHold| {
                let marked = hold_id(&h.name).is_some_and(|id| quiet.contains(&id));
                hold_view(h, clock.wall, m.total, None, (marked, false))
            };
            snap.holds = live.iter().map(view).collect();
            snap.mem = Some(mem_view(&cfg, &m, &live, clock.wall));
            snap.live = live;
            if let Some(why) = held_back(&snap, &self.request) {
                self.last = (why, None);
                return Ok(None);
            }
        }
        if !self.request.real_memory || snap.live.is_empty() {
            let queue = self.queue(clock, true, (false, forced));
            snap.tickets = queue.map_err(Refusal::Strict)?.tickets;
        }
        let watch = self.engine.store().read_watch();
        let mut obs = observer(&snap, self.name.id, &self.request, forced, Some(&watch));
        let (d, h) = decide_confirmed(&snap, &mut obs, &self.history, sampler);
        self.history = h;
        match d {
            Decision::Cancelled => Err(self.cancelled(Some(sec))),
            Decision::Wait(reason, w) => {
                self.last = (reason, w);
                Ok(None)
            }
            Decision::Admit(how, w) => self
                .admit(sec, (how, w), obs.gate, watch, clock.wall)
                .map(Some),
        }
    }

    /// The queue as this waiter decides on it at `clock`, with its own well-formed cancel request
    /// when one was found; a cancelled or started ticket reads no ticket, for neither decision
    /// reads one. Outside the section `queue/` is listed again only once `gen` changed since the
    /// last listing, as the reference client rescans; inside, always, as its re-election lists
    /// the tickets ahead. Then what the decision reads of the tickets is read afresh.
    fn queue(
        &mut self,
        clock: Clock,
        in_section: bool,
        (cancelled, forced): (bool, bool),
    ) -> Result<Snapshot, StateError> {
        let mine = cancelled.then_some(self.name.id);
        let mut snap = Snapshot::queue_only(mine.into_iter().collect(), clock);
        if cancelled || forced {
            return Ok(snap);
        }
        if in_section {
            self.list()?;
        } else {
            let n = self.engine.store().r#gen()?.n;
            if self.listed != Some(n) {
                self.list()?;
                self.listed = Some(n);
            }
        }
        snap.tickets = self.queue.iter().map(Listed::view).collect();
        self.read_ahead(&mut snap, in_section)?;
        Ok(snap)
    }

    /// Lists `queue/` and the order overrides, in queue order: a ticket listed before keeps its
    /// body, a new one's is read once, and a malformed one or a stray takes no place (PROTOCOL.md
    /// section 7.2). Its mtime and liveness are read only where the decision reads them.
    fn list(&mut self) -> Result<(), StateError> {
        count(Count::Listing);
        let st = self.engine.store();
        let (orders, _) = st.orders()?;
        let mut queue = Vec::new();
        let Some(d) = st.existing_dir(Entry::Queue)? else {
            self.queue = queue;
            return Ok(());
        };
        let path = st.path().join(Entry::Queue.row().name);
        for file in read_names(&d, &path)? {
            let Some(name) = TicketName::parse(file.as_bytes()) else {
                continue;
            };
            let body = match self.queue.iter().find(|l| l.name == name) {
                Some(l) => l.body.clone(),
                None => {
                    let mut o = match st.open_in(&d, Entry::Queue, &file, READ) {
                        Ok(o) => o,
                        Err(Stray::State(e)) => return Err(e),
                        Err(_) => continue,
                    };
                    let bytes = o.read_body(MAX_BODY_BYTES);
                    let bytes = bytes.map_err(|e| Op::Read.at(&path.join(&file), e))?;
                    count(Count::Decode);
                    let Ok(body) = Body::decode(&bytes) else {
                        continue;
                    };
                    body
                }
            };
            let order = orders.iter().find(|o| o.0 == name.id);
            let order_key = order.map_or(name.id.order_key, |o| o.1);
            queue.push(Listed {
                name,
                body,
                order_key,
            });
        }
        queue.sort_by_key(|l| (l.order_key, l.name.id.pid, l.name.id.seq));
        self.queue = queue;
        Ok(())
    }

    /// Reads afresh, one ticket at a time, what the decision on `snap` reads of the tickets it
    /// reads, until it reads none that was not read in this call: each one's mtime and, where the
    /// decision reads it, its liveness. A ticket gone or replaced by a stray leaves the snapshot,
    /// as it would a listing. `queue/` is opened once, at the first ticket read.
    fn read_ahead(&self, snap: &mut Snapshot, in_section: bool) -> Result<(), StateError> {
        let (st, mut read, mut dir) = (self.engine.store(), Vec::new(), None);
        loop {
            let unread = |&(i, live): &(usize, bool)| {
                let id = snap.tickets.get(i).map(|t| t.name.id);
                id.is_some_and(|id| !read.contains(&(id, true)) && !read.contains(&(id, live)))
            };
            let next = reads(snap, self.name.id, &self.history, in_section);
            let Some((i, live)) = next.into_iter().find(unread) else {
                return Ok(());
            };
            let Some(t) = snap.tickets.get_mut(i) else {
                return Ok(());
            };
            if dir.is_none() {
                dir = Some(st.existing_dir(Entry::Queue)?);
            }
            let found = match &dir {
                Some(Some(d)) => look(st, d, &OsString::from(t.name.format()), live)?,
                _ => None,
            };
            match found {
                Some((mtime, dead)) => {
                    t.refreshed_ns = mtime;
                    if live {
                        t.position = u32::from(!dead);
                    }
                    read.push((t.name.id, live));
                }
                None => _ = snap.tickets.remove(i),
            }
        }
    }

    /// Step 7 (PROTOCOL.md section 12.1): the start recorded for spacing when the gate asks it,
    /// the hold published, the ticket's marks moved to it, and the ticket and its side files
    /// removed, with a `gen` bump. The grant carries how and with which `W` it was admitted.
    fn admit(
        &mut self,
        sec: &Section<'_>,
        (how, expected): (How, Option<Duration>),
        gate: Gate,
        mut watch: WatchState,
        now: WallNs,
    ) -> Result<Grant<'e>, Refusal> {
        if let Gate::Go {
            record_admit: Some(at),
        } = gate
        {
            watch.detector.last_admit_ns = Some(at);
            // A start it could not record only spaces the next one less.
            let _ = sec.write_watch(&watch);
        }
        let req = &self.request;
        let pid = Pid::new(i64::from(std::process::id())).ok_or_else(|| {
            let detail = "the process id is out of range".into();
            Refusal::Strict(StateError::Machine { detail })
        })?;
        let body = Hold {
            label: req.label.clone(),
            pid,
            start_ns: WallNs(now.0.max(0)),
            arrival_ns: self.arrival,
            need: req.need,
            typical_s: req.typical_s,
            stops: 0,
            footprint: Mib(0),
            d_user_ns: Ns(0),
            d_sys_ns: Ns(0),
            d_page_wait_ns: Ns(0),
            normal_share: 0.0,
            sampled_ns: WallNs(0),
            victim: false,
            learned: false,
            child_exited: false,
            cpu_ns: Ns(0),
            typical_cpu_s: 0.0,
            stall_ewma: 0.0,
            container: false,
            no_cpu_s: 0,
            asked: Mib(0),
            trimmed: false,
            target: None,
            forced: how == How::Forced,
            pool_from: req.pool_from.clone(),
        };
        let (name, hold) = sec.publish_hold(&body).map_err(Refusal::Strict)?;
        // A mark lost to a state error fails open, and what stays of the ticket is dead.
        let _ = sec.move_marks(&self.name.id, &name);
        self.lock = None;
        let _ = leave(sec, &self.name, Job::Admitted(&self.name.id));
        Ok(Grant {
            hold,
            name,
            how,
            need: req.need,
            arrival_ns: self.arrival,
            expected,
            engine: self.engine,
        })
    }

    /// A cancel request found (PROTOCOL.md section 13.1): the ticket leaves as a withdrawn one,
    /// inside `sec` when the attempt found it there.
    fn cancelled(&mut self, sec: Option<&Section<'_>>) -> Refusal {
        match sec {
            Some(sec) => {
                self.lock = None;
                let _ = leave(sec, &self.name, Job::Withdrawn(&self.name.id));
            }
            None => _ = self.close(),
        }
        Refusal::Cancelled
    }

    /// Drops the lock, then in a section entered at once reconciles when that is due and leaves
    /// as a withdrawn ticket; a held section or another format leaves the dead ticket behind.
    fn close(&mut self) -> Result<(), StateError> {
        if self.lock.take().is_none() {
            return Ok(());
        }
        match self.engine.store().enter(Duration::ZERO) {
            Ok(sec) => {
                sec.reconcile()?;
                leave(&sec, &self.name, Job::Withdrawn(&self.name.id))
            }
            Err(Busy::State(e)) => Err(e),
            Err(_) => Ok(()),
        }
    }

    /// Sets the ticket's mtime through its lock to the wall clock `clock` read (PROTOCOL.md
    /// section 10.2), as the reference client does, and notes a gap since the last refresh above
    /// the stall time on either clock.
    fn refresh(&mut self, clock: Clock) -> Result<(), Refusal> {
        if let Some(lock) = &self.lock {
            let queue = self.engine.store().path().join(Entry::Queue.row().name);
            let path = queue.join(self.name.format());
            let touched = touch(lock.as_fd(), clock.wall.0);
            touched.map_err(|e| Refusal::Strict(Op::Chtimes.at(&path, e)))?;
        }
        point("ticket.refreshed");
        let (mono, wall) = self.refreshed;
        let wall_gap = i128::from(clock.wall.0) - i128::from(wall.0);
        let stall = Duration::from_nanos(STALL_AFTER_NS);
        self.need_bump |= since(clock.mono, mono) > stall || wall_gap > i128::from(STALL_AFTER_NS);
        self.refreshed = (clock.mono, clock.wall);
        Ok(())
    }

    /// The `gen` bump a long refresh gap owes, so that every waiter rescans, in a section
    /// entered at once; a held section leaves it to the next refresh.
    fn bump(&mut self) -> Result<(), Refusal> {
        let sec = match self.engine.store().enter(Duration::ZERO) {
            Ok(sec) => sec,
            Err(Busy::Held) => return Ok(()),
            Err(b) => return Err(Refusal::from(b)),
        };
        let bumped = sec.reconcile().and_then(|_| sec.bump_gen());
        bumped.map_err(Refusal::Strict)?;
        self.need_bump = false;
        Ok(())
    }

    fn waiting(&self) -> Waiting {
        let (reason, expected) = self.last;
        Waiting {
            position: self.history.position(),
            reason,
            expected,
        }
    }
}

/// Removes the ticket `name`, whose lock is gone, and the side files `job`'s step removes, then
/// bumps `gen` whatever was removed (an extra wake is harmless); the first error once all three
/// were tried.
fn leave(sec: &Section<'_>, name: &TicketName, job: Job<'_>) -> Result<(), StateError> {
    let removed = sec.remove(Entry::Queue, &OsString::from(name.format()));
    let side = sec.remove_side_files(job);
    removed.and(side).and(sec.bump_gen())
}

/// Whether a well-formed request of `e`, a cancel or a start request, names the ticket `id`; a
/// missing, stray or malformed one does not.
fn requested(st: &Store, e: Entry, id: &TicketId) -> Result<bool, StateError> {
    let name = OsString::from(id.format());
    let mut o = match st.open_entry(e, &name, READ) {
        Ok(o) => o,
        Err(Stray::State(err)) => return Err(err),
        Err(_) => return Ok(false),
    };
    let body = o.read_body(MAX_BODY_BYTES);
    let body = body.map_err(|err| Op::Read.at(&st.path().join(e.row().name).join(&name), err))?;
    Ok(Cancel::decode(&body).is_ok())
}

/// The ticket `file` of `queue/`, `d`, its mtime and, with `live`, whether it is dead, its lock
/// probed and released at once; without, its mtime alone, through `lstat`, as the reference
/// client watches the front of the queue. `None` when it is gone, or with `live` a stray.
fn look(st: &Store, d: &Dir, file: &OsStr, live: bool) -> Result<Option<(i64, bool)>, StateError> {
    let path = st.path().join(Entry::Queue.row().name).join(file);
    if !live {
        return match d.stat_at(file) {
            Ok(s) => Ok(Some((s.mtime_ns, false))),
            Err(e) if e.kind() == NotFound => Ok(None),
            Err(e) => Err(Op::Lstat.at(&path, e)),
        };
    }
    match st.open_in(d, Entry::Queue, file, READ) {
        Ok(o) => Ok(Some((o.stat.mtime_ns, probe(&o.file, &path)?))),
        Err(Stray::State(e)) => Err(e),
        Err(_) => Ok(None),
    }
}

fn after(t: MonoNs, d: Duration) -> MonoNs {
    MonoNs(t.0.saturating_add(u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)))
}

fn since(now: MonoNs, then: MonoNs) -> Duration {
    Duration::from_nanos(now.0.saturating_sub(then.0))
}

/// What `decide` reads besides the snapshot for the waiter `me` asking `req`, at the snapshot's
/// clock. Without `watch` (outside the section) only the election is acted on, so the gate, the
/// calm and the pressure are read with it alone.
pub fn observer(
    snap: &Snapshot,
    me: TicketId,
    req: &Request,
    forced: bool,
    watch: Option<&WatchState>,
) -> Observer {
    let now = snap.now.wall;
    let (gate, calm, pressure) = match watch {
        None => (Gate::Go { record_admit: None }, Duration::ZERO, None),
        Some(w) => {
            let mem = snap.mem.as_ref();
            let room = mem.and_then(|m| if req.real_memory { m.real_room } else { m.room });
            let path = match () {
                () if forced => AdmissionPath::Forced,
                () if snap.live.is_empty() => AdmissionPath::Idle,
                () if req.restart => AdmissionPath::Restart {
                    need: req.need,
                    room,
                },
                () => AdmissionPath::Head,
            };
            (
                machine_gate(path, w, now),
                calm_left(w, now),
                pressure_normal(),
            )
        }
    };
    Observer {
        me,
        request: req.clone(),
        forced,
        confirm: Confirm::NotChecked,
        gate,
        pressure_normal: pressure,
        calm_left: calm,
        in_section: watch.is_some(),
    }
}

/// The decision for `obs` on `snap` after `history`, with the room confirmed only where the
/// reference client measures it: once it would admit by turn, by duration or out of turn, with
/// the memory read. The confirmation is left in `obs`.
pub fn decide_confirmed(
    snap: &Snapshot,
    obs: &mut Observer,
    history: &History,
    sampler: &mut Sampler,
) -> (Decision, History) {
    let (d, h) = decide(snap, obs, history.clone());
    let confirms = matches!(
        d,
        Decision::Admit(How::Turn | How::Duration | How::OutOfTurn, _)
    );
    match (confirms, &snap.mem) {
        (true, Some(m)) => {
            let (need, now) = (obs.request.need, snap.now.wall);
            obs.confirm = confirm_room(sampler, &snap.live, need, m.reserve, now, m.total);
            decide(snap, obs, history.clone())
        }
        _ => (d, h),
    }
}

/// Whether the kernel's memory pressure level is normal: the test hook's reading `PressureLevel`
/// first, else the kernel's (macOS: 1 normal, 2 warning, 4 critical). A level of 0, Linux's,
/// and one that cannot be read are `None`.
fn pressure_normal() -> Option<bool> {
    let level = match hooks::reading("PressureLevel") {
        Some(l) => u32::try_from(l).ok(),
        None => coreslot_sys::host::pressure_level().ok(),
    };
    level.filter(|&l| l != 0).map(|l| l == 1)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
pub(crate) mod tests {
    use std::ffi::OsString;

    use super::*;
    use crate::engine::decide::How;
    use crate::engine::tests::paths_in;
    use crate::memsample::HostSample;
    use crate::spec::{HostNs, Label, Mib};
    use crate::store::layout::Entry;
    use crate::store::policy::tests::{Scratch, ok};
    use crate::store::publish::HoldLock;
    use crate::store::section::tests::{START, WAIT, alone, entered, hold};
    use crate::store::side::hold_id;
    use crate::store::watch::WatchState;
    use crate::watch::{Detector, Level};
    use crate::wire::files::Cancel;

    const MS: u64 = 1_000_000;

    /// An engine over a new state directory, with `config` as its configuration when not empty.
    pub(crate) fn engine(s: &Scratch, config: &str) -> Engine {
        let Ok(e) = Engine::with_paths(paths_in(s)) else {
            panic!("the engine did not open");
        };
        if !config.is_empty() {
            std::fs::write(&e.paths().config_file, config).unwrap();
        }
        e
    }

    /// The clocks `ms` milliseconds into a test.
    pub(crate) fn at(ms: u64) -> Clock {
        let ns = ms * MS;
        Clock {
            wall: WallNs(START + i64::try_from(ns).unwrap()),
            mono: MonoNs(1_000_000 * MS + ns),
            host: HostNs(ns),
        }
    }

    fn request(need: u64) -> Request {
        Request {
            need: Mib(need),
            label: Label::new(b"build x/y".to_vec()).unwrap(),
            restart: false,
            real_memory: false,
            typical_s: 0,
            arrival: None,
            pool_from: None,
        }
    }

    pub(crate) fn enqueue(e: &Engine, need: u64, ms: u64) -> Ticket<'_> {
        match e.enqueue(&request(need), &mut || at(ms), WAIT) {
            Ok(t) => t,
            Err(r) => panic!("{}", r.text()),
        }
    }

    pub(crate) fn step<'e>(t: &mut Ticket<'e>, ms: u64) -> Result<Step<'e>, String> {
        t.step(&mut || at(ms), &mut Sampler::new())
            .map_err(|r| r.text())
    }

    pub(crate) fn admitted(s: Result<Step<'_>, String>) -> Grant<'_> {
        match s {
            Ok(Step::Admitted(g)) => g,
            Ok(Step::Waiting(w)) => panic!("waiting: {}", w.reason.text()),
            Err(e) => panic!("{e}"),
        }
    }

    fn waiting(s: Result<Step<'_>, String>) -> (u32, WaitReason) {
        match s {
            Ok(Step::Waiting(w)) => (w.position, w.reason),
            Ok(Step::Admitted(g)) => panic!("admitted: {:?}", g.how),
            Err(e) => panic!("{e}"),
        }
    }

    /// Steps `t` whenever it is due from `from` until `to` ms, and returns each step's time and
    /// what it found.
    fn drive(t: &mut Ticket<'_>, from: u64, to: u64) -> Vec<(u64, (u32, WaitReason))> {
        let (mut now, mut steps) = (from, Vec::new());
        while now < to {
            steps.push((now, waiting(step(t, now))));
            now += u64::try_from(t.due().as_millis()).unwrap();
        }
        steps
    }

    /// Another run's live hold needing `need`, marked quiet when `quiet`, live while the returned
    /// lock is.
    fn other_hold(e: &Engine, need: u64, quiet: bool) -> HoldLock {
        let sec = entered(e.store().enter(WAIT));
        let (name, lock) = ok(sec.publish_hold(&hold(0, need)));
        if quiet {
            ok(sec.mark(Entry::Quiet, &hold_id(&name).unwrap()));
        }
        lock
    }

    /// A fresh green sample at `ms` whose yellow cleared a second before, with no start recorded
    /// since: the next start with a hold live goes and is recorded for spacing. It returns
    /// `watch.json` as written.
    fn spacing_window(e: &Engine, ms: u64) -> Vec<u8> {
        let host = HostNs(1_000_000 * MS);
        let sample = HostSample {
            decomp: 0,
            swap_ins: 0,
            psi_some_us: None,
            swap_used: Mib(0),
            swap_free: Mib(0),
            vm_volume_free: None,
            mem_available: None,
            wall_ns: host,
            awake_ns: MonoNs(1),
        };
        let detector = Detector {
            level: Level::Green,
            yellow_cleared_ns: Some(HostNs(host.0 - 1_000 * MS)),
            ..Detector::default()
        };
        let w = WatchState {
            sampled_ns: at(ms).wall,
            sample: Some(sample),
            detector,
            ..WatchState::default()
        };
        ok(entered(e.store().enter(WAIT)).write_watch(&w));
        std::fs::read(e.store().path().join("watch.json")).unwrap()
    }

    /// A well-formed cancel or start request's body.
    fn request_body() -> Vec<u8> {
        let body = Cancel {
            requested_ns: at(0).wall,
            requester_pid: 1,
        };
        body.encode().unwrap()
    }

    fn names(e: &Engine, d: Entry) -> Vec<OsString> {
        ok(e.store().names(d))
    }

    fn generation(e: &Engine) -> u64 {
        ok(e.store().r#gen()).n
    }

    /// The head with no hold live starts by the idle rule (PROTOCOL.md section 12.1 step 7): its
    /// hold says its need and its ticket's arrival, its marks move to the hold, its ticket and
    /// order override go, and `gen` is bumped. Released, the hold and its marks go and `gen` is
    /// bumped again. Mutation: leave the ticket's order file behind at admission.
    #[test]
    fn an_idle_head_is_admitted_and_nothing_of_its_ticket_stays() {
        if !alone("engine::ticket::tests::an_idle_head_is_admitted_and_nothing_of_its_ticket_stays")
        {
            return;
        }
        let s = Scratch::new();
        let e = engine(&s, "");
        let g0 = generation(&e);
        let mut t = enqueue(&e, 384, 0);
        assert_eq!(generation(&e), g0 + 1, "the enqueue bumps gen");
        let id = t.name.id;
        let sec = entered(e.store().enter(WAIT));
        ok(sec.write_order(&id, id.order_key));
        ok(sec.mark(Entry::Quiet, &id));
        drop(sec);
        let g = admitted(step(&mut t, 0));
        assert_eq!(
            (g.how, g.need, g.arrival_ns),
            (How::Idle, Mib(384), at(0).wall)
        );
        let holds = ok(e.store().live_holds_unlocked());
        let body = holds[0].body.as_ref().unwrap();
        assert_eq!(
            (body.need, body.arrival_ns, body.forced),
            (Mib(384), at(0).wall, false)
        );
        assert_eq!(
            names(&e, Entry::Queue),
            [] as [OsString; 0],
            "the ticket stays"
        );
        assert_eq!(
            names(&e, Entry::Order),
            [] as [OsString; 0],
            "the override stays"
        );
        let moved = ok(e.store().marks(Entry::Quiet));
        assert_eq!(
            moved,
            [hold_id(&g.name).unwrap()],
            "the mark is not the hold's"
        );
        assert_eq!(generation(&e), g0 + 2, "the admission bumps gen");
        ok(g.release());
        assert_eq!(
            names(&e, Entry::Holds),
            [] as [OsString; 0],
            "the hold stays"
        );
        assert_eq!(ok(e.store().marks(Entry::Quiet)), []);
        assert_eq!(generation(&e), g0 + 3, "the release bumps gen");
    }

    /// A start request admits the ticket at once past a quiet job, and its hold says `forced`; a
    /// forced start records no start for spacing, while an ordinary one with a hold live in the
    /// same window does. Mutations: take the forced start's gate on the head's path, and its row
    /// writes `watch.json`; record no start, and the ordinary row reddens.
    #[test]
    fn a_forced_start_records_no_start_for_spacing_and_an_ordinary_one_does() {
        for forced in [true, false] {
            let s = Scratch::new();
            let e = engine(&s, "[memory]\nreserve = 0\n");
            let _other = other_hold(&e, 1, forced);
            let mut t = enqueue(&e, 1, 0);
            let id = t.name.id;
            if forced {
                ok(e.store()
                    .publish_request(Entry::Start, &id, &request_body()));
            }
            let before = spacing_window(&e, 0);
            let g = admitted(step(&mut t, 0));
            let after = std::fs::read(e.store().path().join("watch.json")).unwrap();
            let holds = ok(e.store().live_holds_unlocked());
            let mine = holds.iter().find(|h| h.name == g.name).unwrap();
            assert_eq!(mine.body.as_ref().map(|b| b.forced), Some(forced));
            if forced {
                assert_eq!(g.how, How::Forced);
                assert!(after == before, "a forced start wrote watch.json");
                assert_eq!(names(&e, Entry::Start), [] as [OsString; 0]);
            } else {
                assert_eq!(g.how, How::Turn);
                let recorded = e.store().read_watch().detector.last_admit_ns;
                assert_eq!(recorded, Some(HostNs(1_000_000 * MS)), "no start recorded");
            }
        }
    }

    /// A cancel request found on a step ends the wait as a refusal, ahead of a start request, and
    /// a withdrawal ends it too: either removes the ticket, its cancel and start requests, its
    /// order override and its marks, and bumps `gen` once. Mutation: remove the ticket alone.
    #[test]
    fn a_cancelled_or_withdrawn_ticket_leaves_nothing() {
        if !alone("engine::ticket::tests::a_cancelled_or_withdrawn_ticket_leaves_nothing") {
            return;
        }
        for cancel in [true, false] {
            let s = Scratch::new();
            let e = engine(&s, "");
            let mut t = enqueue(&e, 128, 0);
            let id = t.name.id;
            let body = request_body();
            let sec = entered(e.store().enter(WAIT));
            ok(sec.write_order(&id, 5));
            ok(sec.mark(Entry::Quiet, &id));
            ok(sec.mark(Entry::NoStop, &id));
            drop(sec);
            ok(e.store().publish_request(Entry::Start, &id, &body));
            let g0 = generation(&e);
            if cancel {
                ok(e.store().publish_request(Entry::Cancel, &id, &body));
                let refused = step(&mut t, 0).err();
                assert_eq!(refused, Some(Refusal::Cancelled.text()));
            } else {
                t.withdraw().unwrap_or_else(|e| panic!("{}", e.text()));
            }
            let dirs = [Entry::Queue, Entry::Cancel, Entry::Start, Entry::Order];
            for d in dirs.into_iter().chain([Entry::Quiet, Entry::NoStop]) {
                assert_eq!(names(&e, d), [] as [OsString; 0], "{d:?}, cancel {cancel}");
            }
            assert_eq!(generation(&e), g0 + 1, "cancel {cancel}");
        }
    }

    /// A waiter without a typical run time behind a live ticket, stepped when due, steps once per
    /// second and waits behind it, second in the queue, reading no hold and entering no section:
    /// with `holds/` unreadable it still waits, and `admit.lock` names no new entry. The election
    /// of the next second finds the ticket ahead withdrawn and starts. Mutations: elect every 2 s;
    /// list the holds in the election.
    #[test]
    fn a_waiter_behind_a_live_ticket_elects_once_per_second_and_reads_no_hold() {
        use std::os::unix::fs::PermissionsExt;
        let s = Scratch::new();
        let e = engine(&s, "");
        drop(other_hold(&e, 128, false)); // holds/ exists, its one hold dead
        let ahead = enqueue(&e, 128, 0);
        let mut w = enqueue(&e, 128, 0);
        let (holds, lock) = (s.state().join("holds"), s.state().join("admit.lock"));
        let mode = |m| std::fs::set_permissions(&holds, std::fs::Permissions::from_mode(m));
        let entered = std::fs::read(&lock).unwrap();
        mode(0).unwrap();
        let steps = drive(&mut w, 0, 5_000);
        mode(0o700).unwrap();
        let want: Vec<_> = (0..5)
            .map(|i| (i * 1_000, (2, WaitReason::BehindTicket)))
            .collect();
        assert_eq!(steps, want);
        assert_eq!(
            std::fs::read(&lock).unwrap(),
            entered,
            "a section was entered"
        );
        ok(ahead.withdraw());
        assert_eq!(admitted(step(&mut w, 5_000)).how, How::Idle);
    }

    /// Known defect, kept on purpose as the reference client has it: a waiter stopped between its
    /// election and its section counts the stop as time it watched the head. The clock moves 30 s
    /// between the step's two readings, the head ahead never refreshed, and the waiter, watching
    /// it for 39 s, calls it STALLED and starts. Mutation: read the clock once per step, and the
    /// waiter waits behind the head.
    #[test]
    fn known_defect_a_stop_between_the_election_and_the_section_counts_as_watched() {
        // Its waiter enters the section with a zero bound: alone, so that no concurrent spawn
        // still holds the description of a section it just left.
        let name = "engine::ticket::tests::known_defect_a_stop_between_the_election_and_the_section_counts_as_watched";
        if !alone(name) {
            return;
        }
        let s = Scratch::new();
        let e = engine(&s, "");
        let _ahead = enqueue(&e, 128, 0);
        let req = Request {
            typical_s: 5,
            ..request(128)
        };
        let Ok(mut w) = e.enqueue(&req, &mut || at(0), WAIT) else {
            panic!("not enqueued");
        };
        for ms in (0..=8).map(|s| s * 1_000) {
            assert_eq!(
                waiting(step(&mut w, ms)),
                (2, WaitReason::BehindHead),
                "{ms}"
            );
        }
        let mut reads = [at(9_000), at(39_000)].into_iter().cycle();
        let stopped = w.step(&mut || reads.next().unwrap(), &mut Sampler::new());
        assert_eq!(admitted(stopped.map_err(|r| r.text())).how, How::Idle);
    }

    /// A malformed cancel or start request naming the ticket is ignored: it neither refuses the
    /// waiter nor starts it past a quiet job. Mutations: trust the listed cancel request; trust
    /// the listed start request.
    #[test]
    fn a_malformed_cancel_or_start_request_is_ignored() {
        let s = Scratch::new();
        let e = engine(&s, "");
        let _quiet = other_hold(&e, 128, true);
        let mut t = enqueue(&e, 128, 0);
        for d in [Entry::Cancel, Entry::Start] {
            ok(e.store().publish_request(d, &t.name.id, b"{}"));
        }
        assert_eq!(waiting(step(&mut t, 0)), (1, WaitReason::Quiet));
    }

    /// The head held back by a quiet job retries on its backoff, 0.25 s after its first attempt
    /// and then every 0.5 s, refreshing before each entry that may wait once 0.5 s passed since
    /// the last refresh, so no step only refreshes. Mutation: back off up to 2 s.
    #[test]
    fn the_head_retries_on_its_backoff() {
        let s = Scratch::new();
        let e = engine(&s, "");
        let _quiet = other_hold(&e, 128, true);
        let mut t = enqueue(&e, 128, 0);
        let times: Vec<u64> = drive(&mut t, 0, 2_000).iter().map(|s| s.0).collect();
        assert_eq!(times, [0, 250, 750, 1_250, 1_750]);
        assert_eq!(waiting(step(&mut t, 2_000)), (1, WaitReason::Quiet));
    }

    /// While another client holds the section the head waits with the section busy, and an
    /// enqueue refuses at the end of its bound having published nothing. Mutation: refuse a held
    /// section as a timeout.
    #[test]
    fn a_held_section_keeps_the_head_waiting_and_refuses_an_enqueue() {
        let s = Scratch::new();
        let e = engine(&s, "");
        let mut t = enqueue(&e, 128, 0);
        let sec = entered(e.store().enter(WAIT));
        assert_eq!(waiting(step(&mut t, 0)), (1, WaitReason::SectionBusy));
        let bound = Duration::from_millis(300);
        let r = e.enqueue(&request(128), &mut || at(0), bound);
        assert!(matches!(r, Err(Refusal::SectionHeld)));
        drop(sec);
        assert_eq!(names(&e, Entry::Queue).len(), 1);
    }

    /// A ticket arrives at the wall clock read inside the section: A, whose caller read the clock
    /// first, waits for the section while B enters, reads the clock and publishes; A sorts
    /// behind B. A restart's first arrival keeps its place ahead of both. Mutations: read the
    /// clock before entering, and A sorts ahead; ignore the first arrival, and it sorts last.
    #[test]
    fn a_ticket_that_entered_second_sorts_behind() {
        let s = Scratch::new();
        let e = engine(&s, "");
        let reads = std::sync::atomic::AtomicU64::new(1);
        let tick = || at(reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) * 1_000);
        let sec = entered(e.store().enter(WAIT));
        let a = std::thread::scope(|sc| {
            let a = sc.spawn(|| e.enqueue(&request(1), &mut || tick(), WAIT).map(|t| t.name));
            std::thread::sleep(Duration::from_millis(200));
            let (label, need) = (Label::new(b"b".to_vec()).unwrap(), Mib(1));
            let (created_ns, restart) = (tick().wall, false);
            let b = Body {
                label,
                need,
                created_ns,
                restart,
                pool_from: None,
            };
            let _b = ok(e.store().publish_ticket(&b, order_key(b.created_ns)));
            drop(sec);
            a.join().unwrap().unwrap_or_else(|r| panic!("{}", r.text()))
        });
        let first = Some(at(0).wall);
        let _c = e.enqueue(
            &Request {
                arrival: first,
                ..request(1)
            },
            &mut || at(9_000),
            WAIT,
        );
        let queue = ok(e.snapshot(None, || at(9_000))).tickets;
        let labels: Vec<&[u8]> = queue.iter().map(|t| t.label.as_bytes()).collect();
        assert_eq!(
            labels,
            [&b"build x/y"[..], b"b", b"build x/y"],
            "A {}",
            a.format()
        );
    }

    /// A waiter whose refresh comes more than 10 s after the last bumps `gen` once, so that every
    /// waiter rescans. Mutation: never bump.
    #[test]
    fn a_refresh_after_a_long_gap_bumps_gen() {
        let s = Scratch::new();
        let e = engine(&s, "");
        let _quiet = other_hold(&e, 128, true);
        let mut t = enqueue(&e, 128, 0);
        assert_eq!(waiting(step(&mut t, 0)), (1, WaitReason::Quiet));
        let g0 = generation(&e);
        assert_eq!(waiting(step(&mut t, 9_000)), (1, WaitReason::Quiet));
        assert_eq!(generation(&e), g0, "a gap of 9 s");
        assert_eq!(waiting(step(&mut t, 20_000)), (1, WaitReason::Quiet));
        assert_eq!(generation(&e), g0 + 1, "a gap of 11 s");
    }

    /// A refresh sets the ticket's mtime to the wall clock its step read, as the reference
    /// client does, not to the kernel's: a test that steps the wall clock reads the refresh on
    /// the stepped clock. Mutation: touch with the kernel's time (`UTIME_NOW`).
    #[test]
    fn a_refresh_sets_the_mtime_to_the_steps_wall_clock() {
        let s = Scratch::new();
        let e = engine(&s, "");
        let _quiet = other_hold(&e, 128, true);
        let mut t = enqueue(&e, 128, 0);
        assert_eq!(waiting(step(&mut t, 1_000)), (1, WaitReason::Quiet));
        let path = s.state().join("queue").join(t.name.format());
        let mtime = std::fs::metadata(path).unwrap().modified().unwrap();
        let since = mtime.duration_since(std::time::UNIX_EPOCH).unwrap();
        assert_eq!(since.as_nanos(), u128::try_from(at(1_000).wall.0).unwrap());
    }

    /// A ticket ahead that died, or left `queue/`, with no `gen` bump is passed over at the
    /// waiter's next election, which reads it afresh: dead by its probe, gone by its open.
    /// Mutations: never apply the probe's liveness, and the waiter waits behind the dead ticket;
    /// keep a gone ticket, and it waits behind the removed one.
    #[test]
    fn a_ticket_ahead_dead_or_gone_without_a_gen_bump_is_passed_at_the_next_election() {
        for gone in [false, true] {
            let s = Scratch::new();
            let e = engine(&s, "");
            let mut w = enqueue(&e, 128, 0);
            let body = crate::store::publish::tests::ticket(1);
            let (name, lock) = ok(e.store().publish_ticket(&body, 1));
            assert_eq!(waiting(step(&mut w, 0)), (2, WaitReason::BehindTicket));
            let path = s.state().join("queue").join(name.format());
            // Gone: its file is removed and its lock kept; dead: its lock is dropped.
            let kept = if gone {
                std::fs::remove_file(path).unwrap();
                Some(lock)
            } else {
                drop(lock);
                None
            };
            assert_eq!(admitted(step(&mut w, 1_000)).how, How::Idle, "gone {gone}");
            drop(kept);
        }
    }

    /// A stopped ticket at the front, watched through the front window while a live ticket
    /// nearer the waiter ends each election, is STALLED once that one leaves: the window read its
    /// unchanged mtime all along. Mutation: skip the window's `lstat`, and the window watches
    /// mtime 0, so the stopped ticket's first examination restarts its timer.
    #[test]
    fn the_front_window_watches_the_real_mtime() {
        let s = Scratch::new();
        let e = engine(&s, "");
        let near = enqueue(&e, 128, 0);
        let mut w = enqueue(&e, 128, 0);
        let body = crate::store::publish::tests::ticket(1);
        let (_stopped, _lock) = ok(e.store().publish_ticket(&body, 1));
        let path = s.state().join("queue").join(near.name.format());
        for ms in (0..=10).map(|s| s * 1_000) {
            let at = std::time::UNIX_EPOCH + Duration::from_millis(1_000_000 + ms);
            let f = std::fs::File::options().write(true).open(&path).unwrap();
            f.set_modified(at).unwrap();
            assert_eq!(
                waiting(step(&mut w, ms)),
                (3, WaitReason::BehindTicket),
                "{ms}"
            );
        }
        ok(near.withdraw());
        assert_eq!(admitted(step(&mut w, 11_000)).how, How::Idle);
    }

    /// A waiter third in the queue opens `queue/` twice on its first step, to list it and to read
    /// ahead, and once its election comes round with `gen` unchanged it opens `gen` and the ticket
    /// just ahead of it and nothing else, decoding no ticket; the head held back by a quiet job
    /// lists no queue, since step 1c stops it before the re-election, and reads the configuration
    /// once, as every attempt reads it afresh: it opens `gen`, `admit.lock`, `FORMAT` and the live
    /// hold. Counts are entries opened, tickets decoded, listings of the queue and configuration
    /// reads. Mutations: open `queue/` again for each ticket, and the first count reddens; list
    /// the queue on every step, and the waiter's row does; build the step's own snapshot besides
    /// the attempt's, and the head's does.
    #[test]
    fn a_waiter_reads_gen_and_the_ticket_ahead_and_a_held_back_head_lists_no_queue() {
        use crate::store::counted;
        let s = Scratch::new();
        let e = engine(&s, "");
        let _quiet = other_hold(&e, 128, true);
        let mut head = enqueue(&e, 128, 0);
        let _second = enqueue(&e, 128, 0);
        let mut third = enqueue(&e, 128, 0);
        crate::store::DIRS.with(|n| n.set(0));
        assert_eq!(waiting(step(&mut third, 0)), (3, WaitReason::BehindTicket));
        assert_eq!(
            crate::store::DIRS.with(|n| n.get()),
            2,
            "directories opened"
        );
        assert_eq!(waiting(step(&mut head, 0)), (1, WaitReason::Quiet));
        counted();
        assert_eq!(
            waiting(step(&mut third, 1_000)),
            (3, WaitReason::BehindTicket)
        );
        assert_eq!(counted(), [2, 0, 0, 0, 0], "the waiter's step");
        assert_eq!(waiting(step(&mut head, 250)), (1, WaitReason::Quiet));
        assert_eq!(counted(), [4, 0, 0, 1, 0], "the head's step");
    }

    /// The head held back by a room too short reads nothing the steps after it read: its step
    /// opens `gen`, `admit.lock`, `FORMAT` and the live hold and reads the configuration, but
    /// lists no queue and opens neither its order override nor `watch.json`. Counts as in the
    /// test above. Mutation: read the queue and `watch.json` before steps 1c to 4, and the step
    /// lists the queue once and opens two entries more.
    #[test]
    fn a_head_held_back_by_the_room_reads_no_queue_order_or_watch() {
        use crate::store::counted;
        let s = Scratch::new();
        let e = engine(&s, "[memory]\nreserve = 0\n");
        let _big = other_hold(&e, 1 << 30, false);
        let mut head = enqueue(&e, 128, 0);
        let sec = entered(e.store().enter(WAIT));
        ok(sec.write_order(&head.name.id, head.name.id.order_key));
        ok(sec.write_watch(&WatchState::default()));
        drop(sec);
        assert_eq!(waiting(step(&mut head, 0)), (1, WaitReason::RoomShort));
        counted();
        assert_eq!(waiting(step(&mut head, 250)), (1, WaitReason::RoomShort));
        assert_eq!(counted(), [4, 0, 0, 1, 0], "the head's step");
    }

    /// The attempt reads only what its steps read, as the reference client does. A cancel request
    /// refuses it before the configuration, the machine and the holds are read, so an invalid
    /// configuration beside one is no state error; a container request with a hold live takes no
    /// step 5, so it lists neither `queue/` nor `order/` and an unreadable `queue/` does not stop
    /// it. Counts as in the tests above. Mutations: read the configuration before the cancel
    /// request, and the first row refuses with its state error; read the queue for a container
    /// request, and the second row lists it and decodes two tickets, and the third refuses.
    #[test]
    fn the_attempt_skips_the_reads_its_steps_do_not_take() {
        use std::os::unix::fs::PermissionsExt;
        let (container, cancelled) = (Ok(Some(How::Container)), Err(Refusal::Cancelled.text()));
        let rows = [
            (true, 0o700, cancelled, [3, 0, 0, 0, 0]),
            (false, 0o700, container.clone(), [3, 0, 0, 1, 0]),
            (false, 0, container, [2, 0, 0, 1, 0]),
        ];
        for (cancel, mode, want, counts) in rows {
            let s = Scratch::new();
            let reserve = if cancel { "\"x\"" } else { "0" };
            let e = engine(&s, &format!("[memory]\nreserve = {reserve}\n"));
            let (_hold, _ahead) = (other_hold(&e, 1, false), enqueue(&e, 128, 0));
            let mut req = request(128);
            req.real_memory = !cancel;
            let Ok(mut t) = e.enqueue(&req, &mut || at(0), WAIT) else {
                panic!("not enqueued");
            };
            if cancel {
                ok(e.store()
                    .publish_request(Entry::Cancel, &t.name.id, &request_body()));
            }
            let queue = s.state().join("queue");
            let set = |m| std::fs::set_permissions(&queue, std::fs::Permissions::from_mode(m));
            set(mode).unwrap();
            let sec = entered(e.store().enter(WAIT));
            crate::store::counted();
            let got = t.attempt(&sec, false, at(0), &mut Sampler::new());
            let got = (got.map(|g| g.map(|g| g.how)), crate::store::counted());
            set(0o700).unwrap();
            let got = (got.0.map_err(|r| r.text()), got.1);
            assert_eq!(got, (want, counts), "cancel {cancel}, mode {mode:o}");
        }
    }

    /// The attempt's decision, without step 7, and the history it leaves, with the queue read
    /// before steps 1c to 4 instead of after them and the watch state read whatever they find.
    fn queue_first(t: &mut Ticket<'_>, sec: &Section<'_>, clock: Clock) -> (Decision, String) {
        let (e, id) = (t.engine, t.name.id);
        let cancelled = ok(requested(e.store(), Entry::Cancel, &id));
        let mut snap = ok(t.queue(clock, true, (cancelled, false)));
        let (cfg, m) = (ok(e.config()), ok(config::machine()));
        let (live, quiet) = (ok(sec.live_holds()).0, ok(e.store().marks(Entry::Quiet)));
        let view = |h: &LiveHold| {
            let marked = hold_id(&h.name).is_some_and(|id| quiet.contains(&id));
            hold_view(h, clock.wall, m.total, None, (marked, false))
        };
        snap.holds = live.iter().map(view).collect();
        snap.mem = Some(mem_view(&cfg, &m, &live, clock.wall));
        snap.live = live;
        let watch = e.store().read_watch();
        let mut obs = observer(&snap, id, &t.request, false, Some(&watch));
        let (d, h) = decide_confirmed(&snap, &mut obs, &t.history, &mut Sampler::new());
        (d, format!("{h:?}"))
    }

    /// On one state each, the attempt decides as `queue_first` does and leaves the same history:
    /// at the exits of steps 1c to 4 (a quiet job, a room too short), with a cancel request
    /// beside a room too short, with a live ticket ahead, and on an idle machine. Mutation: test
    /// steps 1c to 4 before the cancel request, and the cancelled row waits.
    #[test]
    fn the_attempt_decides_as_when_it_read_the_queue_first() {
        use WaitReason::{BehindHead, Quiet, RoomShort};
        let (wait, big) = (|r| Decision::Wait(r, None), 1 << 30);
        let rows = [
            (Some((128, true)), false, false, wait(Quiet)),
            (Some((big, false)), false, false, wait(RoomShort)),
            (Some((big, false)), true, false, Decision::Cancelled),
            (Some((big, true)), false, true, wait(Quiet)),
            (Some((128, false)), false, true, wait(BehindHead)),
            (None, false, false, Decision::Admit(How::Idle, None)),
        ];
        for (hold, cancel, ahead, want) in rows {
            let s = Scratch::new();
            let e = engine(&s, "[memory]\nreserve = 0\n");
            let _hold = hold.map(|(need, quiet)| other_hold(&e, need, quiet));
            let _ahead = ahead.then(|| enqueue(&e, 128, 0));
            let mut t = enqueue(&e, 128, 0);
            if cancel {
                ok(e.store()
                    .publish_request(Entry::Cancel, &t.name.id, &request_body()));
            }
            let sec = entered(e.store().enter(WAIT));
            let old = queue_first(&mut t, &sec, at(0));
            let new = match t.attempt(&sec, false, at(0), &mut Sampler::new()) {
                Ok(Some(g)) => Decision::Admit(g.how, g.expected),
                Ok(None) => Decision::Wait(t.last.0, t.last.1),
                Err(Refusal::Cancelled) => Decision::Cancelled,
                Err(r) => panic!("{}", r.text()),
            };
            let row = format!("hold {hold:?}, cancel {cancel}, ahead {ahead}");
            assert_eq!(old, (want, format!("{:?}", t.history)), "{row}");
            assert_eq!(new, want, "{row}");
        }
    }
}
