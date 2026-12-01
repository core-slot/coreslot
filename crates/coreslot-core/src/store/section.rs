#![allow(unused_variables)]

use std::ffi::OsStr;
use std::marker::PhantomData;
use std::time::Duration;

use crate::errors::StateError;
use crate::spec::HoldName;
use crate::store::Store;
use crate::store::layout::Entry;
use crate::store::publish::HoldLock;
use crate::wire::bodies::Hold;

pub enum Busy {
    Held,
    OtherFormat(u32),
    State(StateError),
}

pub struct Section<'a>(PhantomData<&'a Store>);

pub struct QueuedTicket {}

impl Store {
    pub fn enter(&self, bound: Duration) -> Result<Section<'_>, Busy> {
        todo!()
    }
}

impl Section<'_> {
    pub fn tickets(&self) -> Result<Vec<QueuedTicket>, StateError> {
        todo!()
    }
    pub fn publish_hold(&self, h: &Hold) -> Result<(HoldName, HoldLock), StateError> {
        todo!()
    }
    pub fn remove(&self, e: Entry, name: &OsStr) -> Result<(), StateError> {
        todo!()
    }
    pub fn bump_gen(&self) -> Result<(), StateError> {
        todo!()
    }
    pub fn write_degraded(&self, reason: &[u8]) -> Result<(), StateError> {
        todo!()
    }
    pub fn clear_degraded(&self) -> Result<(), StateError> {
        todo!()
    }
}
