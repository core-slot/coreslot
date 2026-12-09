//! What a client shows of the state directory: one snapshot read outside the admission section,
//! one view per hold and per ticket, why a ticket waits, and one size formatter. `status`,
//! `doctor`, the run's waiting line and the run log render these views and derive nothing of a
//! hold on their own: whether its run measures it, whether its need follows what the run uses
//! and whether a person may stop it are each one predicate here.

use std::ffi::OsStr;
use std::io::Read;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::time::Duration;

use coreslot_sys::fs::{Dir, OpenHow, try_lock_exclusive};
use serde::{Deserialize, Serialize};

use crate::config::{self, Config, Machine, Mode};
use crate::engine::Engine;
use crate::engine::decide::Clock;
use crate::engine::gate::{GateReason, calm_left};
use crate::engine::reserve::{expected_wait, left_s, reserve, room};
use crate::errors::{Op, StateError};
use crate::memsample::Sampler;
use crate::spec::{
    HoldName, HostNs, Mib, Pid, PoolName, ProcRoot, TicketId, Untrusted, WallNs, format_mib,
};
use crate::state::{fresh, room_of};
use crate::store::degraded::DegradedRecord;
use crate::store::format::FormatState;
use crate::store::r#gen::Gen;
use crate::store::holds::{LiveHold, probe_named};
use crate::store::layout::{Entry, read_names};
use crate::store::policy::{FILE_MODE, Stray};
use crate::store::side::hold_id;
use crate::store::{Count, Ignored, Store, count};
use crate::watch::{Level, RunningHold, stop_preview};
use crate::wire::admitlock::AdmitLock;
use crate::wire::bodies::{Hold, Ticket};
use crate::wire::files::Cancel;
use crate::wire::names::TicketName;
use crate::wire::strict::MAX_BODY_BYTES;

/// The state directory as one read outside the section saw it, judged at `now`. It can be
/// momentarily inconsistent.
pub struct Snapshot {
    pub format: FormatState,
    pub r#gen: Gen,
    pub section: SectionInfo,
    /// `None` when the configuration or the machine's memory cannot be read; `config_error` says
    /// why.
    pub mem: Option<MemView>,
    pub watch: WatchView,
    /// The live holds, in name order.
    pub holds: Vec<HoldView>,
    /// The same holds as listed, each with its body when it parses: what admission reads.
    pub live: Vec<LiveHold>,
    /// The queue in queue order: by the order key an override gives, else the name's.
    pub tickets: Vec<TicketView>,
    /// The runs sent to a peer that still run, oldest first.
    pub sent: Vec<SentRun>,
    pub cancel_requests: Vec<TicketId>,
    pub start_requests: Vec<StartRequest>,
    pub degraded: Option<DegradedRecord>,
    /// Per directory: names outside the grammar, strays, and malformed tickets and overrides.
    pub ignored: Ignored,
    pub config_error: Option<String>,
    pub now: Clock,
}

/// The admission section: whether a client is inside it now, and what `admit.lock`'s body records
/// of the last one that entered, `None` when it is missing or malformed. For display only.
pub struct SectionInfo {
    pub held: bool,
    pub recorded: Option<AdmitLock>,
}

/// The memory budget.
pub struct MemView {
    /// What the live holds reserve together.
    pub reserved: Mib,
    /// What admission keeps free: the reserve's percent of the machine.
    pub reserve: Mib,
    pub reserve_pct: u8,
    pub total: Mib,
    /// `None`, and the two rooms with it, when the headroom cannot be read.
    pub headroom: Option<Mib>,
    /// What a new job may take; below 0 when the holds and the reserve take more than there is.
    pub room: Option<i64>,
    /// The headroom less the reserve: a container request's room.
    pub real_room: Option<i64>,
    /// What everything outside coreslot uses: the machine less the headroom and the live holds'
    /// footprints, never below 0; `None` with the headroom.
    pub outside: Option<Mib>,
}

impl MemView {
    /// `outside` as a whole percent of the machine, rounded down.
    pub fn outside_pct(&self) -> Option<u64> {
        let pct = |o: Mib| u128::from(o.0) * 100 / u128::from(self.total.0.max(1));
        self.outside
            .map(|o| u64::try_from(pct(o)).unwrap_or(u64::MAX))
    }
}

/// The watchdog, from the newest shared sample.
pub struct WatchView {
    pub level: Level,
    pub excess: f64,
    /// When the newest sample was taken, by the wall clock; 0 with none.
    pub sampled_ns: WallNs,
    /// The sample is young enough for admission to read.
    pub fresh: bool,
    /// The mode in force on this machine.
    pub mode: Mode,
    /// The configuration's own mode while this machine's override replaces it.
    pub configured: Option<Mode>,
    /// The last round was written under enforce and a hold it listed is live and still a victim,
    /// so it still stops that hold whatever the mode is now (PROTOCOL.md section 23.5).
    pub enforce_round_live: bool,
    /// The hold the next stop round lists first, from a fresh sample.
    pub next_victim: Option<HoldName>,
    /// The running jobs of a fresh sample whose label has no normal share yet.
    pub learning: usize,
}

/// The memory budget and the watchdog's gate as admission read them, without the queue or the
/// process table.
pub struct Budget {
    /// `None` when the configuration or the machine's memory cannot be read.
    pub mem: Option<MemView>,
    /// The newest shared sample's level.
    pub level: Level,
    /// That sample is young enough for admission to read.
    pub fresh: bool,
}

/// A live hold as every renderer shows it. A hold whose body does not parse is shown from its
/// name: it reserves the cold start need, and all its body would say is absent or false.
pub struct HoldView {
    pub name: HoldName,
    pub label: Untrusted,
    pub pid: Pid,
    pub start_ns: WallNs,
    pub arrival_ns: Option<WallNs>,
    /// What it reserves now.
    pub reserved: Mib,
    /// The need it was admitted with.
    pub asked: Mib,
    pub target: Option<Mib>,
    pub footprint: Option<Mib>,
    pub typical_s: Option<u64>,
    /// What remains of `typical_s`, never below 0.
    pub left_s: Option<u64>,
    pub stops: u64,
    /// When its run last wrote a sample.
    pub sampled_ns: Option<WallNs>,
    pub measured: bool,
    pub follows: bool,
    pub trimmed: bool,
    pub forced: bool,
    pub pool_from: Option<PoolName>,
    pub stoppable: bool,
    pub container: bool,
    pub quiet: bool,
    pub no_stop: bool,
    pub child_exited: bool,
    /// `None` when the process table could not be read.
    pub owner_exited: Option<bool>,
    /// How long its tree has used next to no CPU, in s, while its run measures it; 0 otherwise.
    pub no_cpu_s: u64,
}

/// A ticket of the queue.
pub struct TicketView {
    pub name: TicketName,
    pub label: Untrusted,
    pub need: Mib,
    pub created_ns: WallNs,
    /// Its effective order key: its override's, else its name's (PROTOCOL.md section 9).
    pub order_key: u64,
    /// The entry's last refresh, as a token: never compare it with a clock.
    pub refreshed_ns: i64,
    /// 1 for the first live ticket; 0 for a dead one, whose lock nobody holds.
    pub position: u32,
    pub restart: bool,
    pub pool_from: Option<PoolName>,
    pub quiet: bool,
    pub no_stop: bool,
    /// The expected wait of PROTOCOL.md section 10.3, on the first live ticket only; `None` where
    /// the rule leaves it unknown.
    pub expected_wait: Option<Duration>,
}

/// A run this machine sent to a peer: the body of its file in `pool/away/`, which its run keeps
/// locked until it removes it at its exit.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct SentRun {
    pub label: String,
    pub host: String,
    pub since_ns: i64,
}

/// A pending start request, and when it was written; `None` when its body is malformed.
pub struct StartRequest {
    pub id: TicketId,
    pub requested_ns: Option<WallNs>,
}

/// Why a ticket's last step did not admit it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitReason {
    BehindTicket,
    SectionBusy,
    RoomShort,
    BehindHead,
    WatchLevel,
    WatchSpacing,
    RestartStale,
    RestartLevel,
    /// The calm the restart still needs: the run log's `calm_left_s`.
    RestartCalm {
        left: Duration,
    },
    RestartMargin,
    /// A job marked quiet runs: no other job is admitted.
    Quiet,
}

impl WaitReason {
    /// The reason as the run log names it.
    pub fn text(self) -> &'static str {
        use WaitReason::*;
        match self {
            BehindTicket => "behind_ticket",
            SectionBusy => "section_busy",
            RoomShort => "room_short",
            BehindHead => "behind_head",
            WatchLevel => "watch_level",
            WatchSpacing => "watch_spacing",
            RestartStale => "restart_stale",
            RestartLevel => "restart_level",
            RestartCalm { .. } => "restart_calm",
            RestartMargin => "restart_margin",
            Quiet => "quiet",
        }
    }
}

impl From<GateReason> for WaitReason {
    fn from(g: GateReason) -> WaitReason {
        match g {
            GateReason::WatchLevel => WaitReason::WatchLevel,
            GateReason::WatchSpacing => WaitReason::WatchSpacing,
            GateReason::RestartStale => WaitReason::RestartStale,
            GateReason::RestartLevel => WaitReason::RestartLevel,
            GateReason::RestartCalm { left } => WaitReason::RestartCalm { left },
            GateReason::RestartMargin => WaitReason::RestartMargin,
        }
    }
}

/// Whether the run of `b` measures it at `now`: its command has not exited and its last sample
/// is fresh (`state::fresh`). What the hold reserves and its idle mark follow it.
pub fn measured(b: &Hold, now: WallNs) -> bool {
    !b.child_exited && fresh(b.sampled_ns, now)
}

/// Whether the need of `b` follows what its run uses rather than the need it asked: its body
/// carries that need, which its run writes while it follows its footprint over a learned window
/// or after a trim, with a target or without.
pub fn follows(b: &Hold) -> bool {
    b.asked > Mib(0)
}

/// Whether the owner of a live hold at `pid` has exited while a descendant keeps the hold's
/// lock, from `alive`, the process table's answer; `None` when the table could not be read, for
/// unknown is not exited. Pids 0 and 1, the kernel's and init's, are never a run's.
pub fn owner_exited(pid: Pid, alive: Option<bool>) -> Option<bool> {
    alive.map(|alive| pid.get() < 2 || !alive)
}

/// Whether a reader may offer to stop the run of `b`: its body marks it a victim, its command has
/// not exited, and the process table showed its owner alive at a pid of at least 2. A convenience
/// that stops no one: `stop` checks the process table again just before it signals.
pub fn stoppable(b: &Hold, owner_exited: Option<bool>) -> bool {
    b.victim && !b.child_exited && owner_exited == Some(false)
}

/// The hold `h` as shown at `now` on a machine of `total`, with its owner's state and its marks
/// (quiet, do not stop).
pub(crate) fn hold_view(
    h: &LiveHold,
    now: WallNs,
    total: Mib,
    owner_exited: Option<bool>,
    marks: (bool, bool),
) -> HoldView {
    let b = h.body.as_ref();
    let reserved = reserve(h, now, total);
    let is = |f: fn(&Hold) -> bool| b.is_some_and(f);
    let measured = b.is_some_and(|b| measured(b, now));
    HoldView {
        name: h.name.clone(),
        label: Untrusted::new(b.map(|b| b.label.as_bytes().to_vec()).unwrap_or_default()),
        pid: h.name.pid,
        start_ns: h.name.start_ns,
        arrival_ns: b.map(|b| b.arrival_ns).filter(|t| t.0 > 0),
        reserved,
        asked: b.filter(|b| follows(b)).map_or(reserved, |b| b.asked),
        target: b.and_then(|b| b.target),
        footprint: b.map(|b| b.footprint).filter(|f| f.0 > 0),
        typical_s: b.map(|b| b.typical_s).filter(|&s| s > 0),
        left_s: b.filter(|b| b.typical_s > 0).map(|b| left_s(b, now)),
        stops: b.map_or(0, |b| b.stops),
        sampled_ns: b.map(|b| b.sampled_ns).filter(|t| t.0 > 0),
        measured,
        follows: is(follows),
        trimmed: is(|b| b.trimmed),
        forced: is(|b| b.forced),
        pool_from: b.and_then(|b| b.pool_from.clone()),
        stoppable: b.is_some_and(|b| stoppable(b, owner_exited)),
        container: is(|b| b.container),
        quiet: marks.0,
        no_stop: marks.1,
        child_exited: is(|b| b.child_exited),
        owner_exited,
        no_cpu_s: b.filter(|_| measured).map_or(0, |b| b.no_cpu_s),
    }
}

/// The memory of a machine `m` with the live holds `live` at `now`, under the configuration `c`.
pub fn mem_view(c: &Config, m: &Machine, live: &[LiveHold], now: WallNs) -> MemView {
    let (total, reserved) = (m.total, live.iter().map(|h| reserve(h, now, m.total)));
    let kept = c.kept(total);
    let footprints = (live.iter().filter_map(|h| h.body.as_ref())).map(|b| b.footprint);
    let used = footprints.fold(Mib(0), Mib::saturating_add);
    MemView {
        reserved: reserved.fold(Mib(0), Mib::saturating_add),
        reserve: kept,
        reserve_pct: c.reserve_pct,
        total,
        headroom: m.headroom,
        room: (m.headroom).map(|hr| room(hr, kept, live, now, total)),
        real_room: (m.headroom).map(|hr| room_of(hr, kept, std::iter::empty())),
        outside: (m.headroom).map(|hr| total.saturating_sub(hr).saturating_sub(used)),
    }
}

/// A ticket of `queue/` as the snapshot read it: its body, its mtime and whether it is dead.
struct Queued {
    name: TicketName,
    body: Ticket,
    refreshed_ns: i64,
    dead: bool,
}

pub(crate) const READ: OpenHow = OpenHow {
    write: false,
    create_excl: false,
    append: false,
    mode: FILE_MODE,
};

impl Snapshot {
    /// A waiter's view at `now`: the queue alone, its tickets added by the caller, with the cancel
    /// requests it found. It read nothing else, so the rest is an empty directory's, and a
    /// ticket's position says only whether it is dead.
    pub(crate) fn queue_only(cancel_requests: Vec<TicketId>, now: Clock) -> Snapshot {
        let watch = WatchView {
            level: Level::default(),
            excess: 0.0,
            sampled_ns: WallNs(0),
            fresh: false,
            mode: Mode::default(),
            configured: None,
            enforce_round_live: false,
            next_victim: None,
            learning: 0,
        };
        Snapshot {
            format: FormatState::Ours,
            r#gen: Gen {
                n: 0,
                reconciled_ns: WallNs(0),
            },
            section: SectionInfo {
                held: false,
                recorded: None,
            },
            mem: None,
            watch,
            holds: Vec::new(),
            live: Vec::new(),
            tickets: Vec::new(),
            sent: Vec::new(),
            cancel_requests,
            start_requests: Vec::new(),
            degraded: None,
            ignored: Ignored::default(),
            config_error: None,
            now,
        }
    }
}

impl Engine {
    /// The memory budget with the live holds, and the newest shared sample's level and whether
    /// it is fresh, read as `snapshot` reads them with a sampler and judged at the time `clock`
    /// gives once the reads are done. It lists neither the queue nor the process table. Only
    /// `holds/` that cannot be read is an error.
    pub fn budget(&self, clock: impl FnOnce() -> Clock) -> Result<Budget, StateError> {
        let cfg = self.config();
        let machine = cfg.as_ref().ok().map(|_| config::machine());
        let live = self.store().live_holds_unlocked()?;
        let watch = self.store().read_watch();
        let now = clock();
        let reading = cfg.ok().zip(machine.and_then(Result::ok));
        Ok(Budget {
            mem: reading.map(|(c, m)| mem_view(&c, &m, &live, now.wall)),
            level: watch.detector.level,
            fresh: fresh(watch.sampled_ns, now.wall),
        })
    }

    /// The state directory, read outside the admission section so that it works while another
    /// client holds the section, and changing nothing: it creates no file and takes no lock but a
    /// probe's, released at once. It judges what it read at the time `clock` gives, called once
    /// after the reads, so that a hold or sample written while it read counts as fresh. Only a
    /// directory that cannot be read is an error; a malformed `FORMAT`, an invalid configuration
    /// and malformed or stray entries are reported in the snapshot.
    ///
    /// Without a `sampler` it is a waiter's view of the queue: it lists no hold and no process,
    /// counts no ignored entry and reads no memory (`mem` is `None`).
    pub fn snapshot(
        &self,
        mut sampler: Option<&mut Sampler>,
        clock: impl FnOnce() -> Clock,
    ) -> Result<Snapshot, StateError> {
        count(Count::Listing);
        let (st, full) = (self.store(), sampler.is_some());
        let (format, r#gen) = (st.read_format(), st.r#gen()?);
        let cfg = self.config();
        let machine = cfg.as_ref().map(|_| full.then(config::machine));
        let mut ignored = if full {
            st.count_ignored()
        } else {
            Ignored::default()
        };
        let (orders, bad_orders) = st.orders()?;
        ignored.order = bad_orders;
        let mut queue = queue(st, &mut ignored.queue)?;
        let order_key = |id: TicketId| {
            orders
                .iter()
                .find(|o| o.0 == id)
                .map_or(id.order_key, |o| o.1)
        };
        queue.sort_by_key(|q| (order_key(q.name.id), q.name.id.pid, q.name.id.seq));
        let live = if full {
            st.live_holds_unlocked()?
        } else {
            Vec::new()
        };
        let watch = st.read_watch();
        let (quiet, no_stop) = (st.marks(Entry::Quiet)?, st.marks(Entry::NoStop)?);
        let cancel_requests = st.sound_entries(Entry::Cancel)?;
        let cancel_requests = cancel_requests
            .iter()
            .filter_map(|n| TicketId::parse(n.as_bytes()));
        let start_requests = starts(st)?;
        let section = section_info(st)?;
        let degraded = st.degraded()?;
        let now = clock();

        let reading = cfg.as_ref().ok().zip(
            machine
                .as_ref()
                .ok()
                .and_then(|m| m.as_ref()?.as_ref().ok()),
        );
        let config_error = match (&cfg, &machine) {
            (Err(e), _) | (_, Ok(Some(Err(e)))) => Some(e.text()),
            _ => None,
        };
        let total = reading.map_or(Mib(0), |(_, m)| m.total);
        let marked = |m: &[TicketId], id: Option<TicketId>| id.is_some_and(|id| m.contains(&id));
        let roots: Vec<ProcRoot> = (live.iter())
            .map(|h| ProcRoot {
                pid: h.name.pid,
                start: h.name.start_ns,
            })
            .collect();
        // One listing of the process table for every hold: on Linux a listing reads all of /proc.
        let alive = sampler.as_mut().and_then(|s| s.alive_each(&roots).ok());
        let holds = live.iter().enumerate().map(|(i, h)| {
            let alive = alive.as_ref().and_then(|a| a.get(i).copied());
            let (id, exited) = (hold_id(&h.name), owner_exited(h.name.pid, alive));
            hold_view(
                h,
                now.wall,
                total,
                exited,
                (marked(&quiet, id), marked(&no_stop, id)),
            )
        });
        let mem = reading.map(|(c, m)| mem_view(c, m, &live, now.wall));
        // The head's expected wait, as the passing rule judges it: 0 with no hold live; unknown
        // with the headroom unread; a restart's at least the calm it still needs.
        let head_wait = |t: &Ticket| {
            let room = mem.as_ref()?.room;
            if live.is_empty() {
                return Some(Duration::ZERO);
            }
            let calm = calm_left(&watch, now.wall) * u32::from(t.restart);
            expected_wait(&live, t.need, room?, now.wall, calm)
        };
        let mut position = 0;
        let tickets = queue.into_iter().map(|q| {
            let head = !q.dead && position == 0;
            position += u32::from(!q.dead);
            let id = Some(q.name.id);
            TicketView {
                label: Untrusted::new(q.body.label.as_bytes().to_vec()),
                need: q.body.need,
                created_ns: q.body.created_ns,
                order_key: order_key(q.name.id),
                refreshed_ns: q.refreshed_ns,
                position: if q.dead { 0 } else { position },
                restart: q.body.restart,
                pool_from: q.body.pool_from.clone(),
                quiet: marked(&quiet, id),
                no_stop: marked(&no_stop, id),
                expected_wait: head.then(|| head_wait(&q.body)).flatten(),
                name: q.name,
            }
        });

        let d = &watch.detector;
        let fresh = fresh(watch.sampled_ns, now.wall);
        let listed = |h: &LiveHold| {
            let name = h.name.format();
            h.body.as_ref().is_some_and(|b| b.victim) && name.is_some_and(|n| d.stop.contains(&n))
        };
        // The sample's host clock carried to now by its age (PROTOCOL.md section 7.11).
        let age = now.wall.0.saturating_sub(watch.sampled_ns.0);
        let host_now = watch
            .sample
            .as_ref()
            .map_or(0, |s| s.wall_ns.0)
            .saturating_add_signed(age);
        // A sample's job is a running hold only while its hold is live and its run still measures
        // it (PROTOCOL.md section 23.3): a run that ended after the sample counts no more.
        let running = |j: &RunningHold| {
            (live.iter())
                .any(|h| h.name == j.name && h.body.as_ref().is_some_and(|b| measured(b, now.wall)))
        };
        let watch_view = WatchView {
            level: d.level,
            excess: d.excess,
            sampled_ns: watch.sampled_ns,
            fresh,
            mode: cfg.as_ref().map_or(Mode::default(), |c| c.mode),
            configured: cfg.as_ref().ok().and_then(|c| c.configured),
            enforce_round_live: !d.observed && live.iter().any(listed),
            next_victim: fresh
                .then(|| stop_preview(d, &watch.holds, &live, Mib(1), HostNs(host_now)))
                .and_then(|stop| stop.into_iter().next()),
            learning: (watch.holds.iter())
                .filter(|h| fresh && !h.learned && running(h))
                .count(),
        };
        Ok(Snapshot {
            format,
            r#gen,
            section,
            holds: holds.collect(),
            tickets: tickets.collect(),
            sent: if full { sent(st) } else { Vec::new() },
            live,
            mem,
            watch: watch_view,
            cancel_requests: cancel_requests.collect(),
            start_requests,
            degraded,
            ignored,
            config_error,
            now,
        })
    }
}

/// The tickets of `queue/` whose names match the grammar, in no order; a stray and a ticket
/// removed meanwhile are skipped, and a malformed body is counted in `malformed`.
fn queue(st: &Store, malformed: &mut usize) -> Result<Vec<Queued>, StateError> {
    let mut out = Vec::new();
    let Some(d) = st.existing_dir(Entry::Queue)? else {
        return Ok(out);
    };
    for file in read_names(&d, &st.path().join(Entry::Queue.row().name))? {
        let Some(name) = TicketName::parse(file.as_bytes()) else {
            continue;
        };
        let Some((body, refreshed_ns, dead)) = read_in(st, &d, Entry::Queue, &file, true)? else {
            continue;
        };
        count(Count::Decode);
        match Ticket::decode(&body) {
            Ok(body) => out.push(Queued {
                name,
                body,
                refreshed_ns,
                dead,
            }),
            Err(_) => *malformed += 1,
        }
    }
    Ok(out)
}

/// The runs in `pool/away/` whose lock is held, oldest first. A file whose lock is free is a
/// killed run's, and one that cannot be read is skipped: this is for display only.
fn sent(st: &Store) -> Vec<SentRun> {
    let away = std::fs::read_dir(st.path().join("pool/away"));
    let run = |e: std::fs::DirEntry| {
        let file = std::fs::File::open(e.path()).ok()?;
        if try_lock_exclusive(file.as_fd()).unwrap_or(true) {
            return None;
        }
        let mut body = Vec::new();
        (&file)
            .take(MAX_BODY_BYTES as u64)
            .read_to_end(&mut body)
            .ok()?;
        serde_json::from_slice(&body).ok()
    };
    let mut sent: Vec<SentRun> = away
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(run)
        .collect();
    sent.sort_by_key(|r| r.since_ns);
    sent
}

/// The pending start requests, each with when it was written when its body says.
fn starts(st: &Store) -> Result<Vec<StartRequest>, StateError> {
    let mut out = Vec::new();
    for file in st.sound_entries(Entry::Start)? {
        let Some(id) = TicketId::parse(file.as_bytes()) else {
            continue;
        };
        let body = read_entry(st, Entry::Start, &file, false)?;
        let requested = body.and_then(|b| Cancel::decode(&b.0).ok());
        let requested_ns = requested.map(|c| c.requested_ns).filter(|t| t.0 > 0);
        out.push(StartRequest { id, requested_ns });
    }
    Ok(out)
}

/// The entry `name` of `e`, read whole up to a body's bound, its mtime and, with `probe_it`,
/// whether it is dead: its lock taken by this read, and released at once. `None` when it is gone
/// or a stray.
pub(crate) fn read_entry(
    st: &Store,
    e: Entry,
    name: &OsStr,
    probe_it: bool,
) -> Result<Option<(Vec<u8>, i64, bool)>, StateError> {
    let d = st.existing_dir(e)?;
    d.map_or(Ok(None), |d| read_in(st, &d, e, name, probe_it))
}

/// `read_entry` through `d`, the directory `e` as `existing_dir` checked it.
fn read_in(
    st: &Store,
    d: &Dir,
    e: Entry,
    name: &OsStr,
    probe_it: bool,
) -> Result<Option<(Vec<u8>, i64, bool)>, StateError> {
    let path = || st.path().join(e.row().name).join(name);
    let mut o = match st.open_in(d, e, name, READ) {
        Ok(o) => o,
        Err(Stray::State(err)) => return Err(err),
        Err(_) => return Ok(None),
    };
    let body = o.read_body(MAX_BODY_BYTES);
    let body = body.map_err(|err| Op::Read.at(&path(), err))?;
    let dead = probe_it && probe_named(&o.file, path)?;
    Ok(Some((body, o.stat.mtime_ns, dead)))
}

/// Whether a client is inside the section now, by one probe of `admit.lock` that never creates
/// it, and what its body records, tolerating one that is missing or malformed.
fn section_info(st: &Store) -> Result<SectionInfo, StateError> {
    let path = st.path().join(Entry::AdmitLock.row().name);
    let held = match st.open_entry(Entry::AdmitLock, OsStr::new(""), READ) {
        Ok(o) => !try_lock_exclusive(o.file.as_fd()).map_err(|e| Op::Flock.at(&path, e))?,
        Err(Stray::State(e)) => return Err(e),
        Err(_) => false,
    };
    let body = st
        .read_small(Entry::AdmitLock, MAX_BODY_BYTES)
        .ok()
        .flatten();
    let recorded = body.and_then(|b| AdmitLock::decode(&b).ok());
    Ok(SectionInfo { held, recorded })
}

/// A size for a person: MiB below 1 GiB, GiB with one decimal above it.
pub fn format_size(a: Mib) -> String {
    format_mib(a)
}

/// Two sizes shown side by side, both in MiB when they differ and would print equal.
pub fn format_pair(a: Mib, b: Mib) -> (String, String) {
    let (x, y) = (format_mib(a), format_mib(b));
    if a != b && x == y {
        return (format!("{} MiB", a.0), format!("{} MiB", b.0));
    }
    (x, y)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::engine::reserve::tests::{TOTAL, hold, torn};
    use crate::engine::tests::paths_in;
    use crate::store::policy::tests::{Scratch, ok};
    use crate::store::section::tests::{WAIT, alone, entered};

    const S: i64 = 1_000_000_000;
    const NOW: WallNs = WallNs(1_000_000 * S);

    fn body(f: impl FnOnce(&mut Hold)) -> Hold {
        hold(f).body.unwrap()
    }

    // Two figures that differ and print alike are both shown in MiB; any other pair as each
    // prints alone. Mutation: compare the sizes, not their texts, and the 1.5 and 2.9 GiB row
    // turns red.
    #[test]
    fn format_pair_shows_mib_when_two_figures_print_equal() {
        for (a, b, want) in [
            (4096, 4100, ("4096 MiB", "4100 MiB")),
            (1000, 1001, ("1000 MiB", "1001 MiB")),
            (4096, 4096, ("4 GiB", "4 GiB")),
            (1500, 3000, ("1.5 GiB", "2.9 GiB")),
        ] {
            let got = format_pair(Mib(a), Mib(b));
            assert_eq!((got.0.as_str(), got.1.as_str()), want, "{a} {b}");
        }
        assert_eq!(format_size(Mib(1536)), "1.5 GiB");
    }

    // A run measures its hold while its command lives and its sample is at most 6 s old. Mutation:
    // drop the command's exit, and the third row turns red.
    #[test]
    fn measured_table() {
        for (name, exited, age, want) in [
            ("fresh", false, Some(S), true),
            ("7 s old", false, Some(7 * S), false),
            ("command exited", true, Some(S), false),
            ("never sampled", false, None, false),
        ] {
            let b = body(|b| {
                b.child_exited = exited;
                b.sampled_ns = age.map_or(WallNs(0), |a| WallNs(NOW.0 - a));
            });
            assert_eq!(measured(&b, NOW), want, "{name}");
        }
    }

    // A hold follows what its run uses while its body carries the need it asked: a learned window,
    // a trim, a trim to a target. Mutation: read `trimmed` instead, and the learned row turns red.
    #[test]
    fn follows_table() {
        for (name, asked, trimmed, target, want) in [
            ("its need", 0, false, None, false),
            ("learned window", 4000, false, None, true),
            ("trimmed", 4000, true, None, true),
            ("trimmed to a target", 4000, true, Some(Mib(1000)), true),
        ] {
            let b = body(|b| (b.asked, b.trimmed, b.target) = (Mib(asked), trimmed, target));
            assert_eq!(follows(&b), want, "{name}");
        }
    }

    // Stoppable: a victim whose command lives and whose owner the process table showed alive at a
    // pid of at least 2; unknown is not alive, and never pid 1. Mutation: let pid 1's owner be alive,
    // and the pid 1 row turns red.
    #[test]
    fn stoppable_table() {
        let pid = |n| Pid::new(n).unwrap();
        for (name, n, victim, exited, alive, want) in [
            ("a live victim", 4000, true, false, Some(true), true),
            ("pid 1", 1, true, false, Some(true), false),
            ("no victim", 4000, false, false, Some(true), false),
            ("command exited", 4000, true, true, Some(true), false),
            ("owner gone", 4000, true, false, Some(false), false),
            ("table unread", 4000, true, false, None, false),
        ] {
            let b = body(|b| (b.pid, b.victim, b.child_exited) = (pid(n), victim, exited));
            assert_eq!(stoppable(&b, owner_exited(b.pid, alive)), want, "{name}");
        }
        assert_eq!(owner_exited(pid(1), Some(true)), Some(true));
        assert_eq!(owner_exited(pid(4000), None), None);
    }

    // Every reason has its own name, today's. Mutation: name restart_calm "restart_level", and
    // the table turns red.
    #[test]
    fn wait_reason_text_table() {
        use WaitReason::*;
        let calm = RestartCalm {
            left: Duration::from_secs(6),
        };
        let all = [
            (BehindTicket, "behind_ticket"),
            (SectionBusy, "section_busy"),
            (RoomShort, "room_short"),
            (BehindHead, "behind_head"),
            (WatchLevel, "watch_level"),
            (WatchSpacing, "watch_spacing"),
            (RestartStale, "restart_stale"),
            (RestartLevel, "restart_level"),
            (calm, "restart_calm"),
            (RestartMargin, "restart_margin"),
            (Quiet, "quiet"),
        ];
        for (r, want) in all {
            assert_eq!(r.text(), want);
        }
        let left = Duration::from_secs(6);
        for (g, want) in [
            (GateReason::WatchLevel, WatchLevel),
            (GateReason::WatchSpacing, WatchSpacing),
            (GateReason::RestartStale, RestartStale),
            (GateReason::RestartLevel, RestartLevel),
            (GateReason::RestartCalm { left }, calm),
            (GateReason::RestartMargin, RestartMargin),
        ] {
            assert_eq!(WaitReason::from(g), want);
        }
    }

    // A torn hold is shown from its name and reserves the cold start need; a parsed one that
    // follows shows the need it asked beside what it reserves, and its idle mark only while
    // measured. Mutation: show the idle mark of a hold not measured, and the second check turns
    // red.
    #[test]
    fn a_hold_view_reads_its_body_through_the_predicates() {
        let v = hold_view(&torn(), NOW, TOTAL, Some(false), (true, false));
        assert_eq!(
            (v.pid.get(), v.reserved, v.asked),
            (4242, Mib(426), Mib(426))
        );
        assert!(v.label.as_bytes().is_empty() && !v.stoppable && !v.measured && v.quiet);
        let h = hold(|b| {
            (b.need, b.asked, b.no_cpu_s, b.typical_s) = (Mib(600), Mib(4000), 1800, 10);
            (b.victim, b.sampled_ns) = (true, WallNs(NOW.0 - 7 * S));
        });
        let v = hold_view(&h, NOW, TOTAL, Some(false), (false, false));
        assert_eq!((v.reserved, v.asked, v.no_cpu_s), (Mib(4000), Mib(4000), 0));
        assert!(v.follows && !v.measured && v.stoppable && v.left_s == Some(0));
    }

    /// A store's snapshot lists the holds in name order and the tickets in queue order, an
    /// override ahead of the names and a dead ticket at position 0; a victim of this process is
    /// stoppable, one at pid 1 is not; the process table is listed once for the three holds, and
    /// not at all with none. Mutations: leave the overrides out of the queue order, and the first
    /// ticket is the wrong one; list the process table for each hold (3 listings), or with no
    /// hold (1).
    #[test]
    fn a_snapshot_orders_holds_by_name_and_tickets_by_queue() {
        if !alone("engine::report::tests::a_snapshot_orders_holds_by_name_and_tickets_by_queue") {
            return;
        }
        let s = Scratch::new();
        let Ok(e) = Engine::with_paths(paths_in(&s)) else {
            panic!("the engine did not open");
        };
        let st = e.store();
        let (own, now) = (i64::from(std::process::id()), st.now_ns());
        let empty = Clock {
            wall: now,
            mono: crate::spec::MonoNs(0),
            host: HostNs(0),
        };
        crate::store::counted();
        ok(e.snapshot(Some(&mut Sampler::new()), || empty));
        assert_eq!(crate::store::counted()[4], 0, "listings with no hold");
        let sec = entered(st.enter(WAIT));
        let mut locks = Vec::new();
        for (dt, pid, victim) in [(2, own, false), (0, own, true), (1, 1, true)] {
            let b = body(|b| {
                (b.pid, b.start_ns, b.victim) =
                    (Pid::new(pid).unwrap(), WallNs(now.0 + dt), victim);
            });
            locks.push(ok(sec.publish_hold(&b)).1);
        }
        let ticket = |need| crate::store::publish::tests::ticket(need);
        let mut tickets = Vec::new();
        for key in [30, 10, 15, 20] {
            let (name, lock) = ok(st.publish_ticket(&ticket(key), key));
            tickets.push((name, lock));
        }
        ok(sec.write_order(&tickets[0].0.id, 5));
        drop(tickets.remove(2).1); // the ticket of key 15 is dead
        drop(sec);
        let clock = Clock {
            wall: st.now_ns(),
            mono: crate::spec::MonoNs(0),
            host: HostNs(0),
        };
        crate::store::counted();
        let snap = ok(e.snapshot(Some(&mut Sampler::new()), || clock));
        assert_eq!(crate::store::counted()[4], 1, "process-table listings");
        let starts: Vec<i64> = snap.holds.iter().map(|h| h.start_ns.0 - now.0).collect();
        assert_eq!(starts, [0, 1, 2]);
        let stoppable: Vec<bool> = snap.holds.iter().map(|h| h.stoppable).collect();
        assert_eq!(stoppable, [true, false, false]);
        let queue: Vec<(u64, u32)> = snap
            .tickets
            .iter()
            .map(|t| (t.need.0, t.position))
            .collect();
        assert_eq!(queue, [(30, 1), (10, 2), (15, 0), (20, 3)]);
        assert_eq!((snap.tickets[0].order_key, snap.live.len()), (5, 3));
        assert!(snap.tickets[1..].iter().all(|t| t.expected_wait.is_none()));
        assert!(!snap.section.held && snap.section.recorded.is_some_and(|a| a.pid == own));
    }

    /// The budget lists no queue, decodes no ticket and lists no process table, beside two live
    /// holds and two tickets, and reads the budget and the gate a full snapshot reads of the same
    /// state. Mutation: read it from a full snapshot (1 queue listing, 2 decodes, 1 process-table
    /// listing).
    #[test]
    fn the_budget_reads_neither_the_queue_nor_the_process_table() {
        let s = Scratch::new();
        let Ok(e) = Engine::with_paths(paths_in(&s)) else {
            panic!("the engine did not open");
        };
        let (st, now) = (e.store(), e.store().now_ns());
        let sec = entered(st.enter(WAIT));
        let own = Pid::new(i64::from(std::process::id())).unwrap();
        let mut locks = Vec::new();
        for (dt, need) in [(0, 600), (1, 300)] {
            let b = body(|b| (b.pid, b.start_ns, b.need) = (own, WallNs(now.0 + dt), Mib(need)));
            locks.push(ok(sec.publish_hold(&b)).1);
        }
        let detector = crate::watch::Detector {
            level: Level::Yellow,
            ..Default::default()
        };
        let w = crate::store::watch::WatchState {
            sampled_ns: now,
            detector,
            ..Default::default()
        };
        ok(sec.write_watch(&w));
        drop(sec);
        let ticket = crate::store::publish::tests::ticket;
        let _tickets = [10, 20].map(|need| ok(st.publish_ticket(&ticket(need), need)));
        let clock = || Clock {
            wall: st.now_ns(),
            mono: crate::spec::MonoNs(0),
            host: HostNs(0),
        };
        crate::store::counted();
        let b = ok(e.budget(clock));
        let [_, decodes, listings, _, procs] = crate::store::counted();
        assert_eq!(
            (listings, decodes, procs),
            (0, 0, 0),
            "queue, decodes, table"
        );
        let snap = ok(e.snapshot(Some(&mut Sampler::new()), clock));
        assert_eq!(snap.tickets.len(), 2, "the queue the budget left unread");
        let fields = |m: Option<&MemView>| m.map(|m| (m.reserved, m.reserve, m.total));
        assert_eq!(fields(b.mem.as_ref()), fields(snap.mem.as_ref()));
        assert!(b.mem.is_some_and(|m| m.reserved == Mib(900)));
        let gate = (snap.watch.level, snap.watch.fresh);
        assert_eq!((b.level, b.fresh), gate);
        assert_eq!(gate, (Level::Yellow, true));
    }

    /// `learning` counts the running holds that have no normal share: of a fresh sample's
    /// learning jobs, only one whose hold is still live and running now. A run that ended after
    /// the sample and one whose command has exited are no running hold. Mutations: count every
    /// learning job of the sample, and the count is 3; drop the running check, and it is 2.
    #[test]
    fn learning_counts_only_the_running_holds_of_the_sample() {
        let s = Scratch::new();
        let Ok(e) = Engine::with_paths(paths_in(&s)) else {
            panic!("the engine did not open");
        };
        let (st, now) = (e.store(), e.store().now_ns());
        let sec = entered(st.enter(WAIT));
        let own = Pid::new(i64::from(std::process::id())).unwrap();
        let mut published = Vec::new();
        for (dt, exited) in [(0, false), (1, false), (2, true)] {
            let b = body(|b| {
                (b.pid, b.start_ns, b.sampled_ns) = (own, WallNs(now.0 + dt), now);
                (b.learned, b.child_exited) = (false, exited);
            });
            published.push(ok(sec.publish_hold(&b)));
        }
        let job = |name: &HoldName| crate::watch::RunningHold {
            name: name.clone(),
            arrival_ns: now,
            footprint: Mib(512),
            d_user_ns: crate::spec::Ns(0),
            d_sys_ns: crate::spec::Ns(0),
            d_page_wait_ns: crate::spec::Ns(0),
            normal_share: 0.0,
            learned: false,
            victim: true,
            cpu_ns: crate::spec::Ns(0),
            typical_cpu_s: 0.0,
            typical_s: 0,
            stall_ewma: 0.0,
        };
        let w = crate::store::watch::WatchState {
            sampled_ns: now,
            holds: published.iter().map(|(n, _)| job(n)).collect(),
            ..Default::default()
        };
        ok(sec.write_watch(&w));
        drop(sec);
        drop(published.remove(1).1); // this run has ended since the sample
        let clock = || Clock {
            wall: st.now_ns(),
            mono: crate::spec::MonoNs(0),
            host: HostNs(0),
        };
        let snap = ok(e.snapshot(Some(&mut Sampler::new()), clock));
        assert_eq!((snap.live.len(), snap.watch.fresh), (2, true));
        assert_eq!(snap.watch.learning, 1);
    }

    /// A listing of N tickets opens `queue/` once, not N + 1 times. Mutation: read each ticket
    /// through `read_entry`, which reopens `queue/`.
    #[test]
    fn the_queue_is_opened_once_per_listing() {
        let s = Scratch::new();
        let st = crate::store::policy::tests::open(&s);
        let ticket = crate::store::publish::tests::ticket;
        let _tickets = [10, 20, 30].map(|need| ok(st.publish_ticket(&ticket(need), need)));
        crate::store::DIRS.with(|n| n.set(0));
        assert_eq!(ok(queue(&st, &mut 0)).len(), 3);
        assert_eq!(crate::store::DIRS.with(|n| n.get()), 1);
    }

    /// A snapshot reads its clock once its reads are done: a hold its run rewrote while the
    /// snapshot read is judged at a later clock, so it is measured. Mutation: read the clock
    /// before the reads, and the body the clock source rewrites, sampled after that clock, is
    /// read from the future: the hold reserves the need it asked.
    #[test]
    fn a_snapshot_reads_its_clock_after_the_holds() {
        let s = Scratch::new();
        let Ok(e) = Engine::with_paths(paths_in(&s)) else {
            panic!("the engine did not open");
        };
        let (st, now) = (e.store(), e.store().now_ns());
        let sampled = |at: i64| {
            body(|b| {
                (b.pid, b.start_ns) = (Pid::new(i64::from(std::process::id())).unwrap(), now);
                (b.need, b.asked, b.trimmed, b.sampled_ns) =
                    (Mib(4000), Mib(4001), true, WallNs(at));
            })
        };
        let lock = ok(entered(st.enter(WAIT)).publish_hold(&sampled(now.0 - S))).1;
        let clock = || {
            ok(lock.rewrite(st, &sampled(now.0 + S)));
            Clock {
                wall: now,
                mono: crate::spec::MonoNs(0),
                host: HostNs(0),
            }
        };
        let snap = ok(e.snapshot(Some(&mut Sampler::new()), clock));
        let h = &snap.holds[0];
        assert_eq!(
            (h.measured, h.reserved, h.asked),
            (true, Mib(4000), Mib(4001))
        );
    }
}
