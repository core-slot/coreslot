//! The one way coreslot starts a process: the program looked up by an explicit rule, an explicit
//! argument list, environment and descriptor list, the signal state coreslot inherited, and a
//! handle that owns the child's pid until it is reaped.

use std::collections::HashSet;
use std::ffi::{CString, OsStr, OsString, c_char};
use std::fs::File;
use std::io::{self, PipeReader, Read};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags};
use rustix::io::Errno;
use rustix::process::{Pid, Signal};

/// The process group a child starts in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Group {
    /// A group of its own, which the child leads.
    Own,
    /// The caller's group.
    Callers,
    /// A session of its own, which it leads, and so a group of its own outside the caller's
    /// terminal session.
    Session,
}

/// How a program named without a slash is found; a name with a slash is used as given.
#[derive(Clone, Copy, Debug)]
pub enum Search {
    /// A program found through a relative or empty PATH entry is not run. For coreslot's own
    /// helper programs it stops a repository's `./git` from running on every run; its anchor is
    /// this rule, which the working directory's contents cannot move because the rule looks only
    /// at absolute entries.
    ///
    /// The entries are those of coreslot's own `PATH`, as Go's `os/exec` reads it, not the
    /// child's environment; the first that holds an executable file of the name decides, and an
    /// empty entry means the working directory.
    NoRelativeEntries,
    /// These directories, in order, under the same rule; `PATH` is not read.
    Fixed(&'static [&'static str]),
}

/// What a child starts with.
pub struct SpawnSpec<'a> {
    /// The program, which is also the child's `argv[0]`.
    pub program: &'a OsStr,
    /// The arguments after `argv[0]`.
    pub args: &'a [OsString],
    /// The child's whole environment; of two entries with one name, the later is kept.
    pub env: &'a [(OsString, OsString)],
    /// Each descriptor at the number the child sees it under.
    pub pass: &'a [(i32, BorrowedFd<'a>)],
    pub group: Group,
    /// Closes every descriptor from 3 that `pass` does not name; otherwise the child also
    /// inherits every descriptor of the caller that is not close-on-exec.
    pub close_others: bool,
    pub search: Search,
}

#[derive(Debug)]
pub enum SpawnError {
    NotFound,
    NotExecutable,
    RelativePathEntry,
    Other(io::Error),
}

impl From<io::Error> for SpawnError {
    fn from(e: io::Error) -> SpawnError {
        SpawnError::Other(e)
    }
}

impl From<rustix::io::Errno> for SpawnError {
    fn from(e: rustix::io::Errno) -> SpawnError {
        SpawnError::Other(e.into())
    }
}

const HOLD_FD: RawFd = 3;

/// Makes the inherited hold's descriptor, 3 whenever `CORESLOT_HOLD` is set, close-on-exec, and
/// returns it when it was not: run first, before anything can start a process, so that no child
/// keeps a parent's hold locked for as long as it runs. Passing the descriptor at 3 gives it to
/// one child; dropping it closes it. A descriptor already close-on-exec was not inherited, and is
/// not taken.
pub fn shield_inherited_hold() -> Option<OwnedFd> {
    if std::env::var_os("CORESLOT_HOLD").is_none_or(|v| v.is_empty()) {
        return None;
    }
    take_inherited(HOLD_FD)
}

/// Makes the inherited descriptor `fd` close-on-exec and returns it; none when it is not open or
/// already close-on-exec, which was not inherited and is not taken.
pub fn take_inherited(fd: RawFd) -> Option<OwnedFd> {
    // SAFETY: F_GETFD on a plain number only reads its flags, or fails when it is not open.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 || flags & libc::FD_CLOEXEC != 0 {
        return None;
    }
    // SAFETY: F_SETFD sets the flags of the open descriptor read above.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return None;
    }
    // SAFETY: `fd` is open and was not close-on-exec, so it came through exec and nothing in this
    // process owns it.
    Some(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Whether standard input is a terminal whose foreground group is this process's group: the
/// command then shares that group, so that the terminal's keys reach both.
pub fn stdin_is_foreground_terminal() -> bool {
    // SAFETY: tcgetpgrp only reads; on a descriptor that is not a terminal it fails with ENOTTY.
    let foreground = unsafe { libc::tcgetpgrp(0) };
    // SAFETY: getpgrp cannot fail.
    foreground > 0 && foreground == unsafe { libc::getpgrp() }
}

/// The child's pid and its reap state behind one lock; on Linux also a pidfd.
#[derive(Debug)]
pub struct Child {
    pid: Pid,
    own_group: bool,
    #[cfg(target_os = "linux")]
    pidfd: Option<OwnedFd>,
    reap: Mutex<Reap>,
}

#[derive(Clone, Copy, Debug)]
enum Reap {
    Running,
    Exited(Exit, Usage),
    /// `wait4` failed for good: the pid is no longer this handle's to signal.
    Lost,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    Signal(i32),
}

/// What the reaped child used, from `wait4`'s rusage: it covers the child and the descendants
/// it waited for, not those it left running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Usage {
    pub user_ns: u64,
    pub sys_ns: u64,
    /// The peak resident set size in KiB; `None` when the kernel's value is unusable.
    pub max_rss_kib: Option<u64>,
}

/// Two timevals and fourteen longs; musl's `struct rusage` ends with `long __reserved[16]` more.
#[cfg(not(target_env = "musl"))]
const RUSAGE_SIZE: usize = 144;
#[cfg(target_env = "musl")]
const RUSAGE_SIZE: usize = 144 + 16 * 8;
const _: () = assert!(size_of::<libc::rusage>() == RUSAGE_SIZE);

impl Usage {
    fn from_rusage(ru: &libc::rusage) -> Usage {
        let ns = |t: libc::timeval| {
            let secs = u64::try_from(t.tv_sec).unwrap_or(0);
            let micros = u64::try_from(t.tv_usec).unwrap_or(0);
            secs.saturating_mul(1_000_000_000)
                .saturating_add(micros.saturating_mul(1_000))
        };
        // macOS reports ru_maxrss in bytes, Linux in KiB.
        #[cfg(target_os = "macos")]
        let kib = u64::try_from(ru.ru_maxrss).ok().map(|bytes| bytes / 1024);
        #[cfg(target_os = "linux")]
        let kib = u64::try_from(ru.ru_maxrss).ok();
        Usage {
            user_ns: ns(ru.ru_utime),
            sys_ns: ns(ru.ru_stime),
            max_rss_kib: kib,
        }
    }
}

/// Held from the error pipe's creation through the fork: on macOS a pipe becomes close-on-exec
/// only after it is made, and a fork in between would give that child the write end.
static SPAWN: Mutex<()> = Mutex::new(());

/// What the child reports through the error pipe: which step failed, then its errno.
const SETUP: i32 = 0;
const EXEC: i32 = 1;

/// Everything the child needs, built before the fork so that the child allocates nothing.
struct Plan<'a> {
    path: &'a CString,
    argv: &'a [*const c_char],
    envp: &'a [*const c_char],
    /// (a close-on-exec copy above every target, the target)
    moves: &'a [(RawFd, RawFd)],
    report: RawFd,
    /// The highest descriptor to close from 3, with `close_others`.
    sweep_to: Option<RawFd>,
    group: Group,
    sigpipe: libc::sigaction,
    mask: &'a libc::sigset_t,
}

impl Child {
    /// Starts `spec`: it returns once the child has run `execve`, or with why it could not.
    pub fn spawn(spec: &SpawnSpec<'_>) -> Result<Child, SpawnError> {
        let env = last_of_each(spec.env);
        let path = cstring(resolve(spec.program, spec.search)?.as_os_str().as_bytes())?;
        let program = std::iter::once(spec.program);
        let argv: Vec<CString> = program
            .chain(spec.args.iter().map(OsString::as_os_str))
            .map(|arg| cstring(arg.as_bytes()))
            .collect::<Result<_, _>>()?;
        let envp: Vec<CString> = env
            .iter()
            .map(|(k, v)| cstring(&[k.as_bytes(), b"=", v.as_bytes()].concat()))
            .collect::<Result<_, _>>()?;
        let (argv_ptrs, envp_ptrs) = (pointers(&argv), pointers(&envp));
        let targets = spec.pass.iter().map(|&(target, _)| target);
        if targets.clone().any(|t| t < 0) {
            return Err(io::Error::from(io::ErrorKind::InvalidInput).into());
        }
        let above = targets.max().unwrap_or(0).saturating_add(1).max(3);
        let inherited = crate::signal::inherited();
        // SAFETY: a zeroed sigaction is a valid value: no flags, an empty mask.
        let mut sigpipe: libc::sigaction = unsafe { std::mem::zeroed() };
        sigpipe.sa_sigaction = if inherited.sigpipe_ignored {
            libc::SIG_IGN
        } else {
            libc::SIG_DFL
        };

        let spawning = SPAWN.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut reader, writer) = io::pipe()?;
        let report = rustix::io::fcntl_dupfd_cloexec(OwnedFd::from(writer), above)?;
        let copies = spec
            .pass
            .iter()
            .map(|(_, fd)| rustix::io::fcntl_dupfd_cloexec(fd, above));
        let copies: Vec<OwnedFd> = copies.collect::<Result<_, _>>()?;
        let moves: Vec<(RawFd, RawFd)> = (copies.iter().map(AsRawFd::as_raw_fd))
            .zip(spec.pass.iter().map(|&(target, _)| target))
            .collect();
        let plan = Plan {
            path: &path,
            argv: &argv_ptrs,
            envp: &envp_ptrs,
            moves: &moves,
            report: report.as_raw_fd(),
            sweep_to: spec.close_others.then(highest_open_fd),
            group: spec.group,
            sigpipe,
            mask: inherited.mask.as_raw(),
        };
        // SAFETY: fork has no preconditions; the child makes only async-signal-safe calls on
        // memory built before the fork, and ends in execve or _exit.
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            in_child(&plan);
        }
        let forked = io::Error::last_os_error();
        drop((report, copies, spawning));
        // A failed fork returns -1, which `Pid::from_raw` takes: a handle on -1 would reap any
        // child, and its signals would reach every process the user owns.
        let pid = (pid > 0).then(|| Pid::from_raw(pid)).flatten();
        let pid = pid.ok_or(forked)?;

        let mut msg = Vec::new();
        // A read that fails leaves the child running: the handle still owns and reaps it.
        let _ = reader.read_to_end(&mut msg);
        let error = match msg.as_slice() {
            [] => None,
            &[a, b, c, d, e, f, g, h] => Some(exec_error(
                i32::from_ne_bytes([a, b, c, d]),
                i32::from_ne_bytes([e, f, g, h]),
            )),
            _ => Some(io::Error::other("the child's error report was cut short").into()),
        };
        if let Some(error) = error {
            reap_blocking(pid);
            return Err(error);
        }
        Ok(Child {
            pid,
            own_group: spec.group != Group::Callers,
            #[cfg(target_os = "linux")]
            pidfd: rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()).ok(),
            reap: Mutex::new(Reap::Running),
        })
    }

    pub fn pid(&self) -> i32 {
        self.pid.as_raw_nonzero().get()
    }

    /// Sends `sig` to the child under the lock the reap takes, through its pidfd on Linux: true
    /// once sent, false once the child is reaped, and then nothing is sent. The lock keeps the
    /// pid from being reaped, and so from being reused, while the signal goes out.
    pub fn signal(&self, sig: i32) -> io::Result<bool> {
        let sig = Signal::from_named_raw(sig).ok_or(io::ErrorKind::InvalidInput)?;
        let reap = self.lock();
        if !matches!(*reap, Reap::Running) {
            return Ok(false);
        }
        #[cfg(target_os = "linux")]
        if let Some(pidfd) = &self.pidfd {
            rustix::process::pidfd_send_signal(pidfd, sig)?;
            return Ok(true);
        }
        rustix::process::kill_process(self.pid, sig)?;
        Ok(true)
    }

    /// Sends `sig` to the child's own process group under the reap's lock, as `signal` does to
    /// the child: false once the child is reaped, and false for a child in the caller's group,
    /// which is never signalled as a group from here.
    pub fn signal_group(&self, sig: i32) -> io::Result<bool> {
        let sig = Signal::from_named_raw(sig).ok_or(io::ErrorKind::InvalidInput)?;
        let reap = self.lock();
        if !self.own_group || !matches!(*reap, Reap::Running) {
            return Ok(false);
        }
        rustix::process::kill_process_group(self.pid, sig)?;
        Ok(true)
    }

    /// Reaps the child if it has exited, without waiting: `None` while it runs, its exit and
    /// usage from then on.
    pub fn try_reap(&self) -> io::Result<Option<(Exit, Usage)>> {
        let mut reap = self.lock();
        match *reap {
            Reap::Running => {}
            Reap::Exited(exit, usage) => return Ok(Some((exit, usage))),
            Reap::Lost => return Err(io::Error::from_raw_os_error(libc::ECHILD)),
        }
        let mut status = 0;
        // SAFETY: a zeroed rusage is a valid value: integers and timevals.
        let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
        // SAFETY: `status` and `ru` are valid for writes.
        let got = unsafe { libc::wait4(self.pid(), &mut status, libc::WNOHANG, &mut ru) };
        let error = io::Error::last_os_error();
        crate::testhook::point("reap.after-wait");
        if got == self.pid() {
            let exit = if libc::WIFSIGNALED(status) {
                Exit::Signal(libc::WTERMSIG(status))
            } else {
                Exit::Code(libc::WEXITSTATUS(status))
            };
            let usage = Usage::from_rusage(&ru);
            *reap = Reap::Exited(exit, usage);
            return Ok(Some((exit, usage)));
        }
        if got == 0 {
            return Ok(None);
        }
        if error.kind() != io::ErrorKind::Interrupted {
            *reap = Reap::Lost;
        }
        Err(error)
    }

    fn lock(&self) -> MutexGuard<'_, Reap> {
        self.reap.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Sends `sig` to the process group `pgid`, which may outlive its leader: false when no process
/// is left in it. A number below 2 is refused, since 0 and 1 would signal far more than a group,
/// and so is the caller's own group, which a wrong number read back would end with the caller.
pub fn kill_group(pgid: i32, sig: i32) -> io::Result<bool> {
    let sig = Signal::from_named_raw(sig).ok_or(io::ErrorKind::InvalidInput)?;
    let own = rustix::process::getpgrp().as_raw_nonzero().get();
    let pgid = (pgid >= 2 && pgid != own)
        .then(|| Pid::from_raw(pgid))
        .flatten();
    match rustix::process::kill_process_group(pgid.ok_or(io::ErrorKind::InvalidInput)?, sig) {
        Err(Errno::SRCH) => Ok(false),
        sent => Ok(sent.map(|()| true)?),
    }
}

/// Makes a read or write of `fd` return at once instead of waiting, or, not `on`, wait again.
pub fn set_nonblocking(fd: BorrowedFd<'_>, on: bool) -> io::Result<()> {
    Ok(rustix::io::ioctl_fionbio(fd, on)?)
}

/// What a captured program reads.
pub enum Input<'a> {
    Null,
    Bytes(&'a [u8]),
    Fd(BorrowedFd<'a>),
}

/// Where a captured program's stdout goes.
pub enum Output<'a> {
    Captured,
    Fd(BorrowedFd<'a>),
}

/// A captured program's end; `stdout` is empty for `Output::Fd`.
pub struct Captured {
    pub exit: Exit,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// How often the exit of a program that has closed its output is looked for.
const REAP_POLL: Duration = Duration::from_millis(2);

/// Runs `program` to its end in the working directory, in a group of its own, with only 0 to 2
/// open and found under `Search::NoRelativeEntries`. Its stderr keeps its first `cap` bytes, the
/// rest read and dropped; a captured stdout past `cap` (`FileTooLarge`) or the deadline
/// (`TimedOut`) kills the program's group.
pub fn capture(
    program: &OsStr,
    args: &[OsString],
    env: &[(OsString, OsString)],
    input: Input<'_>,
    output: Output<'_>,
    deadline: Duration,
    cap: usize,
) -> io::Result<Captured> {
    let end = Instant::now().checked_add(deadline);
    let null = File::options().read(true).write(true).open("/dev/null")?;
    let ((in_r, in_w), (out_r, out_w), (err_r, err_w)) = (io::pipe()?, io::pipe()?, io::pipe()?);
    let (stdin, mut pending) = match input {
        Input::Null => (null.as_fd(), &[][..]),
        Input::Bytes(bytes) => (in_r.as_fd(), bytes),
        Input::Fd(fd) => (fd, &[][..]),
    };
    let stdout = match output {
        Output::Captured => out_w.as_fd(),
        Output::Fd(fd) => fd,
    };
    let child = Child::spawn(&SpawnSpec {
        program,
        args,
        env,
        pass: &[(0, stdin), (1, stdout), (2, err_w.as_fd())],
        group: Group::Own,
        close_others: true,
        search: Search::NoRelativeEntries,
    });
    drop((in_r, out_w, err_w, null));
    let child = child.map_err(|e| match e {
        SpawnError::Other(e) => e,
        SpawnError::NotExecutable => io::ErrorKind::PermissionDenied.into(),
        SpawnError::NotFound | SpawnError::RelativePathEntry => io::ErrorKind::NotFound.into(),
    })?;
    // Not blocking, so that a program that stops reading cannot stop this loop.
    for end in [in_w.as_fd(), out_r.as_fd(), err_r.as_fd()] {
        rustix::io::ioctl_fionbio(end, true)?;
    }
    let mut writer = (!pending.is_empty()).then_some(in_w);
    let (mut out, mut err) = (Some(out_r), Some(err_r));
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let failed = loop {
        let left = end.map(|end| end.saturating_duration_since(Instant::now()));
        if stdout.len() > cap {
            break Some(io::ErrorKind::FileTooLarge);
        }
        if left.is_some_and(|left| left.is_zero()) {
            break Some(io::ErrorKind::TimedOut);
        }
        let ends = [
            (writer.as_ref().map(AsFd::as_fd), PollFlags::OUT),
            (out.as_ref().map(AsFd::as_fd), PollFlags::IN),
            (err.as_ref().map(AsFd::as_fd), PollFlags::IN),
        ];
        let ends = ends
            .into_iter()
            .filter_map(|(fd, on)| Some(PollFd::from_borrowed_fd(fd?, on)));
        let mut polled: Vec<PollFd<'_>> = ends.collect();
        if polled.is_empty() {
            if child.try_reap()?.is_some() {
                break None;
            }
            std::thread::sleep(left.map_or(REAP_POLL, |left| left.min(REAP_POLL)));
            continue;
        }
        let timeout = left.map(rustix::time::Timespec::try_from).transpose();
        let timeout = timeout.map_err(|_| io::ErrorKind::InvalidInput)?;
        match rustix::event::poll(&mut polled, timeout.as_ref()) {
            Err(Errno::INTR) => continue,
            polled => polled?,
        };
        if let Some(fd) = &writer {
            match rustix::io::write(fd, pending) {
                Ok(n) => pending = pending.get(n..).unwrap_or_default(),
                Err(Errno::AGAIN | Errno::INTR) => {}
                // The program stopped reading: what it did not read is its own business.
                Err(_) => pending = &[],
            }
            if pending.is_empty() {
                writer = None;
            }
        }
        read_some(&mut out, &mut stdout, cap.saturating_add(1));
        read_some(&mut err, &mut stderr, cap);
    };
    if let Some(kind) = failed {
        let _ = child.signal_group(libc::SIGKILL);
        while child.try_reap()?.is_none() {
            std::thread::sleep(REAP_POLL);
        }
        return Err(kind.into());
    }
    let exit = child.try_reap()?.ok_or(io::ErrorKind::Other)?.0;
    Ok(Captured {
        exit,
        stdout,
        stderr,
    })
}

/// One read of a stream that does not block, kept up to `keep` bytes in all; end of file or a
/// failure closes it.
fn read_some(stream: &mut Option<PipeReader>, into: &mut Vec<u8>, keep: usize) {
    let mut buf = [0u8; 16 << 10];
    let Some(reader) = stream.as_mut() else {
        return;
    };
    match reader.read(&mut buf) {
        Ok(0) => *stream = None,
        Ok(n) => {
            let room = keep.saturating_sub(into.len());
            into.extend(buf.get(..n).unwrap_or_default().iter().take(room));
        }
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
            ) => {}
        Err(_) => *stream = None,
    }
}

/// The child's side of `spawn`, from the fork to `execve`: async-signal-safe calls only.
fn in_child(plan: &Plan<'_>) -> ! {
    for &(copy, target) in plan.moves {
        // SAFETY: dup2 on two numbers changes only this process's table; the copy lies above
        // every target, so no move overwrites a descriptor still to be moved.
        if unsafe { libc::dup2(copy, target) } < 0 {
            fail(plan.report, SETUP);
        }
    }
    if let Some(last) = plan.sweep_to {
        for fd in 3..=last {
            let kept = fd == plan.report || plan.moves.iter().any(|&(_, t)| t == fd);
            if !kept {
                // SAFETY: closes a number the child does not keep; one not open fails, harmlessly.
                unsafe { libc::close(fd) };
            }
        }
    }
    let grouped = match plan.group {
        // SAFETY: setpgid on the calling process, with plain numbers.
        Group::Own => unsafe { libc::setpgid(0, 0) },
        // SAFETY: setsid on the calling process, which leads no group after the fork.
        Group::Session => unsafe { libc::setsid() },
        Group::Callers => 0,
    };
    if grouped < 0 {
        fail(plan.report, SETUP);
    }
    // SAFETY: a valid action built before the fork; a null old action is allowed.
    if unsafe { libc::sigaction(libc::SIGPIPE, &plan.sigpipe, ptr::null_mut()) } != 0 {
        fail(plan.report, SETUP);
    }
    // SAFETY: the mask is initialised; a null old mask is allowed.
    if unsafe { libc::sigprocmask(libc::SIG_SETMASK, plan.mask, ptr::null_mut()) } != 0 {
        fail(plan.report, SETUP);
    }
    // SAFETY: the path is a C string and both arrays are null-terminated arrays of C strings,
    // all built before the fork and alive in this copy of the memory.
    unsafe { libc::execve(plan.path.as_ptr(), plan.argv.as_ptr(), plan.envp.as_ptr()) };
    fail(plan.report, EXEC)
}

/// Reports `step` and errno to the parent and ends the child.
fn fail(report: RawFd, step: i32) -> ! {
    let errno = io::Error::last_os_error().raw_os_error().unwrap_or(0);
    let ([a, b, c, d], [e, f, g, h]) = (step.to_ne_bytes(), errno.to_ne_bytes());
    let msg = [a, b, c, d, e, f, g, h];
    // SAFETY: writes 8 bytes of a stack array; a pipe takes them in one write.
    unsafe { libc::write(report, msg.as_ptr().cast(), msg.len()) };
    // SAFETY: _exit ends the child without running anything of the parent's.
    unsafe { libc::_exit(127) }
}

fn exec_error(step: i32, errno: i32) -> SpawnError {
    match (step, errno) {
        (EXEC, libc::ENOENT | libc::ENOTDIR) => SpawnError::NotFound,
        (EXEC, libc::EACCES | libc::EPERM | libc::EISDIR | libc::ENOEXEC) => {
            SpawnError::NotExecutable
        }
        _ => io::Error::from_raw_os_error(errno).into(),
    }
}

/// Waits for a child that is about to exit, so that it leaves no zombie.
fn reap_blocking(pid: Pid) {
    let mut status = 0;
    loop {
        // SAFETY: `status` is valid for writes; a null rusage is allowed.
        let got =
            unsafe { libc::wait4(pid.as_raw_nonzero().get(), &mut status, 0, ptr::null_mut()) };
        if got >= 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return;
        }
    }
}

/// The environment with only the last entry of each name, in the order of those entries.
fn last_of_each(env: &[(OsString, OsString)]) -> Vec<(&OsStr, &OsStr)> {
    let mut seen = HashSet::new();
    let mut out: Vec<(&OsStr, &OsStr)> = (env.iter().rev())
        .filter(|(k, _)| seen.insert(k.as_os_str()))
        .map(|(k, v)| (k.as_os_str(), v.as_os_str()))
        .collect();
    out.reverse();
    out
}

/// The program a spawn of `program` would run, found as `search` says; a name with a slash is
/// returned as given, unchecked.
pub fn resolve(program: &OsStr, search: Search) -> Result<PathBuf, SpawnError> {
    if program.as_bytes().contains(&b'/') {
        return Ok(PathBuf::from(program));
    }
    if program.is_empty() {
        return Err(SpawnError::NotFound);
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let entries: Vec<&OsStr> = match search {
        // An empty PATH has no entries, as Go's `filepath.SplitList` reads it.
        Search::NoRelativeEntries if path.is_empty() => Vec::new(),
        Search::NoRelativeEntries => (path.as_bytes().split(|&b| b == b':'))
            .map(OsStr::from_bytes)
            .collect(),
        Search::Fixed(dirs) => dirs.iter().map(OsStr::new).collect(),
    };
    for entry in entries {
        let dir = if entry.is_empty() {
            Path::new(".")
        } else {
            Path::new(entry)
        };
        let candidate = dir.join(program);
        if is_executable(&candidate) {
            if !candidate.is_absolute() {
                return Err(SpawnError::RelativePathEntry);
            }
            return Ok(candidate);
        }
    }
    Err(SpawnError::NotFound)
}

/// Whether `path` is a file, not a directory, with an execute bit set, as Go's `os/exec` checks.
pub fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| !m.is_dir() && m.permissions().mode() & 0o111 != 0)
}

/// `bytes` as a C string; one with a NUL inside cannot be passed to the child.
fn cstring(bytes: &[u8]) -> Result<CString, SpawnError> {
    CString::new(bytes).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput).into())
}

fn pointers(strings: &[CString]) -> Vec<*const c_char> {
    strings
        .iter()
        .map(|s| s.as_ptr())
        .chain([ptr::null()])
        .collect()
}

/// The highest descriptor open now, from the system's list of them; when that cannot be read,
/// the descriptor limit, at most 2^20. A descriptor another thread opens after this is
/// close-on-exec, as every descriptor coreslot opens.
fn highest_open_fd() -> RawFd {
    #[cfg(target_os = "macos")]
    const OPEN: &str = "/dev/fd";
    #[cfg(target_os = "linux")]
    const OPEN: &str = "/proc/self/fd";
    let listed = std::fs::read_dir(OPEN).map(|dir| {
        dir.filter_map(|e| e.ok()?.file_name().to_str()?.parse::<RawFd>().ok())
            .max()
            .unwrap_or(2)
    });
    listed.unwrap_or_else(|_| {
        let limit = rustix::process::getrlimit(rustix::process::Resource::Nofile).current;
        let limit = limit
            .and_then(|n| RawFd::try_from(n).ok())
            .unwrap_or(RawFd::MAX);
        limit.min(1 << 20) - 1
    })
}
