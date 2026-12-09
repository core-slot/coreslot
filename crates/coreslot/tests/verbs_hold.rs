//! `quiet`, `no-stop`, `watch` and `trim`, run as the built binary against a temporary state
//! directory that this test builds with the store.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use coreslot_core::config::Mode;
use coreslot_core::spec::{HoldName, Label, Mib, Pid, TicketId, WallNs};
use coreslot_core::store::Store;
use coreslot_core::store::layout::Entry;
use coreslot_core::store::publish::{HoldLock, TicketLock};
use coreslot_core::store::side::hold_id;
use coreslot_core::wire::bodies::{Hold, Ticket};
use coreslot_core::wire::files::Format;
use coreslot_sys::host;

const SECOND: Duration = Duration::from_secs(1);

/// One moment for every hold's start, so that a body rewritten later keeps its name's start.
static START: OnceLock<i64> = OnceLock::new();

/// A directory of this test's own; its `state` is the state directory. Removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir = format!("coreslot-hold-{}-{name}", std::process::id());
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

    /// `trim.json` as it is on disk, or empty.
    fn trim_json(&self) -> String {
        std::fs::read_to_string(self.state().join("trim.json")).unwrap_or_default()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Starts the binary with `args` over the state directory `state`.
fn spawn(state: &Path, args: &[&str]) -> Child {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_coreslot"));
    cmd.args(args).env("CORESLOT_STATE_DIR", state);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.spawn().unwrap()
}

/// What `child` said once it ended, within 30 s or the test fails: `code | stdout | stderr`,
/// each stream's lines joined by `/`.
fn output(mut child: Child) -> String {
    let deadline = Instant::now() + Duration::from_secs(30);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("a child still ran after 30 s");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let out = child.wait_with_output().unwrap();
    let text = |b: &[u8]| String::from_utf8_lossy(b).trim_end().replace('\n', "/");
    let code = out.status.code().unwrap_or(-1);
    format!("{code} | {} | {}", text(&out.stdout), text(&out.stderr))
}

fn coreslot(state: &Path, args: &[&str]) -> String {
    output(spawn(state, args))
}

fn label(l: &str) -> Label {
    Label::new(l.as_bytes().to_vec()).unwrap()
}

fn names(store: &Store, e: Entry) -> Vec<String> {
    let names = store.names(e).ok().unwrap().into_iter();
    let mut names: Vec<String> = names.map(|n| n.to_string_lossy().into_owned()).collect();
    names.sort();
    names
}

/// A hold body of this process labelled `l`, started `ago` ns before `START`, sampled now,
/// needing `need` MiB, with the JSON fields `extra` (each led by a comma).
fn body(l: &str, ago: i64, need: u64, extra: &str) -> Hold {
    let (me, now) = (std::process::id(), host::wall_ns());
    let start_ns = *START.get_or_init(|| now - 1_000_000_000) - ago;
    let name = HoldName::new(WallNs(start_ns), Pid::new(me.into()).unwrap(), 0, &label(l));
    let json = format!(
        r#"{{"label":"{l}","pid":{me},"start_ns":{start_ns},"arrival_ns":{start_ns},
        "need_mib":{need},"stops":0,"footprint_mib":0,"d_user_ns":0,"d_sys_ns":0,
        "d_page_wait_ns":0,"normal_share":0,"sampled_ns":{now},"victim":true,"learned":false,
        "child_exited":false{extra}}}"#
    );
    Hold::decode(json.as_bytes(), &name.unwrap()).unwrap()
}

/// Publishes `body` in `holds/`: its id, and its name; it is live while its lock is kept.
fn held(store: &Store, body: &Hold) -> (String, HoldLock) {
    let sec = store.enter(SECOND).ok().unwrap();
    let (name, lock) = sec.publish_hold(body).ok().unwrap();
    (hold_id(&name).unwrap().format(), lock)
}

/// Publishes a waiting ticket labelled `l`, live while its lock is kept.
fn ticket(store: &Store, l: &str) -> (String, TicketLock) {
    let body = Ticket {
        label: label(l),
        need: Mib(128),
        created_ns: WallNs(host::wall_ns()),
        restart: false,
        pool_from: None,
    };
    let (name, lock) = store.publish_ticket(&body, 1).ok().unwrap();
    (name.id.format(), lock)
}

/// An id of nothing: `id` with another seq.
fn other_seq(id: &str) -> String {
    let id = TicketId::parse(id.as_bytes()).unwrap();
    let seq = id.seq + 100;
    TicketId { seq, ..id }.format()
}

/// `quiet` and `no-stop` mark a waiting ticket and a live hold by their ids, each in its own
/// directory, and a second mark says so; `--off`, before or after the id, removes it, and an
/// `--off` with nothing to remove is refused; an id of nothing live is refused and marks
/// nothing, and `--off` with the id of the ticket a hold's run was admitted from unmarks it. Mutation: `no-stop` sets the quiet mark (`MarkKind::Quiet`), and its rows find
/// nothing in `nostop/`.
#[test]
fn a_mark_is_set_on_a_live_job_and_removed() {
    let s = Scratch::new("marks");
    let store = s.store();
    let (t, _t) = ticket(&store, "late");
    let (h, _h) = held(&store, &body("gate", 1_000_000_000, 512, ""));
    let gone = other_seq(&h);
    let said = |c: &str, out: &str| format!("{c} | {out} | ");
    for (verb, e, set, removed) in [
        (
            "quiet",
            Entry::Quiet,
            "quiet window set for ID: while it runs, no other job starts",
            "quiet window removed from ID",
        ),
        (
            "no-stop",
            Entry::NoStop,
            "ID marked do-not-stop: the watchdog will not stop it",
            "do-not-stop removed from ID",
        ),
    ] {
        let line = |text: &str, id: &str| format!("coreslot: {}", text.replace("ID", id));
        for id in [&t, &h] {
            let set = said("0", &line(set, id));
            assert_eq!(coreslot(&s.state(), &[verb, id]), set, "{verb} {id}");
            let again = said("0", &line("ID was already marked", id));
            assert_eq!(coreslot(&s.state(), &[verb, id]), again, "{verb} {id}");
        }
        assert_eq!(names(&store, e), {
            let mut both = [t.clone(), h.clone()];
            both.sort();
            both
        });
        let off = |id: &str| said("0", &line(removed, id));
        assert_eq!(coreslot(&s.state(), &[verb, "--off", &t]), off(&t));
        assert_eq!(coreslot(&s.state(), &[verb, &h, "--off"]), off(&h));
        let none = format!(
            "75 |  | coreslot: {verb} --off: {h} carries no such mark, and no live hold of its \
             run does"
        );
        assert_eq!(coreslot(&s.state(), &[verb, "--off", &h]), none);
        let dead = format!(
            "75 |  | coreslot: {verb}: no live ticket or hold {gone} (it ended, or was cancelled \
             or removed)"
        );
        assert_eq!(coreslot(&s.state(), &[verb, &gone]), dead);
        // `gone` is also the id of the ticket `h`'s run was admitted from: `--off` follows it.
        assert_eq!(coreslot(&s.state(), &[verb, &h]), said("0", &line(set, &h)));
        assert_eq!(coreslot(&s.state(), &[verb, "--off", &gone]), off(&gone));
        assert_eq!(names(&store, e), [] as [String; 0]);
    }
    let bad = coreslot(&s.state(), &["no-stop", "not-an-id"]);
    assert!(bad.starts_with("64 |  | "), "{bad}");
}

/// `watch` sets this machine's override of the mode over the configuration's, which every
/// reader then gets, and says so as the reference client did; `watch config` removes it.
/// Mutation: `watch config` writes an override (`Some(Mode::Enforce)`), and the file stays.
#[test]
fn watch_sets_and_removes_the_override() {
    let s = Scratch::new("watch");
    let store = s.store();
    std::fs::write(
        s.state().join("config.toml"),
        "[watch]\nmode = \"observe\"\n",
    )
    .unwrap();
    let switched = |m: &str| {
        format!(
            "0 | coreslot: the watchdog is in {m} mode on this machine, switched by hand until \
             switched back (`coreslot watch config` returns to the configuration) | "
        )
    };
    let follows = "0 | coreslot: the watchdog follows the configuration's mode on this machine | ";
    for (to, want, mode) in [
        ("enforce", switched("enforce"), Some(Mode::Enforce)),
        ("config", follows.into(), None),
        ("observe", switched("observe"), Some(Mode::Observe)),
        ("config", follows.into(), None),
    ] {
        assert_eq!(coreslot(&s.state(), &["watch", to]), want, "{to}");
        assert_eq!(store.settings().watch_mode, mode, "{to}");
        let file = s.state().join("settings").exists();
        assert_eq!(file, mode.is_some(), "{to}");
    }
    for args in [
        &["watch"][..],
        &["watch", "off"],
        &["watch", "observe", "enforce"],
    ] {
        let bad = coreslot(&s.state(), args);
        let head = "64 |  | coreslot: watch takes observe, enforce or config/usage: coreslot watch";
        assert!(bad.starts_with(head), "{bad}");
    }
}

/// Under an override, `status` names the configuration's own mode, read from the file and not
/// from the override, and `status --json` says the mode comes from the override. Mutation: fill
/// `configured` with the override's value, and the line says observe.
#[test]
fn status_names_the_configured_mode() {
    let s = Scratch::new("configured");
    drop(s.store());
    std::fs::write(
        s.state().join("config.toml"),
        "[watch]\nmode = \"enforce\"\n",
    )
    .unwrap();
    assert!(coreslot(&s.state(), &["watch", "observe"]).starts_with("0 | "));
    let text = coreslot(&s.state(), &["status"]);
    assert!(text.contains("the configuration says enforce"), "{text}");
    let json = coreslot(&s.state(), &["status", "--json"]);
    assert!(json.contains(r#""mode_source": "override""#), "{json}");
}

/// On a machine where nothing has run each command refuses with its own line and creates
/// nothing; with the section held past its bound each refuses naming its holder and changes
/// nothing; on another format each refuses with the notice. Mutation: the mark command's word
/// drops `--off`, and the `no-stop --off` rows read `no-stop`.
#[test]
fn each_command_refuses_a_fresh_machine_a_held_section_and_another_format() {
    let s = Scratch::new("refusals");
    let never = s.0.join("never ran");
    let id = "00000000000000000001-0000000002-000003";
    let commands = [
        (
            "quiet",
            vec!["quiet", id],
            "so no ticket is waiting",
            "nothing was changed",
        ),
        (
            "no-stop --off",
            vec!["no-stop", id, "--off"],
            "so no ticket is waiting",
            "nothing was changed",
        ),
        (
            "watch",
            vec!["watch", "enforce"],
            "so the mode was not changed",
            "the mode was not changed",
        ),
        (
            "trim",
            vec!["trim", id],
            "so no hold is live",
            "no request was written",
        ),
    ];
    for (verb, args, so, _) in &commands {
        let want =
            format!("75 |  | coreslot: {verb}: no state directory yet (nothing has run), {so}");
        assert_eq!(coreslot(&never, args), want);
    }
    assert!(!never.exists(), "a command created the state directory");

    let store = s.store();
    let sec = store.enter(SECOND).ok().unwrap();
    let me = std::process::id();
    for (verb, args, _, tail) in &commands {
        let got = coreslot(&s.state(), args);
        let head = format!(
            "75 |  | coreslot: {verb} refused: the admission section stayed held for 1s; it is \
             held by pid {me} for "
        );
        let end = format!("(as recorded in admit.lock); {tail}");
        assert!(got.starts_with(&head) && got.ends_with(&end), "{got}");
    }
    drop(sec);
    assert_eq!(names(&store, Entry::Quiet), [] as [String; 0]);
    assert_eq!(names(&store, Entry::NoStop), [] as [String; 0]);
    assert!(!s.state().join("settings").exists());
    assert_eq!(s.trim_json(), "");

    std::fs::write(s.state().join("FORMAT"), Format { n: 9 }.encode()).unwrap();
    for (verb, args, _, _) in &commands {
        let want = format!(
            "75 |  | coreslot: {verb} refused: state format 9 is not supported; run coreslot \
             doctor --reset"
        );
        assert_eq!(coreslot(&s.state(), args), want);
    }
    assert_eq!(s.trim_json(), "");
}

/// Runs `trim` with `args` and, once `trim.json` holds `entry` for the hold `id`, answers as the
/// hold's run would, rewriting its body with `body(answer)`, sampled then; then what the command
/// said.
fn answered(
    s: &Scratch,
    args: &[&str],
    (id, entry): (&str, &str),
    lock: &HoldLock,
    (l, start, need, extra): (&str, i64, u64, &str),
) -> String {
    let child = requested(s, args, (id, entry));
    lock.rewrite(&s.store(), &body(l, start, need, extra))
        .ok()
        .unwrap();
    output(child)
}

/// Starts `trim` with `args` and waits, up to 10 s, until `trim.json` holds `entry` for `id`.
fn requested(s: &Scratch, args: &[&str], (id, entry): (&str, &str)) -> Child {
    let child = spawn(&s.state(), args);
    let want = format!(r#""{id}":{entry}"#);
    let deadline = Instant::now() + 10 * SECOND;
    while !s.trim_json().contains(&want) {
        assert!(
            Instant::now() < deadline,
            "no request {want} in {}",
            s.trim_json()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    child
}

/// `trim` writes its hold's request, `{}` or its target, waits for the run's answer and says
/// what the hold reserves from that answer, both figures in MiB where they would print alike;
/// a hold that already follows what it uses, and container work, are said at once; a hold with a
/// target is no hold that already follows; a torn body is answered at its target clamped to
/// what it asked; a hold that ends unanswered is said so. A hold that reserves nothing is told
/// so, and the refusals are the engine's: 64 for a target above the need asked or of 0, 75 for
/// a command that has exited and an id of no live hold; anything but one hold id is a usage
/// error. Mutations: wait for `trimmed` alone, not the target, and the `--to` row reads the
/// answer before it; wait for the target to equal `--to`, and the torn row is not answered.
#[test]
fn a_trim_writes_its_request_and_says_how_the_run_answered() {
    let s = Scratch::new("trim");
    let store = s.store();
    let start = 10_000_000_000;
    let trimmed = r#","asked_mib":4000,"trimmed":true"#;
    let target = format!(r#"{trimmed},"target_mib":3072"#);
    let (plain, p) = held(&store, &body("x", start, 4001, ""));
    let (to, t) = held(&store, &body("y", start + 1, 600, trimmed));
    let (most, m) = held(&store, &body("z", start + 2, 4000, ""));
    let (after, a) = held(&store, &body("w", start + 6, 3072, &target));
    let (torn, u) = held(&store, &body("u", start + 7, 4000, ""));
    let holds = s.state().join("holds");
    let file = names(&store, Entry::Holds)
        .into_iter()
        .find(|n| n.starts_with(&torn));
    std::fs::write(holds.join(file.unwrap()), br#"{"label":"#).unwrap();
    let rows = [
        (
            vec!["trim", &plain],
            (plain.as_str(), "{}"),
            &p,
            ("x", start, 4000, r#","asked_mib":4001,"trimmed":true"#),
            "coreslot: x reserves 4000 MiB now (asked 4001 MiB) and follows what it uses",
        ),
        (
            vec!["trim", &to, "--to", "3G"],
            (to.as_str(), r#"{"to_mib":3072}"#),
            &t,
            ("y", start + 1, 3072, &target),
            "coreslot: y reserves 3 GiB now and at least 3 GiB from now on, more if it uses more \
             (asked 3.9 GiB)",
        ),
        (
            vec!["trim", &most],
            (most.as_str(), "{}"),
            &m,
            ("z", start + 2, 4000, trimmed),
            "coreslot: z follows what it uses from now on; nothing is released yet (asked 3.9 \
             GiB); coreslot status shows its reservation when it falls",
        ),
        (
            vec!["trim", &after],
            (after.as_str(), "{}"),
            &a,
            ("w", start + 6, 1843, trimmed),
            "coreslot: w reserves 1.8 GiB now (asked 3.9 GiB) and follows what it uses",
        ),
        (
            vec!["trim", &torn, "--to", "5G"],
            (torn.as_str(), r#"{"to_mib":5120}"#),
            &u,
            (
                "u",
                start + 7,
                4000,
                &format!(r#"{trimmed},"target_mib":4000"#),
            ),
            "coreslot: u reserves 3.9 GiB now and at least 3.9 GiB from now on, more if it uses \
             more (asked 3.9 GiB)",
        ),
    ];
    for (args, request, lock, answer, want) in rows {
        let got = answered(&s, &args, request, lock, answer);
        assert_eq!(got, format!("0 | {want} | "), "{args:?}");
    }
    let (ends, lock) = held(&store, &body("v", start + 8, 4000, ""));
    let child = requested(&s, &["trim", &ends], (&ends, "{}"));
    drop(lock);
    let want = "0 | coreslot: v: asked, but the hold ended before its run answered | ";
    assert_eq!(output(child), want);

    let docker = format!(r#"{trimmed},"container":true"#);
    let (box_, _b) = held(&store, &body("box", start + 3, 600, &docker));
    let (open, _o) = held(&store, &body("open", start + 4, 0, ""));
    let mut done = body("done", start + 5, 512, "");
    done.child_exited = true;
    let (exited, _e) = held(&store, &done);
    let gone = other_seq(&plain);
    let rows = [
        (
            vec!["trim", &box_],
            "0 | coreslot: box already follows what it uses (reserves 600 MiB, asked 3.9 GiB)/\
             coreslot: its containers' memory is not measured, so its reservation follows the \
             client's own memory | "
                .to_owned(),
        ),
        (
            vec!["trim", &open, "--to", "1G"],
            "0 | coreslot: open reserves nothing (it runs outside the budget): nothing to lower | "
                .into(),
        ),
        (
            vec!["trim", &to, "--to", "5G"],
            "64 |  | coreslot: trim --to: at most the 3.9 GiB it asked for".into(),
        ),
        (
            vec!["trim", &exited],
            "75 |  | coreslot: trim: the command of done has exited; its run is releasing the hold"
                .into(),
        ),
        (
            vec!["trim", &gone],
            format!(
                "75 |  | coreslot: trim: no live hold {gone} (it has ended, or the id is not a \
                 hold's)"
            ),
        ),
    ];
    for (args, want) in rows {
        assert_eq!(coreslot(&s.state(), &args), want, "{args:?}");
    }
    for args in [
        vec!["trim", &to, "--to", "0"],
        vec!["trim", &to, "--to", "3T"],
        vec!["trim"],
        vec!["trim", &to, &to],
        vec!["trim", "not-an-id"],
    ] {
        let got = coreslot(&s.state(), &args);
        let usage = "/usage: coreslot trim <hold-id> [--to SIZE]/";
        assert!(
            got.starts_with("64 |  | coreslot: ") && got.contains(usage),
            "{got}"
        );
    }
    let help = coreslot(&s.state(), &["trim", "--help"]);
    assert!(
        help.starts_with("0 | usage: coreslot trim <hold-id> [--to SIZE]/"),
        "{help}"
    );
    let mut want = [
        format!(r#""{plain}":{{}}"#),
        format!(r#""{to}":{{"to_mib":3072}}"#),
        format!(r#""{most}":{{}}"#),
        format!(r#""{box_}":{{}}"#),
        format!(r#""{after}":{{}}"#),
        format!(r#""{torn}":{{"to_mib":5120}}"#),
        format!(r#""{ends}":{{}}"#),
    ];
    want.sort();
    assert_eq!(
        s.trim_json(),
        format!(r#"{{"holds":{{{}}}}}"#, want.join(","))
    );
}

/// A plain trim and a `--to` on two holds at once each keep the other's request in `trim.json`.
/// Mutation (named): rewrite `trim.json` with this hold's entry alone, and one round leaves one
/// entry.
#[test]
fn two_trims_at_once_keep_both_requests() {
    let s = Scratch::new("race");
    let store = s.store();
    let trimmed = r#","asked_mib":4000,"trimmed":true"#;
    let (a, _a) = held(&store, &body("a", 1_000_000_000, 600, trimmed));
    let both = format!(r#"{trimmed},"target_mib":2048"#);
    let (b, _b) = held(&store, &body("b", 1_000_000_001, 2048, &both));
    let mut want = [
        format!(r#""{a}":{{}}"#),
        format!(r#""{b}":{{"to_mib":2048}}"#),
    ];
    want.sort();
    let want = format!(r#"{{"holds":{{{}}}}}"#, want.join(","));
    for round in 0..5 {
        let _ = std::fs::remove_file(s.state().join("trim.json"));
        let first = spawn(&s.state(), &["trim", &a]);
        let second = spawn(&s.state(), &["trim", &b, "--to", "2G"]);
        let (first, second) = (output(first), output(second));
        assert!(
            first.starts_with("0 | coreslot: a already follows"),
            "{first}"
        );
        assert!(second.starts_with("0 | coreslot: b reserves "), "{second}");
        assert_eq!(s.trim_json(), want, "round {round}");
    }
}

/// A hold whose body does not parse gets its request written with its target unbounded, and
/// its run, which reads no body, never answers: the command says so after its 8 s. The one
/// test that pays the bound. Mutation: wait no time, and it ends before 8 s.
#[test]
fn a_trim_of_an_unreadable_hold_is_written_and_not_answered() {
    let s = Scratch::new("torn");
    let store = s.store();
    let (id, _lock) = held(&store, &body("torn", 1_000_000_000, 512, ""));
    let name = store.names(Entry::Holds).ok().unwrap().pop().unwrap();
    std::fs::write(s.state().join("holds").join(name), br#"{"label":"#).unwrap();
    let begun = Instant::now();
    let got = coreslot(&s.state(), &["trim", &id, "--to", "64G"]);
    let want = "0 | coreslot: (no label): asked; the run has not answered yet. A run started by \
                an older coreslot never will; see coreslot status | ";
    assert_eq!(got, want);
    assert!(begun.elapsed() >= 8 * SECOND, "{:?}", begun.elapsed());
    let entry = format!(r#"{{"holds":{{"{id}":{{"to_mib":65536}}}}}}"#);
    assert_eq!(s.trim_json(), entry);
}
