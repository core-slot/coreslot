#![allow(unused_variables)]

use crate::engine::decide::Clock;
use crate::memsample::{Reading, Tree};
use crate::state::Tail;
use crate::store::trim::TrimRequest;
use crate::wire::bodies::Hold;

pub struct TickInput<'a> {
    pub tree: Reading<Tree>,
    pub tail: &'a Tail,
    pub trim: Option<TrimRequest>,
    pub no_stop: bool,
    pub container: bool,
    pub now: Clock,
    pub trim_window_s: u64,
}

pub fn next_body(prev: &Hold, t: &TickInput<'_>) -> Hold {
    todo!()
}
