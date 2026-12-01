use crate::store::Store;

pub enum FormatState {
    Absent,
    Ours,
    Other(u32),
    Malformed,
}

impl Store {
    pub fn read_format(&self) -> FormatState {
        todo!()
    }
}
