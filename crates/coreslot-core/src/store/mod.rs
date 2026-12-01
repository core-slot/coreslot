#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
#![allow(unused_variables)]

pub mod degraded;
pub mod format;
pub mod r#gen;
pub mod holds;
pub mod layout;
pub mod marks;
pub mod policy;
pub mod publish;
pub mod reconcile;
pub mod reset;
pub mod runlog;
pub mod section;
pub mod side;
pub mod trim;
pub mod watch;
pub mod watchmode;

use std::ffi::OsStr;
use std::path::Path;

use coreslot_sys::fs::{Dir, OpenHow};

use crate::errors::StateError;
use crate::store::layout::Entry;
use crate::store::policy::{Opened, Stray};

pub struct Store {}

pub struct Ignored {}

impl Store {
    pub fn open(state_dir: &Path) -> Result<Store, StateError> {
        todo!()
    }
    pub fn dir(&self, e: Entry) -> Result<Dir, StateError> {
        todo!()
    }
    pub fn open_entry(&self, e: Entry, name: &OsStr, how: OpenHow) -> Result<Opened, Stray> {
        todo!()
    }
    pub fn count_ignored(&self) -> Ignored {
        todo!()
    }
}
