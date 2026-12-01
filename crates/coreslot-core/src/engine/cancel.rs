#![allow(unused_variables)]

use crate::engine::Engine;
use crate::engine::errors::Refusal;
use crate::spec::{Label, TicketId};

pub enum TicketRef {
    Id(TicketId),
    Label(Label),
}

pub struct Cancelled {}

impl Engine {
    pub fn cancel(&self, target: TicketRef) -> Result<Cancelled, Refusal> {
        todo!()
    }
}
