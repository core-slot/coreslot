#![allow(unused_variables)]

use crate::engine::Engine;
use crate::engine::errors::Refusal;
use crate::spec::{HoldName, Mib};

pub struct TrimRequested {}

impl Engine {
    pub fn trim(&self, hold: &HoldName, to: Option<Mib>) -> Result<TrimRequested, Refusal> {
        todo!()
    }
}
