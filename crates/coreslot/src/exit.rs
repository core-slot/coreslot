#![allow(dead_code)]

pub enum ExitStatus {
    Ok,
    Usage,
    Refusal,
    Internal,
    Degraded,
    DoctorProblem,
    NotExecutable,
    NotFound,
    Interrupted,
    Child(i32),
    ChildSignal(i32),
}

pub struct Io {}
