//! `coreslot status` and `status --json` as the binary prints them, over state directories built
//! with the store's own functions under a temporary `CORESLOT_STATE_DIR`; with `--docker`, against
//! the canned engine, with Docker's VM faked by the readings hook.

#[path = "support/fake_engine.rs"]
mod fake_engine;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use coreslot_core::errors::StateError;
use coreslot_core::spec::{HoldName, Label, Mib, Pid, WallNs};
use coreslot_core::store::Store;
use coreslot_core::store::layout::Entry;
use coreslot_core::store::side::hold_id;
use coreslot_core::wire::bodies::{Hold, Ticket};
use coreslot_core::wire::files::Cancel;
use serde_json::Value;

/// A directory holding the state directory `state`, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir =
            std::env::temp_dir().join(format!("coreslot-status-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        Scratch(dir)
    }

    fn state(&self) -> PathBuf {
        self.0.join("state")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `coreslot status <args>` with `CORESLOT_STATE_DIR` set to `state`, 8 GiB of headroom and `env`:
/// its exit code, stdout and stderr. It is killed, and the test fails, past 30 s.
fn run(state: &Path, args: &[&str], env: &[(&str, &Path)], stdout: Stdio) -> (i32, String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_coreslot"));
    cmd.arg("status")
        .args(args)
        .env("CORESLOT_STATE_DIR", state);
    cmd.env("CORESLOT_TESTHOOK_HEADROOM_MIB", "8192")
        .envs(env.iter().copied());
    let mut child = cmd.stdout(stdout).stderr(Stdio::piped()).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("status {args:?} still runs after 30 s");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let out = child.wait_with_output().unwrap();
    let text = |b: Vec<u8>| String::from_utf8(b).unwrap();
    (
        out.status.code().unwrap_or(-1),
        text(out.stdout),
        text(out.stderr),
    )
}

fn status(state: &Path, args: &[&str], stdout: Stdio) -> (i32, String, String) {
    run(state, args, &[], stdout)
}

/// The kept keys of `docs/status-json.md`'s tables, each followed by its documented types, in
/// table order; `[]` is an array's every element.
const KEYS: &str = "
schema int  state_dir string  format int  format_understood bool  format_error string  gen int
reconciled_ns int  config_error string  config_warnings array  degraded object|null
degraded.reason string  degraded.first_ns int  degraded.count int  degraded.malformed bool
section object  section.holder object|null  section.holder.pid int
section.holder.held_for_s number  mem object|null  mem.reserved_mib int  mem.free_mib int
mem.machine_mib int  mem.reserve_mib int  mem.reserve_pct int  mem.headroom_mib int
mem.room_mib int  mem.admits_mib int  mem.outside_mib int  mem.outside_pct int  watch object
watch.level string  watch.protecting bool  watch.reason string  watch.next_victim string
watch.learning int  watch.mode string  watch.mode_source string  watch.mode_until_ns int
holds array  holds[] object  holds[].name string  holds[].id string  holds[].label string
holds[].pid int  holds[].start_ns int  holds[].held_for_s number  holds[].arrival_ns int
holds[].need_mib int  holds[].asked_mib int  holds[].trimmed bool  holds[].target_mib int
holds[].forced bool  holds[].quiet bool  holds[].no_stop bool  holds[].footprint_mib int
holds[].stops int  holds[].owner_exited bool  holds[].container bool  holds[].no_cpu_s int
holds[].typical_s int  holds[].left_s int|null  holds[].stoppable bool  tickets array
tickets[] object  tickets[].name string  tickets[].id string  tickets[].label string
tickets[].pid int  tickets[].need_mib int  tickets[].created_ns int  tickets[].waited_s number
tickets[].position int  tickets[].state string  tickets[].expected_wait_s int|null
tickets[].quiet bool  tickets[].no_stop bool  sent array  cancel_requests array  cancel_requests[] string
start_requests array  start_requests[] object  start_requests[].ticket string
start_requests[].age_s number  start_requests[].unanswered bool  head string|null
ignored object  ignored.queue int  ignored.holds int  ignored.cancel int  ignored.start int
ignored.order int
";

/// Every path of `v` below `path`, with the JSON types seen there.
fn shape(v: &Value, path: String, out: &mut BTreeMap<String, BTreeSet<&'static str>>) {
    let kind = match v {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "number",
        Value::Number(_) => "int",
        Value::String(_) => "string",
        Value::Array(a) => {
            a.iter().for_each(|x| shape(x, format!("{path}[]"), out));
            "array"
        }
        Value::Object(m) => {
            let key = |k: &String| {
                if path.is_empty() {
                    k.clone()
                } else {
                    format!("{path}.{k}")
                }
            };
            m.iter().for_each(|(k, x)| shape(x, key(k), out));
            "object"
        }
    };
    out.entry(path).or_default().insert(kind);
}

/// A hold of this process started now, whose body is the required keys and `json`.
fn hold_body(st: &Store, label: &str, json: &str) -> Hold {
    let (start, me) = (st.now_ns().0, std::process::id());
    let l = Label::new(label.as_bytes().to_vec()).unwrap();
    let pid = Pid::new(me.into()).unwrap();
    let name = HoldName::new(WallNs(start), pid, 0, &l).unwrap();
    let (label, arrival) = (serde_json::to_string(label).unwrap(), start - 8_000_000_000);
    let body = format!(
        r#"{{"label":{label},"pid":{me},"start_ns":{start},"arrival_ns":{arrival},"d_user_ns":0,
        "d_sys_ns":0,"d_page_wait_ns":0,"normal_share":0,"learned":false,"child_exited":false,
        "sampled_ns":{},{json}}}"#,
        st.now_ns().0
    );
    Hold::decode(body.as_bytes(), &name).unwrap()
}

/// A busy machine, kept live while `read` runs: two measured holds of this process (one idle for
/// 30 min and marked do-not-stop; one container hold trimmed to a target and started out of turn),
/// three tickets (the second marked quiet and named by a cancel request, the third named by a
/// start request 20 s old), a degraded record, and the admission section held by this process.
fn busy<T>(state: &Path, read: impl FnOnce() -> T) -> T {
    let st = ok(Store::open(state));
    let sec = st.enter(Duration::from_secs(5)).ok().unwrap();
    let a = r#""need_mib":2048,"footprint_mib":1536,"typical_s":600,"no_cpu_s":1800,"stops":1,
        "victim":true"#;
    let b = r#""need_mib":1024,"asked_mib":4096,"trimmed":true,"target_mib":1000,"footprint_mib":0,
        "stops":0,"container":true,"forced":true,"victim":false"#;
    let (a, b) = (
        hold_body(&st, "gate\x1b[31m", a),
        hold_body(&st, "trimmed", b),
    );
    let holds: Vec<_> = [a, b].iter().map(|h| ok(sec.publish_hold(h))).collect();
    let now = st.now_ns().0;
    let ticket = |label: &str, need, key| {
        let label = Label::new(label.as_bytes().to_vec()).unwrap();
        let (need, created_ns, restart) = (Mib(need), WallNs(now - 12_000_000_000), false);
        let t = Ticket {
            label,
            need,
            created_ns,
            restart,
            pool_from: None,
        };
        ok(st.publish_ticket(&t, key))
    };
    let tickets = [
        ticket("first", 1536, 1),
        ticket("second\x1b]0;x\x07", 256, 2),
        ticket("third", 64, 3),
    ];
    let (second, third) = (tickets[1].0.id, tickets[2].0.id);
    let id = hold_id(&holds[0].0).unwrap();
    assert!(!ok(sec.mark(Entry::Quiet, &second)) && !ok(sec.mark(Entry::NoStop, &id)));
    let start = cancel(now - 20_000_000_000);
    assert!(ok(st.publish_request(Entry::Cancel, &second, &cancel(now))));
    assert!(ok(st.publish_request(Entry::Start, &third, &start)));
    ok(st.record_degraded(b"the budget broke\nbadly"));
    let read = read();
    drop((sec, holds, tickets));
    read
}

fn ok<T>(r: Result<T, StateError>) -> T {
    r.unwrap_or_else(|e| panic!("{}", e.text()))
}

/// A cancel or start request's body, written at `at`.
fn cancel(at: i64) -> Vec<u8> {
    let (requested_ns, requester_pid) = (WallNs(at), 1);
    let c = Cancel {
        requested_ns,
        requester_pid,
    };
    c.encode().unwrap()
}

/// On a busy machine with degraded mode recorded `status --json` exits 3 with the whole document:
/// every documented key this client keeps, with its type, and no other, the top level in table
/// order; labels exactly as stored and no raw control on the line. Mutations: leave `target_mib`
/// out, or keep `excess_points`, and the key sets differ; name the last waiting ticket the head,
/// and the head differs.
#[test]
fn the_document_has_every_kept_key_and_no_other() {
    let s = Scratch::new("keys");
    let (code, out, err) = busy(&s.state(), || {
        status(&s.state(), &["--json"], Stdio::piped())
    });
    assert_eq!((code, err.as_str()), (3, ""), "{out}");
    assert!(!out.contains(['\x1b', '\x07']), "{out}");
    let doc: Value = serde_json::from_str(&out).unwrap();
    let mut got = BTreeMap::new();
    shape(&doc, String::new(), &mut got);
    got.remove("");
    let words: Vec<&str> = KEYS.split_whitespace().collect();
    let want: Vec<(&str, &str)> = words.chunks(2).map(|w| (w[0], w[1])).collect();
    let have: BTreeSet<&str> = got.keys().map(String::as_str).collect();
    assert_eq!(have, want.iter().map(|w| w.0).collect());
    for &(path, types) in &want {
        let allowed = |k: &&str| {
            types
                .split('|')
                .any(|t| t == *k || (t, *k) == ("number", "int"))
        };
        let seen = &got[path];
        assert!(seen.iter().all(allowed), "{path}: {seen:?} for {types}");
    }
    let top = want.iter().map(|w| w.0).filter(|k| !k.contains(['.', '[']));
    let at: Vec<Option<usize>> = top.map(|k| out.find(&format!("\n  \"{k}\":"))).collect();
    assert!(
        at.iter().all(Option::is_some) && at.is_sorted(),
        "top-level order {at:?}"
    );
    let (holds, tickets, me) = (&doc["holds"], &doc["tickets"], std::process::id());
    assert_eq!(holds[0]["label"], "gate\x1b[31m");
    assert_eq!(tickets[1]["label"], "second\x1b]0;x\x07");
    let got = [
        &holds[0]["no_cpu_s"],
        &holds[0]["stoppable"],
        &holds[1]["target_mib"],
        &doc["section"]["holder"]["pid"],
        &doc["start_requests"][0]["unanswered"],
        &doc["degraded"]["count"],
    ];
    let want: [Value; 6] = [
        1800.into(),
        true.into(),
        1000.into(),
        me.into(),
        true.into(),
        1.into(),
    ];
    assert_eq!(got, want.each_ref());
    assert_eq!(doc["head"], tickets[0]["id"]);
}

/// The same machine as text: each label escaped on its one line, the marks, the trim, the
/// requests and the degraded record, and no raw control. Mutation: print a label without the
/// escaper, and the raw ESC and BEL are found.
#[test]
fn the_text_shows_the_busy_machine_inert() {
    let s = Scratch::new("text");
    let (code, out, err) = busy(&s.state(), || status(&s.state(), &[], Stdio::piped()));
    assert_eq!((code, err.as_str()), (3, ""), "{out}");
    assert!(!out.contains(['\x1b', '\x07']), "{out}");
    let me = std::process::id();
    for want in [
        format!("\n  gate\\x1b[31m  pid {me}  mem 2 GiB  held "),
        "  footprint 1.5 GiB  arrived ".into(),
        "  no CPU for 30m  stops 1  do not stop  id ".into(),
        format!("\n  trimmed  pid {me}  mem 1 GiB (asked 4 GiB)  container: its containers' memory is not measured  held "),
        "  trimmed  started now, out of turn  id ".into(),
        format!("\n  1. first  pid {me}  need mem 1.5 GiB  waiting "),
        format!("\n  2. second\\x1b]0;x\\x07  pid {me}  need mem 256 MiB  waiting "),
        "s  quiet window  id ".into(),
        "\npending cancel requests: 1\n".into(),
        "\npending start requests: 1, 1 unanswered (a stopped run, or one an older coreslot started, never answers)".into(),
        "\nDEGRADED: the budget broke\\nbadly (1 fail-open run since ".into(),
        format!("\nadmission section: held by pid {me} for "),
    ] {
        assert!(out.contains(&want), "no {want:?} in:\n{out}");
    }
}

/// A state error that leaves the directory readable is still a whole report, exit 3: an invalid
/// configuration, a malformed `FORMAT`, another format. One that leaves it unreadable prints no
/// report and says why on stderr. Mutation: exit 0 for a configuration error, and its rows read 0.
#[test]
fn a_state_error_exits_3() {
    let s = Scratch::new("errors");
    drop(ok(Store::open(&s.state())));
    let write = |name: &str, body: &str| std::fs::write(s.state().join(name), body).unwrap();
    write("config.toml", "[watch]\nmode = \"lots\"\n");
    let (code, out, _) = status(&s.state(), &[], Stdio::piped());
    let mem =
        "\nmem: not known, the configuration cannot be read (runs fail open until it is fixed)\n";
    assert!(
        code == 3 && out.contains("\nCONFIGURATION ERROR: /") && out.contains(mem),
        "{code} {out}"
    );
    let (code, out, _) = status(&s.state(), &["--json"], Stdio::piped());
    let doc: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        (code, doc["mem"].is_null(), doc["holds"].is_array()),
        (3, true, true),
        "{out}"
    );
    assert_ne!(doc["config_error"], "");
    std::fs::remove_file(s.state().join("config.toml")).unwrap();
    for (format, line) in [
        ("x", "format: MALFORMED ("),
        ("0", "format: 0, which this client does not implement\n"),
    ] {
        write("FORMAT", &format!("coreslot-protocol {format}\n"));
        let (code, out, _) = status(&s.state(), &[], Stdio::piped());
        assert!(
            code == 3 && out.contains(&format!("\n{line}")),
            "{code} {out}"
        );
    }
    let (code, out, err) = status(Path::new("relative/state"), &[], Stdio::piped());
    assert_eq!((code, out.as_str()), (3, ""));
    assert!(err.starts_with("coreslot: status: state error: "), "{err}");
}

/// An entry that cannot be read is the system's error on it, exit 3, as the reference client said
/// it (`TestUnreadableStateEntryExitStatuses`). Skipped as root, who reads a mode-000 entry.
/// Mutation: say `state error: ` before it, and every row reddens.
#[test]
fn an_unreadable_entry_is_the_systems_error() {
    use std::os::unix::fs::PermissionsExt;
    if coreslot_sys::fs::real_uid() == 0 {
        return;
    }
    let s = Scratch::new("unreadable");
    let st = ok(Store::open(&s.state()));
    let sec = st.enter(Duration::from_secs(5)).ok().unwrap();
    ok(sec.bump_gen());
    drop(sec);
    ok(st.record_degraded(b"fail-open: test"));
    for d in ["queue", "holds"] {
        std::fs::create_dir(s.state().join(d)).unwrap();
    }
    for entry in ["queue", "holds", "gen", "degraded"] {
        let p = s.state().join(entry);
        let mode = |m| std::fs::set_permissions(&p, PermissionsExt::from_mode(m)).unwrap();
        mode(0o0);
        let (code, _, err) = status(&s.state(), &[], Stdio::piped());
        mode(0o700);
        let want = format!(
            "coreslot: status: open {}: permission denied; ",
            p.display()
        );
        assert!(code == 3 && err.starts_with(&want), "{entry}: {code} {err}");
    }
}

/// With a live hold, `mem` carries the reserve as set and what everything outside coreslot uses:
/// the machine less the headroom and the holds' footprints. Mutation: leave the footprints out of
/// `outside`, and `outside_mib` is off by the first hold's 1.5 GiB. A room below 0 admits nothing:
/// report it unclamped, and `admits_mib` is below 0.
#[test]
fn status_json_reserve_and_outside() {
    let s = Scratch::new("outside");
    let st = ok(Store::open(&s.state()));
    let sec = st.enter(Duration::from_secs(5)).ok().unwrap();
    ok(sec.update_settings(|x| x.reserve_pct = 25));
    drop(sec);
    let headroom = [("CORESLOT_TESTHOOK_HEADROOM_MIB", Path::new("1024"))];
    let json = || run(&s.state(), &["--json"], &headroom, Stdio::piped());
    let doc: Value = serde_json::from_str(&busy(&s.state(), json).1).unwrap();
    let n = |k: &str| doc["mem"][k].as_u64().unwrap();
    let total = n("machine_mib");
    let outside = total.saturating_sub(n("headroom_mib") + 1536);
    let got = ["reserve_pct", "reserve_mib", "outside_mib", "outside_pct"].map(n);
    assert_eq!(n("admits_mib"), 0, "{doc}");
    assert_eq!(
        got,
        [25, total / 4, outside, outside * 100 / total],
        "{doc}"
    );
}

/// Where nothing has run, status says so and creates nothing; its document still carries the
/// budget, empty, and its text no memory line, as at a reserve of 0. A closed
/// stdout ends it quietly. Mutations: leave the budget out where nothing has run, and the
/// document's `mem` is null; print the memory line always, and the text has one.
#[test]
fn nothing_has_run_and_nothing_is_created() {
    let s = Scratch::new("fresh");
    let (code, out, _) = status(&s.state(), &[], Stdio::piped());
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("\nno state directory yet (nothing has run)\nformat: not written yet (the first client writes 8)\n"), "{out}");
    assert!(!out.contains("\nmemory: "), "{out}");
    let (code, out, _) = status(&s.state(), &["--json"], Stdio::piped());
    let doc: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        (code, &doc["mem"]["reserved_mib"], &doc["holds"]),
        (0, &0.into(), &Value::Array(vec![]))
    );
    let (closed, open) = std::io::pipe().unwrap();
    drop(closed);
    let (code, out, err) = status(&s.state(), &[], open.into());
    assert_eq!((code, out.as_str(), err.as_str()), (141, "", ""));
    assert!(!s.state().exists());
}

// ---------------------------------------------------------------- status --docker

/// Docker Desktop's engine is read on macOS alone, and only a test build fakes its VM.
#[cfg(any(feature = "testhooks", not(target_os = "macos")))]
mod docker {
    use serde_json::json;

    use super::fake_engine::{Desktop, Fake, MIB, desktop, id};
    use super::*;

    /// `status <args>` over `s` with Docker's VM faked (`vm` 1: one with a footprint of 4 GiB; 0:
    /// none) and the engine at `sock` (none: no socket hook): its exit code and stdout.
    fn docker_run(s: &Scratch, vm: u8, sock: Option<&Path>, args: &[&str]) -> (i32, String) {
        let readings = format!("DockerVMState {vm}\nDockerVMFootprintMiB 4096\n");
        std::fs::write(s.0.join("readings"), readings).unwrap();
        let mut env = vec![("CORESLOT_TESTHOOK_DIR", s.0.as_path())];
        env.extend(sock.map(|p| ("CORESLOT_TESTHOOK_DOCKER_SOCKET", p)));
        let (code, out, _) = run(&s.state(), args, &env, Stdio::piped());
        (code, out)
    }

    /// The `docker` object of `status --docker --json`.
    fn docker(s: &Scratch, vm: u8, sock: Option<&Path>) -> Value {
        let (_, out) = docker_run(s, vm, sock, &["--docker", "--json"]);
        serde_json::from_str::<Value>(&out).unwrap()["docker"].clone()
    }

    /// The canned Docker Desktop of 8 GiB running `db`, a postgres of project shop using 300 MiB.
    fn db() -> Desktop {
        let mut db = Fake::new(&id('a'));
        (db.name, db.image, db.usage, db.limit) =
            ("db".into(), "postgres:16".into(), 300 * MIB, 2048 * MIB);
        db.labels
            .push(("com.docker.compose.project", "shop".into()));
        desktop(vec![db])
    }

    /// A state with no figures: every key, the VM's null, no container.
    fn empty(state: &str, reason: &str) -> Value {
        let vm = json!({"mem_mib": null, "identified": false, "footprint_mib": null});
        json!({"state": state, "reason": reason, "vm": vm, "free_est_mib": null, "containers": []})
    }

    /// Plain status opens no connection and names `--docker`, and its document has no `docker` key;
    /// `--docker` reads the engine: the VM's size and footprint, free_est as V less the usage, and the
    /// container in the text and the document. Mutation: read the engine without the flag, and the
    /// count is above 0.
    #[cfg(target_os = "macos")]
    #[test]
    fn only_docker_reads_the_engine() {
        let (s, e) = (Scratch::new("ok"), db().serve());
        let (code, text) = docker_run(&s, 1, Some(&e.sock), &[]);
        assert!(code == 0 && text.contains("\ndocker: not read; `coreslot status --docker` reads"));
        let (_, doc) = docker_run(&s, 1, Some(&e.sock), &["--json"]);
        assert!(
            serde_json::from_str::<Value>(&doc)
                .unwrap()
                .get("docker")
                .is_none()
        );
        assert_eq!(e.requests().len(), 0);
        let (code, text) = docker_run(&s, 1, Some(&e.sock), &["--docker"]);
        let block = "\ndocker: V 8 GiB  footprint 4 GiB  free_est 7.7 GiB (an estimate: V less the \
            containers' usage)\ncontainers:\n  aaaaaaaaaaaa  db  postgres:16  project shop  usage 300 \
            MiB of 2 GiB\n";
        assert!(code == 0 && text.ends_with(block), "{text}");
        let c = json!({"id": id('a'), "name": "db", "image": "postgres:16", "project": "shop", "pool": "",
            "usage_mib": 300, "limit_mib": 2048});
        let vm = json!({"mem_mib": 8192, "identified": true, "footprint_mib": 4096});
        let want =
            json!({"state": "ok", "reason": "", "vm": vm, "free_est_mib": 7892, "containers": [c]});
        assert_eq!(docker(&s, 1, Some(&e.sock)), want);
    }

    /// Each state without figures, end to end: no VM and an override without the socket hook connect
    /// to nothing; another engine, a deadline, a failed call and an absent socket are each their own
    /// code, with the exact text. Mutation: leave the `docker` object out of the document, and every
    /// row reads null.
    #[cfg(target_os = "macos")]
    #[test]
    fn each_state_without_figures() {
        let (s, e) = (Scratch::new("states"), db().serve());
        assert_eq!(docker(&s, 0, Some(&e.sock)), empty("not_running", ""));
        assert_eq!(docker(&s, 1, None), empty("off", "state-dir"));
        assert_eq!(e.requests().len(), 0);
        let mut other = db();
        other.os = "Ubuntu 24.04";
        assert_eq!(
            docker(&s, 1, Some(&other.serve().sock)),
            empty("other_engine", "")
        );
        let hung = fake_engine::Engine::serve(|_| fake_engine::Answer::Stall);
        assert_eq!(
            docker(&s, 1, Some(&hung.sock)),
            empty("no_reading", "deadline")
        );
        let mut failed = db();
        failed.containers[0].status = 500;
        let (_, text) = docker_run(&s, 1, Some(&failed.serve().sock), &["--docker"]);
        assert!(text.ends_with("\ndocker: no reading (http)\n"), "{text}");
        let absent = s.0.join("absent.sock");
        assert_eq!(
            docker(&s, 1, Some(&absent)),
            empty("no_reading", "no_socket")
        );
        let (_, text) = docker_run(&s, 1, Some(&absent), &["--docker"]);
        let at = format!(
            "Docker's VM runs but no Docker socket was found at {})\n",
            absent.display()
        );
        assert!(text.ends_with(&at), "{text}");
    }

    /// Engine strings are shown as labels are: escaped in the text, on the one container line, and
    /// JSON-encoded with no raw control on the document's line, each cut to 128 bytes on a character.
    /// Mutation: print the document without the line escaper, and the raw U+202E is found.
    #[cfg(target_os = "macos")]
    #[test]
    fn engine_strings_are_inert() {
        let mut d = db();
        let c = &mut d.containers[0];
        c.name = "x\x1b[31mred\u{202e}".to_owned() + &"n".repeat(300);
        c.image = "a".repeat(127) + "é" + &"b".repeat(170);
        c.labels[0].1 = "p\x1b[0m".into();
        let (s, e) = (Scratch::new("escape"), d.serve());
        let (_, text) = docker_run(&s, 1, Some(&e.sock), &["--docker"]);
        let name = "x\\x1b[31mred\\u202e".to_owned() + &"n".repeat(116);
        let line = format!(
            "\n  aaaaaaaaaaaa  {name}  {}  project p\\x1b[0m  usage ",
            "a".repeat(127)
        );
        assert!(
            text.contains(&line) && !text.contains(['\x1b', '\u{202e}']),
            "{text}"
        );
        let (_, doc) = docker_run(&s, 1, Some(&e.sock), &["--docker", "--json"]);
        assert!(!doc.contains(['\x1b', '\u{202e}']), "{doc}");
        let c = &serde_json::from_str::<Value>(&doc).unwrap()["docker"]["containers"][0];
        let name = "x\x1b[31mred\u{202e}".to_owned() + &"n".repeat(116);
        assert_eq!(
            (&c["name"], &c["image"], &c["project"]),
            (&name.into(), &"a".repeat(127).into(), &"p\x1b[0m".into())
        );
    }

    /// Off Docker Desktop's system, `--docker` says so and connects to nothing.
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn off_elsewhere() {
        let (s, e) = (Scratch::new("platform"), db().serve());
        assert_eq!(docker(&s, 1, Some(&e.sock)), empty("off", "platform"));
        assert_eq!(e.requests().len(), 0);
    }
}
