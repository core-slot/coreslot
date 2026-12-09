//! A peer's corner of the state directory: the repositories sent to it, their workspaces, and the
//! run directories of its sessions, all under `<state>/pool/`.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read, Seek};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use coreslot_core::spec::PoolName;
use coreslot_sys::fs::try_lock_exclusive;
use coreslot_sys::spawn::{Exit, Input, Output, capture};

use super::wire::{nonce, valid_commit, valid_key};

const DAY: u64 = 86_400;
/// Unused this long, a workspace is removed; a repository, with its workspaces, after `REPO_AGE`.
const WORKSPACE_AGE: Duration = Duration::from_secs(7 * DAY);
const REPO_AGE: Duration = Duration::from_secs(30 * DAY);
/// A temporary pack this old is an `index-pack` a lost session killed.
const STALE_PACK: Duration = Duration::from_secs(3600);
const MAX_PACKS: usize = 50;
/// How long one git step may take, and how much of its output is kept.
const GIT_DEADLINE: Duration = Duration::from_secs(600);
const GIT_MAX: usize = 1 << 20;

pub struct Corner {
    dir: PathBuf,
}

/// What a session would like its workspace to have already: the `prepare` stamp's key and the
/// tree of the snapshot it runs.
#[derive(Default)]
pub struct Want<'a> {
    pub key: Option<&'a str>,
    pub tree: Option<&'a str>,
}

/// A repository's bare store, its lock held shared while it is used.
pub struct Store {
    pub git_dir: PathBuf,
    lock: File,
}

/// A workspace of a class, its lock held: the work tree, the run's `TMPDIR` beside it (so that
/// a check listing the tree's untracked files sees the tree the home had), and the stamp.
pub struct Workspace {
    pub tree: PathBuf,
    pub tmp: PathBuf,
    pub stamp: PathBuf,
    lock: File,
}

/// A session's own directory, its lock held for its life; dropping it removes the directory.
pub struct RunDir {
    pub path: PathBuf,
    _lock: File,
}

impl Corner {
    pub fn new(state_dir: &Path) -> Corner {
        Corner {
            dir: state_dir.join("pool"),
        }
    }

    fn repos(&self) -> PathBuf {
        self.dir.join("repos")
    }

    /// The bare store of `repo`, made on first use, its lock held shared and its mtime touched;
    /// a temporary pack older than an hour is removed.
    pub fn store(&self, repo: &str) -> io::Result<Store> {
        fs::create_dir_all(self.repos())?;
        let lock = open_lock(&self.repos().join(format!("{repo}.lock")))?;
        lock.lock_shared()?;
        lock.set_modified(SystemTime::now())?;
        let git_dir = self.repos().join(format!("{repo}.git"));
        if !git_dir.join("HEAD").exists() {
            // Nothing may prune a snapshot that a workspace still has checked out.
            git(("--git-dir", &git_dir), &["init", "-q", "--bare"])?;
            git(("--git-dir", &git_dir), &["config", "gc.auto", "0"])?;
        }
        let packs = git_dir.join("objects/pack");
        for name in names(&packs)? {
            let tmp = name.starts_with("tmp_pack_") || name.starts_with("tmp_idx_");
            if tmp && older(&packs.join(&name), SystemTime::now(), STALE_PACK) {
                gone(fs::remove_file(packs.join(&name)))?;
            }
        }
        Ok(Store { git_dir, lock })
    }

    /// The lowest free workspace of `class` preferring, in order: one stamped with `want.key` at
    /// the tree `want.tree`; one stamped with the key; any; else a new one. It touches the
    /// mtimes of its lock and of the store's, and empties `.tmp/`, where a killed run's files are.
    pub fn take(&self, repo: &str, class: &str, want: Want<'_>) -> io::Result<Workspace> {
        let dir = self.dir.join("ws").join(repo);
        fs::create_dir_all(&dir)?;
        let numbers = numbers(&dir, class)?;
        let free = numbers.iter().map(|&n| Workspace::lock(&dir, class, n));
        let free: Vec<Workspace> = free
            .filter_map(Result::transpose)
            .collect::<io::Result<_>>()?;
        let ws = match free.into_iter().min_by_key(|ws| ws.rank(&want)) {
            Some(ws) => ws,
            None => (1..)
                .filter(|n| !numbers.contains(n))
                .find_map(|n| Workspace::lock(&dir, class, n).transpose())
                .unwrap_or_else(|| Err(io::ErrorKind::StorageFull.into()))?,
        };
        let now = SystemTime::now();
        ws.lock.set_modified(now)?;
        let store = self.repos().join(format!("{repo}.lock"));
        if let Ok(store) = File::options().append(true).open(store) {
            store.set_modified(now)?;
        }
        gone(fs::remove_dir_all(&ws.tmp))?;
        fs::create_dir(&ws.tmp)?;
        Ok(ws)
    }

    /// Whether a free workspace of `class` is stamped with `key`. It makes nothing, and lets go
    /// of each lock it tries at once.
    pub fn prepared(&self, repo: &str, class: &str, key: &str) -> bool {
        let dir = self.dir.join("ws").join(repo);
        let numbers = numbers(&dir, class).unwrap_or_default();
        numbers.into_iter().any(|n| {
            let ws = Workspace::lock(&dir, class, n);
            matches!(ws, Ok(Some(ws)) if ws.stamp_key().as_deref() == Some(key))
        })
    }

    /// The tips of `refs/coreslot/last/*` in the store of `repo`, none when there is no store;
    /// it makes nothing. Each is a commit id, others dropped, before they reach the home's git.
    pub fn bases(&self, repo: &str) -> io::Result<Vec<String>> {
        let git_dir = self.repos().join(format!("{repo}.git"));
        if !git_dir.join("HEAD").exists() {
            return Ok(Vec::new());
        }
        let each = [
            "for-each-ref",
            "--format=%(objectname)",
            "refs/coreslot/last/",
        ];
        let out = git(("--git-dir", &git_dir), &each)?;
        let mut tips: Vec<String> = (String::from_utf8_lossy(&out).lines())
            .filter(|l| valid_commit(l))
            .map(String::from)
            .collect();
        tips.sort_unstable();
        tips.dedup();
        Ok(tips)
    }

    /// Removes, each lock taken without waiting and each age read under it: a repository (store
    /// and workspaces) whose store lock is older than 30 days, a workspace whose lock is older
    /// than 7, and every run directory whose lock is free. Run at each session start. An entry
    /// that cannot be removed is named on stderr, and the rest are still evicted.
    pub fn evict(&self, now: SystemTime) -> io::Result<()> {
        // Adversary: disk growth. Anchor: the peer's own lock files and clock.
        let (ws, runs) = (self.dir.join("ws"), self.dir.join("run"));
        let (repos, dirs, ids) = (names(&self.repos())?, names(&ws)?, names(&runs)?);
        for repo in repos.iter().filter_map(|n| n.strip_suffix(".lock")) {
            let lock = self.repos().join(format!("{repo}.lock"));
            each(&lock, || {
                let Some(_store) = try_lock(&lock)? else {
                    return Ok(());
                };
                let locks = names(&ws.join(repo))?
                    .into_iter()
                    .filter(|n| n.ends_with(".lock"));
                let locks = locks.map(|n| try_lock(&ws.join(repo).join(n)));
                let Some(_workspaces) = locks.collect::<io::Result<Option<Vec<File>>>>()? else {
                    return Ok(());
                };
                if older(&lock, now, REPO_AGE) {
                    gone(fs::remove_dir_all(ws.join(repo)))?;
                    gone(fs::remove_dir_all(self.repos().join(format!("{repo}.git"))))?;
                    fs::remove_file(&lock)?;
                }
                Ok(())
            });
        }
        for dir in dirs.iter().map(|repo| ws.join(repo)) {
            let bases = names(&dir)
                .inspect_err(|e| said(&dir, e))
                .unwrap_or_default();
            for base in bases.iter().filter_map(|n| n.strip_suffix(".lock")) {
                let at = |ext: &str| dir.join(format!("{base}{ext}"));
                each(&at(""), || {
                    let Some(_ws) = try_lock(&at(".lock"))? else {
                        return Ok(());
                    };
                    if older(&at(".lock"), now, WORKSPACE_AGE) {
                        gone(fs::remove_dir_all(at("")))?;
                        gone(fs::remove_dir_all(at(".tmp")))?;
                        gone(fs::remove_file(at(".stamp")))?;
                        fs::remove_file(at(".lock"))?;
                    }
                    Ok(())
                });
            }
        }
        for run in ids.iter().map(|id| runs.join(id)) {
            each(&run, || match try_lock(&run.join(".lock"))? {
                Some(_lock) => fs::remove_dir_all(&run),
                None => Ok(()),
            });
        }
        Ok(())
    }

    /// A run directory of its own, `run/<id>/` under a fresh random id, made exclusively (one
    /// that exists is an error), its `.lock` held until it is dropped.
    pub fn run_dir(&self) -> io::Result<RunDir> {
        // Made empty under a fresh id, so that no session can read another's `verdict`.
        let runs = self.dir.join("run");
        fs::create_dir_all(&runs)?;
        let path = runs.join(nonce());
        fs::create_dir(&path)?;
        let lock = open_lock(&path.join(".lock"))?;
        if !try_lock_exclusive(lock.as_fd())? {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        Ok(RunDir { path, _lock: lock })
    }
}

impl Drop for RunDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

impl Store {
    /// Indexes a thin pack of exactly `n` bytes read from `input`, then points
    /// `refs/coreslot/last/<caller>` at `commit`; above 50 packs, repacks. With `n` 0 there is no
    /// pack: `commit` is one the store has, and `update-ref` refuses one it lacks.
    pub fn add_pack(&self, input: impl Read, n: u64, caller: &str, commit: &str) -> io::Result<()> {
        if PoolName::new(caller).is_none() || !valid_commit(commit) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let at = ("--git-dir", self.git_dir.as_path());
        if n > 0 {
            // What follows the pack on a session's stdin is not the pack's, so git reads a copy.
            let path = self.git_dir.join(format!("incoming-{}", nonce()));
            let mut pack = File::create_new(&path)?;
            fs::remove_file(&path)?;
            if io::copy(&mut input.take(n), &mut pack)? != n {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            pack.rewind()?;
            let index = ["index-pack", "--stdin", "--fix-thin"];
            git_with(Input::Fd(pack.as_fd()), at, &index)?;
        }
        let name = format!("refs/coreslot/last/{caller}");
        git(at, &["update-ref", &name, commit])?;
        self.repack()
    }

    /// The tree of `commit`, which the store has.
    pub fn tree(&self, commit: &str) -> io::Result<String> {
        let at = ("--git-dir", self.git_dir.as_path());
        let tree = git(
            at,
            &["rev-parse", "-q", "--verify", &format!("{commit}^{{tree}}")],
        )?;
        Ok(String::from_utf8_lossy(tree.trim_ascii()).into_owned())
    }

    /// One pack, nothing dropped: `-k` keeps what a workspace may still have checked out. Only
    /// a session that gets the lock alone repacks; another finds the packs later.
    fn repack(&self) -> io::Result<()> {
        let names = names(&self.git_dir.join("objects/pack"))?;
        if names.iter().filter(|n| n.ends_with(".pack")).count() <= MAX_PACKS {
            return Ok(());
        }
        self.lock.unlock()?;
        let at = ("--git-dir", self.git_dir.as_path());
        let done = match try_lock_exclusive(self.lock.as_fd()) {
            Ok(true) => git(at, &["repack", "-a", "-d", "-k", "-q"]),
            got => got.map(|_| Vec::new()),
        };
        self.lock.lock_shared()?;
        done.map(drop)
    }
}

impl Workspace {
    /// Workspace `n` of `class` in `dir`, or `None` when another holds its lock.
    fn lock(dir: &Path, class: &str, n: u64) -> io::Result<Option<Workspace>> {
        let at = |ext: &str| dir.join(format!("{class}-{n}{ext}"));
        let lock = open_lock(&at(".lock"))?;
        if !try_lock_exclusive(lock.as_fd())? {
            return Ok(None);
        }
        let (tree, tmp, stamp) = (at(""), at(".tmp"), at(".stamp"));
        Ok(Some(Workspace {
            tree,
            tmp,
            stamp,
            lock,
        }))
    }

    /// 0 when the stamp has the key and the tree is the one wanted, 1 for the key alone, else 2.
    fn rank(&self, want: &Want<'_>) -> u8 {
        if want.key.is_none() || self.stamp_key().as_deref() != want.key {
            return 2;
        }
        let head = ["rev-parse", "-q", "--verify", "HEAD^{tree}"];
        let tree = git(("-C", &self.tree), &head);
        let tree = tree.is_ok_and(|t| Some(t.trim_ascii()) == want.tree.map(str::as_bytes));
        if tree { 0 } else { 1 }
    }

    /// Checks the tree out at `commit`. It is made on first use with the store's objects as its
    /// alternates, and made again when half-made: no worktree registration can go stale.
    pub fn checkout(&self, store: &Store, commit: &str) -> io::Result<()> {
        // A check against a caller bug; it also keeps a leading `-` from reaching git.
        if !valid_commit(commit) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let dot_git = self.tree.join(".git");
        if !dot_git.join("HEAD").exists() {
            gone(fs::remove_dir_all(&self.tree))?;
            fs::create_dir(&self.tree)?;
            git(("-C", &self.tree), &["init", "-q"])?;
        }
        let objects = store.git_dir.join("objects");
        let alternates = [objects.as_os_str().as_bytes(), b"\n"].concat();
        fs::write(dot_git.join("objects/info/alternates"), alternates)?;
        // No other git runs here while the lock is held.
        gone(fs::remove_file(dot_git.join("index.lock")))?;
        let at = ("-C", self.tree.as_path());
        git(at, &["checkout", "-q", "-f", "--detach", commit])?;
        // Without `-x`: ignored files, a `node_modules`, survive between runs.
        git(at, &["clean", "-ffdq"]).map(drop)
    }

    /// Empties `.tmp/` and lets go of the lock, after the verdict is read: never a drop's.
    pub fn release(self) {
        let _ = fs::remove_dir_all(&self.tmp);
    }

    /// The key the `prepare` stamp starts with, when it is one.
    pub fn stamp_key(&self) -> Option<String> {
        let stamp = fs::read_to_string(&self.stamp).ok()?;
        let key = stamp.split_whitespace().next().filter(|k| valid_key(k));
        key.map(String::from)
    }
}

/// A workspace's class: `plain` without `prepare`, else 16 hex of a 64-bit FNV-1a of it.
pub fn class(prepare: Option<&str>) -> String {
    let hash = |p: &str| format!("{:016x}", fnv1a(p.as_bytes()));
    prepare.map_or_else(|| "plain".into(), hash)
}

/// The 64-bit FNV-1a of `bytes`.
pub fn fnv1a<'a>(bytes: impl IntoIterator<Item = &'a u8>) -> u64 {
    let fnv = |h: u64, b: &u8| (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3);
    bytes.into_iter().fold(0xcbf2_9ce4_8422_2325, fnv)
}

/// `git <-C or --git-dir> <path> <args>` to its end with this process's environment (in
/// `pool-serve`, the login shell's): its stdout, or its stderr as the error.
fn git(at: (&str, &Path), args: &[&str]) -> io::Result<Vec<u8>> {
    git_with(Input::Null, at, args)
}

fn git_with(input: Input<'_>, at: (&str, &Path), args: &[&str]) -> io::Result<Vec<u8>> {
    let env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    let args = [at.0.into(), at.1.into()]
        .into_iter()
        .chain(args.iter().map(OsString::from));
    let args: Vec<OsString> = args.collect();
    let (program, output) = (OsStr::new("git"), Output::Captured);
    let got = capture(program, &args, &env, input, output, GIT_DEADLINE, GIT_MAX)?;
    match got.exit {
        Exit::Code(0) => Ok(got.stdout),
        _ => Err(io::Error::other(format!(
            "git: {}",
            String::from_utf8_lossy(&got.stderr).trim()
        ))),
    }
}

fn open_lock(path: &Path) -> io::Result<File> {
    File::options().create(true).append(true).open(path)
}

/// The lock at `path` taken without waiting; `None` when another holds it or it is gone.
fn try_lock(path: &Path) -> io::Result<Option<File>> {
    let file = match File::open(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        file => file?,
    };
    Ok(try_lock_exclusive(file.as_fd())?.then_some(file))
}

/// The UTF-8 names in `dir`, none when it does not exist.
fn names(dir: &Path) -> io::Result<Vec<String>> {
    match fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        entries => Ok((entries?.filter_map(|e| e.ok()?.file_name().into_string().ok())).collect()),
    }
}

/// The numbers of the workspaces of `class` in `dir`, in order.
fn numbers(dir: &Path, class: &str) -> io::Result<Vec<u64>> {
    let number = |n: &String| {
        let n = n
            .strip_prefix(class)?
            .strip_prefix('-')?
            .strip_suffix(".lock")?;
        n.parse().ok()
    };
    let mut numbers: Vec<u64> = names(dir)?.iter().filter_map(number).collect();
    numbers.sort_unstable();
    Ok(numbers)
}

/// Whether `path` was last modified more than `age` before `now`.
fn older(path: &Path, now: SystemTime, age: Duration) -> bool {
    let modified = fs::metadata(path).and_then(|m| m.modified());
    modified.is_ok_and(|t| now.duration_since(t).is_ok_and(|d| d > age))
}

/// One entry's eviction; its error is named on stderr with `path`, and eviction goes on.
fn each(path: &Path, evict: impl FnOnce() -> io::Result<()>) {
    if let Err(e) = evict() {
        said(path, &e);
    }
}

fn said(path: &Path, e: &io::Error) {
    eprintln!("coreslot: pool: cannot evict {}: {e}", path.display());
}

/// A removal of what is already gone succeeds.
fn gone(removed: io::Result<()>) -> io::Result<()> {
    match removed {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
}

#[cfg(test)]
#[path = "../../../tests/support/pool.rs"]
pub mod fixture;

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::fixture::{Scratch, git, until};
    use super::*;

    const DAY: Duration = Duration::from_secs(86_400);
    const REPO: &str = "examplemac";

    fn name(ws: &Workspace) -> String {
        ws.tree.file_name().unwrap().to_string_lossy().into_owned()
    }

    /// Sets the mtime of `path` to `ago` before `now`.
    fn aged(path: &Path, now: SystemTime, ago: Duration) {
        let f = File::options().append(true).open(path).unwrap();
        f.set_modified(now - ago).unwrap();
    }

    /// Adds a pack of each snapshot, the one before it its base.
    fn send(store: &Store, repo: &super::fixture::Repo, snaps: &[&str]) {
        for (i, snap) in snaps.iter().enumerate() {
            let (pack, n) = repo.pack(snap, &snaps[..i]);
            store.add_pack(&pack, n, "alpha", snap).unwrap();
        }
    }

    /// Two takes of one class get workspaces 1 and 2, and one let go is taken again; a killed
    /// run's `.tmp/` is emptied by the next take. Mutation: empty `.tmp/` at release only.
    #[test]
    fn takes_lowest_free_and_empties_tmp() {
        let s = Scratch::new("take");
        let corner = Corner::new(&s.state());
        let a = corner.take(REPO, "plain", Want::default()).unwrap();
        let b = corner.take(REPO, "plain", Want::default()).unwrap();
        assert_eq!([name(&a), name(&b)], ["plain-1", "plain-2"]);
        std::fs::write(a.tmp.join("left"), "x").unwrap();
        let tmp = a.tmp.clone();
        drop(a);
        until(|| name(&corner.take(REPO, "plain", Want::default()).unwrap()) == "plain-1");
        assert_eq!(std::fs::read_dir(&tmp).unwrap().count(), 0);
    }

    /// A checkout keeps an ignored `node_modules`, drops an untracked file, removes a stale
    /// `index.lock` and makes a half-made workspace again; what a run writes into its `TMPDIR` is
    /// no untracked file of the tree. Mutation: put `.tmp/` inside the tree.
    #[test]
    fn checkout_keeps_ignored_and_tmp_outside() {
        let s = Scratch::new("checkout");
        let repo = s.repo();
        let snap = repo.snapshot(&[(".gitignore", "node_modules/\n"), ("a", "1")]);
        let corner = Corner::new(&s.state());
        let store = corner.store(REPO).unwrap();
        send(&store, &repo, &[&snap]);
        let ws = corner.take(REPO, "plain", Want::default()).unwrap();
        ws.checkout(&store, &snap).unwrap();
        std::fs::write(ws.tmp.join("out"), "x").unwrap();
        let others = ["ls-files", "--others", "--exclude-standard"];
        assert_eq!(git(&ws.tree, &others), "");
        std::fs::create_dir(ws.tree.join("node_modules")).unwrap();
        for p in ["node_modules/m", "untracked", ".git/index.lock"] {
            std::fs::write(ws.tree.join(p), "x").unwrap();
        }
        ws.checkout(&store, &snap).unwrap();
        assert!(ws.tree.join("node_modules/m").exists());
        assert!(!ws.tree.join("untracked").exists());
        std::fs::remove_file(ws.tree.join(".git/HEAD")).unwrap();
        ws.checkout(&store, &snap).unwrap();
        assert_eq!(git(&ws.tree, &["rev-parse", "HEAD"]), snap);
    }

    /// Above 50 packs the store is repacked into one, and a workspace checked out at an early
    /// snapshot that no ref reaches any more still reads every object; opening the store removes
    /// a temporary pack older than an hour and keeps a newer one. Mutation: repack without `-k`.
    #[test]
    fn repack_keeps_checked_out() {
        let s = Scratch::new("repack");
        let repo = s.repo();
        let corner = Corner::new(&s.state());
        let store = corner.store(REPO).unwrap();
        let first = repo.snapshot(&[("a", "0"), ("only-first", "x")]);
        send(&store, &repo, &[&first]);
        let ws = corner.take(REPO, "plain", Want::default()).unwrap();
        ws.checkout(&store, &first).unwrap();
        std::fs::remove_file(repo.0.join("only-first")).unwrap();
        let mut last = first;
        for i in 1..=50 {
            let snap = repo.snapshot(&[("a", &i.to_string())]);
            let (pack, n) = repo.pack(&snap, &[&last]);
            store.add_pack(&pack, n, "alpha", &snap).unwrap();
            last = snap;
        }
        let dir = store.git_dir.join("objects/pack");
        let names = || {
            std::fs::read_dir(&dir)
                .unwrap()
                .map(|e| e.unwrap().file_name())
        };
        let packs = names().filter(|n| n.to_string_lossy().ends_with(".pack"));
        assert_eq!(packs.count(), 1);
        assert_eq!(git(&ws.tree, &["status", "--porcelain"]), "");
        drop(store);
        for name in ["tmp_pack_old", "tmp_idx_new"] {
            std::fs::write(dir.join(name), "").unwrap();
        }
        aged(&dir.join("tmp_pack_old"), SystemTime::now(), DAY / 12);
        drop(corner.store(REPO).unwrap());
        assert!(!dir.join("tmp_pack_old").exists() && dir.join("tmp_idx_new").exists());
    }

    /// Of three free workspaces, one with nothing, one stamped with the key and one stamped with
    /// it at the snapshot's tree, `take` picks the last; without a tree, the stamped one first.
    /// Mutation: take the lowest-numbered free workspace only.
    #[test]
    fn take_prefers_key_and_tree() {
        let s = Scratch::new("prefer");
        let repo = s.repo();
        let (old, new) = (repo.snapshot(&[("a", "1")]), repo.snapshot(&[("a", "2")]));
        let corner = Corner::new(&s.state());
        let store = corner.store(REPO).unwrap();
        send(&store, &repo, &[&old, &new]);
        let key = "ab".repeat(32);
        let taken = [(); 3].map(|()| corner.take(REPO, "c", Want::default()).unwrap());
        for (ws, snap) in taken.iter().zip([&old, &old, &new]) {
            ws.checkout(&store, snap).unwrap();
        }
        for ws in &taken[1..] {
            std::fs::write(&ws.stamp, format!("{key} 12\n")).unwrap();
        }
        drop(taken);
        let tree = git(&repo.0, &["rev-parse", &format!("{new}^{{tree}}")]);
        let want = |tree| Want {
            key: Some(&key),
            tree,
        };
        until(|| name(&corner.take(REPO, "c", want(Some(&tree))).unwrap()) == "c-3");
        until(|| name(&corner.take(REPO, "c", want(None)).unwrap()) == "c-2");
    }

    /// At a session start a workspace unused for 8 days goes and one of 6 stays; a repository
    /// unused for 31 days goes with its workspaces and one of 29 stays. Mutation: compare
    /// workspaces against 30 days.
    #[test]
    fn eviction_ages() {
        let s = Scratch::new("ages");
        let corner = Corner::new(&s.state());
        let (pool, now) = (s.state().join("pool"), SystemTime::now());
        for repo in [REPO, "old", "young"] {
            drop(corner.store(repo).unwrap());
            drop([(); 2].map(|()| corner.take(repo, "plain", Want::default()).unwrap()));
        }
        let ages = [
            ("ws/examplemac/plain-1.lock", 8),
            ("ws/examplemac/plain-2.lock", 6),
            ("repos/old.lock", 31),
            ("repos/young.lock", 29),
        ];
        for (rel, days) in ages {
            aged(&pool.join(rel), now, DAY * days);
        }
        until(|| {
            corner.evict(now).unwrap();
            !pool.join("ws/examplemac/plain-1.lock").exists()
        });
        let gone = ["ws/examplemac/plain-1.lock", "ws/examplemac/plain-1.tmp"];
        let gone = gone
            .into_iter()
            .chain(["repos/old.git", "repos/old.lock", "ws/old"]);
        for rel in gone {
            assert!(!pool.join(rel).exists(), "{rel}");
        }
        for rel in [
            "ws/examplemac/plain-2.tmp",
            "repos/young.git",
            "ws/young/plain-1.tmp",
        ] {
            assert!(pool.join(rel).exists(), "{rel}");
        }
    }

    /// A workspace whose lock is held survives eviction at 8 days, and a store in use at 31.
    /// Mutation: remove without taking the lock.
    #[test]
    fn eviction_skips_locked() {
        let s = Scratch::new("locked");
        let corner = Corner::new(&s.state());
        let now = SystemTime::now();
        let store = corner.store(REPO).unwrap();
        let ws = corner.take(REPO, "plain", Want::default()).unwrap();
        aged(&ws.tmp.with_extension("lock"), now, DAY * 8);
        aged(&s.state().join("pool/repos/examplemac.lock"), now, DAY * 31);
        corner.evict(now).unwrap();
        assert!(ws.tmp.exists() && store.git_dir.exists());
    }

    /// A workspace that cannot be removed, its directory read-only, does not stop the sweep of a
    /// run directory after it.
    // Mutation: return at the first error → the second entry survives.
    #[test]
    fn eviction_goes_past_an_error() {
        use std::os::unix::fs::PermissionsExt;
        let s = Scratch::new("stuck");
        let corner = Corner::new(&s.state());
        let now = SystemTime::now();
        let tmp = corner.take(REPO, "plain", Want::default()).unwrap().tmp;
        aged(&tmp.with_extension("lock"), now, DAY * 8);
        let left = s.state().join("pool/run/x");
        std::fs::create_dir_all(&left).unwrap();
        std::fs::write(left.join(".lock"), "").unwrap();
        let mode = |m| fs::set_permissions(tmp.parent().unwrap(), fs::Permissions::from_mode(m));
        mode(0o500).unwrap();
        until(|| {
            let _ = corner.evict(now);
            !left.exists()
        });
        mode(0o755).unwrap();
        assert!(tmp.exists());
    }

    /// A run directory a killed session left, its lock free, is removed at the next session
    /// start; a held one survives it and goes when dropped; two are never one. Mutation: skip
    /// the sweep of `run/`.
    #[test]
    fn run_dir_is_exclusive_and_swept() {
        let s = Scratch::new("rundir");
        let corner = Corner::new(&s.state());
        let left = s.state().join("pool/run/x");
        std::fs::create_dir_all(&left).unwrap();
        std::fs::write(left.join("verdict"), "refused 75\n").unwrap();
        std::fs::write(left.join(".lock"), "").unwrap();
        let (a, b) = (corner.run_dir().unwrap(), corner.run_dir().unwrap());
        assert_ne!(a.path, b.path);
        corner.evict(SystemTime::now()).unwrap();
        assert!(!left.exists() && a.path.exists() && b.path.exists());
        let path = a.path.clone();
        drop(a);
        assert!(!path.exists());
    }
}
