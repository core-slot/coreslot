pub enum Entry {
    Format,
    AdmitLock,
    Gen,
    WatchJson,
    TrimJson,
    WatchMode,
    Degraded,
    Queue,
    Holds,
    Cancel,
    Start,
    Order,
    Quiet,
    NoStop,
    Log,
    Telemetry,
    Config,
    Needs,
}

pub struct Row {
    pub entry: Entry,
    pub name: &'static str,
    pub dir: bool,
    pub per_job: Option<PerJob>,
    pub lock_carrying: bool,
    pub reset_keeps: bool,
}

pub enum PerJob {
    OfTicket,
    OfHold,
    OfEither,
}

pub const LAYOUT: &[Row] = &[];
