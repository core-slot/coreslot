//! The line a waiting run prints at the start of its wait and every 30 s after, such as
//! `coreslot: waiting for mem 3 GiB: position 2 (1m00s); needs 3 GiB, 1 GiB free; holders: gate
//! pid 4711 mem 1 GiB (3m12s)`.

use std::fs::File;
use std::os::fd::AsFd;
use std::os::unix::fs::FileTypeExt;
use std::time::Duration;

use coreslot_core::engine::Engine;
use coreslot_core::engine::ticket::Waiting;
use coreslot_core::memsample::Sampler;
use coreslot_core::spec::{Request, WallNs, format_mib};

use crate::exit::Io;
use crate::support::{RealClock, holders_text, reason_text};
use crate::text::duration_text;

/// What the first line adds when stdin is a pipe: the command writing it may hold the memory this
/// run waits for and block until this run reads, and coreslot cannot see the pipe's other end.
const PIPE_NOTE: &str = "; stdin is a pipe: if the command writing it holds a grant, it may be \
waiting for this run to read; run the whole pipeline under one coreslot run";
/// What the first line alone adds.
const ADVICE: &str =
    "; if your tool has a time limit, run this in the background or raise the limit";

/// The waiting lines of one wait: what the first one adds is said once.
pub struct WaitingLine {
    first: bool,
    pipe: bool,
}

impl WaitingLine {
    /// The lines of a wait whose stdin is `io`'s.
    pub fn new(io: &Io) -> WaitingLine {
        let stdin = io
            .stdin
            .as_ref()
            .and_then(|s| s.as_fd().try_clone_to_owned().ok());
        let meta = stdin.and_then(|fd| File::from(fd).metadata().ok());
        WaitingLine {
            first: true,
            pipe: meta.is_some_and(|m| m.file_type().is_fifo()),
        }
    }

    /// The line of a run asking `req` that has waited `waited` and was left waiting as `w`
    /// says. Why it waits and the holders come from one snapshot of `engine`; a container request
    /// with a hold live waits on neither the queue nor the holds, so its line gives neither. A
    /// snapshot that fails leaves them out. Every label passes through the escaper.
    pub fn render(
        &mut self,
        engine: &Engine,
        req: &Request,
        w: &Waiting,
        waited: Duration,
        sampler: &mut Sampler,
    ) -> String {
        let snap = engine.snapshot(Some(sampler), || RealClock.now()).ok();
        let why = snap.as_ref().map(|s| reason_text(&w.reason, s, req));
        let why = why.filter(|t| !t.is_empty()).map(|t| format!("; {t}"));
        let now = snap.as_ref().map_or(WallNs(0), |s| s.now.wall);
        let mut holds = snap.map(|s| s.holds).unwrap_or_default();
        let mut place = format!(": position {}", w.position);
        if req.real_memory && !holds.is_empty() {
            (place, holds) = (String::new(), Vec::new());
        }
        let first = std::mem::replace(&mut self.first, false);
        let pipe = if first && self.pipe { PIPE_NOTE } else { "" };
        format!(
            "coreslot: waiting for mem {}{place} ({}){}{}{pipe}{}",
            format_mib(req.need),
            duration_text(waited),
            why.unwrap_or_default(),
            holders_text(&holds, now),
            if first { ADVICE } else { "" },
        )
    }
}
