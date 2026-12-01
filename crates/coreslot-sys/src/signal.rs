pub struct SigSet {}

pub struct Inherited {
    pub mask: SigSet,
    pub sigpipe_ignored: bool,
    pub ignored: SigSet,
}

pub fn inherited() -> &'static Inherited {
    todo!()
}
