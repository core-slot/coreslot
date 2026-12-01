#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]

pub mod admitlock;
pub mod bodies;
pub mod escape;
pub mod files;
pub mod names;
pub mod strict;
