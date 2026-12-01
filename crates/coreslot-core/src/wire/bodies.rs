#![allow(unused_variables)]

use crate::spec::{HoldName, Label, Mib, WallNs};
use crate::wire::strict::Malformed;

pub struct Ticket {
    pub label: Label,
    pub need: Mib,
    pub created_ns: WallNs,
    pub restart: bool,
}

pub struct Hold {}

impl Ticket {
    pub fn decode(b: &[u8]) -> Result<Self, Malformed> {
        todo!()
    }
    pub fn encode(&self) -> Vec<u8> {
        todo!()
    }
}

impl Hold {
    pub fn decode(b: &[u8], name: &HoldName) -> Result<Self, Malformed> {
        todo!()
    }
    pub fn encode_padded(&self, len: usize) -> Vec<u8> {
        todo!()
    }
}
