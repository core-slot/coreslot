#![allow(unused_variables)]

use std::time::Duration;

use crate::engine::Engine;
use crate::engine::decide::Clock;
use crate::engine::errors::Refusal;
use crate::engine::grant::Grant;
use crate::engine::report::{HoldView, WaitReason};
use crate::errors::StateError;
use crate::memsample::Sampler;
use crate::spec::Request;

pub struct Ticket {}

pub struct Waiting {
    pub position: u32,
    pub reason: WaitReason,
    pub expected: Option<Duration>,
    pub holders: Vec<HoldView>,
}

pub enum Step {
    Admitted(Grant),
    Waiting(Waiting),
}

impl Engine {
    pub fn enqueue(&self, req: &Request) -> Result<Ticket, Refusal> {
        todo!()
    }
}

impl Ticket {
    pub fn step(&mut self, clock: Clock, sampler: &mut Sampler) -> Result<Step, StateError> {
        todo!()
    }
    pub fn due(&self) -> Duration {
        todo!()
    }
    pub fn withdraw(self) -> Result<(), StateError> {
        todo!()
    }
}
