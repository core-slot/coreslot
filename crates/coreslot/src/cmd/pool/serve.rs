//! `coreslot pool-serve`: the peer's end of an offer or stage session. For now it answers an
//! offer and ends; it starts nothing.

use std::fs::File;
use std::io::Read;
use std::os::fd::AsFd;
use std::time::{Duration, SystemTime};

use coreslot_core::config;
use coreslot_sys::event::EventLoop;
use serde_json::Value;

use super::corner::Corner;
use super::offer::answer_offer;
use super::wire::{LINE_MAX, OfferRequest, POOL, PeerEvent, marked};
use crate::exit::{ExitStatus, Io};

/// A request that stops this long between two bytes ends the session.
const SILENCE: Duration = Duration::from_secs(30);

/// Reads the request, evicts what has aged in the corner, and answers in one line marked with
/// the request's nonce. A request without one cannot be answered: that is said on stderr, 64.
pub fn run(io: &mut Io) -> ExitStatus {
    let line = read_line();
    let value: Value = (line.as_deref().ok())
        .and_then(|line| serde_json::from_slice(line).ok())
        .unwrap_or_default();
    let Some(nonce) = value["nonce"].as_str().map(String::from) else {
        let why = line.map_or_else(|e| e.to_string(), |_| "the request has no nonce".into());
        let said = io.err(&format!("coreslot: pool-serve: {why}"));
        return said.map_or_else(|s| s, |()| ExitStatus::Usage);
    };
    let event = match config::paths() {
        Err(_) => withdrawn("state"),
        Ok(paths) => {
            let corner = Corner::new(&paths.state_dir);
            if let Err(e) = corner.evict(SystemTime::now()) {
                let _ = io.err(&format!("coreslot: pool-serve: eviction: {e}"));
            }
            answer(value, &corner)
        }
    };
    let json = serde_json::to_vec(&event).unwrap_or_default();
    let line = String::from_utf8_lossy(&marked(&nonce, &json)).into_owned();
    io.out(line.trim_end())
        .map_or_else(|s| s, |()| ExitStatus::Ok)
}

/// The pool number first, so that a request of another protocol is told so whatever its keys.
fn answer(value: Value, corner: &Corner) -> PeerEvent {
    if value["pool"] != POOL {
        return withdrawn("protocol");
    }
    match serde_json::from_value::<OfferRequest>(value) {
        Err(_) => withdrawn("invalid"),
        Ok(req) if req.stage => withdrawn("stage"),
        Ok(req) => match answer_offer(&req, corner) {
            Ok(event) | Err(event) => event,
        },
    }
}

fn withdrawn(why: &str) -> PeerEvent {
    PeerEvent::Withdrawn { why: why.into() }
}

/// One line from stdin, at most `LINE_MAX` bytes, each read within `SILENCE` of the last; what
/// follows it is a later step's.
fn read_line() -> std::io::Result<Vec<u8>> {
    let mut stdin = File::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    let mut events = EventLoop::new(&[])?;
    events.watch_read(stdin.as_fd(), 0)?;
    let (mut line, mut buf) = (Vec::new(), [0u8; 4096]);
    loop {
        if events.wait(Some(SILENCE))?.is_none() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        let n = stdin.read(&mut buf)?;
        line.extend_from_slice(&buf[..n]);
        if let Some(end) = line.iter().position(|&b| b == b'\n') {
            line.truncate(end);
            return Ok(line);
        }
        if n == 0 || line.len() > LINE_MAX {
            let why = "the request ends before its newline or passes 1 MiB";
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, why));
        }
    }
}
