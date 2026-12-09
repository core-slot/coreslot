//! `coreslot run` from its options to its grant, through the built binary on a temporary state
//! directory: admitted, waiting behind a holder, refused at once, out of time, interrupted, and
//! the label and need its options give.

#[path = "support/run.rs"]
mod support;

use std::cell::RefCell;
use std::fs::File;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use coreslot_core::store::Store;
use coreslot_core::store::publish::HoldLock;
use support::{BOUND, Run, Scratch, until};

const ADVICE: &str =
    "; if your tool has a time limit, run this in the background or raise the limit";
const HOLDER: &str = "x\\x1b[2J pid";

impl Scratch {
    /// `coreslot run LINE` on this state directory, in this directory, with no coreslot context
    /// inherited but `env`, `path` as its `PATH` when given, and its stderr in a file.
    fn start(&self, line: &str, path: Option<&str>, stdin: Stdio, env: &[(&str, &Path)]) -> Run {
        static RUNS: AtomicU32 = AtomicU32::new(0);
        let n = RUNS.fetch_add(1, Ordering::Relaxed);
        let (err, release) = (self.0.join(format!("stderr-{n}")), self.0.join("release"));
        let mut cmd = self.command();
        if let Some(p) = path {
            cmd.env("PATH", p);
        }
        cmd.arg("run")
            .args(line.split(' '))
            .envs(env.iter().copied());
        cmd.current_dir(&self.0).stdin(stdin);
        let child = cmd.stderr(File::create(&err).unwrap()).spawn().unwrap();
        let child = RefCell::new(child);
        Run {
            child,
            err,
            release,
        }
    }

    /// `coreslot run LINE` to its end: its exit code and stderr.
    fn run(&self, line: &str) -> (i32, String) {
        self.start(line, None, Stdio::null(), &[]).ended()
    }

    /// The tickets in `queue/`.
    fn queue(&self) -> Vec<String> {
        let names = std::fs::read_dir(self.state().join("queue")).into_iter();
        let names = names.flatten().map(|e| e.unwrap().file_name());
        names.map(|n| n.to_string_lossy().into_owned()).collect()
    }

    /// Another client's grant: a hold of 1 MiB labelled with an escape sequence, owned by this
    /// test process until `release`, or its end.
    fn hold(&self) -> Holder {
        let store = self.store();
        let lock = self.publish_hold(&store, b"x\x1b[2J").1;
        Holder(store, lock)
    }
}

struct Holder(Store, HoldLock);

impl Holder {
    fn release(self) {
        let sec = self.0.enter(BOUND).ok().unwrap();
        self.1.release(&sec).ok().unwrap();
    }
}

impl Run {
    /// Its exit code and stderr once it has ended; the test fails after the bound.
    fn ended(&self) -> (i32, String) {
        (
            self.exited(BOUND).expect("the run did not end"),
            self.stderr(),
        )
    }
}

/// `err` after its first line, the notice that 999999 GiB is more than the machine has.
fn past_over(err: &str) -> &str {
    let (over, rest) = err.split_once('\n').unwrap();
    let starts = "coreslot: needs 999999 GiB, more than the ";
    let ends = " the machine has above its reserve; starts only when no other coreslot job runs \
                and the reserve is free";
    assert!(over.starts_with(starts) && over.ends_with(ends), "{err}");
    rest
}

fn sh(dir: &Path, script: &str) {
    let mut sh = Command::new("/bin/sh");
    assert!(
        sh.args(["-c", script])
            .current_dir(dir)
            .status()
            .unwrap()
            .success()
    );
}

/// A run on a machine where nothing else runs is admitted at once and reaches its granted path,
/// leaving no ticket and no hold.
#[test]
fn a_request_that_fits_is_admitted() {
    let s = Scratch::new("fits");
    let (code, err) = s.run("--restart=yes --mem 64M -- true");
    assert_eq!((code, err.as_str()), (0, ""));
    let holds = std::fs::read_dir(s.state().join("holds")).unwrap().count();
    assert_eq!((s.queue(), holds), (vec![], 0));
}

/// One that does not fit waits, says so at once with why and who holds, every label escaped,
/// and is admitted when the holder ends. A planted `./git`, found through `PATH`'s `.`, is not
/// run, so the label is the command's shape alone. Mutation: look `git` up through every `PATH`
/// entry, and the planted one runs, leaves its mark and names the repository `evil`.
#[test]
fn one_that_does_not_fit_waits_for_the_holder() {
    let s = Scratch::new("waits");
    sh(
        &s.0,
        "printf '#!/bin/sh\\ntouch ran\\necho /x/evil/.git\\n' > git && chmod 755 git",
    );
    let path = format!(".:{}", std::env::var("PATH").unwrap());
    let holder = s.hold();
    let run = s.start(
        "--restart=yes --mem 999999G -- true",
        Some(&path),
        Stdio::piped(),
        &[],
    );
    until("waiting line", || run.stderr().contains(ADVICE));
    let ticket = std::fs::read_to_string(s.state().join("queue").join(&s.queue()[0])).unwrap();
    assert!(ticket.contains("\"label\":\"true\""), "{ticket}");
    let err = run.stderr();
    let line = past_over(&err);
    let (head, tail) = line.split_once("; holders: ").unwrap();
    let want = "coreslot: waiting for mem 999999 GiB: position 1 (0s); needs 999999 GiB, ";
    assert!(head.starts_with(want), "{line}");
    let want = format!("{HOLDER} {} mem 1 MiB (", std::process::id());
    let note = "s); stdin is a pipe: if the command writing it holds a grant, ";
    assert!(tail.starts_with(&want) && tail.contains(note), "{line}");
    assert!(tail.ends_with(&format!("{ADVICE}\n")), "{line}");
    holder.release();
    let (code, err) = run.ended();
    assert_eq!((code, err.lines().count()), (0, 2), "{err}");
    assert!(!s.0.join("ran").exists() && s.queue().is_empty());
}

/// `--no-wait` refuses with 75 when the run is not admitted at once, naming the holders.
#[test]
fn no_wait_refuses() {
    let s = Scratch::new("no-wait");
    let holder = s.hold();
    let (code, err) = s.run("--restart=yes --no-wait --mem 999999G -- true");
    let refusal = "coreslot: not admitted at once (--no-wait); holders:";
    let want = format!("{refusal} {HOLDER} {} mem 1 MiB (0s)\n", std::process::id());
    assert_eq!(
        (code, past_over(&err), s.queue()),
        (75, want.as_str(), vec![])
    );
    holder.release();
}

/// `--timeout 1s --on-timeout fail` refuses with 75 once the second has passed, leaving no ticket.
#[test]
fn a_timeout_refuses() {
    let s = Scratch::new("timeout");
    let holder = s.hold();
    let started = Instant::now();
    let (code, err) = s.run("--restart=yes --timeout 1s --on-timeout fail --mem 999999G -- true");
    let last = err.lines().last().unwrap_or_default();
    let refusal = "coreslot: not admitted within 1s (--timeout); refusing";
    assert_eq!((code, last, s.queue()), (75, refusal, vec![]), "{err}");
    assert!(started.elapsed() < Duration::from_secs(3));
    holder.release();
}

/// SIGINT while waiting exits 130 and leaves no ticket. Mutation: keep the ticket after the
/// signal, and its file stays in `queue/`.
#[test]
fn sigint_while_waiting_withdraws() {
    let s = Scratch::new("sigint");
    let holder = s.hold();
    let line = "--restart=yes --mem 999999G -- true";
    let run = s.start(line, None, Stdio::null(), &[]);
    until("ticket", || s.queue().len() == 1);
    sh(&s.0, &format!("kill -INT {}", run.child.borrow().id()));
    let (code, err) = run.ended();
    assert_eq!(code, 130, "{err}");
    assert!(
        err.ends_with("coreslot: interrupted while waiting\n"),
        "{err}"
    );
    assert_eq!(s.queue(), Vec::<String>::new());
    holder.release();
}

/// A run that a stop could reach and says nothing of `--restart` is a usage error before it
/// queues; a label the needs file marks `no_restart` needs none. A needs file that cannot be read
/// is one notice, and the run goes on without it. Mutation: drop the needs file's `no_restart`,
/// and the labelled run is refused too.
#[test]
fn restart_is_required_where_a_stop_could_reach() {
    let s = Scratch::new("restart");
    let (code, err) = s.run("--mem 64M -- true");
    let want = "When unsure, --restart=no.\nusage: coreslot run ";
    assert!(
        code == 64 && err.starts_with("coreslot: --restart is required: "),
        "{err}"
    );
    assert!(err.contains(want) && s.queue().is_empty(), "{err}");
    let needs = s.state().join("needs.toml");
    std::fs::write(&needs, "[needs.keep]\nno_restart = true\n").unwrap();
    let (code, err) = s.run("--label keep --mem 64M -- true");
    assert_eq!((code, err.as_str()), (0, ""));
    std::fs::write(&needs, "[needs\n").unwrap();
    let (code, err) = s.run("--restart=no --label keep -- true");
    assert_eq!((code, err.lines().count()), (0, 1), "{err}");
    let notice = err.starts_with("coreslot: needs file ") && err.ends_with("; ignoring it\n");
    assert!(notice, "{err}");
}

/// A waiting head paused just after a refresh while its cancel request is published and the
/// section is then held finds the request at its next step, before it refreshes again, and leaves
/// its ticket dead for reconciliation, as the reference client does. Its next step is due counted
/// from the clock that step read, not from when it returned after the section's wait. Mutation:
/// sleep `due` from the step's return, and the next step comes a second after the refresh, which
/// it repeats first and pauses at again.
#[cfg(feature = "testhooks")]
#[test]
fn a_cancel_found_after_a_busy_section_leaves_the_ticket_dead() {
    use coreslot_core::wire::names::TicketName;
    use coreslot_sys::fs::try_lock_exclusive;
    use std::os::fd::AsFd;

    let s = Scratch::new("cancel-busy");
    let hooks = s.0.join("hooks");
    let holder = s.hold();
    let pause = Path::new("ticket.refreshed");
    let env = [
        ("CORESLOT_TESTHOOK_DIR", &*hooks),
        ("CORESLOT_TESTHOOK_PAUSE", pause),
    ];
    let line = "--restart=yes --mem 999999G -- true";
    let run = s.start(line, None, Stdio::null(), &env);
    let point = |end: &str| {
        hooks.join(format!(
            "{}.ticket.refreshed.{end}",
            run.child.borrow().id()
        ))
    };
    until("the refresh", || point("reached").exists());
    let file = s.queue().pop().unwrap();
    let id = TicketName::parse(file.as_bytes()).unwrap().id.format();
    let cancel = Command::new(support::BIN)
        .args(["cancel", &id])
        .env("CORESLOT_STATE_DIR", s.state())
        .output()
        .unwrap();
    assert!(cancel.status.success(), "{cancel:?}");
    let store = Store::open(&s.state()).ok().unwrap();
    let sec = store.enter(BOUND).ok().unwrap();
    std::fs::write(point("go"), "").unwrap();
    let ticket = File::open(s.state().join("queue").join(&file)).unwrap();
    until("the dead ticket", || {
        try_lock_exclusive(ticket.as_fd()).unwrap()
    });
    drop(sec);
    let (code, err) = run.ended();
    assert_eq!(code, 75, "{err}");
    holder.release();
}
