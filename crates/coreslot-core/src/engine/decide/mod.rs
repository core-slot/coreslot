#![allow(unused_variables)]

use std::time::Duration;

use crate::engine::confirm::Confirm;
use crate::engine::gate::Gate;
use crate::engine::report::{Snapshot, WaitReason};
use crate::spec::{HostNs, MonoNs, Request, TicketId, WallNs};

#[cfg(test)]
mod tests;

pub struct Clock {
    pub wall: WallNs,
    pub mono: MonoNs,
    pub host: HostNs,
}

pub struct History {}

pub struct Observer {
    pub me: TicketId,
    pub request: Request,
    pub typical_s: u64,
    pub forced: bool,
    pub confirm: Confirm,
    pub gate: Gate,
}

pub enum How {
    Turn,
    Duration,
    OutOfTurn,
    Idle,
    Forced,
    Container,
}

pub enum Decision {
    Admit(How),
    Wait(WaitReason, Option<Duration>),
    Cancelled,
}

pub fn decide(snap: &Snapshot, me: &Observer, history: History) -> (Decision, History) {
    todo!()
}
