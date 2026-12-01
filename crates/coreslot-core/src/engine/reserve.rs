#![allow(unused_variables)]

use std::time::Duration;

use crate::spec::{Mib, WallNs};
use crate::store::holds::LiveHold;

pub fn reserve(hold: &LiveHold, now: WallNs) -> Mib {
    todo!()
}
pub fn margin(need: Mib) -> Mib {
    todo!()
}
pub fn room(headroom: Mib, reserve_cfg: Mib, holds: &[LiveHold], now: WallNs) -> i64 {
    todo!()
}
pub fn expected_wait(holds: &[LiveHold], need: Mib, now: WallNs) -> Option<Duration> {
    todo!()
}
