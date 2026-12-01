pub mod cancel;
pub mod classify;
pub mod confirm;
pub mod decide;
pub mod env;
pub mod errors;
pub mod failopen;
pub mod gate;
pub mod grant;
pub mod holder;
pub mod marks;
pub mod nested;
pub mod order;
pub mod report;
pub mod reserve;
pub mod reset;
pub mod start;
pub mod stop;
pub mod ticket;
pub mod trim;
pub mod tunables;
pub mod watchmode;

use crate::config::Config;
use crate::engine::errors::Open;
use crate::errors::StateError;
use crate::store::Store;

pub struct Engine {}

impl Engine {
    pub fn open() -> Result<Engine, Open> {
        todo!()
    }
    pub fn store(&self) -> &Store {
        todo!()
    }
    pub fn config(&self) -> Result<Config, StateError> {
        todo!()
    }
}
