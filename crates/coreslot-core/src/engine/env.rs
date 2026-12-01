#![allow(unused_variables)]

use std::ffi::OsString;

use crate::spec::HoldName;

pub fn child_env(
    hold: Option<&HoldName>,
    unbudgeted: Option<&[u8]>,
    telemetry: bool,
    inherited: &[(OsString, OsString)],
) -> Vec<(OsString, OsString)> {
    todo!()
}
