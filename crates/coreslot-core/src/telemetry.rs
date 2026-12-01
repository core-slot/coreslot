#![allow(unused_variables)]

use std::io;

use crate::memsample::{HostSample, Sampler};
use crate::spec::Label;
use crate::store::Store;
use crate::watch::{Level, RunningHold};

pub struct Recorder {}

pub struct Event {}

pub struct Fields {}

impl Recorder {
    pub fn new(store: &Store, run_id: &str, label: &Label, enabled: bool) -> Recorder {
        todo!()
    }
    pub fn emit(&mut self, event: Event, fields: &Fields) -> io::Result<()> {
        todo!()
    }
    pub fn sample(
        &mut self,
        host: &HostSample,
        holds: &[RunningHold],
        level: Level,
    ) -> io::Result<()> {
        todo!()
    }
    pub fn memory_line(&mut self, sampler: &mut Sampler) -> io::Result<()> {
        todo!()
    }
}
