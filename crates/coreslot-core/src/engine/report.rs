#![allow(unused_variables)]

use crate::engine::Engine;
use crate::engine::decide::Clock;
use crate::errors::StateError;
use crate::memsample::Sampler;
use crate::spec::{HoldName, Mib, Pid, TicketId, Untrusted};
use crate::store::Ignored;
use crate::store::format::FormatState;
use crate::store::r#gen::Gen;

pub struct Snapshot {
    pub format: FormatState,
    pub r#gen: Gen,
    pub section: SectionInfo,
    pub mem: Option<MemView>,
    pub watch: WatchView,
    pub holds: Vec<HoldView>,
    pub tickets: Vec<TicketView>,
    pub cancel_requests: Vec<TicketId>,
    pub start_requests: Vec<TicketId>,
    pub degraded: Option<Degraded>,
    pub ignored: Ignored,
    pub config_error: Option<String>,
    pub now: Clock,
}

pub struct SectionInfo {}

pub struct MemView {}

pub struct WatchView {}

pub struct Degraded {}

pub struct HoldView {
    pub name: HoldName,
    pub label: Untrusted,
    pub pid: Pid,
    pub reserved: Mib,
    pub asked: Mib,
    pub target: Option<Mib>,
    pub footprint: Option<Mib>,
    pub measured: bool,
    pub follows: bool,
    pub stoppable: bool,
    pub container: bool,
    pub quiet: bool,
    pub no_stop: bool,
    pub child_exited: bool,
    pub owner_exited: Option<bool>,
    pub no_cpu_s: u64,
}

pub struct TicketView {
    pub id: TicketId,
    pub label: Untrusted,
    pub need: Mib,
    pub position: u32,
    pub stalled_for_observer: bool,
    pub restart: bool,
}

pub enum WaitReason {
    RoomShort,
    WatchLevel,
    WatchSpacing,
    BehindHead,
    BehindTicket,
    RestartCalm,
    RestartMargin,
    Quiet,
    IdleGrowing,
    SectionBusy,
}

impl Engine {
    pub fn snapshot(&self, sampler: &mut Sampler) -> Result<Snapshot, StateError> {
        todo!()
    }
}

pub fn format_size(a: Mib) -> String {
    todo!()
}
pub fn format_pair(a: Mib, b: Mib) -> (String, String) {
    todo!()
}
