#[cfg(feature = "testhooks")]
static CALLBACK: std::sync::OnceLock<fn(&'static str)> = std::sync::OnceLock::new();

#[cfg(feature = "testhooks")]
pub fn set(f: fn(&'static str)) {
    let _ = CALLBACK.set(f);
}

#[cfg(feature = "testhooks")]
pub fn point(name: &'static str) {
    if let Some(f) = CALLBACK.get() {
        f(name);
    }
}

#[cfg(not(feature = "testhooks"))]
#[inline(always)]
pub fn point(_name: &'static str) {}

/// Makes `cmd` start as the leader of a session of its own on a new pseudo-terminal: its stdin is
/// the terminal, which is its controlling one, and its process group is the terminal's foreground
/// one, as a command typed at a shell is. It returns the terminal's master, which keeps the
/// terminal open: dropping it hangs the terminal up.
#[cfg(feature = "testhooks")]
pub fn on_new_terminal(cmd: &mut std::process::Command) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt, process::CommandExt};
    let err = std::io::Error::last_os_error;
    // SAFETY: posix_openpt takes flags alone.
    let master = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
    if master < 0 {
        return Err(err());
    }
    // SAFETY: the descriptor was just opened, and nothing else owns it.
    let master = unsafe { OwnedFd::from_raw_fd(master) };
    let fd = master.as_raw_fd();
    // SAFETY: grantpt and unlockpt take the open master; ptsname returns a C string in a static
    // buffer, copied at once, and nothing else in coreslot calls it.
    let name = unsafe {
        if libc::grantpt(fd) != 0 || libc::unlockpt(fd) != 0 {
            return Err(err());
        }
        let name = libc::ptsname(fd);
        if name.is_null() {
            return Err(err());
        }
        std::ffi::CStr::from_ptr(name).to_owned()
    };
    let path = std::ffi::OsStr::from_bytes(name.to_bytes());
    let mut open = std::fs::OpenOptions::new();
    let terminal = open
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(path)?;
    cmd.stdin(terminal);
    // SAFETY: the closure runs in the child between fork and exec, its stdin already the
    // terminal, and makes only async-signal-safe calls.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0
                || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0
                || libc::tcsetpgrp(0, libc::getpid()) < 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        })
    };
    Ok(master)
}

#[cfg(all(test, feature = "testhooks"))]
mod tests {
    use std::sync::Mutex;

    static REACHED: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

    fn record(name: &'static str) {
        REACHED.lock().unwrap_or_else(|e| e.into_inner()).push(name);
    }

    #[test]
    fn a_point_reaches_the_callback() {
        super::set(record);
        super::point("reap.after-wait");
        let reached = REACHED.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(*reached, ["reap.after-wait"]);
    }
}
