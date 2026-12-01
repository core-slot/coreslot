#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
#![allow(unused_variables)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::spec::{Mib, Untrusted};

pub struct Container {
    pub id: String,
    pub name: Untrusted,
    pub image: Untrusted,
    pub project: Option<Untrusted>,
    pub usage: Mib,
    pub limit: Option<Mib>,
}

pub enum NoReading {
    NoSocket,
    Connect,
    Deadline,
    Http,
    Parse,
}

pub enum Reading {
    Ok {
        vm_mem: Mib,
        containers: Vec<Container>,
    },
    NotRunning,
    OtherEngine,
    NoReading(NoReading),
}

pub fn socket() -> Option<PathBuf> {
    todo!()
}
pub fn read(socket: &Path, deadline: Duration) -> Reading {
    todo!()
}
