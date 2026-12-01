#![allow(unused_variables)]

use crate::config::Mode;
use crate::engine::Engine;
use crate::engine::errors::Refusal;

impl Engine {
    pub fn set_watch_mode(&self, mode: Mode) -> Result<(), Refusal> {
        todo!()
    }
}
