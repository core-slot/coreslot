//! A client of a local Docker engine's unix socket, for `status --docker` and nothing else: GET
//! requests only, HTTP/1.0, no subprocess, and one deadline for the whole reading.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]

use std::collections::HashMap;
use std::fmt;
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde::de::{DeserializeOwned, Deserializer, Visitor};

use crate::config::paths::STATE_DIR_ENV;
use crate::hooks;
use crate::spec::{MAX_LABEL_BYTES, Mib, Untrusted};

/// The largest answer to `/info` and to a container's stats, head included.
pub const RESPONSE_MAX: usize = 1 << 20;
/// The largest container list, head included: a name and labels for each container.
pub const LIST_MAX: usize = 4 << 20;
/// The one engine whose VM is read: any other is another engine.
const DESKTOP_OS: &[u8] = b"Docker Desktop";
const COMPOSE_KEY: &[u8] = b"com.docker.compose.project";
const POOL_KEY: &[u8] = b"local-ci-pool";

/// One running container as `docker stats` shows it. The id is the engine's full 64 hexadecimal
/// characters; the name (without its leading slash), the image, the Compose project and the
/// `local-ci-pool` label are the engine's bytes, each cut to 128 bytes on a character boundary.
/// A container with no project, or an empty one, has `None`; one with no pool label an empty
/// pool.
pub struct Container {
    pub id: String,
    pub name: Untrusted,
    pub image: Untrusted,
    pub project: Option<Untrusted>,
    pub pool: Untrusted,
    pub usage: Mib,
    pub limit: Mib,
}

/// Why there is no reading. The codes are closed, so no path reaches a reader.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoReading {
    NoSocket,
    Connect,
    Deadline,
    Http,
    Parse,
}

impl NoReading {
    pub fn code(self) -> &'static str {
        match self {
            NoReading::NoSocket => "no_socket",
            NoReading::Connect => "connect",
            NoReading::Deadline => "deadline",
            NoReading::Http => "http",
            NoReading::Parse => "parse",
        }
    }
}

/// A reading of the engine: all of it or nothing. `OtherEngine` is an engine that is not Docker
/// Desktop, with no figures. `read` never answers `NotRunning`: that is the VM's, found before.
pub enum Reading {
    Ok {
        vm_mem: Mib,
        containers: Vec<Container>,
    },
    NotRunning,
    OtherEngine,
    NoReading(NoReading),
}

/// Why the engine is not read here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Off {
    /// Not macOS.
    Platform,
    /// The state directory is overridden (a test or a sandbox) and the test hook names no socket.
    StateDir,
}

impl Off {
    pub fn code(self) -> &'static str {
        match self {
            Off::Platform => "platform",
            Off::StateDir => "state-dir",
        }
    }
}

/// Why the engine is not read here, or `None` when it is.
pub fn off() -> Option<Off> {
    let hook = hooks::docker_socket().is_some();
    off_for(cfg!(target_os = "macos"), overridden(), hook)
}

fn off_for(macos: bool, overridden: bool, hook: bool) -> Option<Off> {
    match () {
        () if !macos => Some(Off::Platform),
        () if overridden && !hook => Some(Off::StateDir),
        () => None,
    }
}

/// Whether `CORESLOT_STATE_DIR` is set, its last value read as the state directory's is.
fn overridden() -> bool {
    let vars = std::env::vars_os();
    vars.filter(|(k, _)| k == STATE_DIR_ENV)
        .last()
        .is_some_and(|(_, v)| !v.is_empty())
}

/// The places the engine's socket is looked for, in order: the home's two before the system's.
/// With no home located there are none, since the system's socket alone would reach an engine no
/// location of ours belongs to. Under an overridden state directory the test hook's socket is the
/// only one.
pub fn candidates() -> Vec<PathBuf> {
    let home = || {
        let home = coreslot_sys::fs::home_of_real_user().ok().flatten();
        home.map(PathBuf::from).filter(|h| h.is_absolute())
    };
    candidates_for(overridden(), hooks::docker_socket(), home)
}

fn candidates_for(
    overridden: bool,
    hook: Option<PathBuf>,
    home: impl FnOnce() -> Option<PathBuf>,
) -> Vec<PathBuf> {
    if overridden {
        return hook.into_iter().collect();
    }
    let Some(home) = home() else {
        return Vec::new();
    };
    vec![
        home.join(".docker/run/docker.sock"),
        home.join(".docker/desktop/docker.sock"),
        PathBuf::from("/var/run/docker.sock"),
    ]
}

/// The first of the candidates that exists, or `None`.
pub fn socket() -> Option<PathBuf> {
    candidates().into_iter().find(|p| p.exists())
}

/// Reads the engine's memory and every running container's usage from `socket`: its info, the
/// list, then each container's stats, all within `deadline` of now and with no retry. Any failed
/// call is no reading, and so is a container whose id is not one the engine makes. A container
/// that went between the list and its stats is left out.
pub fn read(socket: &Path, deadline: Duration) -> Reading {
    let now = Instant::now();
    let end = now.checked_add(deadline).unwrap_or(now);
    read_by(socket, end).unwrap_or_else(Reading::NoReading)
}

fn read_by(sock: &Path, end: Instant) -> Result<Reading, NoReading> {
    let info: Info = parse(&ok(get(sock, "/info", end, RESPONSE_MAX)?)?)?;
    if info.os.map(|r| r.0).as_deref() != Some(DESKTOP_OS) {
        return Ok(Reading::OtherEngine);
    }
    let listed: Option<Vec<Listed>> = parse(&ok(get(sock, "/containers/json", end, LIST_MAX)?)?)?;
    let mut containers = Vec::new();
    for l in listed.unwrap_or_default() {
        if let Some(c) = stat(sock, l, end)? {
            containers.push(c);
        }
    }
    let vm_mem = Mib(info.mem_total.unwrap_or(0) >> 20);
    Ok(Reading::Ok { vm_mem, containers })
}

/// One listed container's stats, or `None` for one that went: removed (404) or stopped (a limit
/// of 0, whose zeros are no reading). Its id goes into a request only when it is one the engine
/// makes, else the code is `Parse`.
fn stat(sock: &Path, l: Listed, end: Instant) -> Result<Option<Container>, NoReading> {
    let id = l.id.map(|r| r.0).unwrap_or_default();
    let id = String::from_utf8(id).ok().filter(|id| is_id(id));
    let id = id.ok_or(NoReading::Parse)?;
    let path = format!("/containers/{id}/stats?stream=false&one-shot=true");
    let (status, body) = get(sock, &path, end, RESPONSE_MAX)?;
    match status {
        404 => return Ok(None),
        200 => {}
        _ => return Err(NoReading::Http),
    }
    let m = parse::<Stats>(&body)?.memory_stats;
    if m.limit == 0 {
        return Ok(None);
    }
    let name = l.names.unwrap_or_default().into_iter().next();
    let name = name.unwrap_or_default().0;
    let name = name.strip_prefix(b"/").map(<[u8]>::to_vec).unwrap_or(name);
    let mut labels = l.labels.unwrap_or_default();
    let mut label = |k: &[u8]| {
        labels
            .remove(&Raw(k.into()))
            .flatten()
            .unwrap_or_default()
            .0
    };
    Ok(Some(Container {
        id,
        name: cut(name),
        image: cut(l.image.unwrap_or_default().0),
        project: Some(label(COMPOSE_KEY)).filter(|p| !p.is_empty()).map(cut),
        pool: cut(label(POOL_KEY)),
        usage: Mib(used_bytes(&m) >> 20),
        limit: Mib(m.limit >> 20),
    }))
}

/// Whether `id` is a container id as the engine makes one: 64 hexadecimal characters.
fn is_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// `b` cut to at most 128 bytes, back to the start of a character: an engine's strings are cut
/// as labels are.
fn cut(mut b: Vec<u8>) -> Untrusted {
    if b.len() > MAX_LABEL_BYTES {
        let mut n = MAX_LABEL_BYTES;
        while n > 0 && b.get(n).is_some_and(|&c| c & 0xc0 == 0x80) {
            n -= 1;
        }
        b.truncate(n);
    }
    Untrusted::new(b)
}

/// The usage `docker stats` shows: inactive file pages are left out, under the name of cgroup v1
/// and then of v2, only when they are smaller than the usage.
fn used_bytes(m: &Memory) -> u64 {
    if let Some(&v) = m.stats.get("total_inactive_file")
        && v < m.usage
    {
        return m.usage - v;
    }
    let v = m.stats.get("inactive_file").copied().unwrap_or(0);
    if v < m.usage { m.usage - v } else { m.usage }
}

fn parse<T: DeserializeOwned>(body: &[u8]) -> Result<T, NoReading> {
    serde_json::from_slice(body).map_err(|_| NoReading::Parse)
}

/// The body of a 200; any other status is `Http`.
fn ok((status, body): (i64, Vec<u8>)) -> Result<Vec<u8>, NoReading> {
    if status == 200 {
        Ok(body)
    } else {
        Err(NoReading::Http)
    }
}

/// One GET on a connection of its own: the status line's status and the body.
fn get(sock: &Path, target: &str, end: Instant, max: usize) -> Result<(i64, Vec<u8>), NoReading> {
    let resp = exchange(sock, target, end, max)?;
    let (status, body) = split_response(&resp).ok_or(NoReading::Http)?;
    Ok((status, body.to_vec()))
}

/// The status and the body of a response: `None` when it has no head or no status. A status that
/// is not a number is 0.
fn split_response(resp: &[u8]) -> Option<(i64, &[u8])> {
    let at = resp.windows(4).position(|w| w == b"\r\n\r\n")?;
    let (head, body) = (resp.get(..at)?, resp.get(at + 4..)?);
    let mut fields = head
        .split(u8::is_ascii_whitespace)
        .filter(|f| !f.is_empty());
    let status = std::str::from_utf8(fields.nth(1)?).ok();
    let status = status.and_then(|s| s.parse().ok());
    Some((status.unwrap_or(0), body))
}

/// A response is read up to a fixed size. It stops the engine, and the container names and
/// labels a repository's compose file puts in its answers, from growing coreslot's memory; its
/// anchor is the count kept here, which the other end of the socket cannot move.
///
/// It sends `GET target HTTP/1.0` and reads to the end of the answer, at most `max` bytes: one
/// byte more is `Http`. Each step waits only for what is left until `end`.
fn exchange(sock: &Path, target: &str, end: Instant, max: usize) -> Result<Vec<u8>, NoReading> {
    left(end)?;
    let mut s = UnixStream::connect(sock).map_err(|e| match e.kind() {
        ErrorKind::NotFound => NoReading::NoSocket,
        _ => NoReading::Connect,
    })?;
    let wait = Some(left(end)?);
    (s.set_write_timeout(wait).and(s.set_read_timeout(wait))).map_err(|_| NoReading::Connect)?;
    let request = format!("GET {target} HTTP/1.0\r\nHost: docker\r\n\r\n");
    s.write_all(request.as_bytes()).map_err(failed)?;
    let mut resp = Vec::new();
    let mut chunk = vec![0; 64 << 10];
    loop {
        // macOS refuses to shorten it once the engine has closed its end, and then a read no
        // longer waits: the wait set above still bounds it.
        let _ = s.set_read_timeout(Some(left(end)?));
        let room = (max + 1 - resp.len()).min(chunk.len());
        let buf = chunk.get_mut(..room).unwrap_or_default();
        match s.read(buf) {
            Ok(0) => return Ok(resp),
            Ok(n) => resp.extend_from_slice(buf.get(..n).unwrap_or_default()),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(failed(e)),
        }
        if resp.len() > max {
            return Err(NoReading::Http);
        }
    }
}

/// What is left until `end`; none is `Deadline`.
fn left(end: Instant) -> Result<Duration, NoReading> {
    let d = end.saturating_duration_since(Instant::now());
    if d.is_zero() {
        return Err(NoReading::Deadline);
    }
    Ok(d)
}

fn failed(e: io::Error) -> NoReading {
    match e.kind() {
        ErrorKind::WouldBlock | ErrorKind::TimedOut => NoReading::Deadline,
        _ => NoReading::Connect,
    }
}

/// An engine's string as its bytes: escapes decoded, not checked as UTF-8, since the engine's
/// text need not be.
#[derive(Default, PartialEq, Eq, Hash)]
struct Raw(Vec<u8>);

impl<'de> Deserialize<'de> for Raw {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Raw, D::Error> {
        struct V;
        impl Visitor<'_> for V {
            type Value = Raw;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a string")
            }
            fn visit_str<E>(self, s: &str) -> Result<Raw, E> {
                Ok(Raw(s.as_bytes().to_vec()))
            }
            fn visit_bytes<E>(self, b: &[u8]) -> Result<Raw, E> {
                Ok(Raw(b.to_vec()))
            }
        }
        d.deserialize_bytes(V)
    }
}

#[derive(Deserialize)]
struct Info {
    #[serde(rename = "OperatingSystem", default)]
    os: Option<Raw>,
    #[serde(rename = "MemTotal", default)]
    mem_total: Option<u64>,
}

/// A running container as the engine's list gives it.
#[derive(Deserialize)]
struct Listed {
    #[serde(rename = "Id", default)]
    id: Option<Raw>,
    #[serde(rename = "Names", default)]
    names: Option<Vec<Raw>>,
    #[serde(rename = "Image", default)]
    image: Option<Raw>,
    #[serde(rename = "Labels", default)]
    labels: Option<HashMap<Raw, Option<Raw>>>,
}

/// The part of a container's stats the reading uses.
#[derive(Deserialize)]
struct Stats {
    #[serde(default)]
    memory_stats: Memory,
}

#[derive(Default, Deserialize)]
struct Memory {
    #[serde(default)]
    usage: u64,
    #[serde(default)]
    limit: u64,
    #[serde(default)]
    stats: HashMap<String, u64>,
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    /// A response with no head or fewer than two fields is none; a status that is not a number is
    /// 0. Mutation: reading the first field as the status answers "HTTP/1.0" (0) for the 200.
    #[test]
    fn split_response_reads_the_status_line() {
        let ok = split_response(b"HTTP/1.0 200 OK\r\nX: y\r\n\r\n{}");
        assert_eq!(ok, Some((200, &b"{}"[..])));
        assert_eq!(split_response(b"HTTP/1.0 404\r\n\r\n").unwrap().0, 404);
        assert_eq!(split_response(b"HTTP/1.0 abc\r\n\r\nx").unwrap().0, 0);
        assert_eq!(split_response(b"garbage"), None);
        assert_eq!(split_response(b"HTTP/1.0\r\n\r\n{}"), None);
    }

    /// Usage is what `docker stats` shows. Mutations: subtracting without the smaller-than test
    /// wraps around in the third and fifth rows; reading only `inactive_file` reddens v1; leaving
    /// the v1 branch without trying v2 reddens the fourth.
    #[test]
    fn usage_mirrors_docker_stats() {
        const M: u64 = 1 << 20;
        let rows: [(&[(&str, u64)], u64); 5] = [
            (
                &[("total_inactive_file", 4 * M), ("inactive_file", 9 * M)],
                6 * M,
            ),
            (&[("inactive_file", 3 * M)], 7 * M),
            (&[("inactive_file", 11 * M)], 10 * M),
            (
                &[("total_inactive_file", 20 * M), ("inactive_file", 3 * M)],
                7 * M,
            ),
            (&[("inactive_file", 10 * M)], 10 * M),
        ];
        for (stats, want) in rows {
            let stats = stats.iter().map(|&(k, v)| (k.to_owned(), v)).collect();
            let m = Memory {
                usage: 10 * M,
                limit: 100 * M,
                stats,
            };
            assert_eq!(used_bytes(&m), want, "{:?}", m.stats);
        }
    }

    /// Off macOS is off whatever else; under the override without the hook it is off. Mutation:
    /// testing the override first answers state-dir on Linux.
    #[test]
    fn off_reasons_in_order() {
        assert_eq!(off_for(false, true, false), Some(Off::Platform));
        assert_eq!(off_for(true, true, false), Some(Off::StateDir));
        assert_eq!(off_for(true, true, true), None);
        assert_eq!(off_for(true, false, false), None);
    }

    /// The home's two sockets before the system's; none without a home; the hook's alone under the
    /// override. Mutation: keeping the system socket with no home lists it.
    #[test]
    fn candidates_in_order() {
        let home = || Some(PathBuf::from("/h"));
        let want = [
            "/h/.docker/run/docker.sock",
            "/h/.docker/desktop/docker.sock",
            "/var/run/docker.sock",
        ];
        let want: Vec<PathBuf> = want.iter().map(PathBuf::from).collect();
        assert_eq!(candidates_for(false, Some("/k".into()), home), want);
        assert_eq!(candidates_for(false, None, || None), Vec::<PathBuf>::new());
        assert_eq!(
            candidates_for(true, Some("/k".into()), home),
            [PathBuf::from("/k")]
        );
        assert_eq!(candidates_for(true, None, home), Vec::<PathBuf>::new());
    }
}
