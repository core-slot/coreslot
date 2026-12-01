use crate::errors::StateError;
use crate::store::section::Section;

pub struct Reconciled {}

impl Section<'_> {
    pub fn reconcile(&self) -> Result<Reconciled, StateError> {
        todo!()
    }
}
