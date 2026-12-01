#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
#![allow(unused_variables)]

pub use crate::spec::MAX_STOPS;
use crate::spec::{Label, Mib};
use crate::store::runlog::RunRecord;

pub struct LabelStats {}

pub fn of(label: &Label, runs: &[RunRecord]) -> LabelStats {
    todo!()
}
pub fn need_of(stats: &LabelStats) -> Option<Mib> {
    todo!()
}
pub fn follows_use(stats: &LabelStats) -> bool {
    todo!()
}
