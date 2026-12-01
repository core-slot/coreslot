#![allow(unused_variables)]

use crate::engine::decide::How;
use crate::errors::StateError;
use crate::spec::{HoldName, Mib, WallNs};
use crate::store::publish::HoldLock;

pub struct Grant {
    pub hold: HoldLock,
    pub name: HoldName,
    pub how: How,
    pub need: Mib,
    pub arrival_ns: WallNs,
}

pub struct RunEnd {}

impl Grant {
    pub fn release(self, end: &RunEnd) -> Result<(), StateError> {
        todo!()
    }
}
