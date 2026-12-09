//! `coreslot doctor`, `doctor --clear` and `doctor --reset` as the binary prints them, over state
//! directories built with the store's own functions under a temporary `CORESLOT_STATE_DIR`.

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use coreslot_core::errors::StateError;
use coreslot_core::spec::{HoldName, Label, Mib, Pid, WallNs};
use coreslot_core::store::Store;
use coreslot_core::wire::bodies::{Hold, Ticket};

/// A directory holding the state directory `state`, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir =
            std::env::temp_dir().join(format!("coreslot-doctor-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        Scratch(dir)
    }

    fn state(&self) -> PathBuf {
        self.0.join("state dir")
    }

    fn write(&self, name: &str, body: &str) {
        let p = self.state().join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `coreslot doctor <args>` with `CORESLOT_STATE_DIR` set to `state` and 1536 MiB of headroom: its
/// exit code, stdout and stderr. It is killed, and the test fails, past 30 s.
fn doctor(state: &Path, args: &[&str]) -> (i32, String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_coreslot"));
    cmd.arg("doctor")
        .args(args)
        .env("CORESLOT_STATE_DIR", state);
    cmd.env("CORESLOT_TESTHOOK_HEADROOM_MIB", "1536");
    let mut child = cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("doctor {args:?} still runs after 30 s");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let out = child.wait_with_output().unwrap();
    let text = |b: Vec<u8>| String::from_utf8(b).unwrap();
    let code = out.status.code().unwrap_or(-1);
    (code, text(out.stdout), text(out.stderr))
}

fn ok<T>(r: Result<T, StateError>) -> T {
    r.unwrap_or_else(|e| panic!("{}", e.text()))
}

/// Every path below `dir` with its contents, in name order: what a refused action must not change.
fn tree(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    names.sort();
    for p in names {
        match p.is_dir() {
            true => out.extend(tree(&p)),
            false => out.push((p.clone(), std::fs::read(&p).unwrap())),
        }
    }
    out
}

fn has(out: &str, wants: &[&str]) {
    for want in wants {
        assert!(out.contains(want), "no {want:?} in:\n{out}");
    }
}

const FIX: &str = "`coreslot doctor --clear` removes the record";

/// Each exit status with the lines that go with it: 0 healthy; 3 for a degraded record alone, the
/// section's holder named; 70 for a clear while another client is inside the section, as the Go
/// client's; 1 for an invalid configuration, another or a malformed `FORMAT` and a directory open
/// to group or others, which is named with the `chmod` that fixes it; 75 for a clear under another
/// or a malformed format, in doctor's own words, which changes nothing; 1 for a clear or a reset
/// of a directory that cannot be used, and a reset that went ahead exits 0 though the report after
/// it finds a problem. Mutations: leave the `chmod` out, and the mode row reddens; map the unusable
/// directory's state error back to 75, and its rows read 75; give a held section 75, or print the
/// malformed `FORMAT` as the engine's state error, and their rows redden; exit with the report's
/// status after a reset, and the reset row reads 1.
#[test]
fn each_exit_status_says_why() {
    let s = Scratch::new("exits");
    let st = ok(Store::open(&s.state()));
    s.write("config.toml", "[watch]\nmode = \"enforce\"\n");
    let (code, out, err) = doctor(&s.state(), &[]);
    let dir = s.state().display().to_string();
    assert_eq!((code, err.as_str()), (0, ""), "{out}");
    has(
        &out,
        &[
            &format!("state directory: {dir} (CORESLOT_STATE_DIR)\nfilesystem: host-local\n"),
            "\npermissions: every entry of the layout is the user's, a regular file or directory, \
         not group- or world-writable\n",
            "\nformat: FORMAT not written yet (the first client writes 8)\n",
            &format!("\nconfiguration: {dir}/config.toml (present)\n"),
            "\nlocal record: off (`enabled = true` in [telemetry] turns it on; anything else is off)\n",
            "\ndegraded: no\n",
            "\nnewest machine sample: none yet (no job has run)\n",
            "\nno problems found\n",
        ],
    );
    if cfg!(feature = "testhooks") {
        // A present configuration at a reserve of 0: free is the whole headroom.
        has(&out, &["\nmem: reserved 0 MiB, free 1.5 GiB\n"]);
    }
    s.write("config.toml", "[telemetry]\nenabled = true\n");
    has(
        &doctor(&s.state(), &[]).1,
        &["\nlocal record: on, for runs started from now on\n"],
    );

    ok(st.record_degraded(b"fail-open: test\x1b[2J"));
    let sec = st.enter(Duration::from_secs(5)).ok().unwrap();
    let (code, out, _) = doctor(&s.state(), &[]);
    let me = std::process::id();
    assert!(code == 3 && !out.contains("no problems"), "{code} {out}");
    has(
        &out,
        &[
            "\ndegraded: fail-open: test\\x1b[2J (1 fail-open run since ",
            &format!("; {FIX}\n"),
            &format!("\nadmission section: held by pid {me} for "),
        ],
    );
    let (code, _, err) = doctor(&s.state(), &["--clear"]);
    let held = "coreslot: doctor --clear: cannot enter the admission section: another client \
                held it for 2s\n";
    assert_eq!((code, err.as_str()), (70, held));
    drop(sec);
    let (code, out, _) = doctor(&s.state(), &["--clear"]);
    assert_eq!(code, 0, "{out}");
    has(
        &out,
        &["clear: removed the degraded record\n", "\ndegraded: no\n"],
    );
    assert!(!s.state().join("degraded").exists());
    has(
        &doctor(&s.state(), &["--clear"]).1,
        &["clear: no degraded record\n"],
    );

    s.write("config.toml", "[watch]\nmode = \"lots\"\n");
    let (code, out, _) = doctor(&s.state(), &[]);
    assert_eq!(code, 1, "{out}");
    has(
        &out,
        &[
            &format!(
                "\nPROBLEM: configuration {dir}/config.toml: [watch] mode \"lots\": want \
                  \"enforce\" or \"observe\"\n"
            ),
            "\n1 problem found\n",
        ],
    );
    let (code, out, _) = doctor(&s.state(), &["--reset"]);
    assert_eq!(code, 0, "{out}");
    has(&out, &["reset: removed ", "\nPROBLEM: configuration "]);
    std::fs::remove_file(s.state().join("config.toml")).unwrap();

    for (format, line) in [
        (
            "0",
            "format: 0, which this client does not implement; runs fail open until \
               `coreslot doctor --reset`\n",
        ),
        ("x", "format: FORMAT is malformed (malformed FORMAT "),
    ] {
        s.write("FORMAT", &format!("coreslot-protocol {format}\n"));
        let (code, out, _) = doctor(&s.state(), &[]);
        assert!(
            code == 1 && out.contains(&format!("\nPROBLEM: {line}")),
            "{code} {out}"
        );
    }
    ok(st.record_degraded(b"test"));
    for (format, why) in [
        ("x", "refused: FORMAT is malformed (malformed FORMAT "),
        (
            "9",
            "refused: state format 9 is not supported; run coreslot doctor --reset\n",
        ),
    ] {
        s.write("FORMAT", &format!("coreslot-protocol {format}\n"));
        let before = tree(&s.state());
        let (code, _, err) = doctor(&s.state(), &["--clear"]);
        assert!(
            code == 75 && err.contains(&format!("doctor --clear {why}")),
            "{code} {err}"
        );
        assert_eq!(tree(&s.state()), before);
    }

    let mode = |m| std::fs::set_permissions(s.state(), PermissionsExt::from_mode(m)).unwrap();
    mode(0o750);
    let (code, out, _) = doctor(&s.state(), &[]);
    mode(0o700);
    let want = format!(
        "\nPROBLEM: permissions and layout: state error: {dir} is open to group or others (mode \
         0750); `chmod go= '{dir}'` fixes it\n"
    );
    assert_eq!(code, 1, "{out}");
    has(
        &out,
        &[
            &want,
            "\nconfiguration: ",
            " (not checked)\n1 problem found\n",
        ],
    );
    for state in [s.state(), PathBuf::from("relative/state")] {
        mode(0o750);
        for (args, want) in [
            (&["--clear"][..], "coreslot: doctor --clear: state error: "),
            (&["--reset"], "coreslot: doctor --reset: state error: "),
            (&[], ""),
        ] {
            let (code, _, err) = doctor(&state, args);
            assert!(code == 1 && err.starts_with(want), "{args:?} {code} {err}");
        }
        mode(0o700);
    }
}

/// Go's rows for an entry that cannot be read: `doctor --reset` and `--clear` exit 1 with the I/O
/// error's own text (`TestUnreadableStateEntryExitStatuses`).
#[test]
#[ignore = "the I/O error's own text (`open …`) arrives with a later engine change"]
fn an_unreadable_entry_is_a_problem() {
    let s = Scratch::new("unreadable");
    let st = ok(Store::open(&s.state()));
    let sec = st.enter(Duration::from_secs(5)).ok().unwrap();
    ok(sec.bump_gen());
    drop(sec);
    ok(st.record_degraded(b"fail-open: test"));
    s.write("queue/.keep", "");
    s.write("holds/.keep", "");
    for (entry, arg) in [
        ("queue", "--reset"),
        ("holds", "--reset"),
        ("gen", "--clear"),
        ("degraded", "--clear"),
        ("FORMAT", "--clear"),
    ] {
        let p = s.state().join(entry);
        let mode = |m| std::fs::set_permissions(&p, PermissionsExt::from_mode(m)).unwrap();
        mode(0);
        let (code, _, err) = doctor(&s.state(), &[arg]);
        mode(0o700);
        let want = format!("coreslot: doctor {arg}: open ");
        let read = err.starts_with(&want) && err.contains("permission denied");
        assert!(code == 1 && read, "{entry} {arg}: {code} {err}");
    }
}

/// A hold of this process started now, labelled `label`.
fn hold_body(st: &Store, label: &str) -> Hold {
    let (start, me) = (st.now_ns().0, std::process::id());
    let l = Label::new(label.as_bytes().to_vec()).unwrap();
    let name = HoldName::new(WallNs(start), Pid::new(me.into()).unwrap(), 0, &l).unwrap();
    let label = serde_json::to_string(label).unwrap();
    let body = format!(
        r#"{{"label":{label},"pid":{me},"start_ns":{start},"arrival_ns":{start},"d_user_ns":0,
        "d_sys_ns":0,"d_page_wait_ns":0,"normal_share":0,"learned":false,"child_exited":false,
        "sampled_ns":{start},"need_mib":256,"footprint_mib":0,"stops":0,"victim":false}}"#
    );
    Hold::decode(body.as_bytes(), &name).unwrap()
}

/// A reset refuses while a hold and a ticket are live (their locks held by this process), naming
/// each by its pid and label, and while another client is inside the section, naming its pid;
/// either way it exits 75 and changes nothing, `admit.lock`'s stale record included. Once nothing
/// is live it goes ahead. Mutation (the plan's): exit 0 when the reset was refused, and the first
/// row reads 0.
#[test]
fn a_reset_refuses_what_is_live_and_removes_nothing() {
    let s = Scratch::new("live");
    let st = ok(Store::open(&s.state()));
    let sec = st.enter(Duration::from_secs(5)).ok().unwrap();
    let hold = ok(sec.publish_hold(&hold_body(&st, "hold:three")));
    drop(sec);
    let label = Label::new(b"ticket:one".to_vec()).unwrap();
    let (need, created_ns, restart) = (Mib(128), st.now_ns(), false);
    let t = Ticket {
        label,
        need,
        created_ns,
        restart,
        pool_from: None,
    };
    let ticket = ok(st.publish_ticket(&t, 1));
    s.write("admit.lock", r#"{"pid":7,"entered_ns":1}"#);
    let before = tree(&s.state());
    let (code, out, err) = doctor(&s.state(), &["--reset"]);
    let me = std::process::id();
    assert_eq!((code, out.as_str()), (75, ""), "{err}");
    has(
        &err,
        &[&format!(
            "coreslot: doctor --reset refused: 1 live hold (pid {me}, hold:three); 1 live ticket \
         (pid {me}, ticket:one)\n"
        )],
    );
    assert_eq!(tree(&s.state()), before);
    drop((hold, ticket));

    let sec = st.enter(Duration::from_secs(5)).ok().unwrap();
    let before = tree(&s.state());
    let (code, _, err) = doctor(&s.state(), &["--reset"]);
    assert_eq!(code, 75, "{err}");
    has(
        &err,
        &[&format!(
            "coreslot: doctor --reset refused: another client is inside the admission section \
         (admit.lock records pid {me})\n"
        )],
    );
    assert_eq!(tree(&s.state()), before);
    drop(sec);
    let (code, out, err) = doctor(&s.state(), &["--reset"]);
    assert_eq!(code, 0, "{err}{out}");
    assert!(
        std::fs::read_dir(s.state().join("holds"))
            .unwrap()
            .next()
            .is_none()
    );
}

/// A reset of a format-7 directory recreates it as format 8: `vmwait/` and `yield.json` go with
/// the per-job entries and the degraded record; `admit.lock` (the same file), the configuration,
/// `log/` and `telemetry/` stay; the report after it is clean. Then a reset that cannot remove a
/// stray directory removes the rest, says how much it could not, and exits 1. Mutation: keep
/// `log/` out of the run-log wording, and the kept line reads `admit.lock and config.toml`.
#[test]
fn a_reset_recreates_an_older_format() {
    let s = Scratch::new("format7");
    drop(ok(Store::open(&s.state())));
    for (name, body) in [
        ("FORMAT", "coreslot-protocol 7\n"),
        ("config.toml", "[memory]\nreserve = \"0\"\n"),
        ("yield.json", "{}"),
        ("vmwait/00000000000000000001-0000000001-000001", "{}"),
        ("gen", r#"{"gen":3,"reconciled_ns":1}"#),
        ("degraded", "{}"),
        ("log/runs.jsonl", "{}\n"),
        ("telemetry/samples.jsonl", "{}\n"),
    ] {
        s.write(name, body);
    }
    let inode = |p: &Path| std::fs::metadata(p).unwrap().ino();
    let lock = inode(&s.state().join("admit.lock"));
    let (code, out, err) = doctor(&s.state(), &["--reset"]);
    assert_eq!((code, err.as_str()), (0, ""), "{out}");
    has(
        &out,
        &[
            "reset: removed ",
            " entries; kept admit.lock, config.toml and the run log; wrote FORMAT\n",
            "\nformat: 8\n",
            "\nno problems found\n",
        ],
    );
    let format = std::fs::read_to_string(s.state().join("FORMAT")).unwrap();
    assert_eq!(format, "coreslot-protocol 8\n");
    for (name, kept) in [
        ("vmwait", false),
        ("yield.json", false),
        ("gen", false),
        ("degraded", false),
        ("config.toml", true),
        ("log/runs.jsonl", true),
        ("telemetry/samples.jsonl", true),
    ] {
        assert_eq!(s.state().join(name).exists(), kept, "{name}");
    }
    assert_eq!(inode(&s.state().join("admit.lock")), lock);

    s.write("queue/stuck/x", "");
    s.write("gen", r#"{"gen":3,"reconciled_ns":1}"#);
    let (code, out, err) = doctor(&s.state(), &["--reset"]);
    assert_eq!((code, out.as_str()), (1, ""), "{err}");
    has(
        &err,
        &["coreslot: doctor --reset: removed 1 entries; 1 could not be removed: "],
    );
    assert!(!s.state().join("gen").exists());
}

/// Where nothing has run, `doctor`, `--clear` and `--reset` exit 0, say so, and create nothing;
/// on an empty directory `doctor` and `--clear` create nothing either. Mutation: enter the section
/// for `--clear` before reading the record, and the empty directory gains `admit.lock`.
#[test]
fn nothing_has_run_and_nothing_is_created() {
    let s = Scratch::new("nothing");
    for (args, want) in [
        (&[][..], "no state directory yet (nothing has run)\n"),
        (&["--clear"], "clear: no degraded record\n"),
        (
            &["--reset"],
            "reset: nothing to reset, no state directory yet (nothing has run)\n",
        ),
    ] {
        let (code, out, err) = doctor(&s.state(), args);
        assert_eq!((code, err.as_str()), (0, ""), "{args:?} {out}");
        has(
            &out,
            &[
                want,
                "\npermissions: nothing to check yet\n",
                "\nno problems found\n",
            ],
        );
        assert!(tree(&s.0).is_empty(), "{args:?}");
    }
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(s.state())
        .unwrap();
    for args in [&[][..], &["--clear"]] {
        let (code, out, _) = doctor(&s.state(), args);
        assert_eq!(code, 0, "{args:?} {out}");
        let names: Vec<_> = std::fs::read_dir(s.state()).unwrap().collect();
        assert!(names.is_empty(), "{args:?}");
    }
}

/// `doctor --reset` leaves `pool/`, which is no part of the format. Mutation: count `pool` among
/// the leftovers a reset removes.
#[test]
fn reset_leaves_corner() {
    let s = Scratch::new("reset-pool");
    drop(ok(Store::open(&s.state())));
    let kept = [
        "pool/repos/examplemac.git/HEAD",
        "pool/ws/examplemac/plain-1.lock",
        "pool/run/x/.lock",
    ];
    for rel in kept {
        s.write(rel, "");
    }
    let (_, out, _) = doctor(&s.state(), &["--reset"]);
    assert!(out.contains("reset: removed "), "{out}");
    for rel in kept {
        assert!(s.state().join(rel).exists(), "{rel}");
    }
}
