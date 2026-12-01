#![allow(unused_variables)]

use crate::memsample::Sampler;
use crate::spec::Mib;
use crate::store::holds::LiveHold;

pub enum Confirm {
    Fits,
    Short { room: i64 },
    NotChecked,
}

pub fn confirm_room(
    sampler: &mut Sampler,
    holds: &[LiveHold],
    need: Mib,
    reserve_cfg: Mib,
) -> Confirm {
    todo!()
}
