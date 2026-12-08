//! `coreslot status`: the budget, its holds and its queue, read without writing, as text or as the
//! `status --json` document, and with `--docker` Docker Desktop's VM and its containers. Every
//! figure and predicate comes from the engine's snapshot and view model; this file only renders.

use std::time::Duration;

use coreslot_core::config::{self, Mode, Paths};
use coreslot_core::engine::decide::Clock;
use coreslot_core::engine::report::{
    HoldView, MemView, SectionInfo, SettingsView, Snapshot, TicketView, WatchView, format_pair,
    format_size,
};
use coreslot_core::engine::reserve::room;
use coreslot_core::memsample::Sampler;
use coreslot_core::spec::{FORMAT, HoldName, Mib, PoolName, Untrusted, WallNs};
use coreslot_core::state::room_of;
use coreslot_core::store::Ignored;
use coreslot_core::store::degraded::DegradedRecord;
use coreslot_core::store::format::FormatState;
use coreslot_core::store::r#gen::Gen;
use coreslot_core::store::side::hold_id;
use coreslot_core::watch::Level;
use coreslot_core::wire::escape::{escape_human, escape_json_line};
use coreslot_core::wire::files::Degraded;
use serde::Serialize;

use crate::cli::StatusOpts;
use crate::cmd::stats::utc;
use crate::cmd::status_docker::{DockerView, docker_text, docker_view};
use crate::exit::{ExitStatus, Io};
use crate::support::{
    RealClock, hold_need_text, ignored_text, memory_source, mode_name, mode_text, open_engine,
    quiet_labels, section_holder_text, waiting_tickets,
};
use crate::text::{duration_text, label_text, plural};

/// The `status --json` document's schema number.
const SCHEMA: u32 = 1;

/// A start request older than this whose ticket still waits is unanswered: a live run acts on it
/// at its next poll.
const START_ANSWER_AGE: Duration = Duration::from_secs(10);

const FAILS_OPEN: &str = "runs fail open until it is fixed (`coreslot doctor` checks it)";

/// What one `status` renders: one snapshot, where it was read, and the Docker view when asked.
struct View {
    snap: Snapshot,
    paths: Paths,
    nothing_has_run: bool,
    docker: Option<DockerView>,
}

/// Prints the snapshot as text or as the document. Exits 3 while runs fail open: degraded mode
/// is recorded, `FORMAT` is malformed or names another format, or the configuration or the
/// machine's memory cannot be read; a state directory that cannot be read prints no report.
pub fn run(opts: &StatusOpts, io: &mut Io) -> ExitStatus {
    let engine = match open_engine(io, "status", false) {
        Ok(e) => e,
        Err(s) => return s,
    };
    let (clock, mut sampler) = (|| RealClock.now(), Sampler::new());
    let read = match &engine {
        Some(e) => (e.snapshot(Some(&mut sampler), clock)).map(|s| (s, e.paths().clone())),
        None => config::paths().map(|p| (unread(&p, clock()), p)),
    };
    let (snap, paths) = match read {
        Ok(read) => read,
        Err(e) => {
            let said = io.err(&format!("coreslot: status: {}; {FAILS_OPEN}", e.error()));
            return said.err().unwrap_or(ExitStatus::Degraded);
        }
    };
    let docker = opts.docker.then(|| docker_view(&mut sampler));
    let nothing_has_run = engine.is_none();
    let v = View {
        snap,
        paths,
        nothing_has_run,
        docker,
    };
    let printed = io.out(&if opts.json { json(&v) } else { text(&v) });
    match printed {
        Err(s) => s,
        Ok(()) if fails_open(&v.snap) => ExitStatus::Degraded,
        Ok(()) => ExitStatus::Ok,
    }
}

/// Whether runs fail open on what `snap` shows.
fn fails_open(snap: &Snapshot) -> bool {
    let format = matches!(
        snap.format,
        FormatState::Other(_) | FormatState::Malformed(_)
    );
    snap.degraded.is_some() || format || snap.config_error.is_some()
}

/// The snapshot of a machine where nothing has run: no state directory, so nothing in it, and the
/// configuration and the machine's memory as the engine's snapshot reads them.
pub(crate) fn unread(paths: &Paths, now: Clock) -> Snapshot {
    let cfg = config::read(paths);
    let machine = cfg.as_ref().ok().map(|_| config::machine());
    let config_error = match (&cfg, &machine) {
        (Err(e), _) | (_, Some(Err(e))) => Some(e.text()),
        _ => None,
    };
    let machine = machine.and_then(Result::ok);
    let mem = cfg.as_ref().ok().zip(machine).map(|(c, m)| {
        let kept = c.kept(m.total);
        MemView {
            reserved: Mib(0),
            reserve: kept,
            total: m.total,
            headroom: m.headroom,
            room: m.headroom.map(|hr| room(hr, kept, &[], now.wall, m.total)),
            real_room: m.headroom.map(|hr| room_of(hr, kept, std::iter::empty())),
            settings: SettingsView::of(c, m.total),
        }
    });
    let watch = WatchView {
        level: Level::default(),
        excess: 0.0,
        sampled_ns: WallNs(0),
        fresh: false,
        mode: cfg.map_or(Mode::default(), |c| c.mode),
        configured: None,
        enforce_round_live: false,
        next_victim: None,
        learning: 0,
    };
    let (held, recorded) = (false, None);
    Snapshot {
        format: FormatState::Absent,
        r#gen: Gen {
            n: 0,
            reconciled_ns: WallNs(0),
        },
        section: SectionInfo { held, recorded },
        mem,
        watch,
        holds: Vec::new(),
        live: Vec::new(),
        tickets: Vec::new(),
        cancel_requests: Vec::new(),
        start_requests: Vec::new(),
        degraded: None,
        ignored: Ignored::default(),
        config_error,
        now,
    }
}

/// The time from `then` to `now`, never below 0.
fn age(now: WallNs, then: WallNs) -> Duration {
    Duration::from_nanos(u64::try_from(now.0.saturating_sub(then.0)).unwrap_or(0))
}

fn escaped(text: &str) -> String {
    escape_human(&Untrusted::new(text.as_bytes().to_vec()))
}

// ---------------------------------------------------------------- text

/// The report for a person, every label and engine string escaped.
fn text(v: &View) -> String {
    let (s, now) = (&v.snap, v.snap.now.wall);
    let mut out = vec![format!("state directory: {}", v.paths.location_text())];
    if v.nothing_has_run {
        out.push("no state directory yet (nothing has run)".into());
    }
    out.push(match &s.format {
        FormatState::Malformed(e) => format!("format: MALFORMED ({})", escaped(&e.text())),
        FormatState::Other(n) => format!("format: {n}, which this client does not implement"),
        FormatState::Absent => {
            format!("format: not written yet (the first client writes {FORMAT})")
        }
        FormatState::Ours => format!("format: {FORMAT}"),
    });
    out.push(format!(
        "admission section: {}",
        section_holder_text(&s.section, now)
    ));
    out.push(degraded_text(s.degraded.as_ref()));
    if let Some(e) = &s.config_error {
        let e = e.strip_prefix("configuration ").unwrap_or(e);
        out.push(format!("CONFIGURATION ERROR: {}", escaped(e)));
    }
    out.push(match s.mem.as_ref().filter(|m| m.headroom.is_some()) {
        _ if s.config_error.is_some() => {
            "mem: not known, the configuration cannot be read (runs fail open until it is fixed)"
                .into()
        }
        None => "mem: not known, the machine's free memory cannot be read".into(),
        Some(m) => {
            let free = Mib(u64::try_from(m.room.unwrap_or(0)).unwrap_or(0));
            format!(
                "mem: reserved {}  free {}",
                format_size(m.reserved),
                format_size(free)
            )
        }
    });
    let set = s.mem.as_ref().map(|m| m.settings);
    if let Some(v) = set.filter(|v| v.level != config::Level::Max || v.extra.0 != 0) {
        out.push(format!(
            "memory: {} ({}): {} + {} + {} margin kept free",
            v.level.name(),
            memory_source(&v),
            format_size(v.share),
            format_size(v.extra),
            format_size(config::file::MARGIN)
        ));
    }
    out.push(watch_line(&s.watch, s.holds.is_empty()));
    out.extend(learning_line(s.watch.learning));
    out.push(heading("holds", "none", s.holds.is_empty()));
    let next = s.watch.next_victim.as_ref();
    out.extend(s.holds.iter().map(|h| hold_line(h, next, now)));
    let quiet = quiet_labels(s);
    if !quiet.is_empty() {
        out.push(format!("quiet window: no other job starts until {quiet}"));
    }
    out.push(heading("queue", "empty", s.tickets.is_empty()));
    out.extend(s.tickets.iter().map(|t| ticket_line(t, now)));
    match &v.docker {
        Some(d) => out.push(docker_text(d).trim_end_matches('\n').to_owned()),
        None if cfg!(target_os = "macos") => out.push(
            "docker: not read; `coreslot status --docker` reads Docker Desktop's VM and its \
             containers"
                .into(),
        ),
        None => {}
    }
    if let n @ 1.. = s.cancel_requests.len() {
        out.push(format!("pending cancel requests: {n}"));
    }
    let starts = starts(s);
    if !starts.is_empty() {
        let mut line = format!("pending start requests: {}", starts.len());
        if let n @ 1.. = starts.iter().filter(|s| s.unanswered).count() {
            line += &format!(
                ", {n} unanswered (a stopped run, or one an older coreslot started, never answers)"
            );
        }
        out.push(line);
    }
    let ignored = ignored_text(&s.ignored);
    if !ignored.is_empty() {
        out.push(format!("ignored entries (malformed or stray): {ignored}"));
    }
    out.join("\n")
}

/// `name:` before a list, or `name: none` without one.
fn heading(name: &str, none: &str, empty: bool) -> String {
    match empty {
        true => format!("{name}: {none}"),
        false => format!("{name}:"),
    }
}

/// How many running commands the watchdog does not count yet; nothing when none.
fn learning_line(n: usize) -> Option<String> {
    let has = plural(n, "command has", "commands have");
    (n > 0).then(|| {
        format!(
            "learning: {n} running {has} no normal share yet; the watchdog does not count such a \
             command, and only the floor can stop it, until a run of its label has measured one"
        )
    })
}

/// The degraded-mode record, or that none is recorded.
fn degraded_text(d: Option<&DegradedRecord>) -> String {
    let fix = "`coreslot doctor --clear` removes";
    match d {
        None => "degraded: no".into(),
        Some(DegradedRecord::Malformed) => format!("DEGRADED: the record is unreadable; {fix} it"),
        Some(DegradedRecord::Read(d)) => {
            format!("DEGRADED: {}; {fix} the record", degraded_since(d))
        }
    }
}

/// A readable degraded record for a person, its reason escaped: `the reason (2 fail-open runs
/// since 2026-10-20T08:30:05Z)`.
pub(crate) fn degraded_since(d: &Degraded) -> String {
    let [y, mo, day, h, mi] = utc(d.first_ns);
    let sec = d.first_ns.0.div_euclid(1_000_000_000).rem_euclid(60);
    let runs = plural(usize::try_from(d.count).unwrap_or(0), "run", "runs");
    let since = format!("{y:04}-{mo:02}-{day:02}T{h:02}:{mi:02}:{sec:02}Z");
    format!(
        "{} ({} fail-open {runs} since {since})",
        escaped(&d.reason),
        d.count
    )
}

/// Whether the watchdog `w` protects the machine now, and if not, why; `idle` with no hold live.
fn protection(w: &WatchView, idle: bool) -> Result<(), &'static str> {
    match () {
        () if idle => Err("no coreslot job is running"),
        () if w.mode == Mode::Observe => {
            Err("observe mode logs what it would stop and stops nothing")
        }
        () if !w.fresh => Err("no run has sampled the machine in the last 6 s"),
        () if w.level == Level::Unknown => {
            Err("the last sample is a gap (the machine slept, or a reading is missing)")
        }
        () if w.level >= Level::Red && w.next_victim.is_none() => Err(
            "a round can stop no running command: each is the oldest, still learning, never \
             stopped or marked do-not-stop",
        ),
        () => Ok(()),
    }
}

/// The memory level and E, and whether the watchdog protects.
fn watch_line(w: &WatchView, idle: bool) -> String {
    let mut state = match protection(w, idle) {
        Ok(()) => "protecting".to_owned(),
        Err(why) => format!("not protecting: {why}"),
    };
    if w.configured.is_some() {
        state += &format!("; {}", mode_text(w.mode, w.configured));
    }
    if w.mode == Mode::Observe && w.enforce_round_live {
        state += "; a stop round written before the switch still stops the jobs it listed";
    }
    match w.fresh {
        true => format!(
            "watch: {}, E {:.1} points; {state}",
            w.level.name(),
            w.excess
        ),
        false => format!("watch: no fresh sample; {state}"),
    }
}

/// A mark's words on a hold's or a ticket's line.
fn marks_text(quiet: bool, no_stop: bool) -> String {
    let quiet = if quiet { "  quiet window" } else { "" };
    quiet.to_owned() + if no_stop { "  do not stop" } else { "" }
}

/// The home machine of a run offered here, after its label: its grammar leaves nothing to escape.
fn from_text(from: Option<&PoolName>) -> String {
    from.map_or_else(String::new, |p| format!("  from {}", p.as_str()))
}

/// A live hold at `now`, while `next` is the next stop round's first victim.
fn hold_line(h: &HoldView, next: Option<&HoldName>, now: WallNs) -> String {
    let (reserved, asked) = format_pair(h.reserved, h.asked);
    let mut need = match h.reserved {
        Mib(0) => hold_need_text(h),
        _ => format!("mem {reserved}"),
    };
    if h.asked > h.reserved {
        need += &format!(" (asked {asked})");
    }
    if h.container {
        need += "  container: its containers' memory is not measured";
    }
    let (label, pid, held) = (label_text(&h.label), h.pid.get(), age(now, h.start_ns));
    let footprint = format_size(h.footprint.unwrap_or(Mib(0)));
    let from = from_text(h.pool_from.as_ref());
    let mut line = format!(
        "  {label}{from}  pid {pid}  {need}  held {}  footprint {footprint}",
        duration_text(held)
    );
    if let Some(a) = h.arrival_ns {
        line += &format!("  arrived {} ago", duration_text(age(now, a)));
    }
    if h.no_cpu_s > 0 {
        let idle = duration_text(Duration::from_secs(h.no_cpu_s));
        line += &format!("  no CPU for {}", idle.strip_suffix("00s").unwrap_or(&idle));
    }
    if h.stops > 0 {
        line += &format!("  stops {}", h.stops);
    }
    let (victim, exited) = (next == Some(&h.name), h.owner_exited == Some(true));
    let words = [
        (victim, "  next victim"),
        (exited, "  owner exited, held by a descendant"),
        (h.trimmed, "  trimmed"),
        (h.forced, "  started now, out of turn"),
    ];
    for (_, w) in words.iter().filter(|(on, _)| *on) {
        line += w;
    }
    let id = hold_id(&h.name).map_or_else(|| "?".into(), |id| id.format());
    format!("{line}{}  id {id}", marks_text(h.quiet, h.no_stop))
}

/// A ticket of the queue at `now`: its position, `-` when it is dead.
fn ticket_line(t: &TicketView, now: WallNs) -> String {
    let pos = match t.position {
        0 => "-".to_owned(),
        n => n.to_string(),
    };
    let (label, pid) = (label_text(&t.label), t.name.id.pid.get());
    let (need, waited) = (format_size(t.need), duration_text(age(now, t.created_ns)));
    let from = from_text(t.pool_from.as_ref());
    let mut line = format!("  {pos}. {label}{from}  pid {pid}  need mem {need}  waiting {waited}");
    if t.position == 0 {
        line += "  dead (withdrawn, or its owner exited)";
    }
    let id = t.name.id.format();
    format!("{line}{}  id {id}", marks_text(t.quiet, t.no_stop))
}

// ---------------------------------------------------------------- the document

/// The `status --json` document: the keys of `docs/status-json.md`, in its tables' order.
#[derive(Serialize)]
struct Doc<'a> {
    schema: u32,
    state_dir: String,
    format: u32,
    format_understood: bool,
    format_error: String,
    #[serde(rename = "gen")]
    generation: u64,
    reconciled_ns: i64,
    config_error: String,
    /// No key of the configuration is lenient any more, so there is never a warning.
    config_warnings: [&'a str; 0],
    degraded: Option<DegradedDoc>,
    section: SectionDoc,
    mem: Option<MemDoc>,
    watch: WatchDoc,
    settings: Option<SettingsDoc>,
    holds: Vec<HoldDoc>,
    tickets: Vec<TicketDoc>,
    cancel_requests: Vec<String>,
    start_requests: Vec<StartDoc>,
    head: Option<String>,
    ignored: IgnoredDoc,
    #[serde(skip_serializing_if = "Option::is_none")]
    docker: Option<&'a DockerView>,
}

#[derive(Default, Serialize)]
struct DegradedDoc {
    reason: String,
    first_ns: i64,
    count: i64,
    malformed: bool,
}

#[derive(Serialize)]
struct SectionDoc {
    holder: Option<HolderDoc>,
}

#[derive(Serialize)]
struct HolderDoc {
    pid: i64,
    held_for_s: f64,
}

#[derive(Serialize)]
struct MemDoc {
    reserved_mib: u64,
    free_mib: i64,
    machine_mib: u64,
    reserve_mib: u64,
    headroom_mib: u64,
    room_mib: i64,
}

#[derive(Serialize)]
struct SettingsDoc {
    level: &'static str,
    level_source: &'static str,
    share_mib: u64,
    reserve_extra_mib: u64,
    reserve_source: &'static str,
}

#[derive(Serialize)]
struct WatchDoc {
    level: &'static str,
    protecting: bool,
    reason: &'static str,
    next_victim: String,
    learning: usize,
    mode: &'static str,
    mode_source: &'static str,
    /// An override lasts until it is switched back, so it never ends at a time.
    mode_until_ns: i64,
}

#[derive(Serialize)]
struct HoldDoc {
    name: String,
    id: String,
    label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pool_from: Option<String>,
    pid: i32,
    start_ns: i64,
    held_for_s: f64,
    arrival_ns: i64,
    need_mib: u64,
    asked_mib: u64,
    trimmed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    target_mib: Option<u64>,
    forced: bool,
    quiet: bool,
    no_stop: bool,
    footprint_mib: u64,
    stops: u64,
    owner_exited: bool,
    #[serde(skip_serializing_if = "is_false")]
    container: bool,
    #[serde(skip_serializing_if = "is_zero")]
    no_cpu_s: u64,
    typical_s: u64,
    left_s: Option<u64>,
    stoppable: bool,
}

#[derive(Serialize)]
struct TicketDoc {
    name: String,
    id: String,
    label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pool_from: Option<String>,
    pid: i32,
    need_mib: u64,
    created_ns: i64,
    waited_s: f64,
    position: u32,
    state: &'static str,
    expected_wait_s: Option<u64>,
    quiet: bool,
    no_stop: bool,
}

#[derive(Serialize)]
struct StartDoc {
    ticket: String,
    age_s: f64,
    unanswered: bool,
}

#[derive(Serialize)]
struct IgnoredDoc {
    queue: usize,
    holds: usize,
    cancel: usize,
    start: usize,
    order: usize,
}

fn is_false(b: &bool) -> bool {
    !b
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Text from outside as a JSON string: bytes that are not UTF-8 become U+FFFD.
fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// The pending start requests at the snapshot's clock.
fn starts(s: &Snapshot) -> Vec<StartDoc> {
    let waiting = waiting_tickets(s);
    let each = s.start_requests.iter().map(|r| {
        // A malformed body has no time; its run ignores it.
        let age = r
            .requested_ns
            .map_or(Duration::ZERO, |t| age(s.now.wall, t));
        StartDoc {
            ticket: r.id.format(),
            age_s: age.as_secs_f64(),
            unanswered: age > START_ANSWER_AGE && waiting.contains(&r.id),
        }
    });
    each.collect()
}

/// The document, indented, with what acts on a terminal escaped and labels exactly as stored.
fn json(v: &View) -> String {
    let mut line = serde_json::to_vec_pretty(&document(v)).unwrap_or_default();
    escape_json_line(&mut line);
    String::from_utf8_lossy(&line).into_owned()
}

fn document(v: &View) -> Doc<'_> {
    let (s, now) = (&v.snap, v.snap.now.wall);
    let (format, format_understood, format_error) = match &s.format {
        FormatState::Absent => (0, true, String::new()),
        FormatState::Ours => (FORMAT, true, String::new()),
        FormatState::Other(n) => (*n, false, String::new()),
        FormatState::Malformed(e) => (0, false, e.text()),
    };
    let degraded = s.degraded.as_ref().map(|d| match d {
        DegradedRecord::Read(d) => DegradedDoc {
            reason: d.reason.clone(),
            first_ns: d.first_ns.0,
            count: d.count,
            malformed: false,
        },
        DegradedRecord::Malformed => DegradedDoc {
            malformed: true,
            ..DegradedDoc::default()
        },
    });
    let holder = s.section.held.then(|| {
        let rec = s.section.recorded.as_ref();
        let entered = rec.map(|a| a.entered_ns).filter(|t| t.0 != 0);
        HolderDoc {
            pid: rec.map_or(0, |a| a.pid),
            held_for_s: entered
                .map_or(Duration::ZERO, |t| age(now, t))
                .as_secs_f64(),
        }
    });
    let mem = s.mem.as_ref().and_then(|m| {
        let (headroom, room) = (m.headroom?, m.room.unwrap_or(0));
        Some(MemDoc {
            reserved_mib: m.reserved.0,
            free_mib: room.max(0),
            machine_mib: m.total.0,
            reserve_mib: m.reserve.0,
            headroom_mib: headroom.0,
            room_mib: room,
        })
    });
    let w = &s.watch;
    let why = protection(w, s.holds.is_empty()).err();
    let victim = w.next_victim.as_ref().and_then(HoldName::format);
    let watch = WatchDoc {
        level: if w.fresh { w.level.name() } else { "" },
        protecting: why.is_none(),
        reason: why.unwrap_or(""),
        next_victim: victim.unwrap_or_default(),
        learning: w.learning,
        mode: mode_name(w.mode),
        mode_source: w.configured.map_or("config", |_| "override"),
        mode_until_ns: 0,
    };
    let source = |by_hand| if by_hand { "override" } else { "config" };
    let settings = s.mem.as_ref().map(|m| SettingsDoc {
        level: m.settings.level.name(),
        level_source: source(m.settings.level_by_hand),
        share_mib: m.settings.share.0,
        reserve_extra_mib: m.settings.extra.0,
        reserve_source: source(m.settings.reserve_by_hand),
    });
    let i = &s.ignored;
    Doc {
        schema: SCHEMA,
        state_dir: lossy(v.paths.state_dir.as_os_str().as_encoded_bytes()),
        format,
        format_understood,
        format_error,
        generation: s.r#gen.n,
        reconciled_ns: s.r#gen.reconciled_ns.0,
        config_error: s.config_error.clone().unwrap_or_default(),
        config_warnings: [],
        degraded,
        section: SectionDoc { holder },
        mem,
        watch,
        settings,
        holds: s.holds.iter().map(|h| hold_doc(h, now)).collect(),
        tickets: s.tickets.iter().map(|t| ticket_doc(t, now)).collect(),
        cancel_requests: s.cancel_requests.iter().map(|id| id.format()).collect(),
        start_requests: starts(s),
        head: waiting_tickets(s).first().map(|id| id.format()),
        ignored: IgnoredDoc {
            queue: i.queue,
            holds: i.holds,
            cancel: i.cancel,
            start: i.start,
            order: i.order,
        },
        docker: v.docker.as_ref(),
    }
}

fn hold_doc(h: &HoldView, now: WallNs) -> HoldDoc {
    HoldDoc {
        name: h.name.format().unwrap_or_default(),
        id: hold_id(&h.name).map(|id| id.format()).unwrap_or_default(),
        label: lossy(h.label.as_bytes()),
        pool_from: h.pool_from.as_ref().map(|p| p.as_str().into()),
        pid: h.pid.get(),
        start_ns: h.start_ns.0,
        held_for_s: age(now, h.start_ns).as_secs_f64(),
        arrival_ns: h.arrival_ns.map_or(0, |t| t.0),
        need_mib: h.reserved.0,
        asked_mib: h.asked.0,
        trimmed: h.trimmed,
        target_mib: h.target.map(|t| t.0),
        forced: h.forced,
        quiet: h.quiet,
        no_stop: h.no_stop,
        footprint_mib: h.footprint.map_or(0, |f| f.0),
        stops: h.stops,
        owner_exited: h.owner_exited == Some(true),
        container: h.container,
        no_cpu_s: h.no_cpu_s,
        typical_s: h.typical_s.unwrap_or(0),
        left_s: h.left_s,
        stoppable: h.stoppable,
    }
}

fn ticket_doc(t: &TicketView, now: WallNs) -> TicketDoc {
    TicketDoc {
        name: lossy(t.name.format().as_bytes()),
        id: t.name.id.format(),
        label: lossy(t.label.as_bytes()),
        pool_from: t.pool_from.as_ref().map(|p| p.as_str().into()),
        pid: t.name.id.pid.get(),
        need_mib: t.need.0,
        created_ns: t.created_ns.0,
        waited_s: age(now, t.created_ns).as_secs_f64(),
        position: t.position,
        state: if t.position == 0 { "dead" } else { "waiting" },
        expected_wait_s: t.expected_wait.map(|w| w.as_secs()),
        quiet: t.quiet,
        no_stop: t.no_stop,
    }
}

#[cfg(test)]
mod tests {
    use coreslot_core::spec::{Label, Pid, TicketId};
    use coreslot_core::wire::names::TicketName;

    use super::*;

    const NOW: WallNs = WallNs(1_000_000_000_000_000_000);
    const S: i64 = 1_000_000_000;

    fn watch(level: Level, fresh: bool) -> WatchView {
        WatchView {
            level,
            excess: 41.0,
            sampled_ns: NOW,
            fresh,
            mode: Mode::Enforce,
            configured: None,
            enforce_round_live: false,
            next_victim: None,
            learning: 0,
        }
    }

    /// A hold of `pid` held `held_s` seconds, reserving `reserved` MiB, its owner alive.
    fn hold(label: &[u8], pid: i64, held_s: i64, reserved: u64) -> HoldView {
        let (pid, start) = (Pid::new(pid).unwrap(), WallNs(NOW.0 - held_s * S));
        let name = HoldName::new(start, pid, 1, &Label::new(b"x".to_vec()).unwrap()).unwrap();
        HoldView {
            name,
            label: Untrusted::new(label.to_vec()),
            pid,
            start_ns: start,
            arrival_ns: None,
            reserved: Mib(reserved),
            asked: Mib(reserved),
            target: None,
            footprint: None,
            typical_s: None,
            left_s: None,
            stops: 0,
            sampled_ns: None,
            measured: false,
            follows: false,
            trimmed: false,
            forced: false,
            pool_from: None,
            stoppable: false,
            container: false,
            quiet: false,
            no_stop: false,
            child_exited: false,
            owner_exited: Some(false),
            no_cpu_s: 0,
        }
    }

    /// What each line said for the rows of `each_line_says_what_go_said`, one per line.
    const LINES: &str = "\
watch: red, E 41.0 points; protecting
watch: red, E 41.0 points; not protecting: a round can stop no running command: each is the oldest, still learning, never stopped or marked do-not-stop
watch: floor, E 41.0 points; not protecting: a round can stop no running command: each is the oldest, still learning, never stopped or marked do-not-stop
watch: green, E 41.0 points; not protecting: observe mode logs what it would stop and stops nothing
watch: unknown, E 41.0 points; not protecting: the last sample is a gap (the machine slept, or a reading is missing)
watch: no fresh sample; not protecting: no run has sampled the machine in the last 6 s
watch: green, E 41.0 points; not protecting: no coreslot job is running
watch: green, E 41.0 points; not protecting: observe mode logs what it would stop and stops nothing; observe mode switched by hand until switched back, the configuration says enforce (`coreslot watch config` returns to it); a stop round written before the switch still stops the jobs it listed
learning: 1 running command has no normal share yet; the watchdog does not count such a command, and only the floor can stop it, until a run of its label has measured one
learning: 2 running commands have no normal share yet; the watchdog does not count such a command, and only the floor can stop it, until a run of its label has measured one
  go test@repo  pid 4711  mem 2 GiB  held 3m12s  footprint 1.5 GiB  arrived 3m20s ago  stops 1
  npm run build  pid 4712  mem 512 MiB  held 5s  footprint 100 MiB  arrived 5s ago  next victim
  open  pid 8  unbudgeted  held 0s  footprint 0 MiB
  x\\x1b[2J  pid 9  mem 4059 MiB (asked 4096 MiB)  held 0s  footprint 0 MiB  no CPU for 1h00m  owner exited, held by a descendant  quiet window  do not stop
  -. gone\\x1b]0;t\\x07  pid 7  need mem 64 MiB  waiting 5s  dead (withdrawn, or its owner exited)
degraded: no
DEGRADED: the record is unreadable; `coreslot doctor --clear` removes it
DEGRADED: the budget broke\\nbadly (2 fail-open runs since 2001-09-09T01:46:40Z); `coreslot doctor --clear` removes the record
";

    /// Each line says what the Go client said: the watchdog's protection and why not, in Go's
    /// order, with a switch by hand; the learning count; a hold's need, footprint, age, marks and
    /// state, both figures in MiB where they would print alike; a dead ticket; the degraded
    /// record. Every label is escaped. Mutations: print a label without the escaper, and the
    /// hold's and the ticket's rows carry a raw ESC; give the reason at red only, and the floor
    /// row reads protecting.
    #[test]
    fn each_line_says_what_go_said() {
        let (green, red) = (Level::Green, Level::Red);
        let mut watches = vec![(watch(red, true), false)];
        watches[0].0.next_victim = Some(hold(b"h", 4712, 5, 512).name);
        watches.extend([red, Level::Floor].map(|l| (watch(l, true), false)));
        let mut observe = watch(green, true);
        observe.mode = Mode::Observe;
        watches.push((observe, false));
        watches.push((watch(Level::Unknown, true), false));
        watches.extend([(watch(green, false), false), (watch(green, true), true)]);
        let mut over = watch(green, true);
        (over.mode, over.configured) = (Mode::Observe, Some(Mode::Enforce));
        over.enforce_round_live = true;
        watches.push((over, false));
        let mut got: Vec<String> = watches
            .iter()
            .map(|(w, idle)| watch_line(w, *idle))
            .collect();
        got.extend([1, 2].map(|n| learning_line(n).unwrap()));
        assert_eq!(learning_line(0), None);

        let mut go = hold(b"go test@repo", 4711, 192, 2048);
        (go.footprint, go.arrival_ns, go.stops) =
            (Some(Mib(1536)), Some(WallNs(NOW.0 - 200 * S)), 1);
        let mut npm = hold(b"npm run build", 4712, 5, 512);
        (npm.footprint, npm.arrival_ns) = (Some(Mib(100)), Some(npm.start_ns));
        let mut marked = hold(b"x\x1b[2J", 9, 0, 4059);
        (marked.asked, marked.no_cpu_s, marked.owner_exited) = (Mib(4096), 3600, Some(true));
        (marked.quiet, marked.no_stop) = (true, true);
        let holds = [go, npm, hold(b"open", 8, 0, 0), marked];
        let next = Some(&holds[1].name);
        let id = |line: String| line.split("  id ").next().unwrap().to_owned();
        got.extend(holds.iter().map(|h| id(hold_line(h, next, NOW))));

        let (pid, label) = (Pid::new(7).unwrap(), b"gone\x1b]0;t\x07");
        let order_key = 1;
        let name = TicketName::new(
            TicketId {
                order_key,
                pid,
                seq: 1,
            },
            &Label::new(label.to_vec()).unwrap(),
        );
        let dead = TicketView {
            name,
            label: Untrusted::new(label.to_vec()),
            need: Mib(64),
            created_ns: WallNs(NOW.0 - 5 * S),
            order_key,
            refreshed_ns: 0,
            position: 0,
            restart: false,
            pool_from: None,
            quiet: false,
            no_stop: false,
            expected_wait: None,
        };
        got.push(id(ticket_line(&dead, NOW)));

        let (reason, first_ns, count) = ("the budget broke\nbadly".to_owned(), NOW, 2);
        let read = DegradedRecord::Read(Degraded {
            reason,
            first_ns,
            count,
        });
        let records = [None, Some(&DegradedRecord::Malformed), Some(&read)];
        got.extend(records.map(degraded_text));
        assert_eq!(got.join("\n") + "\n", LINES);
    }
}
