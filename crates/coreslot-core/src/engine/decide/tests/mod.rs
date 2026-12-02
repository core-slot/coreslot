//! Builders of the snapshots and observers the decision's tests decide on.
#![allow(clippy::unwrap_used)]

mod smoke;

use super::*;
use crate::config::Mode;
use crate::engine::report::{MemView, SectionInfo, WatchView, hold_view};
use crate::engine::reserve::room;
use crate::engine::reserve::tests::TOTAL;
use crate::spec::{Label, Mib, Pid};
use crate::state::room_of;
use crate::store::Ignored;
use crate::store::format::FormatState;
use crate::store::r#gen::Gen;
use crate::store::holds::LiveHold;
use crate::watch::Level;
use crate::wire::names::TicketName;

pub(crate) use crate::engine::reserve::tests::hold;

pub(crate) const S: i64 = 1_000_000_000;
/// The wall clock of every snapshot.
pub(crate) const NOW: WallNs = WallNs(1_000_000 * S);
pub(crate) const RESERVE: Mib = Mib(1024);

/// The id of a ticket of pid 100 with seq `n` and the order key 1000 + `n`, after every hold's
/// arrival.
pub(crate) fn id(n: u32) -> TicketId {
    TicketId {
        order_key: 1000 + u64::from(n),
        pid: Pid::new(100).unwrap(),
        seq: n,
    }
}

/// A live ticket `n` of `need`, last refreshed at the token `mtime`.
pub(crate) fn ticket(n: u32, need: u64, mtime: i64) -> TicketView {
    TicketView {
        name: TicketName::new(id(n), &Label::new(b"t".to_vec()).unwrap()),
        label: crate::spec::Untrusted::new(b"t".to_vec()),
        need: Mib(need),
        created_ns: WallNs(1),
        order_key: id(n).order_key,
        refreshed_ns: mtime,
        position: 1,
        restart: false,
        quiet: false,
        no_stop: false,
        expected_wait: None,
    }
}

/// The state directory at `NOW` and the monotonic time `mono_s`: `tickets` in queue order (their
/// positions are recounted, a dead one keeping 0), `live` holds, and the headroom, `None` when
/// it cannot be read.
pub(crate) fn snap(
    headroom: Option<u64>,
    mut tickets: Vec<TicketView>,
    live: Vec<LiveHold>,
    mono_s: u64,
) -> Snapshot {
    let mut position = 0;
    for t in tickets.iter_mut().filter(|t| t.position != 0) {
        position += 1;
        t.position = position;
    }
    let headroom = headroom.map(Mib);
    let mem = MemView {
        reserved: Mib(0),
        reserve: RESERVE,
        total: TOTAL,
        headroom,
        room: headroom.map(|hr| room(hr, RESERVE, &live, NOW, TOTAL)),
        real_room: headroom.map(|hr| room_of(hr, RESERVE, std::iter::empty())),
    };
    Snapshot {
        format: FormatState::Ours,
        r#gen: Gen {
            n: 1,
            reconciled_ns: WallNs(0),
        },
        section: SectionInfo {
            held: false,
            recorded: None,
        },
        mem: Some(mem),
        watch: WatchView {
            level: Level::Green,
            excess: 0.0,
            sampled_ns: NOW,
            fresh: true,
            mode: Mode::default(),
            configured: None,
            enforce_round_live: false,
            next_victim: None,
            learning: 0,
        },
        holds: (live.iter())
            .map(|h| hold_view(h, NOW, TOTAL, Some(false), (false, false)))
            .collect(),
        live,
        tickets,
        cancel_requests: Vec::new(),
        start_requests: Vec::new(),
        degraded: None,
        ignored: Ignored::default(),
        config_error: None,
        now: Clock {
            wall: NOW,
            mono: MonoNs(mono_s * 1_000_000_000),
            host: HostNs(0),
        },
    }
}

/// The waiter of ticket `n` needing `need`, with the typical run time `typical_s`, deciding inside
/// the section; the gate lets it go, nothing was confirmed, and the kernel's pressure is normal.
pub(crate) fn observer(n: u32, need: u64, typical_s: u64) -> Observer {
    Observer {
        me: id(n),
        request: Request {
            need: Mib(need),
            label: Label::new(b"me".to_vec()).unwrap(),
            restart: false,
            real_memory: false,
            typical_s,
        },
        forced: false,
        confirm: Confirm::NotChecked,
        gate: Gate::Go { record_admit: None },
        pressure_normal: Some(true),
        calm_left: Duration::ZERO,
        in_section: true,
    }
}
