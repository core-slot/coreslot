#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
#![allow(unused_variables)]

use std::path::Path;

use crate::spec::Mib;

pub struct Needs {}

pub struct Entry {
    pub no_restart: bool,
    pub mem: Option<Mib>,
}

pub struct NeedsError {}

pub fn load(path: &Path) -> Result<Needs, NeedsError> {
    todo!()
}
pub fn parse(text: &str) -> Result<Needs, NeedsError> {
    todo!()
}
