#![allow(unused_variables)]

use crate::errors::StateError;
use crate::spec::{HoldName, TicketId};
use crate::store::section::Section;

impl Section<'_> {
    pub fn move_marks(&self, from: &TicketId, to: &HoldName) -> Result<(), StateError> {
        todo!()
    }
}
