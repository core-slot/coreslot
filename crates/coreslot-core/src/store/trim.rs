#![allow(unused_variables)]

use crate::errors::StateError;
use crate::spec::{HoldName, Mib};
use crate::store::section::Section;

pub struct TrimRequests {}

pub struct TrimRequest {
    pub to: Option<Mib>,
}

impl TrimRequests {
    pub fn get(&self, hold: &HoldName) -> Option<TrimRequest> {
        todo!()
    }
}

impl Section<'_> {
    pub fn write_trim(&self, hold: &HoldName, to: Option<Mib>) -> Result<(), StateError> {
        todo!()
    }
}
