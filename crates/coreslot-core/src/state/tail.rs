#![allow(unused_variables)]

use crate::spec::{Mib, MonoNs};

pub struct Tail {}

impl Tail {
    pub fn push(&mut self, reading: Mib, at: MonoNs) {
        todo!()
    }
    pub fn need(&self, asked: Mib) -> Mib {
        todo!()
    }
    pub fn full(&self) -> bool {
        todo!()
    }
}
