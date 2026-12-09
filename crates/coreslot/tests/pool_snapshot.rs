//! The home's side of sending a run: the snapshot of the caller's working tree, the thin pack of
//! it, the `prepare` key, and `coreslot pool-stage`, which ships them in one ssh session. A
//! stand-in `ssh` first on `PATH` keeps what it reads; nothing touches the network.
#![cfg(feature = "testhooks")]

#[path = "support/home.rs"]
mod home;
#[path = "support/pool.rs"]
mod pool;

use std::io::Write;
use std::path::Path;
use std::process::Stdio;

use home::{ALPHA, Home, until};
use pool::git;
use serde_json::{Value, json};

/// The stand-in `ssh`: keeps its stdin in `stdin` beside it and exits with the number in
/// `status`, 0 without one.
const SSH: &str = "#!/bin/sh\nd=$(dirname \"$0\")\ncat > \"$d/stdin\"\nexit \"$(cat \"$d/status\" 2>/dev/null || echo 0)\"\n";
/// The names a snapshot leaves on this machine, at the top and deeper, in git's order.
const SECRETS: &str = ".env .env.local .netrc .npmrc a/.env.prod a/.netrc a/b/.npmrc \
                       a/b/id_ed25519.pub a/b/x.pem a/x.key a/x.p12 id_rsa x.key x.pem";

/// A home whose `ssh` is the stand-in.
fn home(name: &str) -> Home {
    let h = Home::new(name, "", "", false);
    std::fs::write(h.shim.join("ssh"), SSH).unwrap();
    h
}

fn write(dir: &Path, files: &[(&str, &str)]) {
    for (name, body) in files {
        let path = dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
}

fn commit(dir: &Path) -> String {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "--no-gpg-sign", "-q", "-m", "c"]);
    git(dir, &["rev-parse", "HEAD"])
}

/// What one ssh session read: the request, the snapshot's commit, and the pack.
struct Shipped {
    request: Value,
    commit: String,
    pack: Vec<u8>,
}

/// `coreslot pool-stage` in `dir`, staging the label `t` on `alpha` without what `bases` have:
/// its exit code, its stderr, and what ssh read, when it ran.
fn stage(h: &Home, dir: &Path, bases: &[&str]) -> (i32, String, Option<Shipped>) {
    let _ = std::fs::remove_file(h.shim.join("stdin"));
    let request = json!({
        "pool": 2, "nonce": "", "caller": "examplemac", "repo": "repo-0123456789ab",
        "label": "t", "argv": ["true"], "subdir": "", "restart": "no", "mem_mib": null,
        "timeout_s": null, "age_ms": 0, "needs": [], "prepare": null, "key": null, "stage": true,
    });
    let line = json!({"host": "alpha", "request": request, "bases": bases});
    let path = format!("{}:{}", h.shim.display(), std::env::var("PATH").unwrap());
    let mut cmd = h.s.command();
    cmd.arg("pool-stage").env("PATH", path).current_dir(dir);
    cmd.stdin(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    writeln!(child.stdin.take().unwrap(), "{line}").unwrap();
    let out = child.wait_with_output().unwrap();
    let err = String::from_utf8(out.stderr).unwrap();
    let shipped = std::fs::read(h.shim.join("stdin")).ok().map(|bytes| {
        let mut parts = bytes.splitn(3, |&b| b == b'\n');
        let request = serde_json::from_slice(parts.next().unwrap()).unwrap();
        let words = String::from_utf8(parts.next().unwrap().to_vec()).unwrap();
        let pack = parts.next().unwrap_or_default().to_vec();
        let [word, commit, n] = words.split(' ').collect::<Vec<_>>()[..] else {
            panic!("{words}")
        };
        assert_eq!((word, n.parse::<usize>().unwrap()), ("pack", pack.len()));
        let commit = commit.to_owned();
        Shipped {
            request,
            commit,
            pack,
        }
    });
    (out.status.code().unwrap(), err, shipped)
}

/// The files of `commit`'s tree.
fn files(dir: &Path, commit: &str) -> String {
    git(dir, &["ls-tree", "-r", "--name-only", commit])
}

/// `pool-stage` sends the request, `pack <commit> <n>` and exactly `n` bytes in one session,
/// exits with ssh's status and leaves nothing in `pool/out/`; a snapshot the peer already has
/// ships 0 bytes.
#[test]
fn pool_stage_ships_one_file() {
    let h = home("ships");
    std::fs::write(h.shim.join("status"), "3").unwrap();
    let (code, err, shipped) = stage(&h, &h.repo(), &[]);
    let s = shipped.unwrap();
    assert_eq!(code, 3, "{err}");
    assert_eq!(s.request["stage"], true);
    assert_eq!(s.request["label"], "t");
    assert_eq!(s.request["nonce"].as_str().unwrap().len(), 32);
    assert!(!s.pack.is_empty());
    let out = std::fs::read_dir(h.s.state().join("pool/out")).unwrap();
    assert_eq!(out.count(), 0);
    let (code, _, again) = stage(&h, &h.repo(), &[&s.commit]);
    let again = again.unwrap();
    assert_eq!((code, again.commit, again.pack.len()), (3, s.commit, 0));
}

/// The snapshot is the whole working tree, from a subdirectory too, untracked files included and
/// ignored ones not, on top of `HEAD`; the user's index, `HEAD` and stash are as they were.
/// Mutation: add to the real index.
#[test]
fn snapshot_leaves_index_and_head() {
    let h = home("index");
    let r = h.repo();
    write(&r, &[("a", "1"), (".gitignore", "ignored\n")]);
    let head = commit(&r);
    write(&r, &[("a", "2")]);
    git(&r, &["add", "a"]);
    write(&r, &[("a", "3"), ("d/new", "n"), ("ignored", "i")]);
    let state = || {
        let index = std::fs::read(r.join(".git/index")).unwrap();
        (
            index,
            git(&r, &["rev-parse", "HEAD"]),
            git(&r, &["stash", "list"]),
        )
    };
    let before = state();
    let (code, err, shipped) = stage(&h, &r.join("d"), &[]);
    let s = shipped.unwrap();
    assert_eq!(code, 0, "{err}");
    assert!(state() == before, "the index, HEAD or stash moved");
    assert_eq!(git(&r, &["rev-parse", &format!("{}^", s.commit)]), head);
    assert_eq!(git(&r, &["show", &format!("{}:a", s.commit)]), "3");
    assert_eq!(files(&r, &s.commit), ".gitignore\na\nd/new");
}

/// Each secret-looking name, at the top and deeper, stays here and is named once; an ignored one
/// is not named, and a name that only looks alike travels. Mutation: drop the excludes.
#[test]
fn secret_names_left_out_and_named() {
    let h = home("secrets");
    let r = h.repo();
    let alike = [("env.txt", ""), ("a/monkey.js", ""), ("a/key.pem.txt", "")];
    write(&r, &alike);
    write(
        &r,
        &[(".gitignore", ".env.ignored\n"), (".env.ignored", "")],
    );
    let named: Vec<_> = SECRETS.split_whitespace().collect();
    write(
        &r,
        &named
            .iter()
            .map(|&name| (name, "secret"))
            .collect::<Vec<_>>(),
    );
    let (code, err, shipped) = stage(&h, &r, &[]);
    assert_eq!(code, 0, "{err}");
    let line = format!("coreslot: left on this machine: {}\n", named.join(", "));
    assert_eq!(err, line);
    let tree = files(&r, &shipped.unwrap().commit);
    assert_eq!(tree, ".gitignore\na/key.pem.txt\na/monkey.js\nenv.txt");
}

/// Two linked worktrees of one repository offer one repository id, and one `prepare` key while
/// the key's file is the same in both; it changes with the file. Mutation: take the repository's
/// name from the work tree's top instead of the common git directory.
#[test]
fn linked_worktrees_share_repo_id() {
    let needs =
        "[needs.\"t\"]\nwhere = \"anywhere\"\nprepare = \"true\"\nprepare_key = [\"k.lock\"]\n";
    let h = Home::new("worktrees", ALPHA, needs, true);
    let (r, wt) = (h.repo(), h.s.0.join("wt"));
    write(&r, &[("k.lock", "1")]);
    commit(&r);
    git(&r, &["worktree", "add", "-q", wt.to_str().unwrap()]);
    let offered = |n: usize, dir: &Path| {
        let _run = h.wait_in(dir, "t", &[]);
        until("the offer", || !h.record("alpha", n, "req").is_empty());
        serde_json::from_str::<Value>(&h.record("alpha", n, "req")).unwrap()
    };
    let (main, linked) = (offered(0, &r), offered(1, &wt));
    assert_eq!(main["repo"], linked["repo"]);
    assert_eq!(main["key"].as_str().unwrap().len(), 64, "{main}");
    assert_eq!(main["key"], linked["key"]);
    write(&wt, &[("k.lock", "2")]);
    assert_ne!(offered(2, &wt)["key"], main["key"]);
}

/// A shallow clone, an unborn `HEAD` and submodules are not sent: one line, and no ssh.
#[test]
fn not_sendable_trees() {
    let h = home("unsendable");
    let r = h.repo();
    let url = format!("file://{}", r.display());
    git(&h.s.0, &["clone", "-q", "--depth", "1", &url, "shallow"]);
    git(&h.s.0, &["init", "-q", "unborn"]);
    let rows = [
        ("shallow", "a shallow repository"),
        ("unborn", "not in a git work tree with a commit"),
        ("repo", "submodules at the top of the repository"),
    ];
    write(&r, &[(".gitmodules", "")]);
    for (dir, why) in rows {
        let (code, err, shipped) = stage(&h, &h.s.0.join(dir), &[]);
        assert_eq!(
            (code, err.as_str()),
            (70, &*format!("coreslot: pool-stage: {why}\n"))
        );
        assert!(shipped.is_none(), "{dir}");
    }
}

/// Against a base the peer has, the pack is much smaller than a whole one and indexes into a
/// store that holds the base; a base this repository lacks is left out. Mutation: make the
/// snapshot without `-p HEAD`.
#[test]
fn thin_pack_against_base() {
    let h = home("thin");
    let r = h.repo();
    let spread = |i: u64| format!("{:x}\n", i.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    let big: String = (0..8192).map(spread).collect();
    write(&r, &[("big", &big), ("a", "1")]);
    let base = commit(&r);
    git(&h.s.0, &["clone", "-q", "--bare", "repo", "peer.git"]);
    write(&r, &[("a", "2")]);
    let unknown = "0".repeat(40);
    let thin = stage(&h, &r, &[&base, &unknown]).2.unwrap();
    let whole = stage(&h, &r, &[]).2.unwrap();
    let (n, whole) = (thin.pack.len(), whole.pack.len());
    assert!(n * 4 < whole, "{n} of {whole}");
    std::fs::write(h.s.0.join("thin.pack"), &thin.pack).unwrap();
    let index = "git --git-dir=peer.git index-pack --stdin --fix-thin <thin.pack >/dev/null";
    let mut indexed = std::process::Command::new("/bin/sh");
    indexed.args(["-c", index]).current_dir(&h.s.0);
    assert!(indexed.status().unwrap().success());
    git(
        &h.s.0.join("peer.git"),
        &["cat-file", "-e", &format!("{}:a", thin.commit)],
    );
}
