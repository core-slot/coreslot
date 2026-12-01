#[cfg(feature = "testhooks")]
static CALLBACK: std::sync::OnceLock<fn(&'static str)> = std::sync::OnceLock::new();

#[cfg(feature = "testhooks")]
pub fn set(f: fn(&'static str)) {
    let _ = CALLBACK.set(f);
}

#[cfg(feature = "testhooks")]
pub fn point(name: &'static str) {
    if let Some(f) = CALLBACK.get() {
        f(name);
    }
}

#[cfg(not(feature = "testhooks"))]
#[inline(always)]
pub fn point(_name: &'static str) {}

#[cfg(all(test, feature = "testhooks"))]
mod tests {
    use std::sync::Mutex;

    static REACHED: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

    fn record(name: &'static str) {
        REACHED.lock().unwrap_or_else(|e| e.into_inner()).push(name);
    }

    #[test]
    fn a_point_reaches_the_callback() {
        super::set(record);
        super::point("reap.after-wait");
        let reached = REACHED.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(*reached, ["reap.after-wait"]);
    }
}
