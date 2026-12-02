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

use coreslot_sys::fs::{OpenHow, try_lock_exclusive};
use coreslot_sys::host::{host_clock_ns, mono_ns};

use crate::config::{self, Mode};
use crate::engine::Engine;
use crate::engine::decide::Clock;
use crate::engine::gate::{GateReason, calm_left};
use crate::engine::reserve::{expected_wait, left_s, reserve, room};
use crate::errors::StateError;
use crate::memsample::Sampler;
use crate::spec::{
    HoldName, HostNs, Mib, MonoNs, Pid, ProcRoot, TicketId, Untrusted, WallNs, format_mib,
};
use crate::state::{fresh, room_of};
use crate::store::degraded::DegradedRecord;
use crate::store::format::FormatState;
use crate::store::r#gen::Gen;
use crate::store::holds::{LiveHold, probe};
use crate::store::layout::Entry;
use crate::store::policy::{FILE_MODE, Stray, unusable};
use crate::store::side::hold_id;
use crate::store::{Ignored, Store};
use crate::watch::{Level, RunningHold};
use crate::wire::admitlock::AdmitLock;
use crate::wire::bodies::{Hold, Ticket};
use crate::wire::files::Cancel;
use crate::wire::names::TicketName;
use crate::wire::strict::MAX_BODY_BYTES;

/// The state directory as one read outside the section saw it, at `now`, read after everything
/// else. It can be momentarily inconsistent.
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
    /// The queue in queue order: by the order key an override gives, else the name's.
    pub tickets: Vec<TicketView>,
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
    /// `[memory] reserve`.
    pub reserve: Mib,
    pub total: Mib,
    /// `None`, and the two rooms with it, when the headroom cannot be read.
    pub headroom: Option<Mib>,
    /// What a new job may take; below 0 when the holds and the reserve take more than there is.
    pub room: Option<i64>,
    /// The headroom less the reserve: a container request's room.
    pub real_room: Option<i64>,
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
    /// The entry's last refresh, as a token: never compare it with a clock.
    pub refreshed_ns: i64,
    /// 1 for the first live ticket; 0 for a dead one, whose lock nobody holds.
    pub position: u32,
    pub restart: bool,
    pub quiet: bool,
    pub no_stop: bool,
    /// The expected wait of PROTOCOL.md section 10.3, on the first live ticket only; `None` where
    /// the rule leaves it unknown.
    pub expected_wait: Option<Duration>,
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
            GateReason::WatchLevel(_) => WaitReason::WatchLevel,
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

/// The hold a stop round would list first (PROTOCOL.md section 23.5) among `jobs`, a sample's
/// running holds: a victim, newest arrival first, never the oldest job, and a learned one unless
/// `floor`, whose round takes the learning ones after the learned. It records nothing, and it does
/// not apply a red round's keep of a nearly finished hold.
pub fn next_victim(jobs: &[RunningHold], floor: bool) -> Option<HoldName> {
    let mut newest: Vec<_> = jobs
        .iter()
        .map(|h| ((h.arrival_ns, h.name.format().unwrap_or_default()), h))
        .collect();
    newest.sort_by(|a, b| b.0.cmp(&a.0));
    newest.pop(); // never the oldest
    let first = |learned| newest.iter().find(|n| n.1.victim && n.1.learned == learned);
    let first = first(true).or_else(|| first(false).filter(|_| floor));
    first.map(|n| n.1.name.clone())
}

/// The hold `h` as shown at `now` on a machine of `total`, with its owner's state and its marks
/// (quiet, do not stop).
fn hold_view(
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
        stoppable: b.is_some_and(|b| stoppable(b, owner_exited)),
        container: is(|b| b.container),
        quiet: marks.0,
        no_stop: marks.1,
        child_exited: is(|b| b.child_exited),
        owner_exited,
        no_cpu_s: b.filter(|_| measured).map_or(0, |b| b.no_cpu_s),
    }
}

/// A ticket of `queue/` as the snapshot read it: its body, its mtime and whether it is dead.
struct Queued {
    name: TicketName,
    body: Ticket,
    refreshed_ns: i64,
    dead: bool,
}

const READ: OpenHow = OpenHow {
    write: false,
    create_excl: false,
    append: false,
    mode: FILE_MODE,
};

impl Engine {
    /// The state directory, read outside the admission section so that it works while another
    /// client holds the section, and changing nothing: it creates no file and takes no lock but a
    /// probe's, released at once. The clock is read after the reads it judges. Only a directory
    /// that cannot be read is an error; a malformed `FORMAT`, an invalid configuration and
    /// malformed or stray entries are reported in the snapshot.
    pub fn snapshot(&self, sampler: &mut Sampler) -> Result<Snapshot, StateError> {
        let st = self.store();
        let (format, r#gen) = (st.read_format(), st.r#gen()?);
        let cfg = self.config();
        let machine = cfg.as_ref().map(|_| config::machine());
        let mut ignored = st.count_ignored();
        let (orders, bad_orders) = st.orders()?;
        ignored.order = bad_orders;
        let mut queue = queue(st, &mut ignored.queue)?;
        queue.sort_by_key(|q| {
            let (id, over) = (q.name.id, orders.iter().find(|o| o.0 == q.name.id));
            (over.map_or(id.order_key, |o| o.1), id.pid, id.seq)
        });
        let live = st.live_holds_unlocked()?;
        let watch = st.read_watch();
        let (quiet, no_stop) = (st.marks(Entry::Quiet)?, st.marks(Entry::NoStop)?);
        let cancel_requests = st.sound_entries(Entry::Cancel)?;
        let cancel_requests = cancel_requests
            .iter()
            .filter_map(|n| TicketId::parse(n.as_bytes()));
        let start_requests = starts(st)?;
        let section = section_info(st)?;
        let degraded = st.degraded()?;
        let over = st.watch_mode();
        let now = Clock {
            wall: st.now_ns(),
            mono: MonoNs(mono_ns()),
            host: HostNs(host_clock_ns()),
        };

        let reading = cfg
            .as_ref()
            .ok()
            .zip(machine.as_ref().ok().and_then(|m| m.as_ref().ok()));
        let config_error = match (&cfg, &machine) {
            (Err(e), _) | (_, Ok(Err(e))) => Some(e.text()),
            _ => None,
        };
        let total = reading.map_or(Mib(0), |(_, m)| m.total);
        let marked = |m: &[TicketId], id: Option<TicketId>| id.is_some_and(|id| m.contains(&id));
        let holds = live.iter().map(|h| {
            let alive = sampler.alive(ProcRoot {
                pid: h.name.pid,
                start: h.name.start_ns,
            });
            let (id, exited) = (hold_id(&h.name), owner_exited(h.name.pid, alive.ok()));
            hold_view(
                h,
                now.wall,
                total,
                exited,
                (marked(&quiet, id), marked(&no_stop, id)),
            )
        });
        let mem = reading.map(|(c, m)| MemView {
            reserved: live
                .iter()
                .map(|h| reserve(h, now.wall, total))
                .fold(Mib(0), Mib::saturating_add),
            reserve: c.reserve,
            total: m.total,
            headroom: m.headroom,
            room: m
                .headroom
                .map(|hr| room(hr, c.reserve, &live, now.wall, total)),
            real_room: m
                .headroom
                .map(|hr| room_of(hr, c.reserve, std::iter::empty())),
        });
        // The head's expected wait, as the passing rule judges it: 0 with no hold live; unknown
        // with the headroom unread; a restart's at least the calm it still needs.
        let head_wait = |t: &Ticket| {
            let room = mem.as_ref()?.room;
            if live.is_empty() {
                return Some(Duration::ZERO);
            }
            let w = expected_wait(&live, t.need, room?, now.wall)?;
            let calm = calm_left(&watch, now.wall).as_secs();
            Some(w.max(Duration::from_secs(if t.restart { calm } else { 0 })))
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
                refreshed_ns: q.refreshed_ns,
                position: if q.dead { 0 } else { position },
                restart: q.body.restart,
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
        let configured = match (&cfg, over) {
            (Ok(_), Some(_)) => config::read(self.paths()).ok().map(|c| c.mode),
            _ => None,
        };
        let watch_view = WatchView {
            level: d.level,
            excess: d.excess,
            sampled_ns: watch.sampled_ns,
            fresh,
            mode: cfg.as_ref().map_or(Mode::default(), |c| c.mode),
            configured,
            enforce_round_live: !d.observed && live.iter().any(listed),
            next_victim: fresh
                .then(|| next_victim(&watch.holds, d.level == Level::Floor))
                .flatten(),
            learning: watch.holds.iter().filter(|h| fresh && !h.learned).count(),
        };
        Ok(Snapshot {
            format,
            r#gen,
            section,
            holds: holds.collect(),
            tickets: tickets.collect(),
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
    for file in st.names(Entry::Queue)? {
        let Some(name) = TicketName::parse(file.as_bytes()) else {
            continue;
        };
        let Some((body, refreshed_ns, dead)) = read_entry(st, Entry::Queue, &file, true)? else {
            continue;
        };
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
fn read_entry(
    st: &Store,
    e: Entry,
    name: &OsStr,
    probe_it: bool,
) -> Result<Option<(Vec<u8>, i64, bool)>, StateError> {
    let path = st.path().join(e.row().name).join(name);
    let mut o = match st.open_entry(e, name, READ) {
        Ok(o) => o,
        Err(Stray::State(err)) => return Err(err),
        Err(_) => return Ok(None),
    };
    let mut body = Vec::new();
    let limit = u64::try_from(MAX_BODY_BYTES).unwrap_or(u64::MAX);
    let read = (&mut o.file)
        .take(limit.saturating_add(1))
        .read_to_end(&mut body);
    read.map_err(|err| unusable(&path, err))?;
    let dead = probe_it && probe(&o.file, &path)?;
    Ok(Some((body, o.stat.mtime_ns, dead)))
}

/// Whether a client is inside the section now, by one probe of `admit.lock` that never creates
/// it, and what its body records, tolerating one that is missing or malformed.
fn section_info(st: &Store) -> Result<SectionInfo, StateError> {
    let path = st.path().join(Entry::AdmitLock.row().name);
    let held = match st.open_entry(Entry::AdmitLock, OsStr::new(""), READ) {
        Ok(o) => !try_lock_exclusive(o.file.as_fd()).map_err(|e| unusable(&path, e))?,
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
    use crate::spec::Label;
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
            (GateReason::WatchLevel(Level::Red), WatchLevel),
            (GateReason::WatchSpacing, WatchSpacing),
            (GateReason::RestartStale, RestartStale),
            (GateReason::RestartLevel, RestartLevel),
            (GateReason::RestartCalm { left }, calm),
            (GateReason::RestartMargin, RestartMargin),
        ] {
            assert_eq!(WaitReason::from(g), want);
        }
    }

    fn job(seq: u32, arrival: i64, victim: bool, learned: bool) -> RunningHold {
        let label = Label::new(Vec::new()).unwrap();
        let name = HoldName::new(WallNs(1), Pid::new(1).unwrap(), seq, &label).unwrap();
        let zero = crate::spec::Ns(0);
        RunningHold {
            name,
            arrival_ns: WallNs(arrival),
            footprint: Mib(256),
            d_user_ns: zero,
            d_sys_ns: zero,
            d_page_wait_ns: zero,
            normal_share: 0.0,
            learned,
            victim,
            cpu_ns: zero,
            typical_cpu_s: 0.0,
            typical_s: 0,
            stall_ewma: 0.0,
        }
    }

    fn seq(v: Option<HoldName>) -> Option<u32> {
        v.map(|n| n.seq)
    }

    // The next victim is the newest victim but never the oldest job, a learned one unless the
    // round is the floor's, which falls back to a learning one. Mutation: keep the oldest job,
    // and the row "only the oldest is a victim" turns red.
    #[test]
    fn next_victim_table() {
        let three = |v: [bool; 3], l: [bool; 3]| {
            (0..3)
                .map(|i| job(i, i64::from(i), v[i as usize], l[i as usize]))
                .collect::<Vec<_>>()
        };
        let (all, none) = ([true; 3], [false; 3]);
        for (name, jobs, floor, want) in [
            ("newest first", three(all, all), false, Some(2)),
            (
                "only the oldest is a victim",
                three([true, false, false], all),
                false,
                None,
            ),
            (
                "learned before newer learning",
                three(all, [false, true, false]),
                false,
                Some(1),
            ),
            ("no learned victim", three(all, none), false, None),
            (
                "the floor takes a learning one",
                three(all, none),
                true,
                Some(2),
            ),
            ("no job", Vec::new(), true, None),
        ] {
            assert_eq!(seq(next_victim(&jobs, floor)), want, "{name}");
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
    /// stoppable, one at pid 1 is not. Mutation: leave the overrides out of the queue order, and
    /// the first ticket is the wrong one.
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
        let snap = ok(e.snapshot(&mut Sampler::new()));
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
        assert!(snap.tickets[1..].iter().all(|t| t.expected_wait.is_none()));
        assert!(!snap.section.held && snap.section.recorded.is_some_and(|a| a.pid == own));
    }
}
