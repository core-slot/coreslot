use std::ffi::OsString;

use crate::errors::StateError;
use crate::store::Store;

pub struct ResetOutcome {}

pub enum ResetRefused {
    Live(Vec<OsString>),
    SectionHeld,
    State(StateError),
}

impl Store {
    pub fn reset(&self) -> Result<ResetOutcome, ResetRefused> {
        todo!()
    }
}
