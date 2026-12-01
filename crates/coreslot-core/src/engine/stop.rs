#![allow(unused_variables)]

use crate::engine::Engine;
use crate::engine::errors::Refusal;
use crate::memsample::Sampler;
use crate::spec::HoldName;

pub struct Stopped {}

impl Engine {
    pub fn stop(&self, hold: &HoldName, sampler: &mut Sampler) -> Result<Stopped, Refusal> {
        todo!()
    }
}
