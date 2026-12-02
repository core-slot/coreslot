//! What coreslot inherited from the process that started it: the signal mask, and which
//! signals were ignored. The spawn primitive gives a child back exactly this.

use std::io;
use std::mem::MaybeUninit;
use std::sync::OnceLock;

/// A signal mask.
pub struct SigSet(libc::sigset_t);

impl SigSet {
    pub fn empty() -> SigSet {
        let mut set = MaybeUninit::<libc::sigset_t>::uninit();
        // SAFETY: sigemptyset initialises the set it is given, which is valid for writes.
        unsafe { libc::sigemptyset(set.as_mut_ptr()) };
        // SAFETY: sigemptyset cannot fail on a valid pointer, so the set is initialised.
        SigSet(unsafe { set.assume_init() })
    }

    pub fn contains(&self, sig: i32) -> bool {
        // SAFETY: the set is initialised; sigismember only reads it.
        unsafe { libc::sigismember(&self.0, sig) == 1 }
    }

    pub(crate) fn add(&mut self, sig: i32) -> io::Result<()> {
        // SAFETY: the set is initialised and valid for writes.
        if unsafe { libc::sigaddset(&mut self.0, sig) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(crate) fn as_raw(&self) -> &libc::sigset_t {
        &self.0
    }
}

pub struct Inherited {
    pub mask: SigSet,
    pub sigpipe_ignored: bool,
    pub ignored: SigSet,
}

static INHERITED: OnceLock<Inherited> = OnceLock::new();

/// What the process inherited, as the constructor below recorded it before `main`: the Rust
/// runtime ignores SIGPIPE before `main` runs, so a reading taken later would always see it
/// ignored.
pub fn inherited() -> &'static Inherited {
    INHERITED
        .get()
        .expect("the signal constructor did not run before main")
}

#[used]
#[cfg_attr(target_os = "macos", unsafe(link_section = "__DATA,__mod_init_func"))]
#[cfg_attr(target_os = "linux", unsafe(link_section = ".init_array"))]
static RECORD: extern "C" fn() = record;

/// Runs before the Rust runtime starts. It reads SIGPIPE's disposition, the signal mask and
/// which of SIGINT, SIGQUIT, SIGTERM, SIGHUP, SIGTSTP, SIGTTIN, SIGTTOU and SIGCONT are ignored,
/// and sets an ignored SIGCHLD back to default.
extern "C" fn record() {
    reset_sigchld();
    let mut ignored = SigSet::empty();
    let job_control = [libc::SIGTSTP, libc::SIGTTIN, libc::SIGTTOU, libc::SIGCONT];
    for sig in [libc::SIGINT, libc::SIGQUIT, libc::SIGTERM, libc::SIGHUP]
        .into_iter()
        .chain(job_control)
    {
        if is_ignored(sig) {
            let _ = ignored.add(sig);
        }
    }
    let sigpipe_ignored = is_ignored(libc::SIGPIPE);
    let _ = INHERITED.set(Inherited {
        mask: blocked(),
        sigpipe_ignored,
        ignored,
    });
}

/// It stops a parent that starts coreslot with SIGCHLD ignored from having the kernel reap
/// coreslot's children: their exit status and usage would be lost, and their pids freed while
/// coreslot can still signal them. A command coreslot starts then gets SIGCHLD at its default.
fn reset_sigchld() {
    // SAFETY: a zeroed sigaction is a valid value: integers, a handler address and a mask.
    let mut act: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: a null new action only reads the current one into `act`, which is valid for writes.
    if unsafe { libc::sigaction(libc::SIGCHLD, std::ptr::null(), &mut act) } != 0 {
        return;
    }
    if act.sa_sigaction != libc::SIG_IGN && act.sa_flags & libc::SA_NOCLDWAIT == 0 {
        return;
    }
    act.sa_sigaction = libc::SIG_DFL;
    act.sa_flags &= !libc::SA_NOCLDWAIT;
    // SAFETY: `act` is the current action with the default handler; a null old action is allowed.
    unsafe { libc::sigaction(libc::SIGCHLD, &act, std::ptr::null_mut()) };
}

fn is_ignored(sig: i32) -> bool {
    // SAFETY: a zeroed sigaction is a valid value: integers, a handler address and a mask.
    let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: a null new action only reads the current one into `old`, which is valid for writes.
    let rc = unsafe { libc::sigaction(sig, std::ptr::null(), &mut old) };
    rc == 0 && old.sa_sigaction == libc::SIG_IGN
}

/// Stops this process with SIGSTOP, which nothing can catch, block or ignore; coreslot runs on
/// one thread, so the stop takes effect before the call returns, and it returns once the process
/// is continued.
pub fn stop_self() -> io::Result<()> {
    // SAFETY: getpid and kill take and return integers and touch no memory of this process; the
    // pid is this process's own, never a group or every process.
    match unsafe { libc::kill(libc::getpid(), libc::SIGSTOP) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// The calling thread's signal mask.
pub(crate) fn blocked() -> SigSet {
    let mut set = SigSet::empty();
    // SAFETY: a null new set only reads the current mask into `set`, which is valid for writes.
    unsafe { libc::sigprocmask(libc::SIG_BLOCK, std::ptr::null(), &mut set.0) };
    set
}
