#![allow(unused_variables)]

use crate::engine::errors::Open;

pub struct FailOpen {
    pub reason: Vec<u8>,
    pub publish_hold: bool,
    pub record_degraded: bool,
}

pub fn fail_open_for(e: &Open) -> FailOpen {
    todo!()
}
