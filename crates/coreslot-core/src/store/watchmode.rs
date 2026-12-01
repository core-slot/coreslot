#![allow(unused_variables)]

use crate::config::Mode;
use crate::errors::StateError;
use crate::store::Store;
use crate::store::section::Section;

impl Store {
    pub fn watch_mode(&self) -> Option<Mode> {
        todo!()
    }
}

impl Section<'_> {
    pub fn set_watch_mode(&self, mode: Option<Mode>) -> Result<(), StateError> {
        todo!()
    }
}
