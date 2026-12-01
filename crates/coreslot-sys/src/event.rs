#![allow(unused_variables)]

use std::io;
use std::time::Duration;

pub enum Event {
    Timer,
    Signal(i32),
    ChildExited,
}

pub struct EventLoop {}

impl EventLoop {
    pub fn new(signals: &[i32]) -> io::Result<Self> {
        todo!()
    }
    pub fn arm_timer(&mut self, every: Duration) -> io::Result<()> {
        todo!()
    }
    pub fn watch_child(&mut self, pid: i32) -> io::Result<()> {
        todo!()
    }
    pub fn wait(&mut self, deadline: Option<Duration>) -> io::Result<Option<Event>> {
        todo!()
    }
}

pub fn sleep_until(deadline: Duration) -> io::Result<()> {
    todo!()
}
