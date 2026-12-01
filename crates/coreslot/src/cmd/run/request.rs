#![allow(dead_code, unused_variables)]

use coreslot_core::engine::Engine;
use coreslot_core::spec::Request;

use crate::cli::{RunOpts, UsageError};

pub struct NeedSource {}

pub fn request(opts: &RunOpts, engine: &Engine) -> Result<(Request, NeedSource), UsageError> {
    todo!()
}
