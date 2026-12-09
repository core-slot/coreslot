//! A run's tick while its command runs (PROTOCOL.md section 23.1): every second a listing of the
//! command's tree, and every second listing its hold rewritten from it, the run's part in the
//! shared machine sample inside a brief section entry, and the watchdog's act on the detector.
//! One thread: the run's event loop calls it on its 1 s timer, and its buffers are kept.

use std::fs::File;
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;
use std::time::Duration;

use coreslot_core::config::file::STOP_FLOOR;
use coreslot_core::config::{self, Mode};
use coreslot_core::engine::Engine;
use coreslot_core::engine::holder::{TickInput, next_body};
use coreslot_core::engine::reserve::room;
use coreslot_core::engine::tunables::{post_kill_s, trim_window_s};
use coreslot_core::hooks;
use coreslot_core::memsample::{self, HostSample, PERIOD_NS, Reading, Sampler, Tree, TreeTimes};
use coreslot_core::runstats::{self, LabelStats};
use coreslot_core::spec::{
    HoldName, Kib, Label, Mib, Ns, Pid, ProcRoot, Untrusted, WallNs, format_mib,
};
use coreslot_core::state::tail::{TAIL_DEFAULT_S, TAIL_FLOOR_S};
use coreslot_core::state::{Tail, fresh};
use coreslot_core::store::format::FormatState;
use coreslot_core::store::holds::LiveHold;
use coreslot_core::store::layout::Entry;
use coreslot_core::store::publish::HoldLock;
use coreslot_core::store::side::hold_id;
use coreslot_core::telemetry::{Event, Fields, Recorder, SampleInputs};
use coreslot_core::watch::{self, Detector, Level, NoRound, RunningHold};
use coreslot_core::wire::bodies::Hold;
use coreslot_core::wire::escape::escape_human;
use coreslot_core::wire::strict::MAX_BODY_BYTES;
use coreslot_sys::host::TelemetryReadings;
use coreslot_sys::spawn::Child;

use super::peak::Peak;
use super::request::container_program;
use super::watchdog::{Seen, Stopped, Watch};
use crate::exit::Io;
use crate::support::{RealClock, command_text};

/// How long a tick may wait to enter the section; one that cannot leaves the period to the others.
const SECTION_BOUND: Duration = Duration::from_millis(500);
/// A stored sample younger than this is this period's: a period less a quarter, so that runs
/// ticking every 2 s never leave the next sample 4 s away.
const SAMPLE_AGE_NS: i64 = PERIOD_NS - PERIOD_NS / 4;
const SIGKILL: i32 = 9;
const NO_TIME: TreeTimes = TreeTimes {
    user_ns: 0,
    sys_ns: 0,
    page_wait_ns: None,
};

/// What a granted run's tick is started with.
pub struct Attempt<'a> {
    pub engine: &'a Engine,
    pub hold: &'a HoldLock,
    pub name: &'a HoldName,
    pub need: Mib,
    pub argv: &'a [std::ffi::OsString],
    /// Its need was pinned (`--mem`, the needs file).
    pub pinned: bool,
    /// Its command may be stopped and run again: `--restart=yes` and no `no_restart` label. One
    /// started in the caller's process group never is.
    pub stoppable: bool,
    /// The run's memory stops before this attempt.
    pub stops: u64,
    /// The label's counted runs as the run's request read them.
    pub stats: &'a LabelStats,
    /// Writes an event of the run.
    pub emit: Emit<'a>,
}

/// Where a run writes its events.
pub type Emit<'a> = &'a mut dyn FnMut(Event, Fields);

/// What a run's ticks measured of an attempt, for its record: the listings, the stop that ended
/// it, its time over the ticks whose paging gate was closed, and the tree's user and system time
/// over all its ticks, `None` before the first.
pub struct Measured {
    pub peak: Peak,
    pub stopped: Option<Stopped>,
    pub closed: (Ns, Ns, Ns),
    pub container: bool,
    pub cpu_ns: Option<u64>,
}

/// What a run's ticks carry from one to the next for the attempt of one grant.
pub struct Tick<'a> {
    a: Attempt<'a>,
    root: ProcRoot,
    body: Hold,
    tail: Tail,
    follows: bool,
    trim_window_s: u64,
    said_target: Option<Option<Mib>>,
    sampler: Sampler,
    prev: Vec<(Pid, TreeTimes)>,
    no_cpu: NoCpu,
    listings: u64,
    shared: Shared<'a>,
    /// The hold's name, label and command as the watchdog's lines name them.
    hold: String,
    label: String,
    command: String,
    watch: Watch,
    m: Measured,
}

/// A run's part in the shared watch tick: its buffer of running holds, the recorder of the sample
/// line, which names no run, and the last sample this run took with its readings, which the next
/// one's CPU rates are taken against.
pub struct Shared<'a> {
    engine: &'a Engine,
    running: Vec<RunningHold>,
    rec: Recorder<'a>,
    last: Option<(HostSample, TelemetryReadings)>,
}

impl<'a> Tick<'a> {
    /// The tick of the attempt `a`, whose command `child` started at `started`, in the caller's
    /// group when `terminal`, once it has written what holds for the attempt into the hold, before
    /// the first tick: `victim`, `normal_share`, `learned`, `typical_cpu_s` and `container`.
    /// `None` when the hold's body cannot be read back: the run then ticks nothing.
    ///
    /// An attempt in the caller's group is never stoppable. This stops no one: no adversary is
    /// involved, so it is a correctness rule, not a control. That group holds the run itself and
    /// the caller's shell job, and the run never signals it as a group, so a stop round that
    /// listed such a hold would get a refused kill, and the listing it leaves would hold back
    /// every later round.
    pub fn start(
        mut a: Attempt<'a>,
        child: &Child,
        started: WallNs,
        terminal: bool,
    ) -> Option<Self> {
        let root = ProcRoot {
            pid: Pid::new(i64::from(child.pid()))?,
            start: started,
        };
        a.stoppable &= !terminal;
        let program = a.argv.first().map(|p| p.as_encoded_bytes());
        let mut buf = vec![0; MAX_BODY_BYTES];
        let file = File::from(a.hold.as_fd().try_clone_to_owned().ok()?);
        let n = file.read_at(&mut buf, 0).ok()?;
        let mut body = Hold::decode(buf.get(..n)?, a.name).ok()?;
        body.stops = a.stops;
        let share = runstats::normal_share(a.stats);
        (body.normal_share, body.learned) = (share.unwrap_or(0.0), share.is_some());
        body.typical_cpu_s = runstats::typical_cpu_s(a.stats).unwrap_or(0.0);
        body.container = program.is_some_and(container_program);
        let bound = config::machine().ok().zip(a.engine.config().ok());
        let bound = bound.map_or(Mib(0), |(m, c)| m.total.saturating_sub(c.kept(m.total)));
        let uses = runstats::follows_use(a.stats);
        let follows = follows(a.pinned, uses, a.need, bound, a.stops);
        let trim_window_s = trim_window_s();
        // A test build may shorten the window's floor and default, as the reference client's does.
        let tail_s = |name, default| {
            let reading = hooks::reading(name).and_then(|n| u64::try_from(n).ok());
            reading.filter(|&n| n > 0).unwrap_or(default)
        };
        let window = match follows {
            true => runstats::window_s(a.stats, tail_s("TailFloorS", TAIL_FLOOR_S))
                .unwrap_or_else(|| tail_s("TailDefaultS", TAIL_DEFAULT_S)),
            false => trim_window_s,
        };
        let label = escape_human(&Untrusted::new(body.label.as_bytes().to_vec()));
        let shared = Shared::new(a.engine, &body.label);
        let mut t = Tick {
            tail: Tail::new(a.need, usize::try_from(window).unwrap_or(usize::MAX)),
            command: command_text(a.argv),
            hold: a.name.format().unwrap_or_default(),
            a,
            root,
            body,
            follows,
            trim_window_s,
            said_target: None,
            sampler: Sampler::new(),
            prev: Vec::new(),
            no_cpu: NoCpu::default(),
            listings: 0,
            shared,
            label,
            watch: Watch::default(),
            m: Measured {
                peak: Peak::default(),
                stopped: None,
                closed: (Ns(0), Ns(0), Ns(0)),
                container: false,
                cpu_ns: None,
            },
        };
        let no_stop = t.watch.no_stop.update(marked(t.a.engine.store(), t.a.name));
        t.body.victim = t.a.stoppable && !no_stop && !t.body.container;
        t.write();
        Some(t)
    }

    /// One second of the run's timer while `child` runs: the tree listed and, every second
    /// listing, the hold rewritten, the shared sample and the watchdog's act. Lines go to `io`.
    pub fn second(&mut self, child: &Child, io: &mut Io) {
        hooks::panic_at("sampler");
        self.listings = self.listings.saturating_add(1);
        let tree = self.sampler.tree(again(&self.root));
        let read = match &tree {
            Reading::Measured(t) => Some(Kib(t.kib)),
            Reading::Failed | Reading::Exited => None,
        };
        self.m.peak.listing(read);
        if let Some(m) = read
            .filter(|_| self.a.need > Mib(0))
            .map(|k| Mib(k.0 >> 10))
        {
            self.tail.push(m);
            self.m.peak.readings.push(m);
        }
        self.body.container |= !self.body.container && self.sampler.container_client();
        if !self.listings.is_multiple_of(2) {
            return;
        }
        hooks::point("tick.before-write");
        self.m.peak.tick(read);
        let (d, fresh) = deltas(&mut self.prev, &tree);
        let cpu = self.m.cpu_ns.get_or_insert(0);
        *cpu = cpu.saturating_add(d.user_ns).saturating_add(d.sys_ns);
        // A child born and reaped between two ticks leaves no time a tick sees: a tree that keeps
        // making processes never counts as quiet.
        let active = read.is_none() || fresh;
        let (sampler, client) = (&self.sampler, self.body.container);
        let no_cpu_s = self
            .no_cpu
            .add(d, active, || client && sampler.container_client());
        let store = self.a.engine.store();
        let trim = match self.a.need > Mib(0) {
            true => store.read_trim().ok().and_then(|t| t.get(self.a.name)),
            false => None,
        };
        if trim.is_some() || self.body.trimmed {
            // The holder shortens a copy at each tick; its own window shortened keeps the copy small.
            self.tail
                .shorten(usize::try_from(self.trim_window_s).unwrap_or(usize::MAX));
        }
        let no_stop = self.watch.no_stop.update(marked(store, self.a.name));
        let now = RealClock.now();
        let input = TickInput {
            tree,
            tail: &self.tail,
            trim,
            no_stop,
            container: self.body.container,
            now,
            trim_window_s: self.trim_window_s,
            follows: self.follows,
            stoppable: self.a.stoppable,
            d,
            no_cpu_s,
        };
        self.body = next_body(&self.body, &input);
        if !self.write() {
            return;
        }
        self.say_trimmed(io);
        hooks::point("tick.before-shared");
        let det = self.shared.tick(false);
        // The tick's time counts toward the run's share over the ticks whose paging gate was
        // closed in a sample whose pair was compared: only then is the level green or yellow.
        let compared = |d: &Detector| matches!(d.level, Level::Green | Level::Yellow);
        if det
            .as_ref()
            .is_some_and(|x| !x.window.is_empty() && compared(x) && !x.gate)
        {
            let (u, s, p) = &mut self.m.closed;
            (u.0, s.0) = (u.0.saturating_add(d.user_ns), s.0.saturating_add(d.sys_ns));
            p.0 = p.0.saturating_add(d.page_wait_ns.unwrap_or(0));
        }
        let b = &self.body;
        let seen = Seen {
            hold: &self.hold,
            label: &self.label,
            command: &self.command,
            container: b.container,
            footprint: b.footprint,
            d: [b.d_user_ns, b.d_sys_ns, b.d_page_wait_ns],
            normal_share: b.normal_share,
            now_ns: now.wall.0,
        };
        let (store, name) = (self.a.engine.store(), self.a.name);
        let marked = || marked(store, name);
        let kill = || self.a.stoppable && child.signal_group(SIGKILL).unwrap_or(false);
        let say = &mut |line: String| _ = io.err(&format!("coreslot: {line}"));
        let emit = &mut *self.a.emit;
        if let Some(s) = self
            .watch
            .act(det.as_ref(), &seen, marked, kill, (say, emit))
        {
            self.m.stopped = Some(s);
        }
    }

    /// Writes `child_exited` once the command has been reaped, and returns what the ticks
    /// measured.
    pub fn ended(mut self) -> Measured {
        self.body.child_exited = true;
        self.write();
        self.m.container = self.body.container;
        self.m
    }

    /// Rewrites the hold with the body, only while the state directory's format is this
    /// client's; whether it wrote.
    fn write(&self) -> bool {
        let store = self.a.engine.store();
        matches!(store.read_format(), FormatState::Ours)
            && self.a.hold.rewrite(store, &self.body).is_ok()
    }

    /// Says what the hold now reserves at the first write of a trim, which the record writes,
    /// and of each new target.
    fn say_trimmed(&mut self, io: &mut Io) {
        let b = &self.body;
        if !b.trimmed || self.said_target == Some(b.target) {
            return;
        }
        if self.said_target.is_none() {
            let f = Fields::default()
                .with("hold", &self.hold)
                .with("asked_mib", b.asked.0)
                .with("need_mib", b.need.0)
                .with("footprint_mib", b.footprint.0);
            (self.a.emit)(Event::Trim, f);
        }
        self.said_target = Some(b.target);
        let how = match b.target.map(format_mib) {
            Some(t) => format!("set to {t} with coreslot trim: it keeps at least that"),
            None => "lowered by hand with coreslot trim: it follows what the command uses".into(),
        };
        let (cmd, asked, now) = (&self.command, format_mib(b.asked), format_mib(b.need));
        let line = format!("the reservation of {cmd} was {how}, up to the {asked} it asked for");
        let _ = io.err(&format!("coreslot: {line} ({now} now)"));
    }
}

impl<'a> Shared<'a> {
    /// The part of a run of `label` on `engine`, before its first tick.
    pub fn new(engine: &'a Engine, label: &Label) -> Shared<'a> {
        Shared {
            engine,
            running: Vec::new(),
            rec: Recorder::new(engine.store(), "", label, true),
            last: None,
        }
    }

    /// The run's part in the shared watch tick: inside the section, entered within its bound, a
    /// new machine sample when the stored one is 1.5 s old or from the future, the detector
    /// advanced on it and a stop round chosen when one is due, then written; with `live_only`,
    /// only while a hold is live. It returns the detector, `None` when the section stayed held,
    /// the state could not be read or written, or no hold was live to tick for.
    pub fn tick(&mut self, live_only: bool) -> Option<Detector> {
        let store = self.engine.store();
        let sec = store.enter(SECTION_BOUND).ok()?;
        let mut w = store.read_watch();
        let now = RealClock.now();
        let age = now.wall.0.saturating_sub(w.sampled_ns.0);
        if w.sampled_ns <= now.wall && age < SAMPLE_AGE_NS {
            return Some(w.detector);
        }
        let (cfg, m) = (self.engine.config().ok()?, config::machine().ok()?);
        let live = sec.live_holds().map(|l| l.0);
        // Timed after the listing, no hold listed is sampled in the tick's future: a run that
        // rewrote its hold while this tick waited is a running hold (PROTOCOL.md section 23.3).
        let now = RealClock.now();
        if live_only && live.as_ref().is_ok_and(Vec::is_empty) {
            return None;
        }
        // A listing that cannot be read is no reading: unknown, and the next sample starts afresh.
        let host = live.as_ref().ok().and_then(|_| memsample::read_host());
        let live = live.unwrap_or_default();
        self.running.clear();
        self.running
            .extend(live.iter().filter_map(|h| running(h, now.wall)));
        w.live.clear();
        if host.is_some() {
            w.live.extend(live.iter().map(|h| h.name.clone()));
            w.detector.prune(&w.live);
        }
        w.detector
            .advance(w.sample.as_ref(), host.as_ref(), &self.running);
        let kept = cfg.kept(m.total);
        let room_mib = m
            .headroom
            .map_or(0, |hr| room(hr, kept, &live, now.wall, m.total));
        // The watchdog defends its own floor, never the reserve: raising it never widens a round.
        let short = m
            .headroom
            .map_or(Mib(0), |hr| STOP_FLOOR.saturating_sub(hr));
        let observe = cfg.mode == Mode::Observe;
        let round = host.map_or(Err(NoRound::Calm), |h| {
            let (d, at) = (&mut w.detector, h.wall_ns);
            watch::choose(d, &self.running, &live, short, at, post_kill_s(), observe)
        });
        if cfg.telemetry {
            let readings = coreslot_sys::host::telemetry_readings();
            let mine = |p: &&(HostSample, _)| w.sample.is_some_and(|s| s.wall_ns == p.0.wall_ns);
            let inputs = SampleInputs {
                time: now.wall,
                host: host.as_ref(),
                detector: &w.detector,
                round: &round,
                running: &self.running,
                live: &live,
                room: room_mib,
                headroom: m.headroom,
                reserve: kept,
                short,
                ncpu: coreslot_sys::host::ncpu(),
                load1_milli: coreslot_sys::host::load1_milli().ok(),
                pressure_level: coreslot_sys::host::pressure_level().ok(),
                readings: &readings,
                prev: self.last.as_ref().filter(mine).map(|(h, r)| (h, r)),
            };
            let _ = self.rec.sample(&sec, &inputs); // a failed line is the line's loss alone
            self.last = host.map(|h| (h, readings));
        }
        (w.sample, w.room, w.short, w.sampled_ns) = (host, room_mib, short, now.wall);
        std::mem::swap(&mut w.holds, &mut self.running);
        let written = sec.write_watch(&w);
        std::mem::swap(&mut w.holds, &mut self.running);
        written.ok().map(|()| w.detector)
    }
}

/// Whether an attempt follows what its run uses (PROTOCOL.md section 12.5): its need was not
/// `pinned`, its label's runs show it `uses` far less than it asks, its `need` is within `bound`,
/// and it is the run's first attempt, with no `stops` before it: a restart after a stop would
/// reuse a window that may have missed the regrowth it was stopped for.
fn follows(pinned: bool, uses: bool, need: Mib, bound: Mib, stops: u64) -> bool {
    !pinned && uses && need > Mib(0) && need <= bound && stops == 0
}

/// `r` again: a root is not `Copy`.
fn again(r: &ProcRoot) -> ProcRoot {
    ProcRoot {
        pid: r.pid,
        start: r.start,
    }
}

/// Whether a do-not-stop mark of `store` names the hold `name`; one that cannot be read is none.
fn marked(store: &coreslot_core::store::Store, name: &HoldName) -> bool {
    let id = hold_id(name);
    let marks = store.marks(Entry::NoStop).unwrap_or_default();
    id.is_some_and(|id| marks.contains(&id))
}

/// The live hold `h` as a running hold at `now`: its body parsed, its command alive and its run
/// ticking within 6 s. Any other has no time to report.
fn running(h: &LiveHold, now: WallNs) -> Option<RunningHold> {
    let b = h
        .body
        .as_ref()
        .filter(|b| !b.child_exited && fresh(b.sampled_ns, now))?;
    Some(RunningHold {
        name: h.name.clone(),
        arrival_ns: b.arrival_ns,
        footprint: b.footprint,
        d_user_ns: b.d_user_ns,
        d_sys_ns: b.d_sys_ns,
        d_page_wait_ns: b.d_page_wait_ns,
        normal_share: b.normal_share,
        learned: b.learned,
        victim: b.victim,
        cpu_ns: b.cpu_ns,
        typical_cpu_s: b.typical_cpu_s,
        typical_s: b.typical_s,
        stall_ewma: b.stall_ewma,
    })
}

/// The time the processes of the listing `tree` spent since `prev`, which becomes its processes,
/// and whether it holds a process new to the tree. A new process, or one whose pid was reused,
/// counts its whole time. A listing that was not read has no time, counts as new and empties
/// `prev`, as the reference client does: the next good one counts each process's whole time.
fn deltas(prev: &mut Vec<(Pid, TreeTimes)>, tree: &Reading<Tree>) -> (TreeTimes, bool) {
    let Reading::Measured(Tree { times: cur, .. }) = tree else {
        prev.clear();
        return (NO_TIME, true);
    };
    let (mut d, mut fresh) = (NO_TIME, false);
    for (pid, t) in cur {
        let was = prev.binary_search_by_key(pid, |p| p.0).ok();
        let was = was.and_then(|i| prev.get(i)).map(|p| p.1).filter(|w| {
            w.user_ns <= t.user_ns && w.sys_ns <= t.sys_ns && w.page_wait_ns <= t.page_wait_ns
        });
        fresh |= was.is_none();
        let was = was.unwrap_or(NO_TIME);
        d.user_ns = d
            .user_ns
            .saturating_add(t.user_ns.saturating_sub(was.user_ns));
        d.sys_ns = d.sys_ns.saturating_add(t.sys_ns.saturating_sub(was.sys_ns));
        if let Some(p) = t.page_wait_ns {
            let spent = p.saturating_sub(was.page_wait_ns.unwrap_or(0));
            d.page_wait_ns = Some(d.page_wait_ns.unwrap_or(0).saturating_add(spent));
        }
    }
    prev.clear();
    prev.extend_from_slice(cur);
    (d, fresh)
}

/// Ticks of 2 s in a no-CPU window of 5 min, and the windows in a row that make the mark: 30 min.
const WINDOW_TICKS: u32 = 150;
const MARK_WINDOWS: u64 = 6;

/// A tree's quiet windows in a row (PROTOCOL.md section 7.4, `no_cpu_s`). It counts ticks, not a
/// clock's time, so that a machine asleep adds nothing. It only informs: status reads it.
#[derive(Debug, Default)]
struct NoCpu {
    /// Of the window under way: its ticks, the tree's time in it, and whether a tick showed
    /// activity its time may not.
    ticks: u32,
    busy_ns: u64,
    active: bool,
    windows: u64,
}

impl NoCpu {
    /// Takes a tick's times `d` and whether it was `active`, and returns the seconds to write, 0
    /// under the mark. A window is quiet when the tree spent under 1 % of a core in it, no tick was
    /// active and `client` finds no container client in the tree at its end. The mark goes once
    /// the window under way is not quiet.
    fn add(&mut self, d: TreeTimes, active: bool, client: impl FnOnce() -> bool) -> u64 {
        let spent = d.user_ns.saturating_add(d.sys_ns);
        self.ticks = self.ticks.saturating_add(1);
        self.busy_ns = self
            .busy_ns
            .saturating_add(spent.saturating_add(d.page_wait_ns.unwrap_or(0)));
        self.active |= active;
        let window_ns = u64::from(WINDOW_TICKS) * PERIOD_NS.unsigned_abs();
        let mut quiet = self.busy_ns < window_ns / 100 && !self.active;
        if self.ticks == WINDOW_TICKS {
            quiet = quiet && !client();
            self.windows = self.windows.saturating_add(u64::from(quiet));
            (self.ticks, self.busy_ns, self.active) = (0, 0, false);
        }
        if !quiet {
            self.windows = 0;
        }
        match self.windows < MARK_WINDOWS {
            true => 0,
            false => self.windows.saturating_mul(window_ns) / 1_000_000_000,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const S: u64 = 1_000_000_000;

    fn t(user: u64, sys: u64, page: Option<u64>) -> TreeTimes {
        TreeTimes {
            user_ns: user,
            sys_ns: sys,
            page_wait_ns: page,
        }
    }

    fn feed(m: &mut NoCpu, n: u32, d: TreeTimes) -> u64 {
        (0..n).fold(0, |_, _| m.add(d, false, || false))
    }

    /// A meter with seven quiet windows, `ticks` into the next.
    fn marked(ticks: u32) -> NoCpu {
        let windows = 7;
        NoCpu {
            ticks,
            windows,
            ..NoCpu::default()
        }
    }

    /// Go's meter table: the mark appears after six quiet windows and counts whole windows; time
    /// of any kind, a tick active anywhere in a window or a client at its end takes it back at
    /// once; 1.5 s in a window is still quiet. Mutations: mark at five windows (1500); count user
    /// time alone (the system and page-wait rows stay marked); judge a busy window only at its end
    /// (the first-tick row reads 2100).
    #[test]
    fn the_no_cpu_meter() {
        let (mut m, q) = (NoCpu::default(), NO_TIME);
        let quiet = [5 * 150, 149, 1, 150].map(|n| feed(&mut m, n, q));
        assert_eq!(quiet, [0, 0, 1800, 2100]);
        let busy = [
            t(S / 50, 0, None),
            t(0, S / 50, None),
            t(0, 0, Some(S / 50)),
        ];
        for d in busy {
            let mut m = marked(0);
            assert_eq!((feed(&mut m, 150, d), m.windows), (0, 0), "{d:?}");
        }
        assert_eq!(feed(&mut marked(0), 150, t(10_000_000, 0, None)), 2400);
        for (d, active) in [(t(3 * S, 0, None), false), (q, true)] {
            let mut m = marked(0);
            let ends = [m.add(d, active, || false), feed(&mut m, 149, q), m.windows];
            assert_eq!(ends, [0, 0, 0], "at once, and to the window's end");
            assert_eq!(
                (feed(&mut m, 150, q), m.windows),
                (0, 1),
                "the next is clean"
            );
        }
        let mut m = marked(149);
        assert_eq!((m.add(q, false, || true), m.windows), (0, 0), "a client");
    }

    /// Go's no-follow table: an attempt follows only when its need was not pinned, its label
    /// follows its use, its need is above 0 and within the bound, and no stop came before it.
    /// Mutation: follow on a restart (the last row follows).
    #[test]
    fn a_restart_does_not_follow() {
        let (need, bound) = (Mib(4000), Mib(4000));
        assert!(follows(false, true, need, bound, 0));
        let rows = [
            (true, true, need, bound, 0),
            (false, false, need, bound, 0),
            (false, true, Mib(0), bound, 0),
            (false, true, need, Mib(3999), 0),
            (false, true, need, bound, 1),
        ];
        for (pinned, uses, need, bound, stops) in rows {
            assert!(
                !follows(pinned, uses, need, bound, stops),
                "{pinned} {uses} {need:?} {bound:?} {stops}"
            );
        }
    }

    /// A tick's deltas count a new process and a reused pid whole and say so, and a known one
    /// since the last listing; a listing not read has none and empties the previous one, so the
    /// next counts its processes whole, as the reference client does. Mutations: count every
    /// process whole (the third row's user time is 10 s); keep the previous listing through a
    /// failed one (the last row's user time is 1 s).
    #[test]
    fn deltas_since_the_last_listing() {
        let p = |n| Pid::new(n).unwrap();
        let read = |times: &[(Pid, TreeTimes)]| {
            let times = times.to_vec();
            Reading::Measured(Tree {
                footprint: Mib(1),
                kib: 1024,
                times,
            })
        };
        let mut prev = Vec::new();
        assert_eq!(
            deltas(&mut prev, &read(&[(p(7), t(5 * S, S, None))])),
            (t(5 * S, S, None), true)
        );
        let cur = [(p(7), t(7 * S, S, None)), (p(9), t(S, 0, Some(S)))];
        assert_eq!(deltas(&mut prev, &read(&cur)), (t(3 * S, 0, Some(S)), true));
        let cur = [(p(7), t(9 * S, 2 * S, None)), (p(9), t(S, 0, Some(3 * S)))];
        assert_eq!(
            deltas(&mut prev, &read(&cur)),
            (t(2 * S, S, Some(2 * S)), false)
        );
        let reused = [(p(7), t(S, 0, None))];
        assert_eq!(deltas(&mut prev, &read(&reused)), (t(S, 0, None), true));
        assert_eq!(deltas(&mut prev, &Reading::Failed), (NO_TIME, true));
        let after = [(p(7), t(2 * S, 0, None))];
        assert_eq!(deltas(&mut prev, &read(&after)), (t(2 * S, 0, None), true));
    }
}
