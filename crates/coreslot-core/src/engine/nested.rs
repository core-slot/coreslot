//! A run inside another run's command (PROTOCOL.md section 18): it runs inside its parent's
//! reservation, under its parent's unbudgeted run, or as an ordinary request.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;

use coreslot_sys::fs::OpenHow;

use crate::engine::env::{HOLD, UNBUDGETED};
use crate::memsample::{Reading, Sampler};
use crate::spec::{HoldName, Pid, ProcRoot, WallNs};
use crate::store::Store;
use crate::store::holds::probe;
use crate::store::layout::Entry;

pub enum Nested {
    /// Inside the live hold of an ancestor, whose descriptor the command gets unchanged.
    PassThrough { parent: HoldName },
    /// Under a parent that runs outside the budget, for this reason.
    Unbudgeted { reason: OsString },
    /// An ordinary request; `miss` says why an inherited `CORESLOT_HOLD` did not count.
    Own { miss: Option<NestedMiss> },
}

/// Why an inherited `CORESLOT_HOLD` did not make the run a pass-through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NestedMiss {
    /// It is not a hold's name.
    Malformed,
    /// Its pid is not an ancestor of this process.
    NotAncestor,
    /// The state directory could not be opened.
    Unresolved,
    /// The hold is gone, or no process holds its lock.
    Dead,
}

impl NestedMiss {
    /// The name the run's telemetry gives it.
    pub fn name(self) -> &'static str {
        match self {
            NestedMiss::Malformed => "malformed",
            NestedMiss::NotAncestor => "not_ancestor",
            NestedMiss::Unresolved => "unresolved",
            NestedMiss::Dead => "dead",
        }
    }
}

/// How a run decides its context from the environment `env` it inherited, a later duplicate
/// winning and an empty value counting as unset. With `CORESLOT_UNBUDGETED` set it runs
/// unbudgeted under its parent. With `CORESLOT_HOLD` naming a hold of `store` whose pid is an
/// ancestor of this process and whose fresh probe fails (some process holds it) it passes
/// through. A hold that is malformed, dead, gone or not an ancestor's, or a state directory that
/// could not be opened (`store` is `None`), makes it an ordinary request, saying which: a parent
/// that holds the budget is always an ancestor whose hold is live. Rule 1 needs no state
/// directory. It writes nothing.
pub fn decide_nested(
    env: &[(OsString, OsString)],
    sampler: &mut Sampler,
    store: Option<&Store>,
) -> Nested {
    let me = Pid::new(std::process::id().into());
    decide(env, |pid| is_ancestor(sampler, pid, me), store)
}

fn decide(
    env: &[(OsString, OsString)],
    mut is_ancestor: impl FnMut(Pid) -> bool,
    store: Option<&Store>,
) -> Nested {
    let set = |key: &str| {
        let last = env.iter().rev().find(|(k, _)| k == key);
        last.map(|(_, v)| v.clone()).filter(|v| !v.is_empty())
    };
    if let Some(reason) = set(UNBUDGETED) {
        return Nested::Unbudgeted { reason };
    }
    let Some(raw) = set(HOLD) else {
        return Nested::Own { miss: None };
    };
    let own = |miss| Nested::Own { miss: Some(miss) };
    let Some(parent) = HoldName::parse(raw.as_bytes()) else {
        return own(NestedMiss::Malformed);
    };
    if !is_ancestor(parent.pid) {
        return own(NestedMiss::NotAncestor);
    }
    let Some(store) = store else {
        return own(NestedMiss::Unresolved);
    };
    if !held(store, &raw) {
        return own(NestedMiss::Dead);
    }
    Nested::PassThrough { parent }
}

/// Whether the hold `name` of `store` is live: some process holds the lock its fresh probe
/// fails to take. One that cannot be opened or probed is not.
fn held(store: &Store, name: &OsString) -> bool {
    let how = OpenHow {
        write: false,
        create_excl: false,
        append: false,
        mode: 0,
    };
    let Ok(opened) = store.open_entry(Entry::Holds, name, how) else {
        return false;
    };
    let path = store.path().join(Entry::Holds.row().name).join(name);
    matches!(probe(&opened.file, &path), Ok(false))
}

/// Whether `pid` is an ancestor of this process `me`, on one listing of the process table: this
/// process is in its tree. Neither this process nor pid 1 counts. The hold's name carries the
/// wall clock its run read, which a test hook may shift, not its process's start, so the pid
/// alone is tested. A table that cannot be read counts as an ancestor's: the live hold the
/// environment names is then trusted, rather than queueing behind a parent that may hold the
/// whole budget.
fn is_ancestor(sampler: &mut Sampler, pid: Pid, me: Option<Pid>) -> bool {
    if pid.get() <= 1 || Some(pid) == me {
        return false;
    }
    let tree = sampler.tree(ProcRoot {
        pid,
        start: WallNs(i64::MAX),
    });
    match tree {
        Reading::Measured(t) => t.times.iter().any(|(p, _)| Some(*p) == me),
        Reading::Failed => true,
        Reading::Exited => false,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::store::policy::tests::{Scratch, open};
    use crate::store::section::tests::{alone, entered, hold};

    fn me() -> Option<Pid> {
        Pid::new(std::process::id().into())
    }

    /// The parent of this process is its ancestor, and neither this process, pid 1 nor a pid no
    /// process has is. Mutation: drop the pid-1 test, and pid 1 reads as an ancestor.
    #[test]
    fn ancestry_on_one_listing() {
        let mut s = Sampler::new();
        let parent = Pid::new(std::os::unix::process::parent_id().into()).unwrap();
        let pids = [parent, me().unwrap(), Pid::new(1).unwrap()];
        let got = pids.map(|p| is_ancestor(&mut s, p, me()));
        assert_eq!(got, [true, false, false]);
        let none = Pid::new(i32::MAX.into()).unwrap();
        assert!(!is_ancestor(&mut s, none, me()));
    }

    fn kind(n: Nested, parent: Pid) -> String {
        match n {
            Nested::PassThrough { parent: p } if p.pid == parent => "pass".into(),
            Nested::Unbudgeted { reason } => format!("unbudgeted {}", reason.to_string_lossy()),
            Nested::Own { miss } => format!("own {}", miss.map_or("", NestedMiss::name)),
            Nested::PassThrough { .. } => "another".into(),
        }
    }

    fn env(vars: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        let kv = vars.iter().map(|(k, v)| ((*k).into(), (*v).into()));
        kv.collect()
    }

    /// Rule 1 needs no state directory, and a hold that cannot be probed there says why. Mutation:
    /// return `Unresolved` before rule 1 when there is no store, and the first line reddens.
    #[test]
    fn rule_1_without_a_state_directory() {
        let name = "01791720000000000000-0000004321-000001-x";
        let hold = &[(UNBUDGETED, "gone"), (HOLD, name)];
        let pid = Pid::new(1).unwrap();
        assert_eq!(
            kind(decide(&env(hold), |_| true, None), pid),
            "unbudgeted gone"
        );
        let got = [true, false].map(|a| kind(decide(&env(&[(HOLD, name)]), |_| a, None), pid));
        assert_eq!(got, ["own unresolved", "own not_ancestor"]);
    }

    /// Rules 1 and 2 of section 18, with stale holds: a run passes through only a live hold of an
    /// ancestor, saying why it does not, and an unbudgeted parent wins over any hold. In a process of its own, so that no
    /// other test's spawn holds a probe's lock. Mutations: skip the probe, and "dead" passes
    /// through; skip the ancestry, and no pid is asked about.
    #[test]
    fn rules_1_and_2_with_a_stale_hold() {
        if !alone("engine::nested::tests::rules_1_and_2_with_a_stale_hold") {
            return;
        }
        let s = Scratch::new();
        let store = open(&s);
        let parent = Pid::new(std::os::unix::process::parent_id().into()).unwrap();
        let mut body = hold(0, 128);
        body.pid = parent;
        let section = entered(store.enter(Duration::from_secs(5)));
        let published = section.publish_hold(&body);
        let (live, _lock) = published.unwrap_or_else(|e| panic!("{}", e.text()));
        drop(section);
        let live = live.format().unwrap();
        let live = live.as_str();
        let dead = "01791720000000000000-0000004321-000001-dead";
        std::fs::write(s.state().join("holds").join(dead), "{}").unwrap();
        let gone = "01791720000000000000-0000004321-000009-gone";
        let why = "state dir gone";
        type Vars<'a> = &'a [(&'a str, &'a str)];
        let rows: [(&str, Vars, bool, &str); 11] = [
            ("live ancestor", &[(HOLD, live)], true, "pass"),
            (
                "a later duplicate wins",
                &[(HOLD, "x"), (HOLD, live)],
                true,
                "pass",
            ),
            (
                "an empty value is unset",
                &[(HOLD, live), (HOLD, "")],
                true,
                "own ",
            ),
            (
                "not an ancestor",
                &[(HOLD, live)],
                false,
                "own not_ancestor",
            ),
            ("dead", &[(HOLD, dead)], true, "own dead"),
            ("gone", &[(HOLD, gone)], true, "own dead"),
            (
                "not a hold name",
                &[(HOLD, "../holds")],
                true,
                "own malformed",
            ),
            ("unset", &[("CORESLOT_STATE_DIR", "/s")], true, "own "),
            (
                "unbudgeted over a dead hold",
                &[(UNBUDGETED, why), (HOLD, dead)],
                false,
                "unbudgeted state dir gone",
            ),
            (
                "unbudgeted over a live one",
                &[(HOLD, live), (UNBUDGETED, why)],
                true,
                "unbudgeted state dir gone",
            ),
            (
                "an empty reason is unset",
                &[(UNBUDGETED, ""), (HOLD, live)],
                true,
                "pass",
            ),
        ];
        for (name, vars, ancestor, want) in rows {
            let mut asked = None;
            let is_ancestor = |pid| {
                asked = Some(pid);
                ancestor
            };
            let got = kind(decide(&env(vars), is_ancestor, Some(&store)), parent);
            assert_eq!(got, want, "{name}");
            if want == "pass" {
                assert_eq!(asked, Some(parent), "{name}: the pid asked about");
            }
        }
        let got = decide_nested(&env(&[(HOLD, live)]), &mut Sampler::new(), Some(&store));
        assert_eq!(kind(got, parent), "pass", "through the process table");
    }
}
