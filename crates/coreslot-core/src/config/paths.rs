use std::path::PathBuf;

use crate::errors::StateError;

pub struct Paths {
    pub state_dir: PathBuf,
    pub config_file: PathBuf,
    pub needs_file: PathBuf,
}

impl Paths {
    pub fn location_text(&self) -> String {
        todo!()
    }
}

pub fn paths() -> Result<Paths, StateError> {
    todo!()
}
