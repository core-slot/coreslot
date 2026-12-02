//! A run's own hold as each tick of its watchdog rewrites it (PROTOCOL.md sections 7.4, 12.5 and
//! 23.1): what the tick measured, whether a stop round may list the hold, and what it reserves
//! while its run follows what it uses or once a request to trim it was found. It is pure: the tick
//! lists the tree, reads the marks and `trim.json`, carries what spans ticks, and writes the body.

use crate::engine::decide::Clock;
use crate::memsample::{PERIOD_NS, Reading, Tree, TreeTimes};
use crate::spec::{Mib, Ns};
use crate::state::Tail;
use crate::store::trim::TrimRequest;
use crate::watch;
use crate::wire::bodies::Hold;

/// What one tick read, and what its run carries from tick to tick.
pub struct TickInput<'a> {
    /// The tick's listing of the command's tree.
    pub tree: Reading<Tree>,
    /// The attempt's window over the listings that succeeded, built with the need the hold was
    /// published with.
    pub tail: &'a Tail,
    /// This tick's request in `trim.json` for the hold; `None` when no entry names it.
    pub trim: Option<TrimRequest>,
    /// The hold stays out of stop rounds: a do-not-stop mark stands, or the run refused a round
    /// while marked and has read no other since.
    pub no_stop: bool,
    /// The run is container work: its command is a container client, or a tick found one in its
    /// tree.
    pub container: bool,
    pub now: Clock,
    /// The trim window, in seconds of the tree's 1 s listings.
    pub trim_window_s: u64,
    /// The attempt follows what it uses from its start (section 12.5); it holds for the attempt.
    pub follows: bool,
    /// The command may be stopped and run again: it runs in a process group of its own and its
    /// run may restart. It holds for the attempt.
    pub stoppable: bool,
    /// The tree's times since the run's previous tick.
    pub d: TreeTimes,
    /// The tree's quiet time as the run counts it, 0 under the mark.
    pub no_cpu_s: u64,
}

/// The tick period in seconds, over which the stall share is smoothed.
const PERIOD_S: f64 = PERIOD_NS as f64 / 1e9;

const NO_TIME: TreeTimes = TreeTimes {
    user_ns: 0,
    sys_ns: 0,
    page_wait_ns: None,
};

/// The body the tick writes after `prev`, the body the run's previous tick built (written or not)
/// or, before its first, the one its command's start wrote. A tree the tick could not read (a
/// failed listing, a live tree none of whose processes could be read, a command gone) is written
/// as measured at 0 with no time, `cpu_ns` and `stall_ewma` kept: Go's tick does not tell them
/// apart. `child_exited` is not the tick's to write.
pub fn next_body(prev: &Hold, t: &TickInput<'_>) -> Hold {
    let mut h = prev.clone();
    let (footprint, d) = match &t.tree {
        Reading::Measured(tree) => (tree.footprint, t.d),
        Reading::Failed | Reading::Exited => (Mib(0), NO_TIME),
    };
    h.footprint = footprint;
    (h.d_user_ns, h.d_sys_ns) = (Ns(d.user_ns), Ns(d.sys_ns));
    h.d_page_wait_ns = Ns(d.page_wait_ns.unwrap_or(0));
    h.cpu_ns = prev
        .cpu_ns
        .saturating_add(h.d_user_ns)
        .saturating_add(h.d_sys_ns);
    if let Some(s) = watch::share(h.d_user_ns, h.d_sys_ns, h.d_page_wait_ns) {
        // No earlier tick had time while both are 0: a tick with time adds to `cpu_ns`, or has
        // only page wait, whose share of 1 is then the smoothed value.
        let first = prev.cpu_ns == Ns(0) && prev.stall_ewma == 0.0;
        h.stall_ewma = watch::smooth(prev.stall_ewma, s, first, PERIOD_S);
    }
    h.no_cpu_s = t.no_cpu_s;
    h.sampled_ns = t.now.wall;
    h.container = prev.container || t.container;
    h.victim = t.stoppable && !t.no_stop && !h.container;
    reserve(&mut h, t);
    h
}

/// Writes what the hold reserves while its run follows what it uses, or once a request to trim it
/// was found: the need asked `A` until the window is full, then min(A, max(T, recent + margin)),
/// with `asked_mib`, `trimmed` and the target `T` once found, which a later request replaces. A
/// following run that became container work writes `A` without `asked_mib`; a trim's write wins.
///
/// It stops a writer of `trim.json` (a script, a hand-edited file, another client) that puts a
/// target above `A` from raising the hold above the need it asked, or one that names a hold
/// reserving nothing from making it reserve; its anchor is the holder's own write of its body,
/// which no other process makes, so the bound 1 to `A` holds whatever the file says.
fn reserve(h: &mut Hold, t: &TickInput<'_>) {
    // Only this writer sets `asked_mib`, always to the need the hold was published with.
    let asked = if h.asked > Mib(0) { h.asked } else { h.need };
    if asked == Mib(0) {
        return;
    }
    let trimmed = h.trimmed || t.trim.is_some();
    let target = t.trim.map_or(h.target, |r| r.to.map(|to| to.min(asked)));
    let follows = t.follows && !h.container;
    if t.follows && h.container {
        (h.need, h.asked) = (asked, Mib(0));
    }
    if !follows && !trimmed {
        return;
    }
    let need = if trimmed {
        // Go shortens the run's window once, at the first request found; a copy shortened at each
        // tick keeps the same newest readings.
        let mut tail = t.tail.clone();
        tail.shorten(usize::try_from(t.trim_window_s).unwrap_or(usize::MAX));
        tail.need()
    } else {
        t.tail.need()
    };
    h.need = asked.min(target.unwrap_or(Mib(0)).max(need));
    (h.asked, h.trimmed, h.target) = (asked, trimmed, target);
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::engine::reserve::tests::hold;
    use crate::spec::{HostNs, MonoNs, Pid, WallNs};

    const S: u64 = 1_000_000_000;
    const NOW: WallNs = WallNs(1_000_000 * S as i64);

    /// A following hold of 4000 MiB measured once, with a stop round allowed to list it.
    fn prev(f: impl FnOnce(&mut Hold)) -> Hold {
        let mut b = hold(|b| {
            b.need = Mib(4000);
            b.footprint = Mib(900);
            b.d_user_ns = Ns(S);
            b.d_sys_ns = Ns(S);
            b.cpu_ns = Ns(7 * S);
            b.stall_ewma = 0.5;
            b.sampled_ns = WallNs(NOW.0 - 2 * S as i64);
            b.victim = true;
            b.learned = true;
            b.typical_s = 30;
            b.child_exited = true;
        })
        .body
        .unwrap();
        f(&mut b);
        b
    }

    fn times(user: u64, sys: u64, page_wait: Option<u64>) -> TreeTimes {
        TreeTimes {
            user_ns: user,
            sys_ns: sys,
            page_wait_ns: page_wait,
        }
    }

    fn measured(mib: u64) -> Reading<Tree> {
        let t = times(5 * S, S, None);
        Reading::Measured(Tree {
            footprint: Mib(mib),
            kib: mib << 10,
            times: vec![(Pid::new(4000).unwrap(), t)],
        })
    }

    fn tail(window: usize, readings: &[u64]) -> Tail {
        let mut t = Tail::new(Mib(4000), window);
        readings.iter().for_each(|&r| t.push(Mib(r)));
        t
    }

    /// A tick of a stoppable run that follows what it uses, with the tree measured at 120 MiB.
    fn input(tail: &Tail) -> TickInput<'_> {
        TickInput {
            tree: measured(120),
            tail,
            trim: None,
            no_stop: false,
            container: false,
            now: Clock {
                wall: NOW,
                mono: MonoNs(5 * S),
                host: HostNs(5 * S),
            },
            trim_window_s: 3,
            follows: true,
            stoppable: true,
            d: times(S, 0, Some(S)),
            no_cpu_s: 0,
        }
    }

    fn trim(to: Option<u64>) -> Option<TrimRequest> {
        Some(TrimRequest { to: to.map(Mib) })
    }

    // What a tick reserves: the need asked A until the window is full, then
    // min(A, max(min(T, A), recent + margin)), for a run that follows or once it found a trim;
    // the margin of 4000 MiB is 400. A target holds once found; a trim makes the window the trim
    // window's 3 readings. Mutations: drop the target from the max (need_mib below the target),
    // and the rows with a target above the tail turn red; skip the shortening, and the row of a
    // trimmed following window gives 3400.
    #[test]
    fn reservation_table() {
        type Case = (
            &'static str,
            fn(&mut Hold),
            (usize, &'static [u64]),
            fn(&mut TickInput<'_>),
            (u64, u64, bool, Option<u64>),
        );
        let cases: [Case; 12] = [
            (
                "window not yet full",
                |_| {},
                (3, &[100, 100]),
                |_| {},
                (4000, 4000, false, None),
            ),
            (
                "follows a full window",
                |_| {},
                (3, &[100, 900, 200]),
                |_| {},
                (1300, 4000, false, None),
            ),
            (
                "recent + margin reaches A",
                |_| {},
                (1, &[3700]),
                |_| {},
                (4000, 4000, false, None),
            ),
            (
                "neither follows nor trimmed",
                |_| {},
                (3, &[100, 100, 100]),
                |t| t.follows = false,
                (4000, 0, false, None),
            ),
            (
                "a plain trim",
                |_| {},
                (3, &[100, 100, 100]),
                |t| {
                    t.follows = false;
                    t.trim = trim(None);
                },
                (500, 4000, true, None),
            ),
            (
                "a target above the tail",
                |_| {},
                (3, &[100, 100, 100]),
                |t| t.trim = trim(Some(2000)),
                (2000, 4000, true, Some(2000)),
            ),
            (
                "a target above A",
                |_| {},
                (3, &[100, 100, 100]),
                |t| t.trim = trim(Some(9000)),
                (4000, 4000, true, Some(4000)),
            ),
            (
                "a target before the window is full",
                |_| {},
                (3, &[100]),
                |t| t.trim = trim(Some(2000)),
                (4000, 4000, true, Some(2000)),
            ),
            (
                "a found target holds without a request",
                |b| {
                    (b.need, b.asked, b.trimmed, b.target) =
                        (Mib(2000), Mib(4000), true, Some(Mib(2000)));
                },
                (3, &[100, 100, 100]),
                |_| {},
                (2000, 4000, true, Some(2000)),
            ),
            (
                "a trim shortens a following window",
                |_| {},
                (5, &[3000, 100, 100, 100, 100]),
                |t| t.trim = trim(None),
                (500, 4000, true, None),
            ),
            (
                "a following run that becomes container work",
                |_| {},
                (3, &[100, 100, 100]),
                |t| t.container = true,
                (4000, 0, false, None),
            ),
            (
                "a trim wins over container work",
                |_| {},
                (3, &[100, 100, 100]),
                |t| {
                    t.container = true;
                    t.trim = trim(Some(1000));
                },
                (1000, 4000, true, Some(1000)),
            ),
        ];
        for (name, shape, (window, readings), tick, want) in cases {
            let tail = tail(window, readings);
            let mut t = input(&tail);
            tick(&mut t);
            let b = next_body(&prev(shape), &t);
            let got = (b.need.0, b.asked.0, b.trimmed, b.target.map(|m| m.0));
            assert_eq!(got, want, "{name}");
        }
        // A hold that reserves nothing keeps reserving nothing, trimmed or not.
        let tail = tail(3, &[100, 100, 100]);
        let mut t = input(&tail);
        t.trim = trim(Some(10));
        let b = next_body(&prev(|b| b.need = Mib(0)), &t);
        assert_eq!(
            (b.need, b.asked, b.trimmed, b.target),
            (Mib(0), Mib(0), false, None)
        );
    }

    // A listing that failed and a child gone are written alike, as Go's tick writes a tree it could
    // not read: footprint 0, no time, `cpu_ns` and `stall_ewma` kept, a fresh `sampled_ns`; every
    // key the tick does not measure is the previous body's. Mutation: add the tick's times on a
    // failed listing, and `cpu_ns` of the failed row turns red.
    #[test]
    fn measured_table() {
        let tail = tail(3, &[100, 100]);
        let after = |tree: Reading<Tree>| {
            let mut t = input(&tail);
            t.tree = tree;
            t.no_cpu_s = 1800;
            next_body(&prev(|_| {}), &t)
        };
        let want = |footprint: u64, d: (u64, u64), cpu: u64, stall: f64| {
            prev(|b| {
                b.footprint = Mib(footprint);
                (b.d_user_ns, b.d_sys_ns, b.d_page_wait_ns) = (Ns(d.0), Ns(0), Ns(d.1));
                b.cpu_ns = Ns(cpu);
                b.stall_ewma = stall;
                b.sampled_ns = NOW;
                b.no_cpu_s = 1800;
                b.asked = Mib(4000);
            })
        };
        // The tick's share is 0.5 (page wait over all), and the smoothed value stays at 0.5.
        assert_eq!(
            after(measured(120)),
            want(120, (S, S), 8 * S, 0.5),
            "measured"
        );
        assert_eq!(
            after(Reading::Failed),
            want(0, (0, 0), 7 * S, 0.5),
            "failed"
        );
        assert_eq!(
            after(Reading::Exited),
            want(0, (0, 0), 7 * S, 0.5),
            "exited"
        );
    }

    // The stall share is the first tick's alone, then moves towards each new one with a time
    // constant of 10 s over the 2 s period; a tick with no time keeps it. Mutation: always smooth,
    // and the first tick gives 0.18 instead of 1.
    #[test]
    fn stall_starts_at_the_first_share() {
        let tail = tail(3, &[]);
        let mut t = input(&tail);
        t.d = times(0, S, None);
        let first = next_body(&prev(|b| (b.cpu_ns, b.stall_ewma) = (Ns(0), 0.0)), &t);
        assert_eq!(first.stall_ewma, 1.0);
        t.d = times(S, 0, None);
        let second = next_body(&first, &t);
        let k = 1.0 - (-0.2f64).exp();
        assert!(
            (second.stall_ewma - (1.0 - k)).abs() < 1e-12,
            "{}",
            second.stall_ewma
        );
        t.d = times(0, 0, None);
        assert_eq!(next_body(&second, &t).stall_ewma, second.stall_ewma);
    }

    // A stop round may list the hold when its command may be stopped and run again, no mark holds
    // it out and it is not container work, which holds once set. Mutation: read only the tick's
    // container, and the row whose start wrote container turns red.
    #[test]
    fn victim_table() {
        let tail = tail(3, &[]);
        for (stoppable, no_stop, was, now, want) in [
            (true, false, false, false, (true, false)),
            (false, false, false, false, (false, false)),
            (true, true, false, false, (false, false)),
            (true, false, false, true, (false, true)),
            (true, false, true, false, (false, true)),
        ] {
            let mut t = input(&tail);
            (t.stoppable, t.no_stop, t.container) = (stoppable, no_stop, now);
            let b = next_body(&prev(|b| b.container = was), &t);
            let row = (stoppable, no_stop, was, now);
            assert_eq!((b.victim, b.container), want, "{row:?}");
        }
    }
}
