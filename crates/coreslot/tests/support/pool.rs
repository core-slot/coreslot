//! What the pool's tests share: a scratch peer's state directory, a git repository whose
//! snapshots are made as a home makes them, and packs of them made with `git pack-objects`.
#![allow(dead_code)]

use std::fs::File;
use std::io::{Seek, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// A directory of its own for one test, removed when it ends: the peer's state directory, not
/// made yet, is `state`, the repository `repo`.
pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new(name: &str) -> Scratch {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("coreslot-pool-{name}-{pid}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }

    pub fn state(&self) -> PathBuf {
        self.0.join("state")
    }

    /// A new repository in `repo`.
    pub fn repo(&self) -> Repo {
        let dir = self.0.join("repo");
        git(&self.0, &["init", "-q", "repo"]);
        Repo(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `git -C dir <args>` with a fixed identity; its stdout, trimmed. It panics when git fails.
pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "git {args:?} in {dir:?}: {err}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

pub struct Repo(pub PathBuf);

impl Repo {
    /// Writes `files` and makes a snapshot of the whole tree: a commit with no parent, as a
    /// home's snapshot is, so that a later one leaves it unreachable from its ref.
    pub fn snapshot(&self, files: &[(&str, &str)]) -> String {
        for (name, body) in files {
            let path = self.0.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        git(&self.0, &["add", "-A"]);
        let tree = git(&self.0, &["write-tree"]);
        git(&self.0, &["commit-tree", &tree, "-m", "snapshot"])
    }

    /// A thin pack of `tip` without what `bases` have, in a file read from its start, and its
    /// length.
    pub fn pack(&self, tip: &str, bases: &[&str]) -> (File, u64) {
        let mut child = Command::new("git")
            .arg("-C")
            .arg(&self.0)
            .args(["pack-objects", "--revs", "--thin", "--stdout", "-q"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let revs: String = bases.iter().map(|b| format!("^{b}\n")).collect();
        let mut stdin = child.stdin.take().unwrap();
        stdin
            .write_all(format!("{tip}\n{revs}").as_bytes())
            .unwrap();
        drop(stdin);
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        let mut file = tempfile(&self.0);
        file.write_all(&out.stdout).unwrap();
        file.rewind().unwrap();
        (file, out.stdout.len() as u64)
    }

    /// The tree of `commit`.
    pub fn tree(&self, commit: &str) -> String {
        git(&self.0, &["rev-parse", &format!("{commit}^{{tree}}")])
    }
}

/// A file beside `dir`, unlinked once open.
fn tempfile(dir: &Path) -> File {
    let path = dir.with_extension(format!("pack-{}", std::process::id()));
    let file = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    std::fs::remove_file(&path).unwrap();
    file
}
