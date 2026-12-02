//! The confirmation of the room (PROTOCOL.md section 12.1, step 6a): the room rebuilt from one
//! instant, the headroom read around one listing of the live holds' trees.

use crate::engine::reserve::reserve;
use crate::hooks;
use crate::memsample::{self, ListingFailed, Sampler};
use crate::spec::{Mib, ProcRoot, WallNs};
use crate::state::room_of;
use crate::store::holds::LiveHold;

/// What the confirmation found: the request fits the confirmed room, built on `headroom`; it does
/// not; or nothing was confirmed (no hold live, or a headroom reading failed), which admits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Confirm {
    Fits { headroom: Mib, room: i64 },
    Short { room: i64 },
    NotChecked,
}

/// Confirms that `need` fits the room at this instant, at `now` on a machine of `total`: the
/// headroom read before and after one listing of every live hold's tree, the lower of the two,
/// and each measured tree's footprint in place of the one its run last wrote. A hold that cannot
/// be measured keeps its written footprint; when the listing fails, all do. It runs after the room
/// test passed on the written footprints, so it only ever refuses. It stops a request taking
/// memory that a hold freed and another took again, or that a hold freed and the headroom already
/// counts, between that hold's last write and this admission; its anchor is the kernel's process
/// table and headroom, read by this process inside the section, which no hold body or other
/// party's file feeds.
pub fn confirm_room(
    sampler: &mut Sampler,
    holds: &[LiveHold],
    need: Mib,
    reserve_cfg: Mib,
    now: WallNs,
    total: Mib,
) -> Confirm {
    if holds.is_empty() {
        return Confirm::NotChecked;
    }
    let got = confirmed(holds, reserve_cfg, now, total, headroom, |roots| {
        sampler.footprints(roots)
    });
    verdict(need, got)
}

/// The headroom admission reads: the test hook's in a test build, else the kernel's.
fn headroom() -> Option<Mib> {
    hooks::headroom_override().or_else(memsample::headroom)
}

/// The headroom used and the room built from the readings `headroom`, `measure`, `headroom` in
/// that order; `None` when a headroom reading fails. Only parsed holds are measured: a torn hold
/// keeps no footprint.
fn confirmed(
    holds: &[LiveHold],
    reserve_cfg: Mib,
    now: WallNs,
    total: Mib,
    mut headroom: impl FnMut() -> Option<Mib>,
    measure: impl FnOnce(&[ProcRoot]) -> Result<Vec<Option<Mib>>, ListingFailed>,
) -> Option<(Mib, i64)> {
    let roots: Vec<ProcRoot> = holds
        .iter()
        .filter_map(|h| h.body.as_ref())
        .map(|b| ProcRoot {
            pid: b.pid,
            start: b.start_ns,
        })
        .collect();
    let first = headroom();
    let measured = measure(&roots).unwrap_or_default();
    let low = first?.min(headroom()?);
    // The measurements follow the parsed holds in order; a missing one keeps the written value.
    let mut measured = measured.into_iter();
    let footprints = holds.iter().map(|h| match &h.body {
        Some(b) => measured.next().flatten().unwrap_or(b.footprint),
        None => Mib(0),
    });
    let reserved = holds.iter().map(|h| reserve(h, now, total));
    Some((low, room_of(low, reserve_cfg, reserved.zip(footprints))))
}

/// Whether `need` fits the confirmed room.
fn verdict(need: Mib, confirmed: Option<(Mib, i64)>) -> Confirm {
    match confirmed {
        None => Confirm::NotChecked,
        Some((headroom, room)) if i128::from(need.0) <= i128::from(room) => {
            Confirm::Fits { headroom, room }
        }
        Some((_, room)) => Confirm::Short { room },
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::engine::reserve::tests::{TOTAL, hold, torn};
    use crate::spec::Pid;

    const RESERVE: Mib = Mib(1024);
    const NOW: WallNs = WallNs(1_000_000_000_000_000_000);

    /// Another client's live hold of `need` at pid `pid`, started at `start`, whose run last
    /// wrote `footprint`.
    fn other(pid: i64, start: i64, need: u64, footprint: u64) -> LiveHold {
        hold(|b| {
            (b.pid, b.start_ns) = (Pid::new(pid).unwrap(), WallNs(start));
            (b.need, b.footprint) = (Mib(need), Mib(footprint));
        })
    }

    /// A machine whose headroom offers `room` above the reserve at the first reading and `fall`
    /// less at the second, and whose listing measures the trees `trees` gives by pid and start
    /// (`None`: the listing fails). It returns the confirmation of `need` and the roots listed.
    fn confirm(
        holds: &[LiveHold],
        need: u64,
        room: u64,
        fall: u64,
        trees: Option<&[((i64, i64), u64)]>,
    ) -> (Confirm, Vec<(i32, i64)>) {
        let mut readings = [room + RESERVE.0, room + RESERVE.0 - fall].into_iter();
        let mut listed = Vec::new();
        let measure = |roots: &[ProcRoot]| {
            listed = roots.iter().map(|r| (r.pid.get(), r.start.0)).collect();
            let trees: HashMap<_, _> = trees.ok_or(ListingFailed)?.iter().copied().collect();
            let by_root = |r: &ProcRoot| trees.get(&(i64::from(r.pid.get()), r.start.0));
            Ok(roots.iter().map(|r| by_root(r).map(|&m| Mib(m))).collect())
        };
        let got = confirmed(
            holds,
            RESERVE,
            NOW,
            TOTAL,
            || readings.next().map(Mib),
            measure,
        );
        (verdict(Mib(need), got), listed)
    }

    // A hold whose run wrote 3072 MiB of its 4096 and whose tree now holds nothing has freed
    // memory the headroom already counts: the 3072 MiB the room test admits on the written
    // footprint (4096 of room) is refused in the confirmed room of 2048. Mutation: building the
    // room on the written footprints admits it.
    #[test]
    fn confirmation_refuses_memory_a_hold_freed() {
        let a = other(4001, 1, 4096, 3072);
        let (got, _) = confirm(&[a], 3072, 6144, 0, Some(&[((4001, 1), 0)]));
        assert_eq!(got, Confirm::Short { room: 2048 });
    }

    // Two holds share a pid: one whose run had another start, which the listing does not find,
    // and the live run's. The first keeps its written footprint, so 3072 MiB still fits.
    // Mutation: giving each hold the measurement of the first root with its pid gives the earlier
    // hold the live tree's 512 and refuses.
    #[test]
    fn confirmation_matches_trees_by_pid_and_start() {
        let holds = [other(4002, 1, 4096, 3072), other(4002, 2, 512, 512)];
        let (got, listed) = confirm(&holds, 3072, 6144, 0, Some(&[((4002, 2), 512)]));
        assert_eq!(listed, [(4002, 1), (4002, 2)]);
        let want = Confirm::Fits {
            headroom: Mib(7168),
            room: 5120,
        };
        assert_eq!(got, want);
    }

    // One hold freed memory and another took it before either wrote again: the headroom never
    // moved, yet the written room is 6144 MiB and the room at this instant 3072. A 4096 MiB
    // request is refused in the confirmed room. Mutation: confirming on a fresh headroom with the
    // written footprints admits it in a room of 6144.
    #[test]
    fn confirmation_sees_memory_moved_between_holds() {
        let holds = [other(4003, 1, 4096, 3072), other(4004, 1, 4096, 3072)];
        let trees = [((4003, 1), 0), ((4004, 1), 3072)];
        let (got, _) = confirm(&holds, 4096, 8192, 0, Some(&trees));
        assert_eq!(got, Confirm::Short { room: 3072 });
    }

    // Memory taken between the two headroom readings counts: the lower reading builds the room.
    // Mutation: confirming on the first reading alone admits it in a room of 5120.
    #[test]
    fn confirmation_takes_the_lower_headroom() {
        let a = other(4005, 1, 4096, 3072);
        let (got, _) = confirm(&[a], 3072, 6144, 3072, Some(&[((4005, 1), 3072)]));
        assert_eq!(got, Confirm::Short { room: 2048 });
    }

    // A hold the listing has no entry for, and every hold when the listing fails, keeps its
    // written footprint: 3072 MiB fits the written room of 5120. Mutations: counting an
    // unmeasured hold at 0 refuses; refusing when the listing fails refuses.
    #[test]
    fn an_unmeasured_hold_keeps_its_written_footprint() {
        for trees in [Some(&[][..]), None] {
            let a = other(4006, 1, 4096, 3072);
            let (got, _) = confirm(&[a], 3072, 6144, 0, trees);
            let want = Confirm::Fits {
                headroom: Mib(7168),
                room: 5120,
            };
            assert_eq!(got, want, "listing ok {}", trees.is_some());
        }
    }

    // An admission reports the room it was confirmed in: a hold measured above its written
    // footprint leaves more room than the written one (2048). Mutation: building the room on the
    // written footprints reports 2048.
    #[test]
    fn an_admission_carries_the_confirmed_room() {
        let a = other(4007, 1, 4096, 0);
        let (got, _) = confirm(&[a], 1024, 6144, 0, Some(&[((4007, 1), 2048)]));
        let want = Confirm::Fits {
            headroom: Mib(7168),
            room: 4096,
        };
        assert_eq!(got, want);
    }

    // A headroom that cannot be read gates nothing: with a hold live the confirmation admits.
    // Mutation: reading a failed headroom as 0 refuses.
    #[test]
    fn unread_headroom_gates_nothing() {
        let holds = [other(4008, 1, 1024, 0)];
        let got = confirmed(&holds, RESERVE, NOW, TOTAL, || None, |_| Ok(vec![None]));
        assert_eq!(verdict(Mib(2048), got), Confirm::NotChecked);
    }

    // A torn hold is not listed and keeps no footprint: it reserves the cold start need of the
    // machine, 426, in full. Mutation: measuring it at its name's pid lists 4242.
    #[test]
    fn torn_hold_is_not_measured() {
        let holds = [torn(), other(4009, 1, 1024, 0)];
        let (got, listed) = confirm(&holds, 4096, 6144, 0, Some(&[((4009, 1), 1024)]));
        assert_eq!(listed, [(4009, 1)]);
        let want = Confirm::Fits {
            headroom: Mib(7168),
            room: 6144 - 426,
        };
        assert_eq!(got, want);
    }

    // Nothing is measured with no hold live. Mutation: dropping the guard lists the table.
    #[test]
    fn no_confirmation_with_no_hold_live() {
        let mut sampler = Sampler::new();
        let got = confirm_room(&mut sampler, &[], Mib(512), RESERVE, NOW, TOTAL);
        assert_eq!(got, Confirm::NotChecked);
    }
}
