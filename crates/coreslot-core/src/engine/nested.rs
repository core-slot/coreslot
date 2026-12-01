#![allow(unused_variables)]

use std::ffi::OsString;

use coreslot_sys::fs::Stat;

use crate::memsample::Sampler;
use crate::spec::HoldName;
use crate::store::Store;

pub enum Nested {
    PassThrough { parent: HoldName },
    Unbudgeted { reason: OsString },
    Own,
}

pub fn decide_nested(
    env: &[(OsString, OsString)],
    fd3: Option<&Stat>,
    sampler: &mut Sampler,
    store: &Store,
) -> Nested {
    todo!()
}
