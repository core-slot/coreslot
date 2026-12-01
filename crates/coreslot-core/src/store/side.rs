#![allow(unused_variables)]

use std::ffi::OsString;

use crate::errors::StateError;
use crate::spec::{HoldName, TicketId};
use crate::store::layout::Entry;
use crate::store::section::Section;

pub struct Job {}

pub fn of_ticket(id: &TicketId) -> impl Iterator<Item = (Entry, OsString)> {
    todo!() as std::iter::Empty<_>
}
pub fn of_hold(name: &HoldName) -> impl Iterator<Item = (Entry, OsString)> {
    todo!() as std::iter::Empty<_>
}

impl Section<'_> {
    pub fn remove_side_files(&self, of: Job) -> Result<(), StateError> {
        todo!()
    }
}
