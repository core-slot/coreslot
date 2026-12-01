use crate::errors::StateError;
use crate::spec::TicketId;

pub enum Open {
    State(StateError),
    OtherFormat(u32),
}

pub enum Refusal {
    NotAdmittedAtOnce,
    Timeout,
    Cancelled,
    Strict(StateError),
    OtherFormat(u32),
    GaveUp,
    SectionHeld,
    NoSuchTicket,
    NoSuchHold,
    Ambiguous(Vec<TicketId>),
    Live,
}

pub struct ExitClass {}

impl Refusal {
    pub fn exit(&self) -> ExitClass {
        todo!()
    }
    pub fn text(&self) -> String {
        todo!()
    }
}
