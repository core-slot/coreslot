#![allow(unused_variables)]

use crate::memsample::HostSample;
use crate::spec::{HoldName, HostNs, WallNs};

pub enum Level {
    Green,
    Unknown,
    Yellow,
    Red,
    Floor,
}

pub struct Thresholds;

pub struct Detector {}

pub struct RunningHold {
    pub name: HoldName,
    pub start_ns: WallNs,
    pub d_user_ns: u64,
    pub d_sys_ns: u64,
    pub d_page_wait_ns: u64,
    pub normal_share: f64,
    pub learned: bool,
    pub victim: bool,
    pub left_s: Option<f64>,
}

impl Detector {
    pub fn advance(
        &mut self,
        prev: Option<&HostSample>,
        next: &HostSample,
        holds: &[RunningHold],
        room: i64,
    ) -> Level {
        todo!()
    }
}

pub struct StopRound {
    pub stop: Vec<HoldName>,
    pub kept: Vec<Kept>,
    pub floor: bool,
}

pub struct Kept {}

pub fn choose(
    d: &Detector,
    holds: &[RunningHold],
    now: HostNs,
    post_kill_s: u64,
) -> Option<StopRound> {
    todo!()
}
