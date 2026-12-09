//! A run's options made into its request: the label, the need and where it came from, and the
//! `--restart` choice where a stop could reach the command.

use std::path::Path;

use coreslot_core::config::Paths;
use coreslot_core::engine::Engine;
use coreslot_core::memsample;
use coreslot_core::needs::{self, Entry};
use coreslot_core::runstats::{self, LabelStats};
use coreslot_core::spec::{Label, Mib, Request, Untrusted, WallNs, cold_start_mib, format_mib};
use coreslot_core::store::Store;
use coreslot_core::wire::escape::escape_human;
use coreslot_sys::spawn::stdin_is_foreground_terminal;

use super::label;
use crate::cli::{RUN_HELP, RunOpts, UsageError};
use crate::exit::Io;
use crate::support::RealClock;

/// Where a run's need came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NeedSource {
    /// `--mem`.
    Flag,
    /// The label's `mem` in the needs file.
    Pin,
    /// What the label's last counted runs needed.
    Learned,
    /// 1 MiB for a command that is itself a container client.
    Container,
    /// The cold start of the machine.
    Cold,
}

/// A run's request, where its need came from, whether a stop round must never stop it (its
/// label is `no_restart` in the needs file, or its command is a container client, which a stop
/// would kill while its container goes on), its label's counted runs, from the run's one read,
/// and its label's needs file entry, whose pool keys say where it may be offered.
pub struct Asked {
    pub request: Request,
    pub source: NeedSource,
    pub no_restart: bool,
    pub stats: LabelStats,
    pub entry: Entry,
}

/// What a run that could be stopped and says nothing of `--restart` is told.
const RESTART_MISSING: &str = "--restart is required: when memory runs short, coreslot may kill \
this command and run it again from scratch
  --restart=yes  the command is safe to kill at any moment and to run again from scratch
                 (tests, builds, linters, type checks)
  --restart=no   anything that changes the world outside its own output (databases,
                 migrations, deploys, pushes, sending messages, writing shared files)
When unsure, --restart=no.";

/// The request of the run `opts`: its label (`--label`, else the automatic one), its need
/// (`--mem`, else the needs file's `mem` for the label, else what the label's last counted runs
/// in `store` needed, else 1 MiB for a container client, else the machine's cold start) and the
/// label's typical run time; with `--arrival`, its arrival then, else with `--age` that long
/// ago. It writes nothing: `paths` and `store` are `None` where the state directory cannot be
/// located or read. A needs file that cannot be read, or a label entry that does not parse, is
/// one notice and no entry.
pub fn request(opts: &RunOpts, paths: Option<&Paths>, store: Option<&Store>, io: &mut Io) -> Asked {
    let label = opts
        .label
        .clone()
        .unwrap_or_else(|| label::auto(&opts.argv));
    let labelled = !label.as_bytes().is_empty();
    let entry = match (labelled, paths) {
        (true, Some(paths)) => entry_of(&label, &paths.needs_file, io),
        _ => Entry::default(),
    };
    let runs = store.and_then(|s| s.read_runs_of(&label).ok());
    let stats = runstats::of(&label, &runs.unwrap_or_default());
    let learned = runstats::need_of(&stats);
    let typical_s = runstats::typical_s(&stats).unwrap_or(0);
    let container = opts
        .argv
        .first()
        .is_some_and(|p| container_program(p.as_encoded_bytes()));
    let total = coreslot_core::config::machine().map_or(Mib(0), |m| m.total);
    let (need, source) = need(opts.mem, entry.mem, learned, container, total);
    let no_restart = entry.no_restart || container;
    let request = Request {
        need,
        label,
        restart: false,
        arrival: opts.arrival.or_else(|| {
            let age = i64::try_from(opts.age?.as_nanos()).unwrap_or(i64::MAX);
            Some(WallNs(RealClock.now().wall.0.saturating_sub(age)))
        }),
        real_memory: container && !matches!(source, NeedSource::Flag | NeedSource::Pin),
        typical_s,
        pool_from: opts.from.clone(),
    };
    Asked {
        request,
        source,
        no_restart,
        stats,
        entry,
    }
}

/// The usage error of a run `asked` that a stop round could reach and whose `opts` do not say
/// `--restart`, checked before anything queues.
pub fn restart_missing(opts: &RunOpts, asked: &Asked) -> Option<UsageError> {
    if opts.restart.is_some() || asked.no_restart || stdin_is_foreground_terminal() {
        return None;
    }
    let usage = RUN_HELP.split_once("\n\n").map_or(RUN_HELP, |(u, _)| u);
    let msg = Some(RESTART_MISSING.to_owned());
    Some(UsageError { msg, usage })
}

/// The notice of a run whose `need` is more than the machine of `total` has above what admission
/// keeps free, `kept`: it is admitted only when no other job runs and the reserve is free.
pub fn over_text(need: Mib, total: Mib, kept: Mib) -> Option<String> {
    let bound = Mib(total.0.saturating_sub(kept.0));
    (need > bound).then(|| {
        let (need, bound) = (format_mib(need), format_mib(bound));
        format!(
            "coreslot: needs {need}, more than the {bound} the machine has above its reserve; \
             starts only when no other coreslot job runs and the reserve is free"
        )
    })
}

/// [`over_text`] for `req` on this machine and `engine`'s configuration; nothing when either
/// cannot be read.
pub fn over(req: &Request, engine: &Engine) -> Option<String> {
    let total = memsample::mem_total()?;
    over_text(req.need, total, engine.config().ok()?.kept(total))
}

/// The needs file's entry for `label`; a file or entry that cannot be read is said once and is
/// none.
fn entry_of(label: &Label, path: &Path, io: &mut Io) -> Entry {
    let found = needs::load(path).and_then(|n| n.lookup(label));
    found
        .unwrap_or_else(|e| {
            let path = escape_human(&Untrusted::new(
                path.as_os_str().as_encoded_bytes().to_vec(),
            ));
            let why = escape_human(&Untrusted::new(e.0.into_bytes()));
            let _ = io.err(&format!("coreslot: needs file {path}: {why}; ignoring it"));
            None
        })
        .unwrap_or_default()
}

/// A container client's program, `argv[0]`'s base name: a wrapped one (`sh -c`, `env`) is not.
pub(crate) fn container_program(program: &[u8]) -> bool {
    let name = program.rsplit(|&b| b == b'/').next().unwrap_or_default();
    matches!(name, b"docker" | b"docker-compose" | b"podman")
}

/// The need from `--mem`, else the needs file's `pin`, else the `learned` one, else 1 MiB for a
/// `container` client, else the cold start of a machine of `total`.
fn need(
    mem: Option<Mib>,
    pin: Option<Mib>,
    learned: Option<Mib>,
    container: bool,
    total: Mib,
) -> (Mib, NeedSource) {
    match (mem, pin, learned) {
        (Some(m), _, _) => (m, NeedSource::Flag),
        (None, Some(p), _) => (p, NeedSource::Pin),
        (None, None, Some(l)) => (l, NeedSource::Learned),
        _ if container => (Mib(1), NeedSource::Container),
        _ => (cold_start_mib(total), NeedSource::Cold),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Go client's order: `--mem` beats the needs file's pin, which beats the learned need,
    /// which beats a container client's 1 MiB, and only then the cold start, the smaller of 4 GiB
    /// and a quarter of the machine. Mutations: take `--mem` after the needs file, and the first
    /// row gives 2048; let the learned need beat the pin, and the second gives 1536; put the
    /// container rule above the learned need, and the docker row with history gives 1.
    #[test]
    fn the_need_in_order() {
        let m = |n| Some(Mib(n));
        let rows = [
            (
                (m(512), m(2048), m(1536), false, 32768),
                (512, NeedSource::Flag),
            ),
            (
                (None, m(2048), m(1536), false, 32768),
                (2048, NeedSource::Pin),
            ),
            (
                (None, None, m(1536), false, 32768),
                (1536, NeedSource::Learned),
            ),
            ((None, None, None, false, 32768), (4096, NeedSource::Cold)),
            ((None, None, None, false, 16384), (4096, NeedSource::Cold)),
            ((None, None, None, false, 8192), (2048, NeedSource::Cold)),
            (
                (m(512), m(2048), m(31), true, 49152),
                (512, NeedSource::Flag),
            ),
            ((None, m(2048), m(31), true, 49152), (2048, NeedSource::Pin)),
            ((None, None, m(31), true, 49152), (31, NeedSource::Learned)),
            ((None, None, None, true, 49152), (1, NeedSource::Container)),
        ];
        for ((mem, pin, learned, container, total), (want, source)) in rows {
            let got = need(mem, pin, learned, container, Mib(total));
            assert_eq!(
                got,
                (Mib(want), source),
                "{mem:?} {pin:?} {learned:?} {container}"
            );
        }
    }

    /// Go's notice of a need above the machine less its reserve, none at that bound, and a
    /// bound of 0 when the reserve is above the machine's size. Mutation: compare with `>=`, and the row at the bound gives the notice.
    #[test]
    fn a_need_above_the_machine() {
        let rows = [(2048, 8192, 7168), (1024, 8192, 7168), (1, 4096, 8192)];
        let got = rows.map(|(n, t, r)| over_text(Mib(n), Mib(t), Mib(r)));
        let want = "coreslot: needs 2 GiB, more than the 1 GiB the machine has above its reserve; \
                    starts only when no other coreslot job runs and the reserve is free";
        let zero = "coreslot: needs 1 MiB, more than the 0 MiB the machine has above its reserve; \
                    starts only when no other coreslot job runs and the reserve is free";
        assert_eq!(got, [Some(want.into()), None, Some(zero.into())]);
    }

    /// The program rule reads `argv[0]`'s base name alone. Mutation: match the whole argument,
    /// and the path row is no container client.
    #[test]
    fn container_programs() {
        let names = [
            "docker",
            "/usr/local/bin/podman",
            "docker-compose",
            "make",
            "dockerd",
            "",
        ];
        let got = names.map(|n| container_program(n.as_bytes()));
        assert_eq!(got, [true, true, true, false, false, false]);
    }
}
