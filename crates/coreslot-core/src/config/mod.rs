#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]

pub mod file;
pub mod paths;

pub use file::{Config, Machine, Mode, machine, read};
pub use paths::{Paths, paths};
