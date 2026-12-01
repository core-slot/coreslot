#![allow(unused_variables)]

use crate::spec::HostNs;
use crate::store::watch::WatchState;
use crate::watch::Level;

pub enum AdmissionPath {
    Head,
    Passer,
    Idle,
    Forced,
    Container,
    Restart,
}

pub enum GateReason {
    WatchLevel(Level),
    WatchSpacing,
    RestartCalm,
    RestartMargin,
    IdleGrowing,
}

pub enum Gate {
    Go,
    Hold(GateReason),
}

pub struct HostView {
    pub pressure_normal: Option<bool>,
    pub headroom_fell_1g_in_60s: bool,
}

pub fn machine_gate(path: AdmissionPath, watch: &WatchState, host: &HostView, now: HostNs) -> Gate {
    todo!()
}
