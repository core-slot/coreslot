//! The signals a run catches, and what reaches its command while it runs. Every signal for the
//! command goes through its handle, which sends nothing once the command is reaped.

use std::time::Duration;

use coreslot_sys::event::{Event, EventLoop};
use coreslot_sys::signal::{inherited, stop_self};
use coreslot_sys::spawn::Child;

pub const SIGHUP: i32 = 1;
pub const SIGINT: i32 = 2;
pub const SIGQUIT: i32 = 3;
pub const SIGTERM: i32 = 15;
#[cfg(target_os = "macos")]
const SIGTSTP: i32 = 18;
#[cfg(target_os = "linux")]
const SIGTSTP: i32 = 20;
#[cfg(target_os = "macos")]
const SIGCONT: i32 = 19;
#[cfg(target_os = "linux")]
const SIGCONT: i32 = 18;

/// The signals that end a wait, and later reach the command: SIGHUP, SIGINT, SIGQUIT and SIGTERM,
/// the same numbers on macOS and Linux. One the run inherited as ignored stays ignored.
pub const HANDLED: [i32; 4] = [SIGHUP, SIGINT, SIGQUIT, SIGTERM];

/// The stop signals the run emulates: SIGTSTP, SIGTTIN and SIGTTOU.
const STOPS: [i32; 3] = [SIGTSTP, 21, 22];

/// Every signal the run's loop watches from its start: [`HANDLED`], [`STOPS`] and SIGCONT, but
/// none the run inherited as ignored, which stays ignored for it and its command.
pub fn watched() -> Vec<i32> {
    let all = HANDLED.into_iter().chain(STOPS).chain([SIGCONT]);
    all.filter(|&sig| !inherited().ignored.contains(sig))
        .collect()
}

/// What a run does with `sig` between two steps of its wait, and says whether it ends the wait:
/// one of [`HANDLED`] does; a stop signal stops the run, and the wait goes on once it is
/// continued; SIGCONT does nothing.
///
/// It stops a stop signal from stopping the run inside the admission section, where it would
/// block every other client's admission; its anchor is the loop that holds the stop signals
/// blocked, read only between steps, each of which enters and leaves the section within itself.
pub fn between_steps(sig: i32) -> bool {
    if STOPS.contains(&sig) {
        let _ = stop_self();
    }
    HANDLED.contains(&sig)
}

/// What a run does with `sig` while its command runs: SIGTSTP is relayed to the command's group
/// and then stops the run, so that a shell sees its whole job stopped; SIGTTIN and SIGTTOU stop
/// the run alone; SIGCONT and the [`HANDLED`] signals are relayed.
pub fn while_running(child: &Child, sig: i32, terminal: bool) {
    if !STOPS.contains(&sig) || sig == SIGTSTP {
        relay(child, sig, terminal);
    }
    if STOPS.contains(&sig) {
        let _ = stop_self();
    }
}

/// Relays `sig`, which the run received while its command runs, to `child`, and says whether it
/// went out. In terminal mode the command shares the run's group, the terminal's foreground one:
/// SIGINT and SIGQUIT from the terminal reached the command already, and one sent to the run
/// alone cannot be told apart, so both are dropped; SIGTERM and SIGHUP go to the command's pid.
/// A pass-through's command shares the run's group in the same way, which is its caller's to
/// signal.
/// Otherwise each goes to the command's own group, or to the command alone once that group is
/// gone. The run's own group is never signalled.
///
/// It stops a relayed signal from reaching a process that took the command's pid after the
/// command was reaped; its anchor is the handle's reap lock, which no reap passes while a signal
/// goes out, and after which the handle sends nothing.
pub fn relay(child: &Child, sig: i32, terminal: bool) -> bool {
    let sent = match terminal {
        true if sig == SIGTERM || sig == SIGHUP => child.signal(sig),
        true => return false,
        false => child.signal_group(sig).or_else(|_| child.signal(sig)),
    };
    sent.unwrap_or(false)
}

/// The first of the [`HANDLED`] signals `events` already holds: one that arrived after the run
/// was let in and before its command started, which then never starts. A stop signal before it
/// stops the run first.
pub fn pending(events: &mut EventLoop) -> Option<i32> {
    loop {
        match events.wait(Some(Duration::ZERO)) {
            Ok(Some(Event::Signal(sig))) if between_steps(sig) => return Some(sig),
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => return None,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::ffi::{OsStr, OsString};
    use std::fs::File;
    use std::os::fd::AsFd;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::Instant;

    use coreslot_sys::spawn::{Exit, Group, Search, SpawnSpec};

    use super::*;

    const BOUND: Duration = Duration::from_secs(5);

    /// A scratch directory of its own, removed at the end.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let pid = std::process::id();
            let dir = std::env::temp_dir().join(format!("coreslot-signals-{name}-{pid}"));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir(&dir).unwrap();
            Scratch(dir)
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// `/bin/sh -c SCRIPT ARGS` in `group`, its output discarded.
    fn shell(group: Group, script: &str, args: &[&Path]) -> Child {
        let args: Vec<OsString> = ["-c", script]
            .into_iter()
            .map(OsString::from)
            .chain(args.iter().map(|p| p.as_os_str().to_owned()))
            .collect();
        let null = File::options().read(true).write(true).open("/dev/null");
        let null = null.unwrap();
        let pass = [(0, null.as_fd()), (1, null.as_fd()), (2, null.as_fd())];
        let spec = SpawnSpec {
            program: OsStr::new("/bin/sh"),
            args: &args,
            env: &[],
            pass: &pass,
            group,
            close_others: true,
            search: Search::NoRelativeEntries,
        };
        Child::spawn(&spec).unwrap()
    }

    /// Polls `cond` every 20 ms until it holds, at most 5 s.
    fn within(mut cond: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + BOUND;
        while !cond() {
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }

    /// The pid a shell wrote to `path`, once it has.
    fn pid_in(path: &Path) -> i32 {
        let mut pid = None;
        let written = within(|| {
            let read = std::fs::read_to_string(path).unwrap_or_default();
            pid = read.trim().parse().ok();
            pid.is_some()
        });
        assert!(written, "no pid in {} after 5 s", path.display());
        pid.unwrap()
    }

    /// Whether `pid` is a process that has not exited: `ps` lists it, and not as a zombie.
    fn alive(pid: i32) -> bool {
        let pid = pid.to_string();
        let out = Command::new("ps")
            .args(["-o", "stat=", "-p", &pid])
            .output();
        let out = out.unwrap().stdout;
        let stat = String::from_utf8_lossy(&out);
        !stat.trim().is_empty() && !stat.trim().starts_with('Z')
    }

    /// Reaps `child` within 5 s, and returns how it ended.
    fn reaped(child: &Child) -> Exit {
        let mut exit = None;
        let ended = within(|| {
            exit = child.try_reap().unwrap().map(|(e, _)| e);
            exit.is_some()
        });
        assert!(ended, "the shell did not end in 5 s");
        exit.unwrap()
    }

    /// Go's table of a signal sent to the run's pid while its command, a shell, runs a grandchild
    /// in the foreground. With the command in a group of its own, each of the four reaches the
    /// whole group: the shell and the grandchild die. In terminal mode the command shares the
    /// run's group: SIGINT and SIGQUIT are dropped, and SIGTERM and SIGHUP reach the command's
    /// pid only, so the grandchild lives on. Mutations: relay to the pid alone in a group of its
    /// own (the grandchild of each `Own` row lives); relay SIGINT in terminal mode (the `Callers`
    /// SIGINT row's shell dies).
    #[test]
    fn a_relayed_signal_reaches_the_command_or_its_group() {
        let dir = Scratch::new("table");
        let script = "ulimit -c 0; echo $$ > \"$0\"; \
                      sh -c 'echo $$ > \"$0\"; exec sleep 2' \"$1\"; :";
        let rows = [
            (Group::Own, SIGINT, true, (false, false)),
            (Group::Own, SIGQUIT, true, (false, false)),
            (Group::Own, SIGTERM, true, (false, false)),
            (Group::Own, SIGHUP, true, (false, false)),
            (Group::Callers, SIGINT, false, (true, true)),
            (Group::Callers, SIGQUIT, false, (true, true)),
            (Group::Callers, SIGTERM, true, (false, true)),
            (Group::Callers, SIGHUP, true, (false, true)),
        ];
        for (n, (group, sig, sent, (sh_lives, gc_lives))) in rows.into_iter().enumerate() {
            let terminal = group == Group::Callers;
            let (sh_file, gc_file) = (dir.path(&format!("sh{n}")), dir.path(&format!("gc{n}")));
            let child = shell(group, script, &[&sh_file, &gc_file]);
            let (sh, gc) = (pid_in(&sh_file), pid_in(&gc_file));
            assert_eq!(sh, child.pid());
            let row = format!("row {n}: signal {sig}, terminal {terminal}");
            assert_eq!(relay(&child, sig, terminal), sent, "{row}: sent");
            std::thread::sleep(Duration::from_millis(300));
            if !sh_lives {
                assert_eq!(reaped(&child), Exit::Signal(sig), "{row}: the shell");
            }
            match gc_lives {
                true => assert!(alive(gc), "{row}: the grandchild died"),
                false => assert!(within(|| !alive(gc)), "{row}: the grandchild lives"),
            }
            if sh_lives {
                assert!(alive(sh), "{row}: the shell died");
                assert_eq!(reaped(&child), Exit::Code(0), "{row}: the shell");
            }
        }
    }

    /// Once the command is reaped its handle relays nothing, even while its group lives on in a
    /// process it left running. Mutation: relay outside the handle, by a group kill of the
    /// command's pid (`kill -TERM -- -PID`): the process left in the group dies.
    #[test]
    fn a_reaped_command_is_sent_nothing() {
        let dir = Scratch::new("reaped");
        let left = dir.path("left");
        let child = shell(Group::Own, "sleep 2 & echo $! > \"$0\"; exit 0", &[&left]);
        let left = pid_in(&left);
        assert_eq!(reaped(&child), Exit::Code(0));
        for sig in HANDLED {
            assert!(!relay(&child, sig, false), "signal {sig} was relayed");
        }
        std::thread::sleep(Duration::from_millis(300));
        assert!(alive(left), "the process left in the command's group died");
    }
}
