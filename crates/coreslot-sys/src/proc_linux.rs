//! The process table and per-process usage on Linux, from `/proc` read as bytes: a process whose
//! name is not UTF-8 still counts.

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;

use crate::proc::{ProcEntry, ProcUsage};

/// The unit of the times in `/proc/<pid>/stat`, in ns: a clock tick of 1/100 s (`USER_HZ`, which
/// the kernel's interface fixes at 100).
const NS_PER_TICK: u64 = 10_000_000;

#[derive(Default)]
pub struct ProcTable {
    entries: Vec<ProcEntry>,
    buf: Vec<u8>,
}

impl ProcTable {
    pub fn new() -> Self {
        Self::default()
    }

    /// Lists every process of `/proc`: its parent, its start time in ns since the epoch (its ticks
    /// after boot plus `btime` of `/proc/stat`) and its name. A process that ends between the
    /// listing and the read of its `stat` is left out, never listed with zeros.
    pub fn refresh(&mut self) -> io::Result<&[ProcEntry]> {
        self.entries.clear();
        let len = read_into(File::open("/proc/stat")?, &mut self.buf)?;
        let btime = boot_time(self.buf.get(..len).unwrap_or_default())
            .ok_or_else(|| invalid("/proc/stat: no btime"))?;
        for ent in fs::read_dir("/proc")? {
            let Some(pid) = parse_num::<i32>(ent?.file_name().as_bytes()) else {
                continue;
            };
            if let Some(entry) = self.entry(pid, btime) {
                self.entries.push(entry);
            }
        }
        Ok(&self.entries)
    }

    /// One process's entry, or None when its `stat` cannot be read or parsed. Its path is written
    /// on the stack: "/proc/", at most 11 bytes of pid and "/stat" fit in 24.
    fn entry(&mut self, pid: i32, btime: i64) -> Option<ProcEntry> {
        let mut path = io::Cursor::new([0u8; 24]);
        write!(path, "/proc/{pid}/stat").ok()?;
        let end = usize::try_from(path.position()).ok()?;
        let path = OsStr::from_bytes(path.get_ref().get(..end)?);
        let len = read_into(File::open(path).ok()?, &mut self.buf).ok()?;
        let stat = parse_stat(self.buf.get(..len)?)?;
        let after_boot = i64::try_from(stat.start_ticks.checked_mul(NS_PER_TICK)?).ok()?;
        let start_ns = btime.checked_mul(1_000_000_000)?.checked_add(after_boot)?;
        let mut name = [0u8; 32];
        for (to, &from) in name.iter_mut().zip(stat.name) {
            *to = from;
        }
        let name_len = u8::try_from(stat.name.len().min(name.len())).ok()?;
        Some(ProcEntry {
            pid,
            ppid: stat.ppid,
            start_ns,
            name,
            name_len,
        })
    }
}

/// Reads `pid`'s usage from `/proc/<pid>/status` and `stat`: its footprint is `RssAnon + VmSwap`,
/// its shared memory `RssShmem`, its times those of `stat`; Linux has no page wait. A read that
/// fails (the process ended, or another user's process is out of reach) is an error, never zeros.
pub fn proc_usage(pid: i32) -> io::Result<ProcUsage> {
    let status = fs::read(format!("/proc/{pid}/status"))?;
    let stat = fs::read(format!("/proc/{pid}/stat"))?;
    usage_from(&status, &stat).ok_or_else(|| {
        invalid(&format!(
            "/proc/{pid}: no RssAnon in status, or a stat without times"
        ))
    })
}

/// Linux has no such call here: the executable's path is not read.
pub fn proc_path(_pid: i32, _buf: &mut [u8]) -> io::Result<Option<usize>> {
    Ok(None)
}

/// Linux has no coalitions.
pub fn proc_coalition(_pid: i32) -> io::Result<Option<u64>> {
    Ok(None)
}

/// A client's socket names no peer off macOS: never found.
pub fn holds_unix_socket_to(_pid: i32, _basename: &[u8]) -> io::Result<bool> {
    Ok(false)
}

/// Raises this process's `oom_score_adj` to `to`, which the commands it starts inherit: the
/// kernel's OOM kill then prefers them to the desktop. A score already at `to` or above stays, so
/// a higher one is never lowered. A score it cannot write is an error the caller may ignore.
pub fn raise_oom_score_adj(to: i32) -> io::Result<()> {
    const PATH: &str = "/proc/self/oom_score_adj";
    if let Ok(now) = fs::read(PATH)
        && parse_num::<i32>(now.trim_ascii()).is_some_and(|n| n >= to)
    {
        return Ok(());
    }
    OpenOptions::new()
        .write(true)
        .open(PATH)?
        .write_all(to.to_string().as_bytes())
}

/// What the listing and the usage take from one `/proc/<pid>/stat`.
struct Stat<'a> {
    name: &'a [u8],
    ppid: i32,
    utime: u64,
    stime: u64,
    start_ticks: u64,
}

/// Reads one `/proc/<pid>/stat` line: the name between the first `(` and the last `)` (a name may
/// hold either, and spaces), then the fields after it, which proc(5) numbers from 3: the parent
/// is field 4, the user and system ticks 14 and 15, the start in ticks after boot 22.
fn parse_stat(line: &[u8]) -> Option<Stat<'_>> {
    let end = line.iter().rposition(|&b| b == b')')?;
    let head = line.get(..end)?;
    let name = head.get(head.iter().position(|&b| b == b'(')? + 1..)?;
    let mut f = fields(line.get(end + 1..)?);
    let ppid = parse_num(f.nth(1)?)?;
    let utime = parse_num(f.nth(9)?)?;
    let stime = parse_num(f.next()?)?;
    let start_ticks = parse_num(f.nth(6)?)?;
    Some(Stat {
        name,
        ppid,
        utime,
        stime,
        start_ticks,
    })
}

/// A process's usage from the text of its `status` and `stat`; None without `RssAnon` (a kernel
/// thread or a zombie has no memory of its own) or without the times.
fn usage_from(status: &[u8], stat: &[u8]) -> Option<ProcUsage> {
    let anon = kib_field(status, b"RssAnon")?;
    let swap = kib_field(status, b"VmSwap").unwrap_or(0);
    let stat = parse_stat(stat)?;
    Some(ProcUsage {
        footprint_kib: anon.saturating_add(swap),
        shared_kib: kib_field(status, b"RssShmem").unwrap_or(0),
        user_ns: stat.utime.saturating_mul(NS_PER_TICK),
        sys_ns: stat.stime.saturating_mul(NS_PER_TICK),
        page_wait_ns: None,
    })
}

/// The boot time of `/proc/stat`'s text, in whole seconds since the epoch: its `btime` line.
fn boot_time(stat: &[u8]) -> Option<i64> {
    lines(stat)
        .find_map(|l| l.strip_prefix(b"btime "))
        .and_then(|v| parse_num(v.trim_ascii()))
}

/// The value of `key`, in KiB, in the text of `/proc/meminfo` or `/proc/<pid>/status`: its line is
/// `key:` then the number and `kB`. None when the key is missing or its line has another form.
pub(crate) fn kib_field(text: &[u8], key: &[u8]) -> Option<u64> {
    let rest = lines(text).find_map(|l| l.strip_prefix(key)?.strip_prefix(b":"))?;
    let mut f = fields(rest);
    match (f.next(), f.next(), f.next()) {
        (Some(n), Some(b"kB"), None) => parse_num(n),
        _ => None,
    }
}

pub(crate) fn lines(text: &[u8]) -> impl Iterator<Item = &[u8]> {
    text.split(|&b| b == b'\n')
}

/// The fields of `text` separated by ASCII white space.
pub(crate) fn fields(text: &[u8]) -> impl Iterator<Item = &[u8]> {
    text.split(u8::is_ascii_whitespace)
        .filter(|f| !f.is_empty())
}

pub(crate) fn parse_num<T: std::str::FromStr>(digits: &[u8]) -> Option<T> {
    std::str::from_utf8(digits).ok()?.parse().ok()
}

pub(crate) fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

/// Reads all of `file` into the front of `buf` and returns its length. `buf` is kept whole from
/// one file to the next and doubles when a file fills it, so a file that fits takes one read and
/// the read that finds its end. There is no size hint, which would cost a `statx` and an `lseek`.
fn read_into(mut file: File, buf: &mut Vec<u8>) -> io::Result<usize> {
    let mut len = 0;
    loop {
        if len == buf.len() {
            buf.resize(len.saturating_mul(2).max(1024), 0);
        }
        match file.read(buf.get_mut(len..).unwrap_or_default()) {
            Ok(0) => return Ok(len),
            Ok(n) => len += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    // Fields from 3: state, parent 7, ..., user 250 and system 31 ticks (14, 15), start 1234 (22).
    const STAT: &[u8] = b"42 (a) (b c) S 7 42 42 0 -1 4194560 120 0 0 0 250 31 0 0 20 0 1 0 1234 \
        9000000 300 18446744073709551615 1 1 0 0 0 0 0 0 0 0 0 0 17 3 0 0 0 0 0\n";

    const STATUS: &[u8] =
        b"Name:\tx\nState:\tS (sleeping)\nVmRSS:\t   70000 kB\nRssAnon:\t   65600 kB\n\
        RssFile:\t    4000 kB\nRssShmem:\t     400 kB\nVmSwap:\t    1024 kB\n";

    // A name may hold spaces and either parenthesis, so the fields start after the last ')'.
    // Mutation: split at the first ')' → the name is cut short and the fields shift, red.
    #[test]
    fn stat_is_split_at_the_last_parenthesis() {
        let s = parse_stat(STAT).expect("the fixture parses");
        assert_eq!(
            (s.name, s.ppid, s.utime, s.stime, s.start_ticks),
            (&b"a) (b c"[..], 7, 250, 31, 1234)
        );
        assert!(parse_stat(b"42 no name").is_none());
        assert!(parse_stat(b"42 (short) S 7\n").is_none());
    }

    // Mutation: read VmRSS for RssAnon → 71024, red.
    #[test]
    fn usage_is_anonymous_memory_plus_swap() {
        let u = usage_from(STATUS, STAT).expect("the fixtures parse");
        assert_eq!(
            (
                u.footprint_kib,
                u.shared_kib,
                u.user_ns,
                u.sys_ns,
                u.page_wait_ns
            ),
            (66_624, 400, 2_500_000_000, 310_000_000, None)
        );
        assert!(usage_from(b"Name:\tkthreadd\n", STAT).is_none());
        assert_eq!(kib_field(b"RssAnon:\t12 MB\n", b"RssAnon"), None);
        assert_eq!(
            kib_field(b"RssAnonX:\t12 kB\nRssAnon:\t5 kB\n", b"RssAnon"),
            Some(5)
        );
        assert_eq!(
            boot_time(b"cpu  1 2 3\nbtime 1700000000\nprocesses 9\n"),
            Some(1_700_000_000)
        );
    }

    fn wall_ns() -> i64 {
        let since = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("after the epoch");
        i64::try_from(since.as_nanos()).expect("fits")
    }

    // Mutation: read /proc/<pid>/stat with read_to_string → the child's name is not UTF-8, its
    // entry is skipped, red.
    #[test]
    fn a_child_named_with_an_invalid_byte_is_listed() {
        let dir = std::env::temp_dir().join(format!("coreslot-sys-name-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("makes the directory");
        let link = dir.join(OsStr::from_bytes(b"\xffsh"));
        std::os::unix::fs::symlink("/bin/sh", &link).expect("links /bin/sh");
        let spawned = wall_ns();
        let mut child = Command::new(&link)
            .args(["-c", "read x"])
            .stdin(Stdio::piped())
            .spawn()
            .expect("spawns");
        let pid = i32::try_from(child.id()).expect("a pid");
        let me = i32::try_from(std::process::id()).expect("a pid");
        let mut table = ProcTable::new();
        let listed = table.refresh().map(|l| {
            let find = |pid| l.iter().find(|e| e.pid == pid);
            let named = |e: &ProcEntry| e.name.get(..usize::from(e.name_len)).map(<[u8]>::to_vec);
            (
                find(pid).map(|e| (e.ppid, named(e), e.start_ns)),
                find(me).map(|e| e.ppid),
                find(1).is_some(),
            )
        });
        drop(child.stdin.take());
        let _ = child.wait();
        let _ = fs::remove_dir_all(&dir);
        let (child_entry, my_parent, init) = listed.expect("lists");
        let (ppid, name, start_ns) = child_entry.expect("the child is listed");
        assert_eq!((ppid, name.as_deref()), (me, Some(&b"\xffsh"[..])));
        // btime is whole seconds, so a start may read up to a second early.
        assert!(
            (start_ns - spawned).abs() < 2_000_000_000,
            "start {start_ns}, spawned {spawned}"
        );
        let parent = i32::try_from(std::os::unix::process::parent_id()).expect("a pid");
        assert_eq!(my_parent, Some(parent));
        assert!(init, "pid 1, root's process, is not listed");
    }

    // A file longer than the buffer is read whole, then a short one into the same buffer reads its
    // own length; two listings read this process and its parent as a whole read of each `stat`
    // does, field by field. Mutations: stop at the first read, and the long file is cut at 1024
    // bytes; return the buffer's length, not the bytes read, and the short one reads 4096.
    #[test]
    fn the_listing_reads_each_stat_whole() {
        let path = std::env::temp_dir().join(format!("coreslot-sys-read-{}", std::process::id()));
        let long: Vec<u8> = (0..3000u32).map(|i| b'a' + (i % 26) as u8).collect();
        let mut buf = Vec::new();
        let mut read = |text: &[u8]| {
            fs::write(&path, text).expect("writes");
            let len = read_into(File::open(&path).expect("opens"), &mut buf).expect("reads");
            buf.get(..len).map(<[u8]>::to_vec)
        };
        let got = (read(&long), read(b"short\n"));
        let _ = fs::remove_file(&path);
        assert_eq!(got, (Some(long), Some(b"short\n".to_vec())));
        let btime = boot_time(&fs::read("/proc/stat").expect("reads")).expect("a btime");
        let want = |pid: i32| {
            let text = fs::read(format!("/proc/{pid}/stat")).expect("reads");
            let s = parse_stat(&text).expect("parses");
            let after = i64::try_from(s.start_ticks * NS_PER_TICK).expect("fits");
            let name: Vec<u8> = s.name.iter().take(32).copied().collect();
            Some((s.ppid, btime * 1_000_000_000 + after, name))
        };
        let me = i32::try_from(std::process::id()).expect("a pid");
        let parent = i32::try_from(std::os::unix::process::parent_id()).expect("a pid");
        let mut table = ProcTable::new();
        for _ in 0..2 {
            let listed = table.refresh().expect("lists");
            for pid in [me, parent] {
                let got = listed.iter().find(|e| e.pid == pid).map(|e| {
                    let name = e.name.get(..usize::from(e.name_len)).expect("in bounds");
                    (e.ppid, e.start_ns, name.to_vec())
                });
                assert_eq!(got, want(pid), "pid {pid}");
            }
        }
    }

    const TOUCH: &str = "CORESLOT_SYS_TEST_TOUCH";

    #[test]
    #[ignore = "a helper that a_child_that_touches_64_mib_shows_it starts in a child process"]
    fn touch_64_mib_and_wait() {
        if std::env::var_os(TOUCH).is_none() {
            return;
        }
        let mut block = vec![0u8; 64 << 20];
        for b in block.iter_mut().step_by(4096) {
            *b = 1;
        }
        println!("touched");
        let _ = io::stdin().read(&mut [0u8; 1]);
        std::hint::black_box(&block);
    }

    // Mutation: read RssFile for RssAnon → a few MiB, red.
    #[test]
    fn a_child_that_touches_64_mib_shows_it() {
        let mut child = Command::new(std::env::current_exe().expect("the test binary"))
            .args([
                "--exact",
                "proc_linux::tests::touch_64_mib_and_wait",
                "--ignored",
                "--nocapture",
            ])
            .env(TOUCH, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawns");
        // The reader lives until the child ends: its test harness still writes its summary.
        let mut out = BufReader::new(child.stdout.take().expect("its output"));
        let touched = out
            .by_ref()
            .lines()
            .any(|l| l.is_ok_and(|l| l == "touched"));
        let usage = proc_usage(i32::try_from(child.id()).expect("a pid"));
        drop(child.stdin.take());
        let _ = out.read_to_end(&mut Vec::new());
        let status = child.wait().expect("waits for the child");
        assert!(touched, "the child never said it touched its memory");
        assert!(status.success(), "the child failed: {status}");
        let kib = usage.expect("reads the child's usage").footprint_kib;
        assert!(kib >= 64 << 10, "footprint {kib} KiB, want at least 64 MiB");
    }

    #[test]
    fn the_usage_of_a_reaped_process_is_an_error() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .expect("spawns");
        let pid = i32::try_from(child.id()).expect("a pid");
        child.wait().expect("reaps");
        assert!(proc_usage(pid).is_err());
    }

    // Mutation: drop the check of the score already set → the second call lowers it, red.
    #[test]
    fn the_oom_score_is_raised_and_never_lowered() {
        let read = || {
            parse_num::<i32>(
                fs::read("/proc/self/oom_score_adj")
                    .expect("reads")
                    .trim_ascii(),
            )
        };
        let now = read().expect("a score");
        if now >= 1000 {
            return;
        }
        raise_oom_score_adj(now + 1).expect("raises");
        assert_eq!(read(), Some(now + 1));
        raise_oom_score_adj(now).expect("leaves a higher score");
        assert_eq!(read(), Some(now + 1));
    }
}
