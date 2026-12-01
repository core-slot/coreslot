#![allow(unused_variables)]

use crate::engine::Engine;
use crate::engine::cancel::TicketRef;
use crate::engine::errors::Refusal;
use crate::spec::TicketId;

pub enum Place {
    First,
    Last,
    Before(TicketId),
    After(TicketId),
}

pub struct Moved {}

impl Engine {
    pub fn move_ticket(&self, ticket: TicketRef, place: Place) -> Result<Moved, Refusal> {
        todo!()
    }
}
