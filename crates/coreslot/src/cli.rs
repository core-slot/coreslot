#![allow(dead_code, unused_variables)]

use std::ffi::{OsStr, OsString};
use std::time::Duration;

use coreslot_core::config::Mode;
use coreslot_core::engine::cancel::TicketRef;

pub enum Command {
    Run(RunOpts),
    Status(StatusOpts),
    Cancel(Target),
    Start(TicketRef),
    Move(MoveOpts),
    Quiet(Mark),
    NoStop(Mark),
    Trim(TrimOpts),
    Stop(HoldRef),
    Watch(Mode),
    Doctor(DoctorOpts),
    Stats(StatsOpts),
    Report(ReportOpts),
    Version,
    Help(Option<&'static str>),
}

pub struct RunOpts {}

pub struct StatusOpts {}

pub struct Target {}

pub struct MoveOpts {}

pub struct Mark {}

pub struct TrimOpts {}

pub struct HoldRef {}

pub struct DoctorOpts {}

pub struct StatsOpts {}

pub struct ReportOpts {}

pub struct UsageError {}

pub fn parse(args: impl Iterator<Item = OsString>) -> Result<Command, UsageError> {
    todo!()
}
pub fn parse_duration(s: &OsStr) -> Option<Duration> {
    todo!()
}
