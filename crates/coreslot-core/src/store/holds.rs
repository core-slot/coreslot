#![allow(unused_variables)]

use crate::errors::StateError;
use crate::spec::HoldName;
use crate::store::Store;
use crate::store::publish::HoldLock;
use crate::store::section::Section;
use crate::wire::bodies::Hold;

pub struct LiveHold {
    pub name: HoldName,
    pub body: Option<Hold>,
}

impl Section<'_> {
    pub fn live_holds(&self) -> Result<(Vec<LiveHold>, Vec<HoldName>), StateError> {
        todo!()
    }
}

impl Store {
    pub fn live_holds_unlocked(&self) -> Result<Vec<LiveHold>, StateError> {
        todo!()
    }
}

impl HoldLock {
    pub fn rewrite(&self, h: &Hold) -> Result<(), StateError> {
        todo!()
    }
    pub fn release(self, s: &Section<'_>) -> Result<(), StateError> {
        todo!()
    }
}
