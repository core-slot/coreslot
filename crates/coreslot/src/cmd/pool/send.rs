//! The granted run sent: its snapshot and pack, then the command's output and verdict.

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::time::{Duration, Instant};

use coreslot_sys::spawn::{Exit, Input, Output, capture};

use crate::cmd::run::label::repo_name;

/// The longest the sendability check's `git` may take, in all.
const GIT_DEADLINE: Duration = Duration::from_secs(2);
/// More than any line git prints here.
const GIT_MAX: usize = 64 << 10;

/// Why a run cannot go to another machine, which it says once before it stays here.
#[derive(Debug)]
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

/// What `git -C dir ARGS` prints, when it ends with 0 before `end`; a `git` found through a
/// relative or empty `PATH` entry is not run.
fn git(dir: &Path, args: &[&str], end: Instant) -> Option<String> {
    let mut argv: Vec<OsString> = vec!["-C".into(), dir.into()];
    argv.extend(args.iter().map(OsString::from));
    let env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    let left = end.saturating_duration_since(Instant::now());
    let out = capture(
        OsStr::new("git"),
        &argv,
        &env,
        Input::Null,
        Output::Captured,
        left,
        GIT_MAX,
    );
    let out = out.ok().filter(|o| o.exit == Exit::Code(0))?;
    String::from_utf8(out.stdout).ok()
}
