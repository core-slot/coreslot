//! `cancel`, `move`, `start` and `stop`, run as the built binary against a temporary state
//! directory that this test builds with the store, or a helper process with the engine.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use coreslot_core::engine::Engine;
use coreslot_core::engine::decide::Clock;
use coreslot_core::engine::ticket::Step;
use coreslot_core::memsample::Sampler;
use coreslot_core::spec::{HoldName, HostNs, Label, Mib, MonoNs, Pid, Request, TicketId, WallNs};
use coreslot_core::store::Store;
use coreslot_core::store::layout::Entry;
use coreslot_core::store::publish::{HoldLock, TicketLock};
use coreslot_core::store::side::hold_id;
use coreslot_core::wire::bodies::{Hold, Ticket};
use coreslot_core::wire::files::Format;
use coreslot_core::wire::names::TicketName;
use coreslot_sys::host;

const SECOND: Duration = Duration::from_secs(1);

/// A directory of this test's own; its `state` is the state directory. Removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir = format!("coreslot-verbs-{}-{name}", std::process::id());
        let dir = std::env::temp_dir().join(dir);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        Scratch(dir)
    }

    fn state(&self) -> PathBuf {
        self.0.join("state")
    }

    fn store(&self) -> Store {
        Store::open(&self.state()).ok().unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Waits up to `limit` for `child` to end; kills it and fails the test past that.
fn ended(child: &mut Child, limit: Duration) -> std::process::ExitStatus {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("a child still ran after {limit:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Runs the binary with `args` over the state directory `state` and the environment `env`:
/// `code | stdout | stderr`, each stream's lines joined by `/`.
fn coreslot(state: &Path, args: &[&str], env: &[(&str, &OsStr)]) -> String {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_coreslot"));
    cmd.args(args)
        .env("CORESLOT_STATE_DIR", state)
        .envs(env.iter().copied());
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    ended(&mut child, Duration::from_secs(30));
    let out = child.wait_with_output().unwrap();
    let text = |b: &[u8]| String::from_utf8_lossy(b).trim_end().replace('\n', "/");
    let code = out.status.code().unwrap_or(-1);
    format!("{code} | {} | {}", text(&out.stdout), text(&out.stderr))
}

fn label(l: &str) -> Label {
    Label::new(l.as_bytes().to_vec()).unwrap()
}

/// Publishes a waiting ticket labelled `l` with the order key `key`, live while its lock is kept.
fn ticket(store: &Store, l: &str, key: u64) -> (TicketId, TicketLock) {
    let body = Ticket {
        label: label(l),
        need: Mib(128),
        created_ns: WallNs(host::wall_ns()),
        restart: false,
    };
    let (name, lock) = store.publish_ticket(&body, key).ok().unwrap();
    (name.id, lock)
}

/// The labels of `tickets` in the order the election reads: by each one's effective order key,
/// its override's or its name's.
fn order(store: &Store, tickets: &[(&str, TicketId)]) -> String {
    let (overrides, _) = store.orders().ok().unwrap();
    let key = |id: &TicketId| {
        overrides
            .iter()
            .find(|o| o.0 == *id)
            .map_or(id.order_key, |o| o.1)
    };
    let mut q = tickets.to_vec();
    q.sort_by_key(|(_, id)| (key(id), id.seq));
    q.iter().map(|(l, _)| *l).collect()
}

fn names(store: &Store, e: Entry) -> Vec<String> {
    let names = store.names(e).ok().unwrap().into_iter();
    let mut names: Vec<String> = names.map(|n| n.to_string_lossy().into_owned()).collect();
    names.sort();
    names
}

/// An id that names no ticket: `id` with another seq, its pid kept.
fn other_seq(id: TicketId) -> TicketId {
    TicketId {
        seq: id.seq + 100,
        ..id
    }
}

/// `cancel` names one waiting ticket, by its id (after `--` too) or by the label of the one that
/// has it, and publishes its request; a second request is no error. A label of two is refused
/// with their ids, a label or an id of no waiting ticket is refused, and a refusal publishes
/// nothing; no id, a malformed one, or an id with `--label` is a usage error. Mutation: match a ticket by its pid alone (the engine's match), and the id of another
/// seq names all three tickets of its pid.
#[test]
fn a_cancel_names_one_waiting_ticket() {
    let s = Scratch::new("cancel");
    let store = s.store();
    let (twin1, _a) = ticket(&store, "twin", 1);
    let (twin2, _b) = ticket(&store, "twin", 2);
    let (solo, _c) = ticket(&store, "solo", 3);
    let (gone, sole) = (other_seq(solo).format(), solo.format());
    let usage = "usage: coreslot cancel <ticket-id>/       coreslot cancel --label LABEL";
    let takes = format!("64 |  | coreslot: cancel takes a ticket id or --label/{usage}");
    let rows = [
        (
            vec!["cancel", "--label", "twin"],
            format!(
                "75 |  | coreslot: cancel: 2 waiting tickets have the label twin; cancel one by id: {}, {}",
                twin1.format(),
                twin2.format()
            ),
        ),
        (
            vec!["cancel", "--label", "nobody"],
            "75 |  | coreslot: cancel: no waiting ticket has the label nobody".into(),
        ),
        (
            vec!["cancel", &gone],
            format!(
                "75 |  | coreslot: cancel: no waiting ticket {gone} (it was admitted, withdrawn or removed)"
            ),
        ),
        (vec!["cancel", "--label", "x", &sole], takes.clone()),
        (vec!["cancel", &sole, "--label", "x"], takes.clone()),
        (vec!["cancel"], takes),
        (
            vec!["cancel", "not-an-id"],
            format!(
                "64 |  | coreslot: \"not-an-id\" is not a ticket id (the id column of `coreslot status`)/{usage}"
            ),
        ),
        (vec!["cancel", "--help"], format!("0 | {usage} | ")),
    ];
    for (args, want) in rows {
        assert_eq!(coreslot(&s.state(), &args, &[]), want, "{args:?}");
    }
    assert_eq!(names(&store, Entry::Cancel), [] as [String; 0]);
    let requested = |id: TicketId| {
        format!(
            "0 | coreslot: cancel requested for ticket {} | ",
            id.format()
        )
    };
    assert_eq!(
        coreslot(&s.state(), &["cancel", "--label", "solo"], &[]),
        requested(solo)
    );
    assert_eq!(
        coreslot(&s.state(), &["cancel", "--", &sole], &[]),
        requested(solo)
    );
    assert_eq!(
        coreslot(&s.state(), &["cancel", &twin1.format()], &[]),
        requested(twin1)
    );
    assert_eq!(
        names(&store, Entry::Cancel),
        [twin1.format(), solo.format()]
    );
}

/// `move` puts a waiting ticket where it says, named by its id (its place before or after it) or
/// by its label; a ticket, a reference or a label of no waiting ticket is refused and moves
/// nothing, and a missing, doubled or self place is a usage error. Mutation: give `--before` the reference's own key (the engine's), and `cba` reads
/// `bca`.
#[test]
fn a_move_puts_a_waiting_ticket_where_it_says() {
    let s = Scratch::new("move");
    let store = s.store();
    let (a, _a) = ticket(&store, "a", 1000);
    let (b, _b) = ticket(&store, "b", 2000);
    let (c, _c) = ticket(&store, "c", 3000);
    let q = [("a", a), ("b", b), ("c", c)];
    let (a, b, c, gone) = (a.format(), b.format(), c.format(), other_seq(a).format());
    for (args, moved, want) in [
        (vec![c.as_str(), "--first"], &c, "cab"),
        (vec!["--last", &c], &c, "abc"),
        (vec!["--label", "a", "--after", &b], &a, "bac"),
        (vec![&c, "--before", &b], &c, "cba"),
    ] {
        let args = [&["move"], args.as_slice()].concat();
        let said = format!("0 | coreslot: moved ticket {moved} | ");
        assert_eq!(coreslot(&s.state(), &args, &[]), said, "{args:?}");
        assert_eq!(order(&store, &q), want, "{args:?}");
    }
    let none = |id: &str| {
        format!(
            "75 |  | coreslot: move: ticket {id} or the one it is placed by is not waiting \
             (admitted, withdrawn or removed)"
        )
    };
    for (args, want) in [
        (vec!["move", &gone, "--first"], none(&gone)),
        (vec!["move", &a, "--before", &gone], none(&a)),
        (
            vec!["move", "--label", "nobody", "--last"],
            "75 |  | coreslot: move: no waiting ticket has the label nobody".into(),
        ),
    ] {
        assert_eq!(coreslot(&s.state(), &args, &[]), want, "{args:?}");
    }
    let takes = "coreslot: move takes a ticket id or --label, and one of --first, --last, --before";
    for (args, head) in [
        (vec![a.as_str()], takes),
        (vec![&a, "--first", "--last"], takes),
        (vec!["--first"], takes),
        (vec![&a, &b, "--first"], takes),
        (
            vec!["not-an-id", "--first"],
            "coreslot: \"not-an-id\" is not a ticket id",
        ),
        (
            vec![&a, "--before", &a],
            "coreslot: move: a ticket cannot be moved next to itself/",
        ),
    ] {
        let got = coreslot(&s.state(), &[&["move"], args.as_slice()].concat(), &[]);
        let usage = "/usage: coreslot move <ticket-id> --first | --last";
        assert!(
            got.starts_with(&format!("64 |  | {head}")) && got.contains(usage),
            "{got}"
        );
    }
    assert_eq!(order(&store, &q), "cba");
}

/// Every verb on a machine where nothing has run refuses with its own line and creates nothing;
/// on a state directory of another format each refuses with the notice; with the section held
/// past its bound, each verb that enters it refuses within 5 s naming its holder, and nothing is
/// published; a directory open to the group, or a relative path, is each verb's state error.
/// Mutation: open the engine creating the directory (`Engine::open`), and the fresh rows read
/// another refusal and the directory exists.
#[test]
fn each_verb_refuses_a_fresh_machine_another_format_and_a_held_section() {
    let s = Scratch::new("refusals");
    let never = s.0.join("never ran");
    let id = TicketId::parse(b"00000000000000000001-0000000002-000003")
        .unwrap()
        .format();
    let verbs = [
        (
            "cancel",
            vec!["cancel", &id],
            "ticket is waiting",
            "no cancel request was published",
        ),
        (
            "move",
            vec!["move", &id, "--first"],
            "ticket is waiting",
            "nothing was moved",
        ),
        (
            "start",
            vec!["start", &id],
            "ticket is waiting",
            "no start request was published",
        ),
        (
            "cancel",
            vec!["cancel", "--label", "x"],
            "ticket is waiting",
            "no cancel request was published",
        ),
        ("stop", vec!["stop", &id], "hold is live", ""),
    ];
    for (verb, args, so, _) in &verbs {
        let want = format!(
            "75 |  | coreslot: {verb}: no state directory yet (nothing has run), so no {so}"
        );
        assert_eq!(coreslot(&never, args, &[]), want);
    }
    assert!(!never.exists(), "a verb created the state directory");

    let store = s.store();
    let (_, _t) = ticket(&store, "t", 1);
    let sec = store.enter(SECOND).ok().unwrap();
    let me = std::process::id();
    for (verb, args, _, tail) in verbs.iter().filter(|v| v.0 != "stop") {
        let begun = Instant::now();
        let got = coreslot(&s.state(), args, &[]);
        assert!(begun.elapsed() < 5 * SECOND, "{:?}", begun.elapsed());
        let head = format!(
            "75 |  | coreslot: {verb} refused: the admission section stayed held for 1s; it is held by pid {me} for "
        );
        assert!(
            got.starts_with(&head)
                && got.ends_with(&format!("(as recorded in admit.lock); {tail}")),
            "{got}"
        );
    }
    drop(sec);
    for e in [Entry::Cancel, Entry::Start, Entry::Order] {
        assert_eq!(names(&store, e), [] as [String; 0]);
    }

    std::fs::write(s.state().join("FORMAT"), Format { n: 9 }.encode()).unwrap();
    for (verb, args, _, _) in &verbs {
        let want = format!(
            "75 |  | coreslot: {verb} refused: state format 9 is not supported; run coreslot doctor --reset"
        );
        assert_eq!(coreslot(&s.state(), args, &[]), want);
    }

    let open = s.0.join("open to the group");
    std::fs::create_dir(&open).unwrap();
    std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o770)).unwrap();
    for dir in [open.as_path(), Path::new("relative/state")] {
        for (verb, args, _, _) in &verbs {
            let got = coreslot(dir, args, &[]);
            let head = format!("75 |  | coreslot: {verb} refused: state error: ");
            assert!(got.starts_with(&head), "{got}");
        }
    }
    assert!(!Path::new("relative").exists());
}

const HELPER: &str = "CORESLOT_VERBS_TEST_HELPER";

/// The command's clock, as the binary reads it.
fn clock() -> Clock {
    Clock {
        wall: WallNs(host::wall_ns()),
        mono: MonoNs(host::mono_ns()),
        host: HostNs(host::host_clock_ns()),
    }
}

/// The helper's body, a ticket's run in a process of its own over `CORESLOT_STATE_DIR`; without
/// `HELPER` it does nothing. It enqueues `late`, 384 MiB, steps its ticket every 20 ms until it is
/// admitted, then keeps its hold; it ends by itself after 30 s.
#[test]
fn helper() {
    if std::env::var_os(HELPER).is_none() {
        return;
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    let e = Engine::open().ok().unwrap();
    let req = Request {
        need: Mib(384),
        label: label("late"),
        restart: false,
        real_memory: false,
        typical_s: 0,
        arrival: None,
    };
    let mut t = e.enqueue(&req, &mut clock, SECOND).ok().unwrap();
    let mut sampler = Sampler::new();
    let mut grant = None;
    while Instant::now() < deadline {
        if grant.is_none()
            && let Ok(Step::Admitted(g)) = t.step(&mut clock, &mut sampler)
        {
            grant = Some(g);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A child the test kills and reaps when it is dropped, within 10 s.
struct Reaped(Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = ended(&mut self.0, Duration::from_secs(10));
    }
}

/// Polls `queue/` until a ticket of `pid` shows, up to 10 s.
fn ticket_of(store: &Store, pid: u32) -> TicketId {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let names = store.names(Entry::Queue).ok().unwrap();
        let mut ids = names.iter().filter_map(|n| TicketName::parse(n.as_bytes()));
        if let Some(t) = ids.find(|t| i64::from(t.id.pid.get()) == i64::from(pid)) {
            return t.id;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("the helper's ticket did not show within 10 s");
}

/// `start` asks a waiting ticket's run, here one behind the head that would not be elected, to
/// start now: the run admits itself with a forced hold, and `start` says so with its label and
/// full need. A ticket that leaves the queue without a forced hold is said so; both exit 0. A
/// ticket that is not waiting is refused and publishes nothing. Mutation: look for the hold
/// without a sampler, which lists none, and the started row reads `left the queue`.
#[test]
fn a_start_says_how_the_run_answered() {
    let s = Scratch::new("start");
    let store = s.store();
    let (_, _head) = ticket(&store, "head", 1);
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "helper", "--nocapture"])
        .env(HELPER, "1");
    let run = Reaped(
        cmd.env("CORESLOT_STATE_DIR", s.state())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let late = ticket_of(&store, run.0.id()).format();
    let gone = other_seq(TicketId::parse(late.as_bytes()).unwrap()).format();
    let none = format!(
        "75 |  | coreslot: start: no waiting ticket {gone} (it was admitted, withdrawn or removed)"
    );
    assert_eq!(coreslot(&s.state(), &["start", &gone], &[]), none);
    for (args, head) in [
        (vec!["start"], "coreslot: start takes a ticket id/"),
        (
            vec!["start", "not-an-id"],
            "coreslot: \"not-an-id\" is not a ticket id",
        ),
        (
            vec!["start", &late, "--label", "x"],
            "coreslot: invalid option '--label'/",
        ),
    ] {
        let got = coreslot(&s.state(), &args, &[]);
        let usage = "/usage: coreslot start <ticket-id>/";
        assert!(
            got.starts_with(&format!("64 |  | {head}")) && got.contains(usage),
            "{got}"
        );
    }
    assert_eq!(names(&store, Entry::Start), [] as [String; 0]);
    let started =
        "0 | coreslot: late started now, out of turn; its full need (384 MiB) still counts | ";
    assert_eq!(coreslot(&s.state(), &["start", &late], &[]), started);

    let (left, lock) = ticket(&store, "left", 2);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_coreslot"));
    cmd.args(["start", &left.format()])
        .env("CORESLOT_STATE_DIR", s.state());
    let mut asking = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !names(&store, Entry::Start).contains(&left.format()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(lock);
    ended(&mut asking, Duration::from_secs(30));
    let out = asking.wait_with_output().unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    let want = format!(
        "coreslot: ticket {} left the queue and no forced hold of its run is live (cancelled, \
         withdrawn, or already finished)\n",
        left.format()
    );
    assert_eq!((out.status.code(), said.as_ref()), (Some(0), want.as_str()));
}

/// A run that does not answer within 8 s is no refusal: `start` says it asked, exit 0, and the
/// request stays for the run to find. Mutation: answer at once without waiting, and it returns
/// in under 8 s.
#[test]
fn a_start_that_is_not_answered_exits_0_after_8_s() {
    let s = Scratch::new("unanswered");
    let store = s.store();
    let (id, _t) = ticket(&store, "asleep", 1);
    let t0 = Instant::now();
    let got = coreslot(&s.state(), &["start", &id.format()], &[]);
    let want = format!(
        "0 | coreslot: ticket {}: asked; the run has not answered yet. A run started by an older \
         coreslot never will; see coreslot status | ",
        id.format()
    );
    assert_eq!(got, want);
    assert!(t0.elapsed() >= Duration::from_secs(8), "{:?}", t0.elapsed());
    assert_eq!(names(&store, Entry::Start), [id.format()]);
}

/// A live hold labelled `job` of `pid` started at `start_ns`, a victim or not (then marked
/// do-not-stop), its command exited or not, published in `holds/` and live while its lock is
/// kept; its id as `status` shows it.
fn hold(store: &Store, pid: u32, start_ns: i64, victim: bool, exited: bool) -> (String, HoldLock) {
    let name = HoldName::new(
        WallNs(start_ns),
        Pid::new(pid.into()).unwrap(),
        0,
        &label("job"),
    );
    let body = format!(
        r#"{{"label":"job","pid":{pid},"start_ns":{start_ns},"arrival_ns":{start_ns},
        "need_mib":128,"stops":0,"footprint_mib":0,"d_user_ns":0,"d_sys_ns":0,
        "d_page_wait_ns":0,"normal_share":0,"sampled_ns":0,"victim":{victim},"learned":false,
        "child_exited":{exited}}}"#
    );
    let body = Hold::decode(body.as_bytes(), &name.unwrap()).unwrap();
    let sec = store.enter(SECOND).ok().unwrap();
    let (name, lock) = sec.publish_hold(&body).ok().unwrap();
    let id = hold_id(&name).unwrap();
    if !victim {
        sec.mark(Entry::NoStop, &id).ok().unwrap();
    }
    (id.format(), lock)
}

/// `stop` signals the run of a live hold, the test's own sleep, which ends by SIGTERM; it refuses
/// with 75 and signals nothing a hold whose pid started after the hold (a reused pid), a hold
/// marked do-not-stop (its run writes no victim while the mark is set), a hold whose command
/// exited, no live hold of the id, and, in a test build, a process table that cannot be read;
/// anything but one hold id is a usage error.
/// Mutation: exit 0 when the listing failed, and its row reads 0.
#[test]
fn a_stop_signals_only_the_run_of_a_live_hold() {
    let s = Scratch::new("stop");
    let store = s.store();
    let sleep = Command::new("/bin/sleep").arg("60").spawn().unwrap();
    let mut sleep = Reaped(sleep);
    let pid = sleep.0.id();
    let now = host::wall_ns();
    let (ok, _l) = hold(&store, pid, now, true, false);
    let (reused, _r) = hold(&store, pid, now - 3_600_000_000_000, true, false);
    let (no_stop, _n) = hold(&store, pid, now + 1, false, false);
    let (exited, _x) = hold(&store, pid, now + 2, true, true);
    let gone = other_seq(TicketId::parse(ok.as_bytes()).unwrap()).format();
    let refused = |id: &str, why: &str| {
        format!("75 |  | coreslot: stop refused: hold {id}: {why}; nothing was sent")
    };
    let mut rows = vec![
        (
            reused.clone(),
            refused(
                &reused,
                &format!(
                    "not known to be the run's process: pid {pid} is gone or started after the hold"
                ),
            ),
            vec![],
        ),
        (
            no_stop.clone(),
            refused(
                &no_stop,
                "not stoppable (no victim, or its command has exited)",
            ),
            vec![],
        ),
        (
            exited.clone(),
            refused(
                &exited,
                "not stoppable (no victim, or its command has exited)",
            ),
            vec![],
        ),
        (gone.clone(), refused(&gone, "no such live hold"), vec![]),
    ];
    let hooks = s.0.join("hooks");
    if cfg!(feature = "testhooks") {
        std::fs::create_dir(&hooks).unwrap();
        std::fs::write(hooks.join("readings"), "FailListing 100\n").unwrap();
        let why = "not known to be the run's process: the process table cannot be read";
        rows.push((
            ok.clone(),
            refused(&ok, why),
            vec![("CORESLOT_TESTHOOK_DIR", hooks.as_os_str())],
        ));
    }
    for (id, want, env) in rows {
        assert_eq!(coreslot(&s.state(), &["stop", &id], &env), want);
    }
    let takes = "coreslot: stop takes one hold id";
    for (args, head) in [
        (vec!["stop"], takes),
        (vec!["stop", &ok, &ok], takes),
        (vec!["stop", "x"], "coreslot: \"x\" is not a hold id"),
        (
            vec!["stop", "--bogus", &ok],
            "coreslot: invalid option '--bogus'",
        ),
    ] {
        let got = coreslot(&s.state(), &args, &[]);
        let usage = "/usage: coreslot stop <hold-id>";
        assert!(
            got.starts_with(&format!("64 |  | {head}")) && got.ends_with(usage),
            "{got}"
        );
    }
    let help = coreslot(&s.state(), &["stop", "--help"], &[]);
    assert_eq!(help, "0 | usage: coreslot stop <hold-id> | ");
    let usage = coreslot(&s.state(), &["help"], &[]);
    assert!(
        usage.contains("/  stop ") && usage.contains("/  trim "),
        "{usage}"
    );
    assert!(
        sleep.0.try_wait().unwrap().is_none(),
        "a refused stop ended the sleep"
    );

    let sent = format!("0 | coreslot: sent SIGTERM to pid {pid}, the run of hold {ok} | ");
    assert_eq!(coreslot(&s.state(), &["stop", &ok], &[]), sent);
    let status = ended(&mut sleep.0, Duration::from_secs(10));
    assert_eq!(status.signal(), Some(15), "{status}");
}

/// The reference client resolved a label without entering the section: `cancel --label x` on an
/// existing, empty state directory refused with 75 and created nothing in it.
#[test]
#[ignore = "differs from the reference client: cancel by label on an existing empty state \
            directory should create nothing; it enters the admission section, which writes \
            FORMAT, gen and admit.lock"]
fn a_cancel_by_label_on_an_empty_directory_creates_nothing() {
    let s = Scratch::new("empty");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(s.state())
        .unwrap();
    let got = coreslot(&s.state(), &["cancel", "--label", "x"], &[]);
    assert!(got.starts_with("75 |  | "), "{got}");
    let left: Vec<_> = std::fs::read_dir(s.state()).unwrap().collect();
    assert!(left.is_empty(), "{left:?}");
}

/// The reference client named a state directory that is a file, whose name holds a newline and
/// an escape, escaped Go's way (`x\ny\x1b[31m`): a failure, on one line, with no raw control
/// character.
#[test]
#[ignore = "differs from the reference client: a control character in the state directory's \
            name should print as \\x1b; the state error prints it as \\u{1b}"]
fn a_state_directory_named_with_controls_is_escaped_as_the_reference_client_did() {
    let s = Scratch::new("controls");
    let bad = s.0.join("x\ny\x1b[31m");
    std::fs::write(&bad, b"").unwrap();
    let id = "00000000000000000001-0000000002-000003";
    let out = Command::new(env!("CARGO_BIN_EXE_coreslot"))
        .args(["cancel", id])
        .env("CORESLOT_STATE_DIR", &bad)
        .output()
        .unwrap();
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let said = format!("{stderr}{stdout}");
    assert_ne!(out.status.code(), Some(0), "{said:?}");
    assert!(said.contains(r"x\ny\x1b[31m"), "{said:?}");
    assert!(!said.contains(['\x1b', '\r']), "{said:?}");
    assert!(stderr.matches('\n').count() <= 1, "{said:?}");
}

/// `cancel args` over a state directory where a run has been, with `entry` made unreadable
/// (mode 000) for the command's run; `None` when this process reads it anyway (root).
fn with_unreadable(entry: &str, args: &[&str]) -> Option<String> {
    let s = Scratch::new(&format!("unreadable-{entry}"));
    let store = s.store();
    let (_, _t) = ticket(&store, "t", 1);
    let (_, _h) = hold(&store, std::process::id(), host::wall_ns(), true, false);
    store.record_degraded(b"fail-open: test").ok().unwrap();
    let _ = coreslot(&s.state(), &["cancel", "--label", "nobody"], &[]);
    let p = s.state().join(entry);
    let mode = std::fs::metadata(&p).unwrap().permissions().mode();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o000)).unwrap();
    let readable = std::fs::File::open(&p).is_ok();
    let got = (!readable).then(|| coreslot(&s.state(), args, &[]));
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
    got
}

/// The reference client refused a cancel over an unreadable `queue/`, `gen` or `degraded` with
/// 75 and the I/O error's own text: `coreslot: cancel refused: open <path>: permission denied`.
#[test]
#[ignore = "differs from the reference client: an unreadable queue directory, gen or degraded \
            file should print \"open <path>: permission denied\"; the state error text prints \
            the I/O error instead"]
fn an_unreadable_entry_is_refused_with_the_io_error() {
    let id = "00000000000000000001-0000000002-000003";
    for (entry, args) in [
        ("queue", vec!["cancel", id]),
        ("queue", vec!["cancel", "--label", "x"]),
        ("gen", vec!["cancel", id]),
        ("degraded", vec!["cancel", "--label", "x"]),
    ] {
        let Some(got) = with_unreadable(entry, &args) else {
            return;
        };
        let head = "75 |  | coreslot: cancel refused: open ";
        assert!(
            got.starts_with(head) && got.contains("permission denied"),
            "{entry}: {got}"
        );
    }
}

/// The reference client read `holds/` for a cancel by label too: an unreadable one refused it
/// with 75 and `coreslot: cancel refused: open <path>: permission denied`.
#[test]
#[ignore = "differs from the reference client: cancel by label over an unreadable holds \
            directory should refuse with \"open <path>: permission denied\"; it never reads \
            holds and says no waiting ticket has the label"]
fn a_cancel_by_label_reads_the_holds() {
    let Some(got) = with_unreadable("holds", &["cancel", "--label", "x"]) else {
        return;
    };
    let head = "75 |  | coreslot: cancel refused: open ";
    assert!(
        got.starts_with(head) && got.contains("permission denied"),
        "{got}"
    );
}
