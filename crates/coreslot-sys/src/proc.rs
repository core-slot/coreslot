#[cfg(target_os = "macos")]
pub use crate::proc_darwin::*;
#[cfg(target_os = "linux")]
pub use crate::proc_linux::*;

pub struct ProcEntry {
    pub pid: i32,
    pub ppid: i32,
    /// The effective uid. Only macOS's listing reads it: no reader on Linux needs it.
    #[cfg(target_os = "macos")]
    pub uid: u32,
    pub start_ns: i64,
    pub name: [u8; 32],
    pub name_len: u8,
}

pub struct ProcUsage {
    pub footprint_kib: u64,
    pub shared_kib: u64,
    pub user_ns: u64,
    pub sys_ns: u64,
    pub page_wait_ns: Option<u64>,
}

/// Sends SIGTERM to `pid`. A pid below 2 (a process group, every process, init) is refused with
/// `EINVAL` and nothing is sent; `ESRCH` and `EPERM` come back as the kernel's errors.
pub fn terminate(pid: i32) -> std::io::Result<()> {
    if pid < 2 {
        return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
    }
    // SAFETY: kill takes two integers and touches no memory of this process; `pid` is at least 2,
    // so it names one process, never a group or every process.
    match unsafe { libc::kill(pid, libc::SIGTERM) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::ffi::OsStr;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::spawn::{Child, Exit, Group, Search, SpawnSpec};

    /// SIGTERM reaches the test's own sleep, which is reaped as killed by it within 10 s; pids
    /// below 2 are refused before any call, and a pid no process has is `ESRCH`. Mutation: send
    /// SIGKILL, and the sleep is reaped killed by 9.
    #[test]
    fn terminate_sends_sigterm_to_one_process_only() {
        for pid in [-1, 0, 1] {
            let e = terminate(pid).unwrap_err();
            assert_eq!(e.raw_os_error(), Some(libc::EINVAL), "pid {pid}");
        }
        let gone = terminate(i32::MAX).unwrap_err();
        assert_eq!(gone.raw_os_error(), Some(libc::ESRCH));
        let child = Child::spawn(&SpawnSpec {
            program: OsStr::new("/bin/sleep"),
            args: &["60".into()],
            env: &[],
            pass: &[],
            group: Group::Own,
            close_others: true,
            search: Search::NoRelativeEntries,
        })
        .unwrap();
        terminate(child.pid()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let exit = loop {
            if let Some((exit, _)) = child.try_reap().unwrap() {
                break Some(exit);
            }
            if Instant::now() > deadline {
                let _ = child.signal(libc::SIGKILL);
                break None;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(exit, Some(Exit::Signal(libc::SIGTERM)));
    }
}
