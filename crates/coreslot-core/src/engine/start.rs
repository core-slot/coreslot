#![allow(unused_variables)]

use crate::engine::Engine;
use crate::engine::errors::Refusal;
use crate::spec::TicketId;

pub struct StartRequested {}

impl Engine {
    pub fn start_now(&self, id: &TicketId) -> Result<StartRequested, Refusal> {
        todo!()
    }
}
