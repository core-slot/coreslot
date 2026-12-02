//! One thread's event loop: a periodic timer, the signals coreslot relays and the exit of its
//! command. kqueue on macOS; epoll with a signalfd, a timerfd and a pidfd on Linux. The loop
//! starts no thread.

use std::io;
use std::time::{Duration, Instant};

use crate::signal::SigSet;

pub enum Event {
    Timer,
    Signal(i32),
    ChildExited,
}

pub struct EventLoop(imp::Loop);

impl EventLoop {
    /// Watches `signals` and blocks them in the calling thread, which is the process's only one,
    /// so that they arrive here instead of acting. They stay blocked when the loop is dropped;
    /// the spawn primitive gives a child the mask coreslot inherited. A signal coreslot inherited
    /// as ignored is the caller's to leave out.
    pub fn new(signals: &[i32]) -> io::Result<Self> {
        let mut set = SigSet::empty();
        for &sig in signals {
            set.add(sig)?;
        }
        let events = imp::Loop::new(signals, &set)?;
        // SAFETY: the set is initialised; a null old set is allowed.
        if unsafe { libc::sigprocmask(libc::SIG_BLOCK, set.as_raw(), std::ptr::null_mut()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(EventLoop(events))
    }

    /// A timer that fires every `every` from now; a second call replaces the period.
    pub fn arm_timer(&mut self, every: Duration) -> io::Result<()> {
        if every.is_zero() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.0.arm_timer(every)
    }

    /// Stops the timer, and drops an expiration not yet waited for; one not armed stays so.
    pub fn disarm_timer(&mut self) -> io::Result<()> {
        self.0.disarm_timer()
    }

    /// Reports once the exit of `pid`, a child of this process that is not yet reaped.
    pub fn watch_child(&mut self, pid: i32) -> io::Result<()> {
        if pid <= 0 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.0.watch_child(pid)
    }

    /// The next event, or `None` once `deadline`, measured from now, has passed; without a
    /// deadline it waits for as long as it takes. An interrupted wait resumes for the time left.
    pub fn wait(&mut self, deadline: Option<Duration>) -> io::Result<Option<Event>> {
        let end = deadline.and_then(|d| Instant::now().checked_add(d));
        loop {
            let left = end.map(|end| end.saturating_duration_since(Instant::now()));
            match self.0.wait_once(left.or(deadline)) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                got => return got,
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::io;
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::ptr;
    use std::time::Duration;

    use super::Event;
    use crate::signal::SigSet;

    const _: () = assert!(size_of::<libc::kevent>() == 32);

    pub struct Loop {
        kq: OwnedFd,
        child_gone: bool,
    }

    fn kevent(ident: usize, filter: i16, flags: u16, fflags: u32, data: isize) -> libc::kevent {
        let udata = ptr::null_mut();
        libc::kevent {
            ident,
            filter,
            flags,
            fflags,
            data,
            udata,
        }
    }

    /// `d` as a timespec, the longest one for a duration beyond its range.
    fn timespec(d: Duration) -> libc::timespec {
        // SAFETY: a zeroed timespec is a valid value (integers, and padding on some systems).
        let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
        ts.tv_sec = d.as_secs().try_into().unwrap_or(i64::MAX);
        ts.tv_nsec = d.subsec_nanos().into();
        ts
    }

    fn out_of_range<E>(_: E) -> io::Error {
        io::ErrorKind::InvalidInput.into()
    }

    impl Loop {
        pub fn new(signals: &[i32], _: &SigSet) -> io::Result<Loop> {
            let kq = rustix::event::kqueue::kqueue()?;
            // macOS has no flag to create a kqueue close-on-exec, and needs none to keep it from
            // a child: a kqueue is never inherited across fork. The flag covers exec alone.
            rustix::io::fcntl_setfd(&kq, rustix::io::FdFlags::CLOEXEC)?;
            let events = Loop {
                kq,
                child_gone: false,
            };
            for &sig in signals {
                let ident = usize::try_from(sig).map_err(out_of_range)?;
                events.change(kevent(ident, libc::EVFILT_SIGNAL, libc::EV_ADD, 0, 0))?;
            }
            Ok(events)
        }

        fn change(&self, change: libc::kevent) -> io::Result<()> {
            let (kq, none) = (self.kq.as_raw_fd(), ptr::null_mut());
            // SAFETY: one valid change and no room for events, so kevent applies it, returns at
            // once, and reports a failure through errno.
            if unsafe { libc::kevent(kq, &change, 1, none, 0, ptr::null()) } < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        pub fn arm_timer(&mut self, every: Duration) -> io::Result<()> {
            let ns = isize::try_from(every.as_nanos()).map_err(out_of_range)?;
            let timer = libc::EVFILT_TIMER;
            self.change(kevent(0, timer, libc::EV_ADD, libc::NOTE_NSECONDS, ns))
        }

        pub fn disarm_timer(&mut self) -> io::Result<()> {
            match self.change(kevent(0, libc::EVFILT_TIMER, libc::EV_DELETE, 0, 0)) {
                Err(e) if e.raw_os_error() == Some(libc::ENOENT) => Ok(()),
                deleted => deleted,
            }
        }

        pub fn watch_child(&mut self, pid: i32) -> io::Result<()> {
            let ident = usize::try_from(pid).map_err(out_of_range)?;
            let flags = libc::EV_ADD | libc::EV_ONESHOT;
            match self.change(kevent(ident, libc::EVFILT_PROC, flags, libc::NOTE_EXIT, 0)) {
                // The child has exited already and waits to be reaped.
                Err(e) if e.raw_os_error() == Some(libc::ESRCH) => {
                    self.child_gone = true;
                    Ok(())
                }
                watched => watched,
            }
        }

        pub fn wait_once(&mut self, left: Option<Duration>) -> io::Result<Option<Event>> {
            if std::mem::take(&mut self.child_gone) {
                return Ok(Some(Event::ChildExited));
            }
            let ts = left.map(timespec);
            let ts = ts.as_ref().map_or(ptr::null(), ptr::from_ref);
            let mut got = kevent(0, 0, 0, 0, 0);
            // SAFETY: no changes, room for one event in `got`, and `ts` is a valid timespec or
            // null for no limit.
            let n = unsafe { libc::kevent(self.kq.as_raw_fd(), ptr::null(), 0, &mut got, 1, ts) };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            if n == 0 {
                return Ok(None);
            }
            match got.filter {
                libc::EVFILT_TIMER => Ok(Some(Event::Timer)),
                libc::EVFILT_PROC => Ok(Some(Event::ChildExited)),
                libc::EVFILT_SIGNAL => {
                    let sig = i32::try_from(got.ident).map_err(out_of_range)?;
                    Ok(Some(Event::Signal(sig)))
                }
                _ => Err(io::ErrorKind::Interrupted.into()),
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::io;
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::time::Duration;

    use rustix::event::epoll;
    use rustix::io::Errno;
    use rustix::time::{Itimerspec, TimerfdClockId, TimerfdFlags, TimerfdTimerFlags, Timespec};

    use super::Event;
    use crate::signal::SigSet;

    const SIGNALS: u64 = 1;
    const TIMER: u64 = 2;
    const CHILD: u64 = 3;

    const _: () = assert!(size_of::<libc::signalfd_siginfo>() == 128);

    pub struct Loop {
        ep: OwnedFd,
        signals: Option<OwnedFd>,
        timer: Option<OwnedFd>,
        child: Option<OwnedFd>,
    }

    /// One read of a non-blocking descriptor the set reported ready; nothing there counts as
    /// an interruption, so the wait goes on.
    fn read(fd: Option<&OwnedFd>, buf: &mut [u8]) -> io::Result<usize> {
        let fd = fd.ok_or(io::ErrorKind::Interrupted)?;
        match rustix::io::read(fd, buf) {
            Err(Errno::AGAIN) => Err(io::ErrorKind::Interrupted.into()),
            got => Ok(got?),
        }
    }

    impl Loop {
        pub fn new(signals: &[i32], set: &SigSet) -> io::Result<Loop> {
            let ep = epoll::create(epoll::CreateFlags::CLOEXEC)?;
            let mut events = Loop {
                ep,
                signals: None,
                timer: None,
                child: None,
            };
            if !signals.is_empty() {
                let flags = libc::SFD_CLOEXEC | libc::SFD_NONBLOCK;
                // SAFETY: `set` is an initialised mask; -1 asks for a new descriptor.
                let raw = unsafe { libc::signalfd(-1, set.as_raw(), flags) };
                if raw < 0 {
                    return Err(io::Error::last_os_error());
                }
                // SAFETY: `raw` is a new descriptor that nothing else owns.
                let fd = unsafe { OwnedFd::from_raw_fd(raw) };
                events.signals = Some(events.add(fd, SIGNALS)?);
            }
            Ok(events)
        }

        fn add(&self, fd: OwnedFd, token: u64) -> io::Result<OwnedFd> {
            let data = epoll::EventData::new_u64(token);
            epoll::add(&self.ep, &fd, data, epoll::EventFlags::IN)?;
            Ok(fd)
        }

        pub fn arm_timer(&mut self, every: Duration) -> io::Result<()> {
            let period = Timespec::try_from(every).map_err(|_| io::ErrorKind::InvalidInput)?;
            if self.timer.is_none() {
                let flags = TimerfdFlags::CLOEXEC | TimerfdFlags::NONBLOCK;
                let fd = rustix::time::timerfd_create(TimerfdClockId::Monotonic, flags)?;
                self.timer = Some(self.add(fd, TIMER)?);
            }
            if let Some(timer) = &self.timer {
                let spec = Itimerspec {
                    it_interval: period,
                    it_value: period,
                };
                rustix::time::timerfd_settime(timer, TimerfdTimerFlags::empty(), &spec)?;
            }
            Ok(())
        }

        pub fn disarm_timer(&mut self) -> io::Result<()> {
            match self.timer.take() {
                Some(timer) => Ok(epoll::delete(&self.ep, &timer)?),
                None => Ok(()),
            }
        }

        /// A pidfd, created close-on-exec by the kernel; replacing an earlier one closes it,
        /// which takes it out of the set.
        pub fn watch_child(&mut self, pid: i32) -> io::Result<()> {
            let pid = rustix::process::Pid::from_raw(pid).ok_or(io::ErrorKind::InvalidInput)?;
            let fd = rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty())?;
            self.child = Some(self.add(fd, CHILD)?);
            Ok(())
        }

        pub fn wait_once(&mut self, left: Option<Duration>) -> io::Result<Option<Event>> {
            let timeout = left.map(Timespec::try_from).transpose();
            let timeout = timeout.map_err(|_| io::ErrorKind::InvalidInput)?;
            let (flags, data) = (epoll::EventFlags::empty(), epoll::EventData::new_u64(0));
            let mut ready = [epoll::Event { flags, data }];
            if epoll::wait(&self.ep, &mut ready, timeout.as_ref())? == 0 {
                return Ok(None);
            }
            let [ready] = ready;
            let data = ready.data; // a copy: the structure is packed on some architectures
            match data.u64() {
                SIGNALS => {
                    let mut info = [0u8; 128];
                    let n = read(self.signals.as_ref(), &mut info)?;
                    let [a, b, c, d, ..] = info;
                    let sig = i32::try_from(u32::from_ne_bytes([a, b, c, d]));
                    match (n == info.len(), sig) {
                        (true, Ok(sig)) => Ok(Some(Event::Signal(sig))),
                        _ => Err(io::ErrorKind::Interrupted.into()),
                    }
                }
                TIMER => {
                    read(self.timer.as_ref(), &mut [0u8; 8])?;
                    Ok(Some(Event::Timer))
                }
                CHILD => {
                    self.child = None;
                    Ok(Some(Event::ChildExited))
                }
                _ => Err(io::ErrorKind::Interrupted.into()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::Instant;

    /// The k-th event comes no earlier than k periods after arming, and events keep coming for
    /// the whole second. A wake late by more than a period folds the expirations it missed into
    /// one event, as Go's ticker drops ticks for a slow reader, so a count has no lower bound.
    #[test]
    fn a_100_ms_timer_keeps_its_schedule_for_a_second() {
        let (period, slack) = (Duration::from_millis(100), Duration::from_millis(5));
        let mut events = EventLoop::new(&[]).unwrap();
        let start = Instant::now();
        events.arm_timer(period).unwrap();
        let mut at = Vec::new();
        while let Some(left) = Duration::from_secs(1).checked_sub(start.elapsed()) {
            match events.wait(Some(left)).unwrap() {
                Some(Event::Timer) => at.push(start.elapsed()),
                None => {}
                Some(_) => panic!("an event that is not the timer"),
            }
        }
        for (k, t) in (1..).zip(&at) {
            assert!(*t + slack >= period * k, "event {k} early: {at:?}");
        }
        let last = at.last().copied().unwrap_or_default();
        assert!(last > period * 8, "the timer stopped: {at:?}");
        assert!(at.len() <= 11, "too many events: {at:?}");
    }

    /// A disarmed timer wakes no one, even with an expiration pending, and one armed again fires.
    /// Mutation: disarm nothing (the wait after the disarm counts events).
    #[test]
    fn a_disarmed_timer_wakes_no_one() {
        let (period, mut events) = (Duration::from_millis(20), EventLoop::new(&[]).unwrap());
        events.arm_timer(period).unwrap();
        assert!(matches!(
            events.wait(Some(period * 50)).unwrap(),
            Some(Event::Timer)
        ));
        std::thread::sleep(period * 2);
        events.disarm_timer().unwrap();
        let mut woken = 0;
        let start = Instant::now();
        while let Some(left) = (period * 10).checked_sub(start.elapsed()) {
            woken += usize::from(events.wait(Some(left)).unwrap().is_some());
        }
        assert_eq!(woken, 0, "events after the disarm");
        events.disarm_timer().unwrap();
        events.arm_timer(period).unwrap();
        assert!(matches!(
            events.wait(Some(period * 50)).unwrap(),
            Some(Event::Timer)
        ));
    }

    /// A child that exits while watched, and one already exited (a zombie) when the watch starts.
    #[test]
    fn a_watched_child_exit_arrives_once() {
        for (secs, before_watch) in [("0.2", 0), ("0", 300)] {
            let mut child = Command::new("sleep").arg(secs).spawn().unwrap();
            std::thread::sleep(Duration::from_millis(before_watch));
            let mut events = EventLoop::new(&[]).unwrap();
            events
                .watch_child(i32::try_from(child.id()).unwrap())
                .unwrap();
            let got = events.wait(Some(Duration::from_secs(5))).unwrap();
            assert!(matches!(got, Some(Event::ChildExited)), "sleep {secs}");
            assert!(
                events
                    .wait(Some(Duration::from_millis(200)))
                    .unwrap()
                    .is_none()
            );
            assert!(child.wait().unwrap().success());
        }
    }

    #[test]
    fn the_watched_signals_are_blocked() {
        std::thread::spawn(|| {
            let _events = EventLoop::new(&[libc::SIGUSR2]).unwrap();
            assert!(crate::signal::blocked().contains(libc::SIGUSR2));
        })
        .join()
        .unwrap();
    }
}
