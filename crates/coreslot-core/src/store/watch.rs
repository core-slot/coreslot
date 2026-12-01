#![allow(unused_variables)]

use crate::errors::StateError;
use crate::store::Store;
use crate::store::section::Section;

pub struct WatchState {}

impl Store {
    pub fn read_watch(&self) -> WatchState {
        todo!()
    }
}

impl Section<'_> {
    pub fn write_watch(&self, w: &WatchState) -> Result<(), StateError> {
        todo!()
    }
}
