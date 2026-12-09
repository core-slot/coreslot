//! The pool: a run that waits here offered to other machines over ssh, and run on one of them.

pub mod caller;
pub mod corner;
pub mod offer;
pub mod send;
pub mod serve;
// The home does not grant yet: its `go` line, stream filter and trailer parse are unused.
#[allow(dead_code)]
pub mod wire;
