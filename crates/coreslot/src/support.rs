#![allow(dead_code, unused_variables)]

use std::time::Duration;

use coreslot_core::config::Mode;
use coreslot_core::engine::Engine;
use coreslot_core::engine::decide::{Clock, Observer};
use coreslot_core::engine::errors::Refusal;
use coreslot_core::engine::report::{HoldView, SectionInfo, Snapshot, TicketView, WaitReason};
use coreslot_core::memsample::Sampler;
use coreslot_core::spec::{HoldName, TicketId};
use coreslot_core::store::Ignored;

use crate::exit::{ExitStatus, Io};

pub struct ModeSource {}

pub fn open_engine(io: &mut Io, strict: bool) -> Result<Engine, ExitStatus> {
    todo!()
}
pub fn observer_for(snap: &Snapshot, ticket: &TicketView, sampler: &mut Sampler) -> Observer {
    todo!()
}
pub fn reason_text(r: &WaitReason, snap: &Snapshot) -> String {
    todo!()
}
pub fn hold_need_text(h: &HoldView) -> String {
    todo!()
}
pub fn section_holder_text(s: &SectionInfo) -> String {
    todo!()
}
pub fn ignored_text(i: &Ignored) -> String {
    todo!()
}
pub fn quiet_labels(snap: &Snapshot) -> String {
    todo!()
}
pub fn mode_text(m: Mode, source: ModeSource) -> String {
    todo!()
}
pub fn refusal(io: &mut Io, command: &str, r: &Refusal) -> ExitStatus {
    todo!()
}
pub fn await_hold(
    engine: &Engine,
    hold: &HoldName,
    bound: Duration,
    done: impl Fn(&HoldView) -> bool,
) -> Option<HoldView> {
    todo!()
}
pub fn await_ticket_gone(engine: &Engine, id: &TicketId, bound: Duration) -> bool {
    todo!()
}

pub struct RealClock;

impl RealClock {
    pub fn now(&self) -> Clock {
        todo!()
    }
    pub fn sleep(&self, d: Duration) {
        todo!()
    }
}
