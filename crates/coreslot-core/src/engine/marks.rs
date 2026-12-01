#![allow(unused_variables)]

use crate::engine::Engine;
use crate::engine::errors::Refusal;

pub struct Target {}

pub struct MarkKind {}

pub struct Marked {}

impl Engine {
    pub fn mark(&self, target: Target, kind: MarkKind, on: bool) -> Result<Marked, Refusal> {
        todo!()
    }
}
