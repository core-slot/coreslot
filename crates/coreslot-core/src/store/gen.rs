use crate::errors::StateError;
use crate::spec::WallNs;
use crate::store::Store;

pub struct Gen {
    pub n: u64,
    pub reconciled_ns: WallNs,
}

impl Store {
    pub fn r#gen(&self) -> Result<Gen, StateError> {
        todo!()
    }
    pub fn now_ns(&self) -> WallNs {
        todo!()
    }
}
