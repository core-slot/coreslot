use crate::memsample::PERIOD_NS;
use crate::spec::WallNs;

/// The age past which a stored sample is none: three sampling periods, 6 s.
const STALE_NS: i64 = 3 * PERIOD_NS;

/// Whether a sample taken at `sampled`, by the wall clock, is still one at `now`: taken, not
/// from the future, and at most 6 s old, that age included (PROTOCOL.md section 12.4).
pub fn fresh(sampled: WallNs, now: WallNs) -> bool {
    sampled.0 > 0
        && now
            .checked_sub(sampled)
            .is_some_and(|age| (0..=STALE_NS).contains(&age.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: i64 = 1_000_000_000;

    // The rows of the admission tests (1 s and 2 s old fresh, 7 s old and 2 s ahead stale) and
    // the bounds. Mutation: treat a sample exactly 6 s old as stale → the "6 s" row red.
    #[test]
    fn fresh_table() {
        let now = 1_000_000_000_000_000_000;
        for (name, age, want) in [
            ("1 s", S, true),
            ("2 s", 2 * S, true),
            ("now", 0, true),
            ("6 s", 6 * S, true),
            ("6 s and 1 ns", 6 * S + 1, false),
            ("7 s", 7 * S, false),
            ("from the future", -2 * S, false),
        ] {
            assert_eq!(fresh(WallNs(now - age), WallNs(now)), want, "{name}");
        }
        assert!(!fresh(WallNs(0), WallNs(S)), "never sampled");
        assert!(!fresh(WallNs(-S), WallNs(S)), "before the epoch");
        assert!(fresh(WallNs(i64::MAX), WallNs(i64::MAX)));
        assert!(!fresh(WallNs(1), WallNs(i64::MAX)));
    }
}
