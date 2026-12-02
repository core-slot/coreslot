//! What a run's listings of its command's tree measured, for its run-log line (PROTOCOL.md
//! section 20): the largest footprint, the mean, the sustained level, all in KiB, and the readings
//! its window is learned from.

use coreslot_core::spec::{Kib, Mib};

/// How many shared ticks in a row a level must hold to be the run's sustained level.
const SUSTAIN_TICKS: usize = 5;

/// The largest footprint of the command's tree, `None` while no listing succeeded; the listings
/// that succeeded, summed and counted; the largest, over every `SUSTAIN_TICKS` tick readings in a
/// row, of their least, `None` while no such row has been seen; and the attempt's footprints in
/// MiB, one per listing that succeeded, kept only for a hold that reserves memory.
#[derive(Debug, Default)]
pub struct Peak {
    pub max: Option<Kib>,
    pub sum_kib: u64,
    pub samples: u64,
    pub sustained: Option<Kib>,
    pub readings: Vec<Mib>,
    row: [u64; SUSTAIN_TICKS],
    row_n: usize,
}

impl Peak {
    /// Records one listing of the tree; `None` is one that failed.
    pub fn listing(&mut self, read: Option<Kib>) {
        if let Some(k) = read {
            self.sum_kib = self.sum_kib.saturating_add(k.0);
            self.samples = self.samples.saturating_add(1);
            self.max = self.max.max(Some(k));
        }
    }

    /// Records one shared tick's listing; one that failed ends the row.
    pub fn tick(&mut self, read: Option<Kib>) {
        let Some(k) = read else {
            self.row_n = 0;
            return;
        };
        if let Some(slot) = self.row.get_mut(self.row_n % SUSTAIN_TICKS) {
            *slot = k.0;
        }
        self.row_n = self.row_n.saturating_add(1);
        if self.row_n < SUSTAIN_TICKS {
            return;
        }
        let least = self.row.iter().min().map(|&k| Kib(k));
        self.sustained = self.sustained.max(least);
    }

    /// The mean footprint of the listings that succeeded, in whole MiB; `None` before the first.
    pub fn mean(&self) -> Option<u64> {
        self.sum_kib.checked_div(self.samples).map(|k| k >> 10)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ticks(reads: &[Option<u64>]) -> Option<Kib> {
        let mut p = Peak::default();
        reads.iter().for_each(|r| p.tick(r.map(Kib)));
        p.sustained
    }

    /// The sustained level is the largest least of five tick readings in a row, and a failed tick
    /// ends the row. Mutations: keep the row through a failed tick, and the failed row has a
    /// level; take the row's largest, and the first row gives 9.
    #[test]
    fn sustained_rows() {
        let some = |v: &[u64]| v.iter().map(|&m| Some(m)).collect::<Vec<_>>();
        assert_eq!(ticks(&some(&[9, 2, 9, 9, 9])), Some(Kib(2)));
        assert_eq!(ticks(&some(&[9, 2, 9, 9, 9, 9, 9])), Some(Kib(9)));
        assert_eq!(ticks(&some(&[5, 5, 5, 5])), None);
        let failed = [Some(9), Some(9), Some(9), Some(9), None, Some(9)];
        assert_eq!(ticks(&failed), None);
    }

    /// The peak and the mean keep the KiB the listings read, as the reference client does: a
    /// 2047.5 MiB listing is a peak of 2096640 KiB. Mutation: cut each listing to whole MiB (the
    /// peak reads 2096128, the mean 1023).
    #[test]
    fn the_peak_keeps_kib() {
        let mut p = Peak::default();
        [Some(2_096_640), None, Some(1023)]
            .into_iter()
            .for_each(|r| p.listing(r.map(Kib)));
        assert_eq!(
            (p.max, p.samples, p.mean()),
            (Some(Kib(2_096_640)), 2, Some(1024))
        );
    }
}
