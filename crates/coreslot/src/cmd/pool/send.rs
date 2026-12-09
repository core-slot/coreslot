//! The granted run sent: its snapshot and pack, then the command's output and verdict.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, BufRead, Read, Seek, Write};
use std::os::fd::AsFd;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use coreslot_core::config;
use coreslot_core::spec::{PoolName, Untrusted};
use coreslot_core::wire::escape::escape_human;
use coreslot_sys::spawn::{Captured, Exit, Input, Output, capture};
use serde::Deserialize;

use super::caller::ssh_command;
use super::corner::fnv1a;
use super::wire::{LINE_MAX, OfferRequest, nonce, valid_commit};
use crate::cmd::run::label::repo_name;
use crate::exit::{ExitStatus, Io};

/// The longest the sendability check's `git` may take, in all.
const GIT_DEADLINE: Duration = Duration::from_secs(2);
/// The longest one `git` building a snapshot or a pack may take.
const BUILD_DEADLINE: Duration = Duration::from_secs(600);
/// More than any line git prints here.
const GIT_MAX: usize = 64 << 10;
/// The secret-looking names a snapshot leaves out, at any depth.
const SECRETS: [&str; 7] = [
    ".env*", ".npmrc", ".netrc", "*.pem", "*.key", "id_*", "*.p12",
];
/// A file this old in `out/` is a killed run's.
const STALE: Duration = Duration::from_secs(3600);
/// The snapshot's identity and date: one tree on one `HEAD` is one commit.
const IDENTITY: [(&str, &str); 6] = [
    ("GIT_AUTHOR_NAME", "coreslot"),
    ("GIT_AUTHOR_EMAIL", "coreslot@localhost"),
    ("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z"),
    ("GIT_COMMITTER_NAME", "coreslot"),
    ("GIT_COMMITTER_EMAIL", "coreslot@localhost"),
    ("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z"),
];

/// The caller's working tree as a commit on top of its `HEAD`, the directory's prefix in it, and
/// the untracked files it left here.
pub struct Snapshot {
    pub commit: String,
    #[allow(dead_code)] // `go` sends it.
    pub subdir: String,
    pub left_out: Vec<String>,
}

/// Why a run cannot go to another machine, which it says once before it stays here.
#[derive(Clone, Copy, Debug)]
pub struct NotSendable(pub &'static str);

/// The repository id of the work tree at `dir`, and `dir`'s prefix in it: the repository's name
/// in the pool name grammar, `-`, and the first 12 hex of its oldest root commit, which linked
/// worktrees share. A tree another machine could not rebuild without credentials or history is
/// not sendable: outside a work tree, shallow, an unborn `HEAD`, submodules or LFS at the top.
pub fn repo_id(dir: &Path) -> Result<(String, String), NotSendable> {
    let end = Instant::now() + GIT_DEADLINE;
    let flags = [
        "--is-shallow-repository",
        "--show-toplevel",
        "--show-prefix",
        "--git-common-dir",
    ];
    let parsed = git(
        dir,
        &[&["rev-parse"][..], &flags, &["--verify", "HEAD"]].concat(),
        end,
    );
    let parsed = parsed.ok_or(NotSendable("not in a git work tree with a commit"))?;
    let [shallow, top, prefix, common, _head] = parsed.lines().collect::<Vec<_>>()[..] else {
        return Err(NotSendable("not in a git work tree with a commit"));
    };
    if shallow != "false" {
        return Err(NotSendable("a shallow repository"));
    }
    let top = Path::new(top);
    if top.join(".gitmodules").exists() {
        return Err(NotSendable("submodules at the top of the repository"));
    }
    let attributes = std::fs::read_to_string(top.join(".gitattributes")).unwrap_or_default();
    if attributes.contains("filter=lfs") {
        return Err(NotSendable("an LFS filter at the top of the repository"));
    }
    let roots = git(dir, &["rev-list", "--max-parents=0", "HEAD"], end);
    let root = roots
        .as_deref()
        .and_then(|r| r.lines().last())
        .and_then(|r| r.get(..12));
    let root = root.ok_or(NotSendable("its history cannot be read"))?;
    let name = repo_name(dir, common.as_bytes()).unwrap_or_default();
    let name = String::from_utf8_lossy(&name).to_ascii_lowercase();
    let keep = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '-';
    let name: String = name
        .chars()
        .map(|c| if keep(c) { c } else { '-' })
        .collect();
    // A pool name starts with a letter or a digit, and the id is at most 63 bytes.
    let name: String = name
        .trim_start_matches(['.', '-'])
        .chars()
        .take(50)
        .collect();
    let id = if name.is_empty() {
        root.to_owned()
    } else {
        format!("{name}-{root}")
    };
    Ok((id, prefix.to_owned()))
}

/// The working tree at `dir` as a commit on `HEAD`, built through a copy of the index in
/// `corner/out/`, removed after; ignored files and the secret-looking names stay here. The user's
/// index, stash and `HEAD` are untouched. Not sendable as [`repo_id`] says, or when git fails.
pub fn snapshot(dir: &Path, corner: &Path) -> Result<Snapshot, NotSendable> {
    let (_, subdir) = repo_id(dir)?;
    let failed = NotSendable("its snapshot could not be made");
    let end = Instant::now() + BUILD_DEADLINE;
    let real = git(dir, &["rev-parse", "--git-path", "index"], end).ok_or(failed)?;
    let out = out_dir(corner).map_err(|_| failed)?;
    let index = out.join(format!("{}.index", std::process::id()));
    if let Err(e) = fs::copy(dir.join(real.trim_end()), &index) {
        // Without an index yet, `add` starts from none.
        (e.kind() == io::ErrorKind::NotFound)
            .then_some(())
            .ok_or(failed)?;
    }
    let env = [("GIT_INDEX_FILE", index.as_os_str())];
    // Secret-name filter: warns, never refuses; adversary, an honest unignored secret file;
    // anchor, this temporary index; a committed secret passes it.
    let names = SECRETS.map(|name| format!(":(top,glob)**/{name}"));
    let excludes = SECRETS.map(|name| format!(":(top,exclude,glob)**/{name}"));
    let add = [
        &["add", "-A", "--", ":/"][..],
        &excludes.each_ref().map(String::as_str),
    ];
    let others = "ls-files -z --others --exclude-standard --full-name --";
    let others: Vec<_> = others.split(' ').collect();
    let others = [&others[..], &names.each_ref().map(String::as_str)];
    let built = git_with(dir, &add.concat(), &env, end)
        .and_then(|_| git_with(dir, &others.concat(), &env, end))
        .zip(git_with(dir, &["write-tree"], &env, end));
    let _ = fs::remove_file(&index);
    let (left_out, tree) = built.ok_or(failed)?;
    let identity = IDENTITY.map(|(name, value)| (name, OsStr::new(value)));
    let args = format!(
        "commit-tree --no-gpg-sign {} -p HEAD -m coreslot",
        tree.trim_end()
    );
    let args: Vec<_> = args.split(' ').collect();
    let commit = git_with(dir, &args, &identity, end).ok_or(failed)?;
    Ok(Snapshot {
        commit: commit.trim_end().to_owned(),
        subdir,
        left_out: left_out.split_terminator('\0').map(String::from).collect(),
    })
}

/// A thin pack of `commit` without what the `bases` this repository has hold, in an unlinked
/// file in `corner/out/`, at its start, and its length: 0 when `commit` is a base.
pub fn pack(dir: &Path, corner: &Path, commit: &str, bases: &[String]) -> io::Result<(File, u64)> {
    let mut file = unlinked(&out_dir(corner)?)?;
    if bases.iter().any(|b| b == commit) {
        return Ok((file, 0));
    }
    let end = Instant::now() + BUILD_DEADLINE;
    // Peer to home: a base that is no commit id never reaches git as an option.
    let known = bases.iter().filter(|b| valid_commit(b));
    let known =
        known.filter(|b| git(dir, &["cat-file", "-e", &format!("{b}^{{commit}}")], end).is_some());
    let revs: String = known.map(|b| format!("^{b}\n")).collect();
    let revs = format!("{commit}\n{revs}");
    let args = ["pack-objects", "--revs", "--thin", "--stdout", "-q"];
    let (input, output) = (Input::Bytes(revs.as_bytes()), Output::Fd(file.as_fd()));
    let out = run_git(dir, &args, &[], (input, output), end)?;
    if out.exit != Exit::Code(0) {
        return Err(io::Error::other(
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ));
    }
    let n = file.stream_position()?;
    file.rewind()?;
    Ok((file, n))
}

/// The `prepare` key of the label of `class` in the work tree at `dir`: 64 hex of the class and
/// the blob ids `git hash-object` gives `files`, paths from the top, as the working tree has
/// them; four 64-bit FNV-1a lanes, each started with its number.
pub fn prepare_key(dir: &Path, class: &str, files: &[String]) -> io::Result<String> {
    let end = Instant::now() + GIT_DEADLINE;
    let failed = || io::Error::other("git hash-object failed");
    let up = git(dir, &["rev-parse", "--show-cdup"], end).ok_or_else(failed)?;
    let args = [
        &["hash-object", "--"][..],
        &files.iter().map(String::as_str).collect::<Vec<_>>(),
    ];
    let ids = git(&dir.join(up.trim_end()), &args.concat(), end).ok_or_else(failed)?;
    let text = format!("{class}\n{ids}");
    let lane = |i: u8| fnv1a([i].iter().chain(text.as_bytes()));
    Ok((0..4).map(|i| format!("{:016x}", lane(i))).collect())
}

/// What a stage child reads on its stdin.
#[derive(Deserialize)]
struct Stage {
    host: String,
    request: OfferRequest,
    bases: Vec<String>,
}

/// `coreslot pool-stage` (hidden): reads one line `{host, request, bases}`, takes a snapshot of
/// its working directory and ships the request, `pack <commit> <n>` and the thin pack from one
/// unlinked file in `pool/out/` as ssh's stdin, its stdout and stderr nowhere. Its status is
/// ssh's; one that cannot ship says why on stderr, 70.
pub fn stage_main(io: &mut Io) -> ExitStatus {
    match stage(io) {
        Ok(Exit::Code(code)) => ExitStatus::Child(code),
        Ok(Exit::Signal(sig)) => ExitStatus::ChildSignal(sig),
        Err(e) => {
            let said = io.err(&format!("coreslot: pool-stage: {e}"));
            said.map_or_else(|s| s, |()| ExitStatus::Internal)
        }
    }
}

fn stage(io: &mut Io) -> Result<Exit, String> {
    let mut line = Vec::new();
    let mut stdin = io::stdin().lock().take(LINE_MAX as u64);
    stdin
        .read_until(b'\n', &mut line)
        .map_err(|e| e.to_string())?;
    let Stage {
        host,
        mut request,
        bases,
    } = serde_json::from_slice(&line).map_err(|e| e.to_string())?;
    let host = PoolName::new(&host).ok_or("the host is no pool name")?;
    let corner = config::paths()
        .map_err(|_| "no state directory")?
        .state_dir
        .join("pool");
    let dir = std::env::current_dir().map_err(|e| e.to_string())?;
    let snap = snapshot(&dir, &corner).map_err(|e| e.0)?;
    if !snap.left_out.is_empty() {
        let line = format!(
            "coreslot: left on this machine: {}",
            snap.left_out.join(", ")
        );
        let line = escape_human(&Untrusted::new(line.into_bytes()));
        let _ = io.err(&line);
    }
    let shipped = (|| {
        let (mut pack, n) = pack(&dir, &corner, &snap.commit, &bases)?;
        (request.nonce, request.stage) = (nonce(), true);
        let mut file = unlinked(&out_dir(&corner)?)?;
        serde_json::to_writer(&mut file, &request)?;
        write!(file, "\npack {} {n}\n", snap.commit)?;
        io::copy(&mut pack, &mut file)?;
        file.rewind()?;
        let env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
        let (program, args, env) = ssh_command(host.as_str(), &env);
        let null = File::options().write(true).open("/dev/null")?;
        let input = Input::Fd(file.as_fd());
        capture(
            &program,
            &args,
            &env,
            input,
            Output::Fd(null.as_fd()),
            Duration::MAX,
            0,
        )
    })();
    shipped.map(|out| out.exit).map_err(|e| e.to_string())
}

/// `corner/out/`, made when absent, every file in it older than an hour removed first.
fn out_dir(corner: &Path) -> io::Result<std::path::PathBuf> {
    let out = corner.join("out");
    fs::create_dir_all(&out)?;
    let now = SystemTime::now();
    for entry in fs::read_dir(&out)?.flatten() {
        let modified = entry.metadata().and_then(|m| m.modified()).unwrap_or(now);
        if now.duration_since(modified).unwrap_or_default() > STALE {
            let _ = fs::remove_file(entry.path());
        }
    }
    Ok(out)
}

/// A new file in `out`, removed from it at once: a killed run leaves nothing.
fn unlinked(out: &Path) -> io::Result<File> {
    let path = out.join(nonce());
    let file = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)?;
    fs::remove_file(&path)?;
    Ok(file)
}

/// What `git -C dir ARGS` prints, when it ends with 0 before `end`; a `git` found through a
/// relative or empty `PATH` entry is not run.
fn git(dir: &Path, args: &[&str], end: Instant) -> Option<String> {
    git_with(dir, args, &[], end)
}

/// [`git`] with `env` added to this process's environment.
fn git_with(dir: &Path, args: &[&str], env: &[(&str, &OsStr)], end: Instant) -> Option<String> {
    let out = run_git(dir, args, env, (Input::Null, Output::Captured), end).ok();
    let out = out.filter(|o| o.exit == Exit::Code(0))?;
    String::from_utf8(out.stdout).ok()
}

/// `git -C dir ARGS` to its end or `end`, with `env` added to this process's environment.
fn run_git(
    dir: &Path,
    args: &[&str],
    env: &[(&str, &OsStr)],
    (input, output): (Input<'_>, Output<'_>),
    end: Instant,
) -> io::Result<Captured> {
    let mut argv: Vec<OsString> = vec!["-C".into(), dir.into()];
    argv.extend(args.iter().map(OsString::from));
    let mut all: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    all.extend(env.iter().map(|(n, v)| (n.into(), v.into())));
    let left = end.saturating_duration_since(Instant::now());
    capture(OsStr::new("git"), &argv, &all, input, output, left, GIT_MAX)
}
