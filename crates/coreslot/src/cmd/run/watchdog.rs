//! What a run does with the detector its tick read (PROTOCOL.md section 23.5): it kills its own
//! command when the last round lists its hold, says what it would stop when that round was
//! written in observe mode, says once per round that a red round kept it as nearly finished, and
//! keeps its hold out of rounds while a do-not-stop mark stands.

use coreslot_core::spec::{HostNs, Mib, Ns, format_mib};
use coreslot_core::telemetry::{Event, Fields};
use coreslot_core::watch::{Detector, Kept, share};
use coreslot_sys::host::local_time_of_day;

/// A run's do-not-stop state: the mark held it out at its last write; the round it refused while
/// marked; the round its last tick read.
#[derive(Debug, Default)]
pub struct NoStop {
    on: bool,
    refused: Option<HostNs>,
    last_read: Option<HostNs>,
}

impl NoStop {
    /// Whether the hold stays out of stop rounds at this write, with `marked` the mark as read
    /// just before it. Once the mark goes, a run that refused round R stays out until a tick has
    /// read a round other than R: R's listing would otherwise stay live and hold back every new
    /// round.
    pub fn update(&mut self, marked: bool) -> bool {
        if marked {
            self.on = true;
        } else if self.on
            && (self.refused.is_none()
                || self.last_read.is_some() && self.last_read != self.refused)
        {
            (self.on, self.refused) = (false, None);
        }
        self.on
    }
}

/// What a run's watchdog carries from tick to tick.
#[derive(Debug, Default)]
pub struct Watch {
    pub no_stop: NoStop,
    /// The last round the run acted on.
    acted: Option<HostNs>,
    /// The last round the run said it was kept in.
    said_kept: Option<HostNs>,
}

/// Where the watchdog says its lines, and writes the run's events.
pub type Out<'a> = (&'a mut dyn FnMut(String), &'a mut dyn FnMut(Event, Fields));

/// Why a round stopped the command: what the watchdog saw, and whether it was a floor round.
#[derive(Debug, PartialEq)]
pub struct Stopped {
    pub why: String,
    pub floor: bool,
}

/// The run as the watchdog's lines name it, and what its last tick measured.
pub struct Seen<'a> {
    /// Its hold's name.
    pub hold: &'a str,
    /// Its label and its command, escaped for a terminal.
    pub label: &'a str,
    pub command: &'a str,
    pub container: bool,
    pub footprint: Mib,
    /// The tree's user, system and page-wait time over the last period.
    pub d: [Ns; 3],
    pub normal_share: f64,
    /// The wall clock now, in ns.
    pub now_ns: i64,
}

impl Watch {
    /// Acts on `det`, the detector the run's tick read (`None` when it read none), and returns
    /// why its command was stopped when `kill` stopped it. It acts on a round once, only when the
    /// round lists the hold and the run is not container work, as the round was written: its kind
    /// and its mode, not the level or the mode now. `say` takes each line, and `emit` the run's
    /// `stopped` and `kept` events.
    ///
    /// It stops a round from killing the command of a hold marked do-not-stop after its run's last
    /// write, which the round listed as a victim; its anchor is `marked`, the mark read again here
    /// just before the kill, which a listing written before the mark cannot move.
    pub fn act(
        &mut self,
        det: Option<&Detector>,
        seen: &Seen<'_>,
        marked: impl FnOnce() -> bool,
        kill: impl FnOnce() -> bool,
        (say, emit): Out<'_>,
    ) -> Option<Stopped> {
        self.no_stop.last_read = det.and_then(|d| d.last_round_ns);
        let det = det?;
        let was_kept = self.kept_notice(det, seen, (say, emit));
        let listed = det.stop.iter().any(|h| h == seen.hold);
        if seen.container || det.last_round_ns == self.acted || !listed {
            return None;
        }
        self.acted = det.last_round_ns;
        let mut why = stop_detail(det.round_floor, seen);
        if marked() {
            (self.no_stop.on, self.no_stop.refused) = (true, det.last_round_ns);
            say(format!(
                "{} is marked do-not-stop: not stopped ({why})",
                seen.command
            ));
            return None;
        }
        if was_kept {
            why.push_str("; an earlier round kept it as nearly finished, this one did not");
        }
        let stopped = || round_fields(det, det.round_floor, seen.hold);
        if det.observed {
            say(format!("would stop {} ({why})", seen.label));
            emit(Event::Stopped, stopped());
            return None;
        }
        if !kill() {
            return None;
        }
        emit(Event::Stopped, stopped());
        Some(Stopped {
            why,
            floor: det.round_floor,
        })
    }

    /// Says so when the last round of `det` kept the hold and it has not said so for that round,
    /// and returns whether any round kept it.
    fn kept_notice(&mut self, det: &Detector, seen: &Seen<'_>, (say, emit): Out<'_>) -> bool {
        let k = det.kept.get(seen.hold);
        if let Some(k) = k.filter(|k| Some(k.round_ns) == det.last_round_ns)
            && self.said_kept != Some(k.round_ns)
        {
            self.said_kept = Some(k.round_ns);
            say(kept_text(det.observed, k, seen));
            // A floor round keeps nothing.
            emit(Event::Kept, round_fields(det, false, seen.hold));
        }
        self.said_kept.is_some()
    }
}

/// The keys the `stopped` and `kept` lines share, whose numbers are on the round's sample line: a
/// `floor` round or a red one, and the hold's place in its list, absent for a hold it spared.
fn round_fields(det: &Detector, floor: bool, hold: &str) -> Fields {
    let f = Fields::default()
        .with("round", if floor { "floor" } else { "red" })
        .with("observe", det.observed)
        .with("level", det.level.name())
        .with("excess", det.excess);
    match det.stop.iter().position(|h| h == hold) {
        Some(i) => f.with("list_pos", i),
        None => f,
    }
}

/// The line of a red round that kept the command as nearly finished: its progress, the round's
/// estimate and the local time of the deadline its first keep set, with no zone, as the reference
/// client gives it; in observe mode that it would have.
fn kept_text(observed: bool, k: &Kept, seen: &Seen<'_>) -> String {
    let left_ns = i64::try_from(k.deadline_ns.0.saturating_sub(k.round_ns.0)).unwrap_or(i64::MAX);
    let at_s = seen
        .now_ns
        .saturating_add(left_ns)
        .div_euclid(1_000_000_000);
    // A time the system cannot convert, far outside any calendar, is given in UTC.
    let utc = at_s.rem_euclid(86_400);
    let (h, m, s) = local_time_of_day(at_s).unwrap_or((utc / 3600, utc / 60 % 60, utc % 60));
    let until = format!("{h:02}:{m:02}:{s:02}");
    let why = format!(
        "memory red, about {:.0} s left, {} done, until {until}",
        k.left_s,
        percent(k.done)
    );
    match observed {
        true => format!("would keep {} ({why})", seen.label),
        false => format!("kept {} running ({why})", seen.command),
    }
}

/// What the watchdog saw when a floor or a red round listed the run: its footprint and the part
/// of its last period that went to memory stalls, against its normal.
fn stop_detail(floor: bool, seen: &Seen<'_>) -> String {
    let reason = match floor {
        true => "swap room under the floor",
        false => "memory red",
    };
    let mut detail = format!("{reason}, at {}", format_mib(seen.footprint));
    if let Some(s) = share(seen.d[0], seen.d[1], seen.d[2]) {
        let (s, normal) = (percent(s), percent(seen.normal_share));
        detail.push_str(&format!(
            ", {s} of its time went to memory stalls against its normal {normal}"
        ));
    }
    detail
}

/// A share in whole percent, or to one decimal below 1 %, so that a small normal share does not
/// read as none; a share below 0 is 0.
fn percent(share: f64) -> String {
    match 100.0 * share.max(0.0) {
        p if p < 0.95 => format!("{p:.1}%"),
        p => format!("{p:.0}%"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: u64 = 1_000_000_000;
    const KEEP: &str = "(memory red, about 9 s left, 80% done, until 12:00:10)";
    /// The wall clock of the table's rows, in s, when the table runs in a zone of its own.
    const NOON: &str = "CORESLOT_WATCHDOG_TEST_NOON";

    /// Go's tables, as rows acted on in turn by one run's watchdog: the flags (`n` a fresh
    /// watchdog; the round `f` a floor one, `o` observed, `l` listing the hold, `k` keeping it;
    /// the run `c` container work, `m` marked), the round's time in s, then why it stopped and
    /// what it said. A run acts once on a round that lists it, as the round was written; a marked
    /// run refuses and says so; container work and an unlisted hold ignore it; a kept run says so
    /// once per round, in the round's mode, and its later stop says so. Mutations: key the reason
    /// to the level (the floor row); skip the mark read before the kill; drop the round check (the
    /// repeat stops again); forget the round said (the keep is said twice); drop the earlier keep
    /// from the reason. The kept line gives local time with no zone, as the reference client's
    /// does: the table runs in a process of its own under `TZ` set to UTC and to 5:30 east of it,
    /// at 12:00 local in both. Mutation: print the time in UTC (the second zone reads 06:30:10).
    #[test]
    fn a_run_acts_on_the_round_as_written() {
        let Some(noon) = std::env::var(NOON).ok().and_then(|n| n.parse::<i64>().ok()) else {
            for (tz, noon) in [
                ("UTC0", 12 * 3600),
                ("XST-5:30", 12 * 3600 - 5 * 3600 - 1800),
            ] {
                let exe = std::env::current_exe().unwrap();
                let mut cmd = std::process::Command::new(exe);
                cmd.args([
                    "--exact",
                    "cmd::run::watchdog::tests::a_run_acts_on_the_round_as_written",
                ]);
                let out = cmd
                    .env("TZ", tz)
                    .env(NOON, noon.to_string())
                    .output()
                    .unwrap();
                assert!(out.status.success(), "{tz}: {out:?}");
            }
            return;
        };
        let red = "memory red, at 1 GiB";
        let floor = Some("swap room under the floor, at 1 GiB".to_string());
        let earlier =
            format!("{red}; an earlier round kept it as nearly finished, this one did not");
        let marked = format!("`go test` is marked do-not-stop: not stopped ({red})");
        let rows = [
            ("nfl", 5, floor, None),
            ("fl", 5, None, None),
            ("nlm", 5, None, Some(marked)),
            ("nlc", 5, None, None),
            ("n", 5, None, None),
            (
                "nk",
                20,
                None,
                Some(format!("kept `go test` running {KEEP}")),
            ),
            ("k", 20, None, None),
            ("l", 40, Some(earlier), None),
            ("nko", 20, None, Some(format!("would keep x {KEEP}"))),
        ];
        let mut w = Watch::default();
        for (flags, at, why, line) in rows {
            let f = |c| flags.contains(c);
            if f('n') {
                w = Watch::default();
            }
            let k = Kept {
                deadline_ns: HostNs(30 * S),
                left_s: 9.4,
                done: 0.8,
                round_ns: HostNs(20 * S),
            };
            let mut det = Detector {
                last_round_ns: Some(HostNs(at * S)),
                ..Detector::default()
            };
            (det.round_floor, det.observed) = (f('f'), f('o'));
            det.stop.extend(f('l').then(|| "h".to_string()));
            det.kept.extend(f('k').then(|| ("h".to_string(), k)));
            let (hold, label, command, footprint, d) =
                ("h", "x", "`go test`", Mib(1024), [Ns(0); 3]);
            let (container, now_ns) = (f('c'), noon * S as i64);
            let seen = Seen {
                hold,
                label,
                command,
                container,
                footprint,
                d,
                normal_share: 0.0,
                now_ns,
            };
            let mut said = Vec::new();
            let say = &mut |l| said.push(l);
            let got = w.act(Some(&det), &seen, || f('m'), || true, (say, &mut |_, _| {}));
            assert_eq!(
                (got.map(|s| s.why), said),
                (why, Vec::from_iter(line)),
                "{flags} {at}"
            );
        }
    }

    /// The mark holds the hold out; once it goes, a run that refused round R stays out until a
    /// tick reads a round other than R, and one that refused none leaves at once. Mutation: clear
    /// the mark as soon as it goes, and the refused round's rows are out at once.
    #[test]
    fn the_mark_and_a_refused_round() {
        let mut n = NoStop::default();
        assert_eq!([n.update(true), n.update(false)], [true, false]);
        let (refused, last_read) = (Some(HostNs(5)), Some(HostNs(5)));
        let mut n = NoStop {
            on: true,
            refused,
            last_read,
        };
        let mut rows = vec![n.update(false)];
        for read in [None, Some(HostNs(9))] {
            n.last_read = read;
            rows.push(n.update(false));
        }
        assert_eq!(
            rows,
            [true, true, false],
            "the refused round, none, another"
        );
        assert_eq!([0.8, 0.005, -0.2].map(percent), ["80%", "0.5%", "0.0%"]);
    }
}
