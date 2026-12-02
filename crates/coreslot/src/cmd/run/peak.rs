//! What a run's listings of its command's tree measured, for its run-log line (PROTOCOL.md
//! section 20): the largest footprint, the mean, the sustained level and the readings its window
//! is learned from.

use coreslot_core::spec::Mib;

/// How many shared ticks in a row a level must hold to be the run's sustained level.
const SUSTAIN_TICKS: usize = 5;

/// The largest footprint of the command's tree, `None` while no listing succeeded; the listings
/// that succeeded, summed and counted; the largest, over every `SUSTAIN_TICKS` tick readings in a
/// row, of their least, `None` while no such row has been seen; and the attempt's footprints, one
/// per listing that succeeded, kept only for a hold that reserves memory.
#[derive(Debug, Default)]
#[allow(dead_code, reason = "the run's record reads it")]
pub struct Peak {
    pub max: Option<Mib>,
    pub sum_mib: u64,
    pub samples: u64,
    pub sustained: Option<Mib>,
    pub readings: Vec<Mib>,
    row: [u64; SUSTAIN_TICKS],
    row_n: usize,
}

impl Peak {
    /// Records one listing of the tree; `None` is one that failed.
    pub fn listing(&mut self, read: Option<Mib>) {
        if let Some(m) = read {
            self.sum_mib = self.sum_mib.saturating_add(m.0);
            self.samples = self.samples.saturating_add(1);
            self.max = self.max.max(Some(m));
        }
    }

    /// Records one shared tick's listing; one that failed ends the row.
    pub fn tick(&mut self, read: Option<Mib>) {
        let Some(m) = read else {
            self.row_n = 0;
            return;
        };
        if let Some(slot) = self.row.get_mut(self.row_n % SUSTAIN_TICKS) {
            *slot = m.0;
        }
        self.row_n = self.row_n.saturating_add(1);
        if self.row_n < SUSTAIN_TICKS {
            return;
        }
        let least = self.row.iter().min().map(|&m| Mib(m));
        self.sustained = self.sustained.max(least);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ticks(reads: &[Option<u64>]) -> Option<Mib> {
        let mut p = Peak::default();
        reads.iter().for_each(|r| p.tick(r.map(Mib)));
        p.sustained
    }

    /// The sustained level is the largest least of five tick readings in a row, and a failed tick
    /// ends the row. Mutations: keep the row through a failed tick, and the failed row has a
    /// level; take the row's largest, and the first row gives 9.
    #[test]
    fn sustained_rows() {
        let some = |v: &[u64]| v.iter().map(|&m| Some(m)).collect::<Vec<_>>();
        assert_eq!(ticks(&some(&[9, 2, 9, 9, 9])), Some(Mib(2)));
        assert_eq!(ticks(&some(&[9, 2, 9, 9, 9, 9, 9])), Some(Mib(9)));
        assert_eq!(ticks(&some(&[5, 5, 5, 5])), None);
        let failed = [Some(9), Some(9), Some(9), Some(9), None, Some(9)];
        assert_eq!(ticks(&failed), None);
        let mut p = Peak::default();
        [Some(3), None, Some(7)]
            .into_iter()
            .for_each(|r| p.listing(r.map(Mib)));
        assert_eq!((p.max, p.sum_mib, p.samples), (Some(Mib(7)), 10, 2));
    }
}
