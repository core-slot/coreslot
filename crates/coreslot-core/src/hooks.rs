#![allow(unused_variables)]

use std::path::PathBuf;

use crate::spec::Mib;

pub struct GetentHook {}

pub fn install() {
    todo!()
}
pub fn point(name: &'static str) {
    todo!()
}
pub fn realtime_offset_ns() -> i64 {
    todo!()
}
pub fn headroom_override() -> Option<Mib> {
    todo!()
}
pub fn reading(name: &str) -> Option<i64> {
    todo!()
}
pub fn docker_socket() -> Option<PathBuf> {
    todo!()
}
pub fn getent() -> Option<GetentHook> {
    todo!()
}
pub fn panic_at(site: &'static str) {
    todo!()
}
pub fn parse_go_duration(s: &[u8]) -> Option<i64> {
    todo!()
}
