//! The command line: the commands, the options each one keeps, and their usage texts.

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::time::Duration;

use coreslot_core::config::Level;
use coreslot_core::engine::cancel::TicketRef;
use coreslot_core::engine::order::Place;
use coreslot_core::spec::{
    HoldName, Label, LabelError, MAX_LABEL_BYTES, Mib, PoolName, TicketId, Untrusted, parse_digits,
    parse_size,
};
use coreslot_core::wire::escape::escape_human;
use coreslot_core::wire::names::TicketName;
use lexopt::Arg::{Long, Short, Value};

/// One invocation, parsed.
pub enum Command {
    Run(RunOpts),
    Status(StatusOpts),
    Cancel(TicketRef),
    Start(TicketRef),
    Move(MoveOpts),
    Quiet(Mark),
    NoStop(Mark),
    Trim(TrimOpts),
    Stop(HoldName),
    Watch(WatchTo),
    Memory(MemoryOpts),
    Doctor(DoctorOpts),
    Stats(StatsOpts),
    Report(ReportOpts),
    /// The peer's end of a pool session, which a home starts over ssh: no arguments, no usage.
    PoolServe,
    Version,
    /// Help on stdout: a command's usage, or with `None` the list of commands.
    Help(Option<&'static str>),
}

/// The options of `run`, and its command.
#[derive(Debug, Default, PartialEq)]
pub struct RunOpts {
    /// `--restart`: yes is `Some(true)`, no `Some(false)`, not given `None`.
    pub restart: Option<bool>,
    pub mem: Option<Mib>,
    /// `--label`; an empty one is not given, and the run names itself.
    pub label: Option<Label>,
    /// `--timeout`; 0 is no limit, as not given.
    pub timeout: Option<Duration>,
    pub on_timeout: OnTimeout,
    pub no_wait: bool,
    pub strict: bool,
    pub place: Where,
    /// The hidden options of a run another machine of the pool offered here: the machine it came
    /// from, how long ago it arrived there, the pipes at 3 and 4 it reports on and starts by, and
    /// the directory its `pgid` and `verdict` go to.
    pub from: Option<PoolName>,
    /// Valid alone too: a run that arrived this long ago.
    pub age: Option<Duration>,
    pub awaits: bool,
    pub run_dir: Option<PathBuf>,
    /// Valid alone: a lock file taken without waiting once the run is admitted.
    pub lock: Option<PathBuf>,
    /// The command and its arguments, as given.
    pub argv: Vec<OsString>,
}

/// `--where`: whether this run may go to another machine of the pool.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Where {
    /// As its label says.
    #[default]
    Default,
    Local,
    Auto,
}

/// What a run does when its `--timeout` passes.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum OnTimeout {
    #[default]
    Fail,
    Run,
}

#[derive(Debug, Default, PartialEq)]
pub struct StatusOpts {
    pub json: bool,
    pub docker: bool,
}

pub struct MoveOpts {
    pub ticket: TicketRef,
    pub place: Place,
}

/// `quiet` or `no-stop` on the job a ticket or hold id names; `off` removes the mark.
#[derive(Debug, PartialEq)]
pub struct Mark {
    pub id: TicketId,
    pub off: bool,
}

#[derive(Debug, PartialEq)]
pub struct TrimOpts {
    pub hold: HoldName,
    pub to: Option<Mib>,
}

/// The watchdog's mode on this machine, or `Config` to follow the configuration's again.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WatchTo {
    Observe,
    Enforce,
    Config,
}

/// `memory`: the level to set, or `Config` to follow the configuration's level and extra again,
/// and the extra to set; neither prints the setting.
#[derive(Debug, Default, PartialEq)]
pub struct MemoryOpts {
    pub level: Option<MemoryTo>,
    pub reserve: Option<Mib>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MemoryTo {
    Level(Level),
    Config,
}

#[derive(Debug, Default, PartialEq)]
pub struct DoctorOpts {
    pub clear: bool,
    pub reset: bool,
}

#[derive(Debug, Default, PartialEq)]
pub struct StatsOpts {
    /// `--label`; an empty one is not given, and every label is shown.
    pub label: Option<Label>,
    pub json: bool,
}

#[derive(Debug, PartialEq)]
pub struct ReportOpts {
    pub days: u32,
    pub json: bool,
}

/// A command line that cannot be run: what is wrong (none when nothing was given) and the usage
/// of the command it was for. It exits 64.
#[derive(Debug)]
pub struct UsageError {
    pub msg: Option<String>,
    pub usage: &'static str,
}

impl UsageError {
    /// What stderr shows: `coreslot: <msg>`, then the usage.
    pub fn text(&self) -> String {
        match &self.msg {
            Some(msg) => format!("coreslot: {msg}\n{}", self.usage),
            None => self.usage.to_owned(),
        }
    }
}

pub const USAGE: &str = "usage: coreslot <command> [arguments]

commands:
  run      run a command inside the budget
  status   show the budget, its holders and its queue
  cancel   cancel a waiting request
  start    start a waiting request now, out of turn
  move     change a waiting request's place in the queue
  quiet    let no other job start while this one runs
  no-stop  never let the watchdog stop this job
  trim     lower a running job's reservation to what it uses
  stop     stop a running job by its hold id (SIGTERM to its run)
  watch    switch the watchdog between observe and enforce on this machine
  memory   set how much memory admission keeps free on this machine
  doctor   check the state directory and the configuration
  stats    show what each label's recent runs used
  report   summarize the runs, waits and memory stops of the last days
  version  print the version and the protocol formats implemented";

const RUN_USAGE: &str =
    "usage: coreslot run --restart=yes|no [--mem SIZE] [--label L] [--timeout D]
       [--on-timeout run|fail] [--no-wait] [--strict] [--where local|auto]
       -- COMMAND...";

/// What `run --help` prints: the synopsis, then each option with its default.
pub const RUN_HELP: &str =
    "usage: coreslot run --restart=yes|no [--mem SIZE] [--label L] [--timeout D]
       [--on-timeout run|fail] [--no-wait] [--strict] [--where local|auto]
       -- COMMAND...

Runs COMMAND once the budget grants it the memory it needs.

  --restart=yes|no      required for a command that coreslot could stop. When memory runs
                        short, coreslot kills the newest commands and runs them again from
                        scratch. yes: the command is safe to kill at any moment and to run
                        again (tests, builds, linters, type checks). no: never stop it; it
                        changes the world outside its own output (databases, migrations,
                        deploys, pushes, sending messages, writing shared files). When
                        unsure, no. A label marked no_restart in needs.toml and a command
                        named docker, docker-compose or podman are never stopped, whatever
                        this says, and need no flag; such a command keeps its Linux
                        oom_score_adj. Not required where the command is never stopped
                        anyway: in a terminal, inside another run's grant, or outside the
                        budget; there no only leaves the run's Linux oom_score_adj as it
                        was, and yes changes nothing
  --mem SIZE            memory the command needs, such as 3G or 768M, more than 0. Without it
                        the run takes the label's entry in needs.toml, beside the
                        configuration, else what the label's last 20 runs needed, else 1M
                        for a command named docker, docker-compose or podman, else the
                        smaller of 4G and a quarter of the machine's memory
  --label L             a name for the request, shown by status and kept in the run log, so
                        never a secret; it names the request's entry in needs.toml (default
                        the command's shape and its repository, such as \"go test@proj\")
  --timeout D           stop waiting after D from the start, restarts included, for example 90s
                        or 10m (default 0, no limit)
  --on-timeout run|fail when --timeout passes: fail refuses, run runs the command outside the
                        budget (default fail)
  --no-wait             refuse unless the request is admitted at once
  --strict              refuse instead of running unbudgeted when the state directory or the
                        configuration cannot be used
  --where local|auto    local keeps the run on this machine whatever its label's where in
                        needs.toml says; auto lets it go to any machine of the pool (default
                        the label's where)";

const STATUS_USAGE: &str = "usage: coreslot status [--json] [--docker]

--docker reads Docker Desktop's VM and its running containers from the Docker socket.";

const CANCEL_USAGE: &str = "usage: coreslot cancel <ticket-id>
       coreslot cancel --label LABEL";

const START_USAGE: &str = "usage: coreslot start <ticket-id>

Starts a waiting job now, ahead of the queue, whatever memory is free. Its full
need still counts, so other jobs wait until memory frees up; if memory runs out,
the watchdog may stop it as it would any job that queued when it did.";

pub const MOVE_USAGE: &str =
    "usage: coreslot move <ticket-id> --first | --last | --before <ticket-id> | --after <ticket-id>
       coreslot move --label LABEL --first | --last | --before <ticket-id> | --after <ticket-id>

Changes a waiting ticket's place in the queue without ending its run: --first and --last put it
ahead of or behind every ticket waiting now, --before and --after next to another one. Tickets
that arrive later queue behind it as usual.";

const QUIET_USAGE: &str = "usage: coreslot quiet <id> [--off]

Marks a waiting or running job, by the id coreslot status shows: while it runs,
no other job starts; jobs already running go on. A waiting job keeps its place
and acts once it starts. The window ends when the job ends, however it ends, or
with --off.";

const NO_STOP_USAGE: &str = "usage: coreslot no-stop <id> [--off]

Marks a waiting or running job, by the id coreslot status shows, so that the
watchdog never stops it; a round stops another job instead, or none.";

const TRIM_USAGE: &str = "usage: coreslot trim <hold-id> [--to SIZE]

Asks a running job's coreslot run to lower the job's reservation to what its
command uses, and to follow it from then on, up to what it asked for; with --to
(such as 6G or 6144M, at most what it asked for), to keep at least SIZE. The id
is the one coreslot status shows on the hold's line.";

const STOP_USAGE: &str = "usage: coreslot stop <hold-id>";

const WATCH_USAGE: &str = "usage: coreslot watch observe | enforce
       coreslot watch config";

const MEMORY_USAGE: &str = "usage: coreslot memory [max | medium | light] [--reserve SIZE]
       coreslot memory config

Sets how much memory admission keeps free on this machine beyond every job's need,
until set again: max keeps the 1 GiB margin alone, medium 10 % of the machine's
memory besides, light 25 %; --reserve keeps SIZE more (such as 4G or 512M, 0
allowed). config returns to the configuration's level and reserve. With neither,
prints the setting. A running job is never stopped for it.";

const DOCTOR_USAGE: &str = "usage: coreslot doctor [--clear] [--reset]";

const STATS_USAGE: &str = "usage: coreslot stats [--label LABEL] [--json]

Shows, per label, the window of its last 20 counted runs in the run log, the
need run learns from it, and the label's entry in needs.toml.";

const REPORT_USAGE: &str = "usage: coreslot report [--days N] [--json]

Summarizes the run log's last N days (default 7): runs, waits, memory stops and
the heaviest labels. It does not measure what the runs would have done without
coreslot.";

const VERSION_USAGE: &str = "usage: coreslot version

Prints the version and the protocol formats this coreslot implements.";

/// What `--timeout` wants, and what `--mem` wants.
const NEVER: &str = "want a duration of 0 or more (0 means no limit)";
const MEM: &str = "want a size of more than 0, such as 3G or 768M";
/// What `--from` wants.
const NAME: &str = "want a pool name: a-z, 0-9, '.' and '-', starting with a letter or digit, \
at most 63 bytes";

/// The longest `report --days`, so that the window's start stays a valid time.
const MAX_REPORT_DAYS: u32 = 36500;

/// Parses the arguments after the program's name: `--name value`, `--name=value`, a boolean bare,
/// `--` ending the options, and for `run` the options ending at its command's first word.
pub fn parse(args: impl Iterator<Item = OsString>) -> Result<Command, UsageError> {
    let p = lexopt::Parser::from_args(args);
    let mut a = Args { p, usage: USAGE };
    match command(&mut a) {
        Ok(c) => Ok(c),
        Err(Stop::Help(usage)) => Ok(Command::Help(usage)),
        Err(Stop::Usage(e)) => Err(e),
    }
}

fn command(a: &mut Args) -> Result<Command, Stop> {
    let name = match a.p.next().map_err(|e| library(&e, USAGE))? {
        Some(Value(name)) => name,
        Some(Long("help") | Short('h')) => return Err(Stop::Help(None)),
        Some(Long("version")) => "version".into(),
        Some(Long(other)) => format!("--{other}").into(),
        Some(Short(other)) => format!("-{other}").into(),
        None => return Err(stop(None, USAGE)),
    };
    let bad_move =
        "move takes a ticket id or --label, and one of --first, --last, --before, --after";
    let bad_stop = "stop takes one hold id (the id coreslot status shows on a hold's line)";
    Ok(match name.to_str().unwrap_or_default() {
        "run" => {
            let spec = "restart= mem= label= timeout= on-timeout= no-wait strict where= from= \
                        age= await run-dir= lock=";
            let g = a.given(RUN_USAGE, spec, true)?;
            if g.operands.is_empty() {
                return Err(a.fail("no command given"));
            }
            let from = a.convert(&g, "from", |v| PoolName::new(v.to_str()?), NAME)?;
            if from.is_none() && (g.flag("await") || g.flag("run-dir")) {
                return Err(a.fail("--await and --run-dir are only for a run with --from"));
            }
            let abs = |v: &OsStr| Some(PathBuf::from(v)).filter(|p| p.is_absolute());
            let ms = |v: &OsStr| parse_digits(v.as_encoded_bytes()).map(u64::from);
            Command::Run(RunOpts {
                restart: a.convert(&g, "restart", yes_no, "want yes or no")?,
                mem: a.convert(&g, "mem", size, MEM)?,
                label: a.label(&g)?.filter(|l| !l.as_bytes().is_empty()),
                timeout: a
                    .convert(&g, "timeout", parse_duration, NEVER)?
                    .filter(|d| !d.is_zero()),
                on_timeout: a
                    .convert(&g, "on-timeout", on_timeout, "want run or fail")?
                    .unwrap_or_default(),
                no_wait: g.flag("no-wait"),
                strict: g.flag("strict"),
                place: a
                    .convert(&g, "where", place, "want local or auto")?
                    .unwrap_or_default(),
                from,
                age: a
                    .convert(&g, "age", ms, "want milliseconds, 0 or more")?
                    .map(Duration::from_millis),
                awaits: g.flag("await"),
                run_dir: a.convert(&g, "run-dir", abs, "want an absolute path")?,
                lock: a.convert(&g, "lock", abs, "want an absolute path")?,
                argv: g.operands,
            })
        }
        "status" => {
            let g = a.given(STATUS_USAGE, "json docker", false)?;
            a.none(&g, "status: unexpected arguments")?;
            let (json, docker) = (g.flag("json"), g.flag("docker"));
            Command::Status(StatusOpts { json, docker })
        }
        "cancel" => {
            let g = a.given(CANCEL_USAGE, "label=", false)?;
            Command::Cancel(a.ticket_ref(&g, "cancel takes a ticket id or --label")?)
        }
        "start" => {
            let g = a.given(START_USAGE, "", false)?;
            let id = a.one(&g, "start takes a ticket id")?;
            Command::Start(TicketRef::Id(a.ticket(id, "a ticket id")?))
        }
        "move" => {
            let g = a.given(MOVE_USAGE, "label= first last before= after=", false)?;
            let places: Vec<_> = g.options.iter().filter(|(n, _)| *n != "label").collect();
            let place = match places.as_slice() {
                [(n, v)] => match n.as_str() {
                    "first" => Place::First,
                    "last" => Place::Last,
                    "before" => Place::Before(a.ticket(v, "a ticket id")?),
                    _ => Place::After(a.ticket(v, "a ticket id")?),
                },
                _ => return Err(a.fail(bad_move)),
            };
            let ticket = a.ticket_ref(&g, bad_move)?;
            Command::Move(MoveOpts { ticket, place })
        }
        "quiet" => Command::Quiet(a.mark(QUIET_USAGE, "quiet takes one ticket or hold id")?),
        "no-stop" => Command::NoStop(a.mark(NO_STOP_USAGE, "no-stop takes one ticket or hold id")?),
        "trim" => {
            let g = a.given(TRIM_USAGE, "to=", false)?;
            let hold = a.hold(a.one(&g, "trim takes one hold id")?)?;
            let want = "want a size of more than 0, such as 6G or 6144M";
            let to = a.convert(&g, "to", size, want)?;
            Command::Trim(TrimOpts { hold, to })
        }
        "stop" => {
            let g = a.given(STOP_USAGE, "", false)?;
            Command::Stop(a.hold(a.one(&g, bad_stop)?)?)
        }
        "watch" => {
            let g = a.given(WATCH_USAGE, "", false)?;
            let bad = "watch takes observe, enforce or config";
            match a.one(&g, bad)?.as_encoded_bytes() {
                b"observe" => Command::Watch(WatchTo::Observe),
                b"enforce" => Command::Watch(WatchTo::Enforce),
                b"config" => Command::Watch(WatchTo::Config),
                _ => return Err(a.fail(bad)),
            }
        }
        "memory" => {
            let g = a.given(MEMORY_USAGE, "reserve=", false)?;
            let bad = "memory takes max, medium, light or config";
            let want = "want a size such as 4G or 512M, 0 allowed";
            let reserve = a.convert(&g, "reserve", |v| parse_size(v.as_encoded_bytes()), want)?;
            let level = match g.operands.as_slice() {
                [] => None,
                [v] if v == "config" => Some(MemoryTo::Config),
                [v] => Some(MemoryTo::Level(
                    v.to_str()
                        .and_then(Level::named)
                        .ok_or_else(|| a.fail(bad))?,
                )),
                _ => return Err(a.fail(bad)),
            };
            if level == Some(MemoryTo::Config) && reserve.is_some() {
                return Err(a.fail("memory config takes no --reserve"));
            }
            Command::Memory(MemoryOpts { level, reserve })
        }
        "doctor" => {
            let g = a.given(DOCTOR_USAGE, "clear reset", false)?;
            a.none(&g, "doctor: unexpected arguments")?;
            let (clear, reset) = (g.flag("clear"), g.flag("reset"));
            Command::Doctor(DoctorOpts { clear, reset })
        }
        "stats" => {
            let g = a.given(STATS_USAGE, "label= json", false)?;
            a.none(&g, "stats: unexpected arguments")?;
            let label = a.label(&g)?.filter(|l| !l.as_bytes().is_empty());
            Command::Stats(StatsOpts {
                label,
                json: g.flag("json"),
            })
        }
        "report" => {
            let g = a.given(REPORT_USAGE, "days= json", false)?;
            a.none(&g, "report: unexpected arguments")?;
            let days = a.convert(&g, "days", days, "want 1 to 36500")?;
            let (days, json) = (days.unwrap_or(7), g.flag("json"));
            Command::Report(ReportOpts { days, json })
        }
        "pool-serve" => {
            let g = a.given(USAGE, "", false)?;
            a.none(&g, "pool-serve takes no arguments")?;
            Command::PoolServe
        }
        "version" => {
            let g = a.given(VERSION_USAGE, "", false)?;
            a.none(&g, "version takes no arguments")?;
            Command::Version
        }
        "help" => Command::Help(None),
        _ => return Err(a.fail(format!("unknown command \"{}\"", shown(&name)))),
    })
}

/// Why a parse ends before its command is whole.
enum Stop {
    Help(Option<&'static str>),
    Usage(UsageError),
}

struct Args {
    p: lexopt::Parser,
    /// The usage of the command being parsed.
    usage: &'static str,
}

/// The options a command was given, in order, a boolean's with an empty value, and its operands.
#[derive(Default)]
struct Given {
    options: Vec<(String, OsString)>,
    operands: Vec<OsString>,
}

impl Given {
    fn flag(&self, name: &str) -> bool {
        self.options.iter().any(|(n, _)| *n == name)
    }

    /// The value an option was given last.
    fn value(&self, name: &str) -> Option<&OsStr> {
        let last = self.options.iter().rfind(|(n, _)| *n == name);
        last.map(|(_, v)| v.as_os_str())
    }
}

impl Args {
    /// Reads a command's arguments: the long options `spec` names (`name=` takes a value), a help,
    /// and operands; with `first`, the first operand ends the options and the rest of the
    /// line is operands as given.
    fn given(&mut self, usage: &'static str, spec: &str, first: bool) -> Result<Given, Stop> {
        self.usage = usage;
        let lib = |e: lexopt::Error| library(&e, usage);
        let mut g = Given::default();
        while let Some(arg) = self.p.next().map_err(lib)? {
            match arg {
                Long("help") | Short('h') if usage == RUN_USAGE => {
                    return Err(Stop::Help(Some(RUN_HELP)));
                }
                Long("help") | Short('h') => return Err(Stop::Help(Some(usage))),
                Value(v) => {
                    g.operands.push(v);
                    if first {
                        g.operands.extend(self.p.raw_args().map_err(lib)?);
                        break;
                    }
                }
                Long(n) => {
                    let name = n.to_owned();
                    match spec
                        .split_whitespace()
                        .find(|s| s.trim_end_matches('=') == name)
                    {
                        Some(s) if s.ends_with('=') => {
                            g.options.push((name, self.p.value().map_err(lib)?))
                        }
                        Some(_) => g.options.push((name, OsString::new())),
                        None => return Err(lib(arg.unexpected())),
                    }
                }
                Short(_) => return Err(lib(arg.unexpected())),
            }
        }
        Ok(g)
    }

    fn fail(&self, msg: impl Into<String>) -> Stop {
        stop(Some(msg.into()), self.usage)
    }

    fn none(&self, g: &Given, msg: &str) -> Result<(), Stop> {
        match g.operands.is_empty() {
            true => Ok(()),
            false => Err(self.fail(msg)),
        }
    }

    fn one<'g>(&self, g: &'g Given, msg: &str) -> Result<&'g OsStr, Stop> {
        match g.operands.as_slice() {
            [one] => Ok(one),
            _ => Err(self.fail(msg)),
        }
    }

    /// An option's value through `parse`; a value it refuses is named with what is wanted.
    fn convert<T>(
        &self,
        g: &Given,
        name: &str,
        parse: impl Fn(&OsStr) -> Option<T>,
        want: &str,
    ) -> Result<Option<T>, Stop> {
        let check = |v| parse(v).ok_or_else(|| self.fail(format!("--{name} {}: {want}", shown(v))));
        g.value(name).map(check).transpose()
    }

    fn label(&self, g: &Given) -> Result<Option<Label>, Stop> {
        let Some(v) = g.value("label") else {
            return Ok(None);
        };
        match Label::new(v.as_encoded_bytes().to_vec()) {
            Ok(label) => Ok(Some(label)),
            Err(LabelError::TooLong(n)) => {
                Err(self.fail(format!("label is {n} bytes, at most {MAX_LABEL_BYTES}")))
            }
            Err(LabelError::NotUtf8) => Err(self.fail("label is not valid UTF-8")),
        }
    }

    /// A ticket's id, or the ticket part of a hold's, as `status` shows it.
    fn ticket(&self, v: &OsStr, what: &str) -> Result<TicketId, Stop> {
        let name = TicketName::parse(v.as_encoded_bytes());
        name.map(|n| n.id)
            .ok_or_else(|| self.not_id(v, what, "the id column of `coreslot status`"))
    }

    fn hold(&self, v: &OsStr) -> Result<HoldName, Stop> {
        let column = "the id coreslot status shows on a hold's line";
        HoldName::parse(v.as_encoded_bytes()).ok_or_else(|| self.not_id(v, "a hold id", column))
    }

    fn not_id(&self, v: &OsStr, what: &str, column: &str) -> Stop {
        self.fail(format!("\"{}\" is not {what} ({column})", shown(v)))
    }

    /// A ticket named by its id or by `--label`.
    fn ticket_ref(&self, g: &Given, wrong: &str) -> Result<TicketRef, Stop> {
        match (g.operands.as_slice(), self.label(g)?) {
            ([id], None) => Ok(TicketRef::Id(self.ticket(id, "a ticket id")?)),
            ([], Some(label)) => Ok(TicketRef::Label(label)),
            _ => Err(self.fail(wrong)),
        }
    }

    fn mark(&mut self, usage: &'static str, wrong: &str) -> Result<Mark, Stop> {
        let g = self.given(usage, "off", false)?;
        let id = self.ticket(self.one(&g, wrong)?, "a ticket or hold id")?;
        let off = g.flag("off");
        Ok(Mark { id, off })
    }
}

/// A library's error, escaped: it may quote what was typed.
fn library(e: &lexopt::Error, usage: &'static str) -> Stop {
    let msg = escape_human(&Untrusted::new(e.to_string().into_bytes()));
    stop(Some(msg), usage)
}

fn stop(msg: Option<String>, usage: &'static str) -> Stop {
    Stop::Usage(UsageError { msg, usage })
}

/// A value from the command line, escaped for a message.
fn shown(v: &OsStr) -> String {
    escape_human(&Untrusted::new(v.as_encoded_bytes().to_vec()))
}

fn yes_no(v: &OsStr) -> Option<bool> {
    match v.as_encoded_bytes() {
        b"yes" => Some(true),
        b"no" => Some(false),
        _ => None,
    }
}

fn place(v: &OsStr) -> Option<Where> {
    match v.as_encoded_bytes() {
        b"local" => Some(Where::Local),
        b"auto" => Some(Where::Auto),
        _ => None,
    }
}

fn on_timeout(v: &OsStr) -> Option<OnTimeout> {
    match v.as_encoded_bytes() {
        b"run" => Some(OnTimeout::Run),
        b"fail" => Some(OnTimeout::Fail),
        _ => None,
    }
}

fn days(v: &OsStr) -> Option<u32> {
    parse_digits(v.as_encoded_bytes()).filter(|d| (1..=MAX_REPORT_DAYS).contains(d))
}

fn size(v: &OsStr) -> Option<Mib> {
    parse_size(v.as_encoded_bytes()).filter(|mib| mib.0 > 0)
}

/// A duration as the command line writes it: `0`, or one or more of a number with an optional
/// fraction of up to nine digits and a unit, `h`, `m`, `s` or `ms` (`90s`, `10m`, `1h30m`,
/// `1.5s`, and what Go's `Duration.String` prints for those units, such as `2.345s`). No sign,
/// and at most what 64 bits of signed nanoseconds hold.
pub fn parse_duration(s: &OsStr) -> Option<Duration> {
    let mut rest = s.as_encoded_bytes();
    if rest == b"0" {
        return Some(Duration::ZERO);
    }
    let mut total: u128 = 0;
    while !rest.is_empty() {
        let (whole, r) = leading_digits(rest)?;
        let (fraction, r) = match r.strip_prefix(b".") {
            Some(r) => leading_digits(r).filter(|(f, _)| f.len() <= 9)?,
            None => (&b""[..], r),
        };
        let (unit, r): (u128, _) = match r {
            [b'm', b's', r @ ..] => (1_000_000, r),
            [b'h', r @ ..] => (3_600_000_000_000, r),
            [b'm', r @ ..] => (60_000_000_000, r),
            [b's', r @ ..] => (1_000_000_000, r),
            _ => return None,
        };
        let scale = 10u128.pow(u32::try_from(fraction.len()).ok()?);
        let fraction = number(fraction)?.checked_mul(unit)? / scale;
        total = total.checked_add(number(whole)?.checked_mul(unit)?.checked_add(fraction)?)?;
        rest = r;
    }
    let nanos = u64::try_from(i64::try_from(total).ok()?).ok()?;
    (!s.is_empty()).then(|| Duration::from_nanos(nanos))
}

/// The leading ASCII digits, at least one, and what follows them.
fn leading_digits(s: &[u8]) -> Option<(&[u8], &[u8])> {
    let n = s.iter().take_while(|c| c.is_ascii_digit()).count();
    s.split_at_checked(n).filter(|(d, _)| !d.is_empty())
}

/// ASCII digits as a number; none is 0.
fn number(digits: &[u8]) -> Option<u128> {
    let next = |n: u128, d: &u8| {
        n.checked_mul(10)?
            .checked_add(u128::from(d.wrapping_sub(b'0')))
    };
    digits.iter().try_fold(0, next)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
pub mod tests {
    use super::*;
    use Command as C;

    const ID: &str = "00000000000000000001-0000000002-000003";
    const HOLD: &str = "00000000000000000004-0000000005-000006-build";

    /// Parses a line split at its spaces; `@` stands for a ticket id, `%` for a hold's and `ESC`
    /// for the escape character.
    fn p(line: &str) -> Result<Command, UsageError> {
        let word = |w: &str| {
            w.replace('@', ID)
                .replace('%', HOLD)
                .replace("ESC", "\x1b")
                .replace("SPACE", " ")
                .into()
        };
        parse(line.split(' ').filter(|w| !w.is_empty()).map(word))
    }

    /// The cases of a table, one `line => want` a line, each side trimmed.
    pub fn cases(table: &str) -> impl Iterator<Item = (&str, &str)> {
        table
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(|l| {
                l.split_once("=>")
                    .map(|(l, w)| (l.trim(), w.trim()))
                    .unwrap()
            })
    }

    /// A command as one line.
    fn show(c: Command) -> String {
        let r = |t: TicketRef| match t {
            TicketRef::Id(id) => id.format(),
            TicketRef::Label(l) => format!("label={}", String::from_utf8_lossy(l.as_bytes())),
        };
        let text = match c {
            C::Cancel(t) => format!("cancel {}", r(t)),
            C::Start(t) => format!("start {}", r(t)),
            C::Move(MoveOpts { ticket, place }) => match place {
                Place::First => format!("move {} first", r(ticket)),
                Place::Last => format!("move {} last", r(ticket)),
                Place::Before(id) => format!("move {} before {}", r(ticket), id.format()),
                Place::After(id) => format!("move {} after {}", r(ticket), id.format()),
            },
            C::Quiet(m) => format!("quiet {} off={}", m.id.format(), m.off),
            C::NoStop(m) => format!("no-stop {} off={}", m.id.format(), m.off),
            C::Trim(t) => format!("trim {} {:?}", t.hold.format().unwrap(), t.to),
            C::Stop(h) => format!("stop {}", h.format().unwrap()),
            C::Watch(w) => format!("{w:?}"),
            C::Memory(o) => format!("{o:?}"),
            C::Run(o) => format!("{o:?}"),
            C::Status(o) => format!("{o:?}"),
            C::Doctor(o) => format!("{o:?}"),
            C::Stats(o) => format!("{o:?}"),
            C::Report(o) => format!("{o:?}"),
            C::PoolServe => "pool-serve".to_owned(),
            C::Version => "version".to_owned(),
            C::Help(h) => format!("help {:?}", h.and_then(|h| h.split(['\n', '[']).next())),
        };
        text.replace(ID, "@").replace(HOLD, "%")
    }

    /// Each kept option; a run's options ending at its command's first word, whatever follows;
    /// an option after a command's operand (`trim <id> --to SIZE`); `--` before an id; helps.
    /// Mutation: keep reading a run's options after its first word, and the `make` row reddens;
    /// require `--from` for `--age`, and the `--age` rows refuse; list `pool-serve` in the usage.
    #[test]
    fn commands() {
        for (line, want) in cases(COMMANDS) {
            assert_eq!(
                show(p(line).unwrap_or_else(|e| panic!("{}", e.text()))),
                want,
                "{line}"
            );
        }
        let Err(none) = p("") else {
            panic!("nothing parsed")
        };
        assert_eq!((none.text(), none.msg), (USAGE.to_owned(), None));
        assert!(matches!(p("run --help"), Ok(C::Help(Some(RUN_HELP)))));
        assert!(!USAGE.contains("pool-serve"));
    }

    const COMMANDS: &str = r#"
        run --restart=yes --mem 3G --label=a_b --timeout 1h30m --on-timeout run --no-wait --strict -- make -j8 => RunOpts { restart: Some(true), mem: Some(Mib(3072)), label: Some(Label([97, 95, 98])), timeout: Some(5400s), on_timeout: Run, no_wait: true, strict: true, place: Default, from: None, age: None, awaits: false, run_dir: None, lock: None, argv: ["make", "-j8"] }
        run --restart no --label= --timeout=0 --on-timeout=fail true => RunOpts { restart: Some(false), mem: None, label: None, timeout: None, on_timeout: Fail, no_wait: false, strict: false, place: Default, from: None, age: None, awaits: false, run_dir: None, lock: None, argv: ["true"] }
        run --restart=yes --restart=no --mem 1G make --mem 2G -- --json => RunOpts { restart: Some(false), mem: Some(Mib(1024)), label: None, timeout: None, on_timeout: Fail, no_wait: false, strict: false, place: Default, from: None, age: None, awaits: false, run_dir: None, lock: None, argv: ["make", "--mem", "2G", "--", "--json"] }
        run -- --strict => RunOpts { restart: None, mem: None, label: None, timeout: None, on_timeout: Fail, no_wait: false, strict: false, place: Default, from: None, age: None, awaits: false, run_dir: None, lock: None, argv: ["--strict"] }
        run --where local --from alpha --age 5000 --await --run-dir /r --lock /l -- true => RunOpts { restart: None, mem: None, label: None, timeout: None, on_timeout: Fail, no_wait: false, strict: false, place: Local, from: Some(PoolName("alpha")), age: Some(5s), awaits: true, run_dir: Some("/r"), lock: Some("/l"), argv: ["true"] }
        run --where=auto --from examplemac true => RunOpts { restart: None, mem: None, label: None, timeout: None, on_timeout: Fail, no_wait: false, strict: false, place: Auto, from: Some(PoolName("examplemac")), age: None, awaits: false, run_dir: None, lock: None, argv: ["true"] }
        run --age 5000 -- true => RunOpts { restart: None, mem: None, label: None, timeout: None, on_timeout: Fail, no_wait: false, strict: false, place: Default, from: None, age: Some(5s), awaits: false, run_dir: None, lock: None, argv: ["true"] }
        run --age 5000 --lock /x -- true => RunOpts { restart: None, mem: None, label: None, timeout: None, on_timeout: Fail, no_wait: false, strict: false, place: Default, from: None, age: Some(5s), awaits: false, run_dir: None, lock: Some("/x"), argv: ["true"] }
        status --json --docker => StatusOpts { json: true, docker: true }
        cancel -- @ => cancel @
        cancel --label b => cancel label=b
        start @ => start @
        move @ --first => move @ first
        move --label b --before @ => move label=b before @
        move @ --after=@ => move @ after @
        move @ --last => move @ last
        quiet % --off => quiet 00000000000000000004-0000000005-000006 off=true
        no-stop @ => no-stop @ off=false
        trim % --to 6G => trim % Some(Mib(6144))
        trim % => trim % None
        stop % => stop %
        watch observe => Observe
        watch enforce => Enforce
        watch config => Config
        memory => MemoryOpts { level: None, reserve: None }
        memory light => MemoryOpts { level: Some(Level(Light)), reserve: None }
        memory max --reserve 4G => MemoryOpts { level: Some(Level(Max)), reserve: Some(Mib(4096)) }
        memory --reserve=0 => MemoryOpts { level: None, reserve: Some(Mib(0)) }
        memory config => MemoryOpts { level: Some(Config), reserve: None }
        doctor --reset --clear => DoctorOpts { clear: true, reset: true }
        stats --label b --json => StatsOpts { label: Some(Label([98])), json: true }
        stats --label= => StatsOpts { label: None, json: false }
        report => ReportOpts { days: 7, json: false }
        report --days=30 --json => ReportOpts { days: 30, json: true }
        pool-serve => pool-serve
        version => version
        --version => version
        help => help None
        --help => help None
        run --restart=yes -h => help Some("usage: coreslot run --restart=yes|no ")
        no-stop --help => help Some("usage: coreslot no-stop <id> ")
        version --help => help Some("usage: coreslot version")
    "#;

    /// What is refused, and the message. Every option the rewrite removed is refused like any
    /// unknown one, as are one-dash long options and Go's spellings of booleans and integers.
    /// Mutation: accept `--refusal-code N` in run, and its row reddens; let a pool name start with
    /// `-` or `.`, and their rows parse.
    #[test]
    fn refusals() {
        let long = format!("run --label {} true", "x".repeat(129));
        let name = "x".repeat(64);
        let table = format!(
            "{REFUSALS}\n{long} => label is 129 bytes, at most 128\nrun --from {name} true => --from {name}: {NAME}"
        );
        for (line, want) in cases(&table) {
            let Err(e) = p(line) else {
                panic!("{line} parsed")
            };
            assert_eq!(e.msg.as_deref(), Some(want), "{line}");
        }
    }

    const REFUSALS: &str = r#"
        run --refusal-code 70 -- true => invalid option '--refusal-code'
        run --independent -- true => invalid option '--independent'
        run --same-group -- true => invalid option '--same-group'
        run -mem 1G -- true => invalid option '-m'
        run --no-wait=true -- true => unexpected argument for option '--no-wait': "true"
        status --observe 10s => invalid option '--observe'
        start --label x => invalid option '--label'
        start @ --no-wait => invalid option '--no-wait'
        trim --label x => invalid option '--label'
        watch enforce --for 1h => invalid option '--for'
        report --days 0x10 => --days 0x10: want 1 to 36500
        report --days=-1 => --days -1: want 1 to 36500
        report --days 36501 => --days 36501: want 1 to 36500
        forward => unknown command "forward"
        --json => unknown command "--json"
        run --mem 1G => no command given
        run --mem => missing argument for option '--mem'
        run --mem 0 true => --mem 0: want a size of more than 0, such as 3G or 768M
        run --restart=maybe true => --restart maybe: want yes or no
        run --on-timeout x true => --on-timeout x: want run or fail
        run --timeout -1s -- true => --timeout -1s: want a duration of 0 or more (0 means no limit)
        run --where remote true => --where remote: want local or auto
        run --await -- true => --await and --run-dir are only for a run with --from
        run --run-dir /r -- true => --await and --run-dir are only for a run with --from
        run --lock x -- true => --lock x: want an absolute path
        run --age 5s -- true => --age 5s: want milliseconds, 0 or more
        run --from= true => --from : want a pool name: a-z, 0-9, '.' and '-', starting with a letter or digit, at most 63 bytes
        run --from ../x true => --from ../x: want a pool name: a-z, 0-9, '.' and '-', starting with a letter or digit, at most 63 bytes
        run --from .x true => --from .x: want a pool name: a-z, 0-9, '.' and '-', starting with a letter or digit, at most 63 bytes
        run --from=-x true => --from -x: want a pool name: a-z, 0-9, '.' and '-', starting with a letter or digit, at most 63 bytes
        run --from Alpha true => --from Alpha: want a pool name: a-z, 0-9, '.' and '-', starting with a letter or digit, at most 63 bytes
        run --from aSPACEb true => --from a b: want a pool name: a-z, 0-9, '.' and '-', starting with a letter or digit, at most 63 bytes
        cancel => cancel takes a ticket id or --label
        cancel @ --label b => cancel takes a ticket id or --label
        start @ @ => start takes a ticket id
        move @ => move takes a ticket id or --label, and one of --first, --last, --before, --after
        move @ --first --last => move takes a ticket id or --label, and one of --first, --last, --before, --after
        quiet => quiet takes one ticket or hold id
        trim => trim takes one hold id
        trim % --to 0 => --to 0: want a size of more than 0, such as 6G or 6144M
        stop % % => stop takes one hold id (the id coreslot status shows on a hold's line)
        watch off => watch takes observe, enforce or config
        memory huge => memory takes max, medium, light or config
        memory light medium => memory takes max, medium, light or config
        memory config --reserve 1G => memory config takes no --reserve
        memory --reserve x => --reserve x: want a size such as 4G or 512M, 0 allowed
        status extra => status: unexpected arguments
        doctor x => doctor: unexpected arguments
        version extra => version takes no arguments
        pool-serve x => pool-serve takes no arguments
        cancel xESC => "x\x1b" is not a ticket id (the id column of `coreslot status`)
        stop @x => "00000000000000000001-0000000002-000003x" is not a hold id (the id coreslot status shows on a hold's line)
    "#;

    /// Mutation: accept a number with no unit, and the `90` case reddens.
    #[test]
    fn durations() {
        for (s, want) in cases(DURATIONS) {
            let got = parse_duration(OsStr::new(s)).map(|d| format!("{d:?}"));
            assert_eq!(got.as_deref().unwrap_or("none"), want, "{s}");
        }
        for s in [
            "", "90", "1.5", "-1s", "+1s", "1d", "1us", "1ns", "1h-30m", ".5s", "1.s", "00", "1 s",
            "s",
        ] {
            assert_eq!(parse_duration(OsStr::new(s)), None, "{s}");
        }
    }

    const DURATIONS: &str = "
        90s => 90s
        10m => 600s
        1h30m => 5400s
        1.5s => 1.5s
        0 => 0ns
        0s => 0ns
        2.345s => 2.345s
        1.05s => 1.05s
        250ms => 250ms
        1m30.5s => 90.5s
        0.000000001s => 1ns
        2562047h47m16.854775807s => 9223372036.854775807s
        2562047h47m16.854775808s => none
        99999999999999999999999h => none
        1.0000000001s => none
    ";
}
