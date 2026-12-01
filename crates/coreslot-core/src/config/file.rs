#![allow(unused_variables)]

use crate::config::Paths;
use crate::errors::StateError;
use crate::spec::Mib;

pub struct Config {
    pub reserve: Mib,
    pub mode: Mode,
    pub telemetry: bool,
}

/// The watchdog's mode (PROTOCOL.md section 7.15).
pub enum Mode {
    Observe,
    Enforce,
}

pub struct Machine {
    pub total: Mib,
    pub headroom: Option<Mib>,
}

pub fn read(paths: &Paths) -> Result<Config, StateError> {
    todo!()
}
pub fn machine() -> Result<Machine, StateError> {
    todo!()
}
