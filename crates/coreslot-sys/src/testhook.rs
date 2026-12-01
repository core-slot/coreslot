//! The test hooks' seam inside this crate: `coreslot-core`'s hooks set the callback at start, and
//! a pause point here calls it. Without the `testhooks` feature a point is an empty function.

#[cfg(feature = "testhooks")]
static CALLBACK: std::sync::OnceLock<fn(&'static str)> = std::sync::OnceLock::new();

/// Stores the callback that every later point calls. Only the first call has an effect.
#[cfg(feature = "testhooks")]
pub fn set(f: fn(&'static str)) {
    let _ = CALLBACK.set(f);
}

/// Calls the stored callback with the point's name; does nothing when none is stored.
#[cfg(feature = "testhooks")]
pub fn point(name: &'static str) {
    if let Some(f) = CALLBACK.get() {
        f(name);
    }
}

/// Without the `testhooks` feature a point does nothing.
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

    fn ignore(_name: &'static str) {}

    #[test]
    fn a_point_reaches_the_callback_set_first() {
        super::set(record);
        super::set(ignore);
        super::point("reap.after-wait");
        let reached = REACHED.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(*reached, ["reap.after-wait"]);
    }
}
