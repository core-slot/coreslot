#![allow(unused_variables)]

use crate::errors::StateError;
use crate::store::Store;

pub struct RunRecord {}

impl Store {
    pub fn append_run(&self, r: &RunRecord) -> Result<(), StateError> {
        todo!()
    }
    pub fn read_runs(&self) -> Result<(Vec<RunRecord>, usize), StateError> {
        todo!()
    }
}
