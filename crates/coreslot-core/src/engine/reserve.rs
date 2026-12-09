//! What a live hold reserves (PROTOCOL.md section 12.1), the room the live holds leave, and the
//! head's expected wait (section 10.3). Every reader of what a hold reserves calls `reserve`: the
//! room, the expected wait and what a client shows.

use std::time::Duration;

use crate::engine::report::measured;
use crate::spec::{Mib, WallNs, cold_start_mib};
use crate::state::room_of;
use crate::store::holds::LiveHold;
use crate::wire::bodies::Hold;

/// What `hold` reserves at `now` on a machine of `total`: its `need` while its run measures it
/// (its command alive and its sample at most 6 s old), the larger of its `need` and `asked` once
/// it does not, and the cold start need of the machine when its body does not parse: unknown is
/// not zero.
pub fn reserve(hold: &LiveHold, now: WallNs, total: Mib) -> Mib {
    hold.body
        .as_ref()
        .map_or_else(|| cold_start_mib(total), |b| reserved(b, now))
}

/// What the parsed body `b` reserves at `now`. A correctness rule with no adversary: its anchor is
/// the holder's own `sampled_ns` and `child_exited`, which only the holder or a writer of the
/// state directory can move, and either can already write any `need`.
fn reserved(b: &Hold, now: WallNs) -> Mib {
    if measured(b, now) {
        return b.need;
    }
    b.need.max(b.asked)
}

/// What the live holds leave of `headroom` at `now` on a machine of `total`: the headroom less
/// `reserve_cfg` and each hold's remaining growth, what it reserves less its footprint. A hold
/// whose body does not parse has no footprint. It may be negative.
pub fn room(headroom: Mib, reserve_cfg: Mib, holds: &[LiveHold], now: WallNs, total: Mib) -> i64 {
    let footprint = |h: &LiveHold| h.body.as_ref().map_or(Mib(0), |b| b.footprint);
    room_of(
        headroom,
        reserve_cfg,
        holds.iter().map(|h| (reserve(h, now, total), footprint(h))),
    )
}

/// What remains at `now` of the typical run time of `b`, in whole seconds: never below 0, and
/// not capped at the typical time (a start ahead of `now`, from a clock that stepped back,
/// leaves more).
pub(crate) fn left_s(b: &Hold, now: WallNs) -> u64 {
    let ran_s = (i128::from(now.0) - i128::from(b.start_ns.0)) / 1_000_000_000;
    let left = i128::from(b.typical_s) - ran_s;
    u64::try_from(left.max(0)).unwrap_or(u64::MAX)
}

/// The expected wait of a head that needs `need` in `room`: 0 with no live hold (the idle rule);
/// otherwise the live holds with a typical run time, soonest to end first, each freeing the
/// larger of what it reserves and its footprint, until the room covers `need`, and the time left
/// to the last one counted. `None` when they never cover it: a hold without a typical run time,
/// a torn one among them, is never expected to end; at least `calm`, the calm a restart head still
/// needs (0 for any other head). The caller has the headroom known.
pub fn expected_wait(
    holds: &[LiveHold],
    need: Mib,
    room: i64,
    now: WallNs,
    calm: Duration,
) -> Option<Duration> {
    if holds.is_empty() {
        return Some(Duration::ZERO);
    }
    let mut ending: Vec<(u64, Mib)> = holds
        .iter()
        .filter_map(|h| h.body.as_ref().filter(|b| b.typical_s > 0))
        .map(|b| (left_s(b, now), reserved(b, now).max(b.footprint)))
        .collect();
    ending.sort_by_key(|&(left, _)| left);
    let (need, mut room, mut w) = (i128::from(need.0), i128::from(room), 0);
    for (left, frees) in ending {
        if room >= need {
            break;
        }
        (room, w) = (room + i128::from(frees.0), left);
    }
    (room >= need).then(|| Duration::from_secs(w).max(calm))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod tests {
    use super::*;
    use crate::spec::{HoldName, Label, Ns, Pid};

    const S: i64 = 1_000_000_000;
    /// The machine of the Go engine tests: its cold start need is 426 MiB.
    pub(crate) const TOTAL: Mib = Mib(1707);
    const RESERVE: Mib = Mib(1024);

    /// A parsed hold of pid 4000 started at 1 that `f` shapes; nothing measured, nothing asked.
    pub(crate) fn hold(f: impl FnOnce(&mut Hold)) -> LiveHold {
        let mut b = Hold {
            label: Label::new(b"h".to_vec()).unwrap(),
            pid: Pid::new(4000).unwrap(),
            start_ns: WallNs(1),
            arrival_ns: WallNs(1),
            need: Mib(0),
            typical_s: 0,
            stops: 0,
            footprint: Mib(0),
            d_user_ns: Ns(0),
            d_sys_ns: Ns(0),
            d_page_wait_ns: Ns(0),
            normal_share: 0.0,
            sampled_ns: WallNs(0),
            victim: false,
            learned: false,
            child_exited: false,
            cpu_ns: Ns(0),
            typical_cpu_s: 0.0,
            stall_ewma: 0.0,
            container: false,
            no_cpu_s: 0,
            asked: Mib(0),
            trimmed: false,
            target: None,
            forced: false,
            pool_from: None,
        };
        f(&mut b);
        LiveHold {
            name: name(b.pid, b.start_ns),
            body: Some(b),
        }
    }

    /// A live hold whose body did not parse.
    pub(crate) fn torn() -> LiveHold {
        LiveHold {
            name: name(Pid::new(4242).unwrap(), WallNs(1)),
            body: None,
        }
    }

    fn name(pid: Pid, start_ns: WallNs) -> HoldName {
        HoldName {
            start_ns,
            pid,
            seq: 1,
            display: b"h".to_vec(),
        }
    }

    /// A hold of `need` with no sample, so that it reserves its need.
    fn need(n: u64) -> LiveHold {
        hold(|b| b.need = Mib(n))
    }

    // A hold that asked for 4000 and reserves 600 at a footprint of 300 reserves its 600 while its
    // run measures it, and its 4000 asked once it does not: the room of 8000 less the 1024
    // reserve subtracts 300 or 3700. A hold without `asked` keeps its need. Each row names its
    // mutation.
    #[test]
    fn reserved_table() {
        let now = WallNs(1_000_000_000 * S);
        let fresh = |b: &mut Hold| {
            (b.need, b.asked, b.footprint) = (Mib(600), Mib(4000), Mib(300));
            b.sampled_ns = WallNs(now.0 - S);
        };
        let stale = |b: &mut Hold| {
            fresh(b);
            b.sampled_ns = WallNs(now.0 - 7 * S);
        };
        for (row, h, want) in [
            // Mutation: always taking the larger of need and asked gives 3276.
            ("fresh following hold reserves need", hold(fresh), 6676),
            // Mutation: reserving need for a hold whose sample is 7 s old (dropping the freshness
            // test) gives 6676.
            ("stale following hold reserves asked", hold(stale), 3276),
            // Mutation: dropping the child_exited clause gives 6676.
            (
                "exited hold reserves asked",
                hold(|b| {
                    fresh(b);
                    b.child_exited = true;
                }),
                3276,
            ),
            // Mutation: applying the rule only to untrimmed holds gives 6676.
            (
                "stale trimmed hold reserves asked",
                hold(|b| {
                    stale(b);
                    b.trimmed = true;
                }),
                3276,
            ),
            // Mutation: taking asked alone for a hold not measured gives 6976.
            (
                "reserved hold without asked unchanged",
                hold(|b| {
                    stale(b);
                    b.asked = Mib(0);
                }),
                6676,
            ),
        ] {
            assert_eq!(room(Mib(8000), RESERVE, &[h], now, TOTAL), want, "{row}");
        }
    }

    // The room is the headroom less the reserve and every live hold's unmeasured need: of 4096
    // MiB, 1024 are the reserve and A's 1 GiB, which leaves B's 2 GiB exactly; with B live none is
    // left. Mutation: forgetting the reserve gives 3072 and 1024.
    #[test]
    fn room_gates_admission() {
        let now = WallNs(S);
        assert_eq!(room(Mib(4096), RESERVE, &[need(1024)], now, TOTAL), 2048);
        let both = [need(1024), need(2048)];
        assert_eq!(room(Mib(4096), RESERVE, &both, now, TOTAL), 0);
    }

    // A hold hands the room back by the footprint its run wrote: of 3584, A's 1 GiB with no
    // footprint leaves 1536 after the reserve; with A's footprint at 1 GiB nothing of it is still
    // to grow and 2560 are left. Mutation: ignoring the footprint gives 1536 both times.
    #[test]
    fn room_counts_footprint() {
        let now = WallNs(S);
        assert_eq!(room(Mib(3584), RESERVE, &[need(1024)], now, TOTAL), 1536);
        let grown = hold(|b| (b.need, b.footprint) = (Mib(1024), Mib(1024)));
        assert_eq!(room(Mib(3584), RESERVE, &[grown], now, TOTAL), 2560);
    }

    // A live hold whose body does not parse (its run rewrites it in place, so a read can be torn)
    // counts at the cold start of the machine, 426 MiB of 1707, not at zero: 2048 MiB of headroom
    // less the 1024 reserve and 426 leaves 598. Mutation: counting it at zero gives 1024.
    #[test]
    fn torn_live_hold_counts_at_cold_start() {
        assert_eq!(reserve(&torn(), WallNs(S), TOTAL), Mib(426));
        assert_eq!(room(Mib(2048), RESERVE, &[torn()], WallNs(S), TOTAL), 598);
    }

    // What a hold shows is what the room subtracts: a stale following hold reserves its 4000
    // asked at a footprint of 300, a fresh one its 500 under a footprint of 900, so 16000 - 1024 -
    // 3700 - 0 = 11276. Mutation: applying the rule in the room alone shows the stale hold at 600.
    #[test]
    fn shown_reservation_matches_room() {
        let now = WallNs(1_000_000_000 * S);
        let a = hold(|b| {
            (b.need, b.asked, b.footprint) = (Mib(600), Mib(4000), Mib(300));
            b.sampled_ns = WallNs(now.0 - 7 * S);
        });
        let b = hold(|b| {
            (b.need, b.footprint) = (Mib(500), Mib(900));
            b.sampled_ns = WallNs(now.0 - S);
        });
        let shown: Vec<Mib> = [&a, &b].map(|h| reserve(h, now, TOTAL)).to_vec();
        assert_eq!(shown, [Mib(4000), Mib(500)]);
        assert_eq!(room(Mib(16000), RESERVE, &[a, b], now, TOTAL), 11276);
    }

    // A hold's time left is its typical run time less what it has run, never below 0 and not
    // capped at the typical time: a start in the future (a clock that stepped back) leaves more
    // than it. Mutation: capping at typical_s reddens "start ahead of now".
    #[test]
    fn hold_left_s() {
        let now = 10_000 * S;
        for (row, start, want) in [
            ("mid run", now - 100 * S, 500),
            ("outlived", now - 900 * S, 0),
            ("start ahead of now", now + 50 * S, 650),
        ] {
            let h = hold(|b| (b.typical_s, b.start_ns) = (600, WallNs(start)));
            let got = left_s(h.body.as_ref().unwrap(), WallNs(now));
            assert_eq!(got, want, "{row}");
        }
    }

    // A hold expected to end frees what it reserves in the head's wait: a stale following hold
    // 10 s into its typical 60 frees its 4000 asked, so a head of 3500 waits 50 s. Mutation:
    // crediting the body's need (600) leaves the wait unknown.
    #[test]
    fn head_wait_credits_reserved() {
        let now = 1_000_000_000 * S;
        let h = hold(|b| {
            (b.need, b.asked, b.footprint) = (Mib(600), Mib(4000), Mib(300));
            (b.sampled_ns, b.start_ns, b.typical_s) =
                (WallNs(now - 7 * S), WallNs(now - 10 * S), 60);
        });
        let w = expected_wait(&[h], Mib(3500), 0, WallNs(now), Duration::ZERO);
        assert_eq!(w, Some(Duration::from_secs(50)));
    }

    // The expected wait of the head of the queue. Mutations: dropping the no-hold branch reddens
    // "no hold, room short"; keeping the listed order instead of sorting by time left reddens
    // "out of order"; returning the partial wait beside an unknown one reddens "partial cover".
    // Go's row "headroom unread, a hold live" is the caller's: it calls this only with the
    // headroom known.
    #[test]
    fn head_wait() {
        let now = 1_000_000 * S;
        let mk = |typical: u64, ago_s: i64, n: u64| {
            hold(|b| (b.typical_s, b.start_ns, b.need) = (typical, WallNs(now - ago_s * S), Mib(n)))
        };
        let rows = [
            ("no hold, room short", 2000, vec![], 0, Some(0)),
            // B is the sooner to end (20 s left against 50 s) though A has the shorter typical
            // time.
            (
                "out of order",
                1500,
                vec![mk(50, 0, 1000), mk(100, 80, 1000)],
                500,
                Some(20),
            ),
            (
                "in order",
                1500,
                vec![mk(100, 80, 1000), mk(50, 0, 1000)],
                500,
                Some(20),
            ),
            (
                "outlived hold covers",
                1000,
                vec![mk(60, 600, 1000)],
                0,
                Some(0),
            ),
            (
                "needed hold without a typical time",
                1000,
                vec![mk(0, 0, 1000)],
                0,
                None,
            ),
            // The hold with a typical time frees 500 at 100 s; the other, without one, is never
            // counted.
            (
                "partial cover",
                2000,
                vec![mk(100, 0, 500), mk(0, 0, 1000)],
                0,
                None,
            ),
            // A torn hold has no typical time: it is never expected to end.
            ("torn hold never ends", 500, vec![torn()], 0, None),
        ];
        for (row, n, holds, room, want) in rows {
            let got = expected_wait(&holds, Mib(n), room, WallNs(now), Duration::ZERO);
            assert_eq!(got, want.map(Duration::from_secs), "{row}");
        }
    }
}
