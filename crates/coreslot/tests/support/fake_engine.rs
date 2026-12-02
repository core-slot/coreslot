//! A canned Docker engine on a unix socket under a short directory of its own. It answers each
//! connection once, by its request path, records the request lines, and stops within a few
//! milliseconds of its drop (by itself after 30 s).
#![allow(dead_code)]

use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::json;

pub const MIB: u64 = 1 << 20;

/// What the engine does with one request.
pub enum Answer {
    /// A status line with this status, a blank line and the body.
    Reply(u16, Vec<u8>),
    /// These bytes as they are.
    Raw(Vec<u8>),
    /// Nothing, until the engine is dropped.
    Stall,
    /// The answer after a pause.
    After(Duration, Box<Answer>),
}

pub struct Engine {
    pub sock: PathBuf,
    dir: PathBuf,
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Engine {
    pub fn serve(route: impl Fn(&str) -> Answer + Send + 'static) -> Engine {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Relaxed);
        let dir = PathBuf::from(format!("/tmp/csfe-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let sock = dir.join("e.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        listener.set_nonblocking(true).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (seen, stopped) = (requests.clone(), stop.clone());
        let thread = thread::spawn(move || {
            let give_up = Instant::now() + Duration::from_secs(30);
            while !stopped.load(Relaxed) && Instant::now() < give_up {
                match listener.accept() {
                    Ok((conn, _)) => answer(conn, &route, &seen, &stopped),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => pause(Duration::ZERO, &stopped),
                    Err(_) => return,
                }
            }
        });
        let thread = Some(thread);
        Engine {
            sock,
            dir,
            requests,
            stop,
            thread,
        }
    }

    /// The request lines received, in order.
    pub fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn answer(
    mut conn: UnixStream,
    route: &dyn Fn(&str) -> Answer,
    seen: &Mutex<Vec<String>>,
    stop: &AtomicBool,
) {
    conn.set_nonblocking(false).unwrap();
    let _ = conn.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = conn.set_write_timeout(Some(Duration::from_secs(2)));
    let (mut head, mut buf) = (Vec::new(), [0; 1024]);
    while !head.windows(4).any(|w| w == b"\r\n\r\n") && head.len() < 8192 {
        match conn.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => head.extend_from_slice(&buf[..n]),
        }
    }
    let line = head.split(|&b| b == b'\r').next().unwrap_or_default();
    let line = String::from_utf8_lossy(line).into_owned();
    let mut a = route(line.split(' ').nth(1).unwrap_or_default());
    seen.lock().unwrap().push(line);
    loop {
        match a {
            Answer::After(d, next) => {
                pause(d, stop);
                a = *next;
            }
            Answer::Stall => return pause(Duration::from_secs(30), stop),
            Answer::Reply(status, body) => {
                let head = format!("HTTP/1.0 {status} X\r\nContent-Type: application/json\r\n\r\n");
                return drop(conn.write_all(&[head.as_bytes(), &body].concat()));
            }
            Answer::Raw(bytes) => return drop(conn.write_all(&bytes)),
        }
    }
}

/// Sleeps for `d`, at least 2 ms, or until the engine stops.
fn pause(d: Duration, stop: &AtomicBool) {
    let end = Instant::now() + d;
    loop {
        thread::sleep(Duration::from_millis(2));
        if Instant::now() >= end || stop.load(Relaxed) {
            return;
        }
    }
}

/// A container id of 64 `c`.
pub fn id(c: char) -> String {
    c.to_string().repeat(64)
}

/// One container of a canned Docker Desktop: its stats answer `status`, and a limit of 0 is a
/// container that stopped.
pub struct Fake {
    pub id: String,
    pub name: String,
    pub image: String,
    pub labels: Vec<(&'static str, String)>,
    pub usage: u64,
    pub inactive: u64,
    pub limit: u64,
    pub status: u16,
}

impl Fake {
    /// A container named as its id, of image `x`, using 10 MiB of 100 MiB.
    pub fn new(id: &str) -> Fake {
        let (id, name, image, labels) = (id.to_owned(), id.to_owned(), "x".to_owned(), Vec::new());
        Fake {
            id,
            name,
            image,
            labels,
            usage: 10 * MIB,
            inactive: 0,
            limit: 100 * MIB,
            status: 200,
        }
    }
}

/// A canned Docker Desktop: its info, its list (padded with `pad` spaces) and each container's
/// stats, every answer `slow` late.
pub struct Desktop {
    pub os: &'static str,
    pub mem: u64,
    pub containers: Vec<Fake>,
    pub pad: usize,
    pub slow: Duration,
}

/// Docker Desktop with 8 GiB and these containers.
pub fn desktop(containers: Vec<Fake>) -> Desktop {
    Desktop {
        os: "Docker Desktop",
        mem: 8 << 30,
        containers,
        pad: 0,
        slow: Duration::ZERO,
    }
}

impl Desktop {
    pub fn serve(self) -> Engine {
        Engine::serve(move |path| Answer::After(self.slow, Box::new(self.answer(path))))
    }

    pub fn answer(&self, path: &str) -> Answer {
        let body = |v: serde_json::Value| v.to_string().into_bytes();
        if path == "/info" {
            let info = json!({"OperatingSystem": self.os, "MemTotal": self.mem});
            return Answer::Reply(200, body(info));
        }
        if path == "/containers/json" {
            let list = self.containers.iter().map(|c| {
                let labels: serde_json::Map<_, _> = c.labels.iter().map(|(k, v)| (k.to_string(), json!(v))).collect();
                json!({"Id": c.id, "Names": [format!("/{}", c.name)], "Image": c.image, "Labels": labels})
            });
            let list = body(json!(list.collect::<Vec<_>>()));
            return Answer::Reply(200, [&b"["[..], &vec![b' '; self.pad], &list[1..]].concat());
        }
        let ours = |c: &&Fake| path.starts_with(&format!("/containers/{}/stats", c.id));
        let Some(c) = self.containers.iter().find(ours) else {
            return Answer::Reply(404, b"{}".to_vec());
        };
        let stats = json!({"memory_stats": {"usage": c.usage, "limit": c.limit, "stats": {"inactive_file": c.inactive}}});
        Answer::Reply(c.status, body(stats))
    }
}
