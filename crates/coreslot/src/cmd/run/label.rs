//! The label of a run that names none: the command's shape and the name of the repository it runs
//! in, such as `go test@proj`.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::ErrorKind::{Interrupted, TimedOut, WouldBlock};
use std::io::Read;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use coreslot_core::spec::Label;
use coreslot_sys::spawn::{Child, Exit, Group, Search, SpawnSpec};

/// How many words a shape has at most, the program's included.
const SHAPE_WORDS: usize = 3;
/// Programs that run the command given after their own arguments: a shape is that command's.
const LAUNCHERS: [&[u8]; 7] = [
    b"caffeinate",
    b"env",
    b"nice",
    b"nohup",
    b"stdbuf",
    b"time",
    b"timeout",
];
/// The longest `git` may take: a hung one costs the run at most this.
const GIT_DEADLINE: Duration = Duration::from_secs(2);
/// The longest one read of git's output waits before the deadline is looked at again.
const READ_WAIT: Duration = Duration::from_millis(50);
/// How often the exit of a git that has closed its output is looked for.
const POLL: Duration = Duration::from_millis(2);
/// More than any path git prints.
const GIT_MAX: usize = 64 << 10;
const SIGKILL: i32 = 9;

/// The label of a run of `argv` in the working directory: its shape, then `@` and the
/// repository's name when there is one; empty when that is no valid label.
pub fn auto(argv: &[OsString]) -> Label {
    let mut label = shape(argv);
    let dir = std::env::current_dir().ok();
    let repo = dir.and_then(|d| repo_name(&d, &git_common_dir()?));
    if let Some(repo) = repo {
        label.push(b'@');
        label.extend_from_slice(&repo);
    }
    Label::new(label).unwrap_or_else(|_| Label::new(Vec::new()).unwrap_or_else(|_| unreachable!()))
}

/// The last element of a path, as Go's `filepath.Base` takes it; the whole argument when it has
/// none.
fn base(arg: &[u8]) -> &[u8] {
    let name = Path::new(OsStr::from_bytes(arg)).file_name();
    name.map_or(arg, OsStr::as_bytes)
}

/// The command a launcher in `argv[0]` runs: from the first argument after it that neither
/// starts with a digit nor holds `=`, taken again while that command is itself a launcher. It is
/// `argv`, the launcher's own name kept, when an empty argument or one that starts with `-`
/// comes first, since an option's value cannot be told from a command, or when none follows.
fn wrapped(mut argv: &[OsString]) -> &[OsString] {
    while let Some((first, rest)) = argv.split_first()
        && LAUNCHERS.contains(&base(first.as_bytes()))
    {
        let skipped = |a: &&OsString| {
            let a = a.as_bytes();
            a.first()
                .is_some_and(|&c| c != b'-' && (c.is_ascii_digit() || a.contains(&b'=')))
        };
        let after = rest.iter().position(|a| !skipped(&a));
        let Some(at) = after.filter(|&i| rest.get(i).is_some_and(|a| !option(a))) else {
            break;
        };
        argv = rest.get(at..).unwrap_or_default();
    }
    argv
}

/// An empty argument, or one that starts with `-`.
fn option(a: &OsString) -> bool {
    a.as_bytes().first().is_none_or(|&c| c == b'-')
}

/// The base name of the program, or of the command a launcher runs, and its leading word-like
/// arguments, `SHAPE_WORDS` in all at most: it stops at the first that starts with `-` or a digit,
/// or holds `/`, `=` or `.`.
fn shape(argv: &[OsString]) -> Vec<u8> {
    let argv = wrapped(argv);
    let Some((program, args)) = argv.split_first() else {
        return Vec::new();
    };
    let wordlike = |a: &&OsString| {
        let b = a.as_bytes();
        !option(a)
            && !b.first().is_some_and(u8::is_ascii_digit)
            && !b.contains(&b'/')
            && !b.contains(&b'=')
            && !b.contains(&b'.')
    };
    let words = args.iter().take_while(wordlike).take(SHAPE_WORDS - 1);
    let words = std::iter::once(base(program.as_bytes())).chain(words.map(|a| a.as_bytes()));
    words.collect::<Vec<_>>().join(&b' ')
}

/// The name of the repository the directory `dir` belongs to, from git's common directory
/// `common`, which every worktree of a repository shares: the name of its parent when it is
/// `.git`, else its own less a `.git` suffix (a submodule's or a bare repository's).
fn repo_name(dir: &Path, common: &[u8]) -> Option<Vec<u8>> {
    let common = common.trim_ascii();
    if common.is_empty() {
        return None;
    }
    let mut path = PathBuf::new();
    for c in dir.join(OsStr::from_bytes(common)).components() {
        match c {
            Component::ParentDir => _ = path.pop(),
            Component::CurDir => {}
            c => path.push(c),
        }
    }
    let name = path.file_name()?.as_bytes();
    let name = match name {
        b".git" => path.parent()?.file_name()?.as_bytes(),
        _ => name.strip_suffix(b".git").unwrap_or(name),
    };
    Some(name.to_vec())
}

/// What `git rev-parse --git-common-dir` prints in the working directory, or `None` when it
/// cannot be run, fails, or has not ended within `GIT_DEADLINE`, when it is killed. A `git` found
/// through a relative or empty `PATH` entry is not run.
fn git_common_dir() -> Option<Vec<u8>> {
    let deadline = Instant::now() + GIT_DEADLINE;
    let (mut out, theirs) = UnixStream::pair().ok()?;
    out.set_read_timeout(Some(READ_WAIT)).ok()?;
    let null = File::options().read(true).write(true).open("/dev/null");
    let null = null.ok()?;
    let env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    let child = Child::spawn(&SpawnSpec {
        program: OsStr::new("git"),
        args: &["rev-parse".into(), "--git-common-dir".into()],
        env: &env,
        pass: &[(0, null.as_fd()), (1, theirs.as_fd()), (2, null.as_fd())],
        group: Group::Own,
        close_others: true,
        search: Search::NoRelativeEntries,
    });
    drop(theirs);
    let child = child.ok()?;
    let (mut text, mut buf, mut open) = (Vec::new(), [0u8; 4096], true);
    let exit = loop {
        if Instant::now() >= deadline || text.len() > GIT_MAX {
            let _ = child.signal_group(SIGKILL);
            let _ = child.try_reap();
            return None;
        }
        if !open {
            match child.try_reap().ok()? {
                Some((exit, _)) => break exit,
                None => std::thread::sleep(POLL),
            }
            continue;
        }
        match out.read(&mut buf) {
            Ok(0) => open = false,
            Ok(n) => text.extend_from_slice(buf.get(..n).unwrap_or_default()),
            Err(e) if matches!(e.kind(), WouldBlock | TimedOut | Interrupted) => {}
            Err(_) => open = false,
        }
    };
    (exit == Exit::Code(0)).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape_of(line: &str) -> String {
        let argv: Vec<OsString> = line
            .split(' ')
            .map(|w| w.replace('_', " ").into())
            .collect();
        String::from_utf8(shape(&argv)).unwrap()
    }

    /// The Go client's shapes. A launcher's shape is its command's, past the launcher's numbers
    /// and assignments; an option or an empty argument before the command keeps the launcher's
    /// name. Mutations: drop a name from the launchers, and its row gives that name; skip no
    /// digit, and the `timeout 10m` row gives `10m npx jest`; stop after one launcher, and the
    /// `env A=1 timeout` row gives `timeout`; match `argv[0]` rather than its base name, and the
    /// `/usr/bin/time` row gives `time make all`.
    #[test]
    fn shapes_as_go_took_them() {
        let rows = [
            ("go test ./...", "go test"),
            ("npm run test:unit", "npm run test:unit"),
            ("pytest -n 8 tests/", "pytest"),
            ("cargo build --release", "cargo build"),
            ("/usr/bin/make all check -j8", "make all check"),
            ("./gradlew build -x test", "gradlew build"),
            ("make CC=clang all", "make"),
            ("node 8080", "node"),
            ("caffeinate make", "make"),
            ("env A=1 make", "make"),
            ("nice make", "make"),
            ("nohup make", "make"),
            ("stdbuf make", "make"),
            ("time make", "make"),
            ("timeout 10m npx jest --ci", "npx jest"),
            ("env A=1 B=2 go test ./...", "go test"),
            ("env a/b=hunter2 deploy", "deploy"),
            ("timeout 10m ./scripts/x.sh", "x.sh"),
            ("env A=1 timeout 10m npm run check", "npm run check"),
            ("/usr/bin/time make all", "make all"),
            ("nice -n 10 make", "nice"),
            ("timeout -k 5 10m make", "timeout"),
            ("env -i PATH=/bin make", "env"),
            ("env -S deploy_--token_hunter2 x", "env"),
            ("time -p make", "time"),
            ("timeout --signal=KILL 10m make", "timeout"),
            ("timeout 5 /opt/a=b/run", "timeout"),
            ("env", "env"),
            ("env A=1 timeout 10m", "timeout"),
            ("sh -c go_test_./...", "sh"),
            ("python -m pytest", "python"),
        ];
        for (line, want) in rows {
            assert_eq!(shape_of(line), want, "{line}");
        }
        let empty = [OsString::from("nohup"), OsString::new(), "make".into()];
        assert_eq!(shape(&empty), b"nohup");
    }

    /// Every worktree names the repository by the parent of the common directory, a relative
    /// answer is taken from the directory git ran in, and a common directory not named `.git`
    /// names it by its own base. Mutation: name the checkout's own directory, and the worktree
    /// row gives `proj-feature`.
    #[test]
    fn repository_names() {
        let name = |dir: &str, common: &str| {
            let got = repo_name(Path::new(dir), common.as_bytes());
            got.map(|n| String::from_utf8(n).unwrap())
        };
        let rows = [
            ("/x/proj", "/x/proj/.git\n", Some("proj")),
            ("/x/proj-feature", "/x/proj/.git", Some("proj")),
            ("/x/proj/sub", "../.git", Some("proj")),
            ("/x/proj", ".git", Some("proj")),
            ("/y", "/x/super/.git/modules/lib", Some("lib")),
            ("/y", "/x/proj.git", Some("proj")),
            ("/y", "", None),
        ];
        for (dir, common, want) in rows {
            assert_eq!(name(dir, common).as_deref(), want, "{dir} {common}");
        }
    }
}
