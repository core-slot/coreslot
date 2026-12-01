//! A trimmed or learned hold's reservation follows its run's footprint: the largest of its last
//! readings plus a margin, never above the need it asked for.

use std::collections::VecDeque;

use crate::spec::Mib;

/// The least a following hold keeps reserved above its recent footprint.
pub const MARGIN_MIN_MIB: Mib = Mib(256);
/// ... or this share of the need asked, whichever is larger.
pub const MARGIN_DIVISOR: u64 = 10;

/// What a following hold keeps reserved above its recent footprint: max(256 MiB, asked / 10).
pub fn margin(asked: Mib) -> Mib {
    MARGIN_MIN_MIB.max(Mib(asked.0 / MARGIN_DIVISOR))
}

// A learned run's reservation follows its footprint over a window learned per label (PROTOCOL.md
// sections 12.5 and 20): 1.5 times the longest gap its label's runs recorded, at least
// `TAIL_FLOOR_S` seconds, `TAIL_DEFAULT_S` while fewer than `TAIL_MIN_WINDOWS` runs recorded one,
// never more than `TAIL_MAX_WINDOW_S`. None is configurable.
pub const TAIL_FACTOR_NUM: u64 = 3;
pub const TAIL_FACTOR_DEN: u64 = 2;
pub const TAIL_FLOOR_S: u64 = 120;
pub const TAIL_DEFAULT_S: u64 = 600;
pub const TAIL_MIN_WINDOWS: usize = 3;
/// A day.
pub const TAIL_MAX_WINDOW_S: u64 = 86_400;

/// A window over a run's footprint readings, one per tree listing that succeeded, and the
/// reservation they give.
#[derive(Clone, Debug)]
pub struct Tail {
    asked: Mib,
    window: usize,
    /// The last readings, oldest first, at most `window` of them.
    readings: VecDeque<Mib>,
}

impl Tail {
    /// A window of `window` readings (a smaller value than 1 spans 1) for a hold that asked for
    /// `asked`.
    pub fn new(asked: Mib, window: usize) -> Tail {
        Tail {
            asked,
            window: window.max(1),
            readings: VecDeque::new(),
        }
    }

    /// Records one reading that succeeded. A listing that failed is not a reading: the caller
    /// pushes nothing for it.
    pub fn push(&mut self, reading: Mib) {
        if self.full() {
            self.readings.pop_front();
        }
        self.readings.push_back(reading);
    }

    /// Whether the window holds as many readings as it spans.
    pub fn full(&self) -> bool {
        self.readings.len() >= self.window
    }

    /// What the hold reserves: the need asked until the window is full, then
    /// min(asked, recent + margin(asked)), recent the largest reading in the window, the newest
    /// included. Counting the newest reading is the rise with growth, a lowered hold's only
    /// protection on its way up: its anchor is the run's own reading of its tree from the kernel,
    /// which no label, run log or hold body moves.
    pub fn need(&self) -> Mib {
        let recent = match self.readings.iter().max() {
            Some(&recent) if self.full() => recent,
            _ => return self.asked,
        };
        let m = margin(self.asked);
        // recent + m reaches the need asked, or would overflow.
        match self.asked.checked_sub(m) {
            Some(below) if recent <= below => recent.saturating_add(m),
            _ => self.asked,
        }
    }

    /// Makes the window span `window` readings (at least 1) when that is fewer than it spans,
    /// keeping the newest readings it holds. It never lengthens the window.
    pub fn shorten(&mut self, window: usize) {
        let window = window.max(1);
        if window >= self.window {
            return;
        }
        self.window = window;
        while self.readings.len() > window {
            self.readings.pop_front();
        }
    }
}

/// The window, in readings, that would never have reserved less than a later reading of the
/// series, for a hold that asked for `asked` (PROTOCOL.md section 20, `mem_window_s`): with m =
/// margin(asked) and readings numbered from 1, for each reading j that has a later one, F the
/// largest later reading and u the last reading at or before j that is at least F − m (0 when
/// none), the largest j − u + 1. `None` under two readings. O(n log n).
pub fn gap(readings: &[Mib], asked: Mib) -> Option<usize> {
    if readings.len() < 2 {
        return None;
    }
    let m = margin(asked);
    // later[j]: the largest reading after reading j (0-based), for every reading but the last.
    let mut later: Vec<Mib> = readings
        .iter()
        .skip(1)
        .rev()
        .scan(Mib(0), |largest, &r| {
            *largest = (*largest).max(r);
            Some(*largest)
        })
        .collect();
    later.reverse();
    // Readings with their 0-based positions, strictly decreasing from bottom to top.
    let mut stack: Vec<(usize, Mib)> = Vec::new();
    let mut n = 0;
    for (j, (&r, &f)) in readings.iter().zip(&later).enumerate() {
        while stack.last().is_some_and(|&(_, top)| top <= r) {
            stack.pop();
        }
        stack.push((j, r));
        // The stack's readings that are at least F − m form a prefix: the topmost of it is u.
        let need = f.saturating_sub(m);
        let k = stack.partition_point(|&(_, s)| s >= need);
        // u is 1-based, 0 when no reading at or before j is at least F − m; it is at most j + 1.
        let u = k
            .checked_sub(1)
            .and_then(|top| stack.get(top))
            .map_or(0, |&(i, _)| i + 1);
        n = n.max(j + 2 - u);
    }
    Some(n)
}

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests {
    use super::*;

    /// Pushes the readings and returns the need after each one.
    fn push_all(tail: &mut Tail, readings: &[u64]) -> Vec<u64> {
        readings
            .iter()
            .map(|&r| {
                tail.push(Mib(r));
                tail.need().0
            })
            .collect()
    }

    fn mibs(readings: &[u64]) -> Vec<Mib> {
        readings.iter().copied().map(Mib).collect()
    }

    /// A small deterministic generator for the property loops below.
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
    }

    // The need asked holds until the window has as many readings as it spans, and with none at
    // all. Mutation: following from the first reading (dropping the count check) gives 500 after
    // the first reading instead of 4000.
    #[test]
    fn tail_keeps_asked_until_window_full() {
        let mut tail = Tail::new(Mib(4000), 3);
        assert_eq!(tail.need(), Mib(4000));
        assert!(!tail.full());
        assert_eq!(push_all(&mut tail, &[100, 100, 100]), [4000, 4000, 500]);
        assert!(tail.full());
    }

    // Recent is the largest of the last window readings (margin 400 for a need of 4000).
    // Mutations: using the newest reading gives 600 after the 200 instead of 1300; using the
    // oldest gives 500 there.
    #[test]
    fn tail_follows_largest_of_window() {
        let mut tail = Tail::new(Mib(4000), 3);
        let got = push_all(&mut tail, &[100, 900, 200, 150, 150, 150]);
        assert_eq!(got, [4000, 4000, 1300, 1300, 600, 550]);
    }

    // The margin is a tenth of the need asked with a floor of 256 MiB. Mutation: dropping the
    // floor gives margin(1000) = 100 and margin(1) = 0.
    #[test]
    fn tail_margin() {
        for (asked, want) in [(1000, 256), (11665, 1166), (1, 256), (0, 256)] {
            assert_eq!(margin(Mib(asked)), Mib(want), "{asked}");
        }
    }

    // A footprint at or above the need asked reserves the need asked, never more, and a need
    // asked below the margin is never exceeded either. Mutation: dropping the cap gives 5256 and
    // 1156.
    #[test]
    fn tail_never_above_asked() {
        let mut tail = Tail::new(Mib(1000), 1);
        assert_eq!(push_all(&mut tail, &[5000, 900]), [1000, 1000]);
        let mut small = Tail::new(Mib(100), 0);
        assert_eq!(push_all(&mut small, &[0, u64::MAX]), [100, 100]);
    }

    // A reading counts in the need that follows its push, so the reservation rises in the same
    // tick as the footprint. Mutation: leaving the newest reading out of recent gives 500
    // instead of 3400.
    #[test]
    fn tail_rises_at_once() {
        let mut tail = Tail::new(Mib(4000), 3);
        push_all(&mut tail, &[100, 100, 100]);
        tail.push(Mib(3000));
        assert_eq!(tail.need(), Mib(3400));
    }

    // Shortening keeps the newest readings and never lengthens. Mutation: keeping the oldest
    // readings (1 and 2) gives 258 after the 0 instead of 261.
    #[test]
    fn tail_shorten_keeps_newest() {
        let mut tail = Tail::new(Mib(1000), 5);
        push_all(&mut tail, &[1, 2, 3, 4, 5]);
        tail.shorten(10);
        assert_eq!(tail.need(), Mib(261), "after shorten(10)");
        tail.shorten(2);
        tail.push(Mib(0));
        assert_eq!(tail.need(), Mib(261), "after shorten(2) and a 0: 5 + 256");
        tail.push(Mib(0));
        assert_eq!(tail.need(), Mib(256), "after a second 0");
    }

    /// For any need asked, window and readings, the need stays within 1 and the need asked, and
    /// once the window is full it covers the newest reading plus the margin, up to the need asked.
    fn check_tail(asked: u64, window: usize, readings: &[u64]) {
        let mut tail = Tail::new(Mib(asked), window);
        for (i, &reading) in readings.iter().enumerate() {
            tail.push(Mib(reading));
            let need = tail.need().0;
            assert!(
                (1..=asked).contains(&need),
                "asked {asked} window {window}: need {need}"
            );
            let floor = asked.min(reading.saturating_add(margin(Mib(asked)).0));
            if i + 1 >= window {
                assert!(
                    need >= floor,
                    "asked {asked} window {window}: need {need} below {floor}"
                );
            }
        }
    }

    // The fuzz property of the Go tests: its seeds (the first two fill their window: asked 4000
    // over 3, asked 1 over 1), then generated cases. Mutation: need returning 0 once the window
    // is full → red on the seeds.
    #[test]
    fn tail_property() {
        check_tail(4000, 3, &[100, 900, 200]);
        check_tail(1, 1, &[u64::from(u32::MAX)]);
        check_tail(1, 1, &[]);
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for _ in 0..500 {
            let asked = 1 + rng.below(1 << 30);
            let window = usize::try_from(1 + rng.below(120)).unwrap_or(1);
            let len = rng.below(200);
            let readings: Vec<u64> = (0..len).map(|_| rng.below(1 << 32)).collect();
            check_tail(asked, window, &readings);
        }
    }

    /// mem_window_s in readings, computed from its definition in quadratic time.
    fn gap_reference(rs: &[u64], asked: u64) -> usize {
        let m = margin(Mib(asked)).0;
        let mut n = 0;
        for j in 1..rs.len() {
            let f = rs[j..].iter().copied().max().unwrap_or(0);
            let u = (1..=j)
                .rev()
                .find(|&i| rs[i - 1] >= f.saturating_sub(m))
                .unwrap_or(0);
            n = n.max(j - u + 1);
        }
        n
    }

    /// Whether a tail of `window` readings, fed the series, never reserves less than a later
    /// reading that is at most the need asked.
    fn covers(rs: &[u64], asked: u64, window: usize) -> bool {
        let mut tail = Tail::new(Mib(asked), window);
        rs.iter().enumerate().all(|(t, &r)| {
            tail.push(Mib(r));
            rs[t + 1..]
                .iter()
                .all(|&later| later > asked || tail.need().0 >= later)
        })
    }

    // A slow climb after a low stretch counts in full, looking forward to the largest reading
    // still to come; a window one reading shorter reserves too little. Mutation: looking back
    // from each reading to the largest earlier one gives 1.
    #[test]
    fn gap_counter_example() {
        let rs = [100, 100, 100, 400, 700, 1000, 1300, 1600];
        assert_eq!(gap(&mibs(&rs), Mib(4000)), Some(7));
        assert!(covers(&rs, 4000, 7) && !covers(&rs, 4000, 6));
    }

    // A climb of k readings, each step above the margin, gives k; a dip of d readings between
    // equal peaks gives d + 1; a flat series gives 1; one reading gives none. Mutation: dropping
    // the + 1 gives 0 for the flat series.
    #[test]
    fn gap_shapes() {
        for (rs, want) in [
            (&[0, 500, 1000, 1500][..], Some(4)),
            (&[3000, 0, 0, 0, 3000], Some(4)),
            (&[800, 800, 800], Some(1)),
            (&[800], None),
            (&[], None),
        ] {
            assert_eq!(gap(&mibs(rs), Mib(4000)), want, "{rs:?}");
        }
    }

    // The 1650 at the end lengthens the gap behind the 0 at reading 6 back to the 1300 at reading
    // 1. Mutation: computing the gap only at the newest reading gives 2.
    #[test]
    fn gap_later_peak_lengthens_earlier_gap() {
        let rs = [1300, 0, 0, 1000, 0, 0, 1250, 0, 1650];
        assert_eq!(gap(&mibs(&rs), Mib(4000)), Some(6));
    }

    fn check_gap(rs: &[u64], asked: u64) {
        let got = gap(&mibs(rs), Mib(asked));
        let want = (rs.len() >= 2).then(|| gap_reference(rs, asked));
        assert_eq!(got, want, "{rs:?} asked {asked}");
        if let Some(n) = got {
            assert!(
                covers(rs, asked, n),
                "a window of {n} does not cover {rs:?} (asked {asked})"
            );
        }
    }

    // The fuzz property of the Go tests: gap equals the definition, and a window of that many
    // readings never reserves less than a later reading at most the need asked. Its seeds, then
    // generated series of up to 64 readings. Mutation: taking the stack's bottom instead of the
    // topmost reading at least F − m gives 5 instead of 3 for the second seed.
    #[test]
    fn gap_property() {
        check_gap(&[100, 100, 100, 400, 700, 1000, 1300, 1600], 4000);
        check_gap(&[400, 0, 300, 0, 0, 300], 0);
        assert_eq!(gap(&mibs(&[400, 0, 300, 0, 0, 300]), Mib(0)), Some(3));
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        for _ in 0..2000 {
            let asked = rng.below(1 << 16);
            let len = rng.below(65);
            // A narrow range of values for some series, so that readings tie and fall within the
            // margin of one another.
            let top = if rng.below(2) == 0 { 8193 } else { 600 };
            let rs: Vec<u64> = (0..len).map(|_| rng.below(top)).collect();
            check_gap(&rs, asked);
        }
    }
}
