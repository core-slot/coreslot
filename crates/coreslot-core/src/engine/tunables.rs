//! The three values that were configuration and are constants now, with Go 0.14.0's defaults.
//! In a build with test hooks the readings `CalmS`, `PostKillS` and `TrimWindowS` replace them,
//! as the suite's configuration file once did; these functions are the only readers of those
//! readings, so every caller of a tunable gets the same value without passing it.

use std::ops::RangeInclusive;

use crate::hooks;

/// The calm, in seconds, that a stopped run waits for before it comes back.
const CALM_S: u64 = 10;
/// The seconds after a stop round before the next may stop anything.
const POST_KILL_S: u64 = 15;
/// The seconds of readings a trimmed hold's reservation looks back over.
const TRIM_WINDOW_S: u64 = 60;

pub fn calm_s() -> u64 {
    tuned("CalmS", CALM_S, 0..=u64::MAX)
}

pub fn post_kill_s() -> u64 {
    tuned("PostKillS", POST_KILL_S, 0..=u64::MAX)
}

pub fn trim_window_s() -> u64 {
    tuned("TrimWindowS", TRIM_WINDOW_S, 2..=3600)
}

/// The reading `name` when it is set and inside `valid`, as the configuration accepted it, else
/// `default`.
fn tuned(name: &str, default: u64, valid: RangeInclusive<u64>) -> u64 {
    let reading = hooks::reading(name).and_then(|n| u64::try_from(n).ok());
    reading.filter(|n| valid.contains(n)).unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With no reading set, each tunable is Go 0.14.0's default. Mutation: a calm of 15 reddens.
    #[test]
    fn the_defaults_are_go_0_14s() {
        assert_eq!([calm_s(), post_kill_s(), trim_window_s()], [10, 15, 60]);
    }

    /// In a build with test hooks, the readings file sets each tunable, and a value the
    /// configuration refused keeps the default. Mutation: ignore the reading, and the first line
    /// reddens.
    #[cfg(feature = "testhooks")]
    #[test]
    fn the_readings_replace_them() {
        use crate::engine::tests::run_helper;
        let dir = crate::config::tests::scratch("tunables");
        let readings = "CalmS 3\nPostKillS 0\nTrimWindowS 2\n";
        std::fs::write(dir.join("readings"), readings).unwrap_or_default();
        let hook = [("CORESLOT_TESTHOOK_DIR", dir.as_os_str())];
        assert_eq!(run_helper("tunables", &[], &hook), ["3 0 2"]);
        let refused = "CalmS -1\nPostKillS -2\nTrimWindowS 3601\n";
        std::fs::write(dir.join("readings"), refused).unwrap_or_default();
        assert_eq!(run_helper("tunables", &[], &hook), ["10 15 60"]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
