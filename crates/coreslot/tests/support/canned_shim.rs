//! An `ssh` for the pool's tests: a `/bin/sh` script first on `PATH` that plays a peer by its
//! host. `down` exits 255; `alpha` and `beta` read the request line and answer it with canned
//! lines marked with the request's nonce, an eligible offer unless a test gives others, then
//! read stdin to its end. Each session records its environment, argv, request, and each later
//! stdin line with the second it came; nothing touches the network.
#![allow(dead_code)]

use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// `DIR` is the shim's directory. A host's files there, each optional: `<host>.answer`, the
/// JSON of the lines it answers with; `<host>.delay`, the seconds it waits before reading.
const SCRIPT: &str = r#"#!/bin/sh
d='DIR'
argv=$(printf '%s\n' "$@")
host=
while [ $# -gt 0 ]; do
  case "$1" in -o) shift ;; -*) ;; *) host=$1; break ;; esac
  shift
done
r="$d/$host.$(ls "$d" | grep -c "^$host\..*\.argv$")"
env > "$r.env"
printf '%s\n' "$argv" > "$r.argv"
echo $$ > "$r.pid"
[ "$host" = down ] && exit 255
[ -f "$d/$host.delay" ] && sleep "$(cat "$d/$host.delay")"
IFS= read -r req || exit 0
printf '%s\n' "$req" > "$r.req"
nonce=$(printf '%s\n' "$req" | sed -n 's/.*"nonce":"\([0-9a-f]*\)".*/\1/p')
answer='{"ev":"offer","eligible":true,"missing":[],"bases":[],"prepared":false}'
[ -f "$d/$host.answer" ] && answer=$(cat "$d/$host.answer")
printf '%s\n' "$answer" | while IFS= read -r line; do
  printf '\036coreslot-pool %s %s\n' "$nonce" "$line"
done
while IFS= read -r line; do printf '%s %s\n' "$(date +%s)" "$line" >> "$r.stdin"; done
echo eof >> "$r.stdin"
"#;

/// The shim's directory: the script `ssh` and the records of its sessions.
pub struct Shim(pub PathBuf);

impl Shim {
    /// A shim in `dir`, which it makes.
    pub fn new(dir: &Path) -> Shim {
        std::fs::create_dir_all(dir).unwrap();
        let ssh = dir.join("ssh");
        std::fs::write(&ssh, SCRIPT.replace("DIR", dir.to_str().unwrap())).unwrap();
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
        Shim(dir.to_path_buf())
    }

    /// The test's `PATH` with the shim first.
    pub fn path(&self) -> OsString {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![self.0.clone()];
        paths.extend(std::env::split_paths(&path));
        std::env::join_paths(paths).unwrap()
    }

    /// Makes `host`'s file `what` (`answer` or `delay`) hold `text`.
    pub fn set(&self, host: &str, what: &str, text: &str) {
        std::fs::write(self.0.join(format!("{host}.{what}")), text).unwrap();
    }

    /// How many sessions `host` has had; `None` counts every host's.
    pub fn sessions(&self, host: Option<&str>) -> usize {
        let names = std::fs::read_dir(&self.0).unwrap().flatten();
        let names = names.map(|e| e.file_name().to_string_lossy().into_owned());
        let of = |n: &String| host.is_none_or(|h| n.starts_with(&format!("{h}.")));
        names.filter(|n| n.ends_with(".argv") && of(n)).count()
    }

    /// The record `what` (`env`, `argv`, `pid`, `req` or `stdin`) of `host`'s session `n`,
    /// counted from 0; empty while there is none.
    pub fn record(&self, host: &str, n: usize, what: &str) -> String {
        std::fs::read_to_string(self.0.join(format!("{host}.{n}.{what}"))).unwrap_or_default()
    }
}
