#![allow(unused_variables)]

pub struct StrictObject {}

pub struct Malformed {}

pub fn read_strict(bytes: &[u8]) -> Result<StrictObject, Malformed> {
    todo!()
}
