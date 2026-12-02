//! A trim request (PROTOCOL.md section 7.13): the run of a live hold asked to lower what it
//! reserves to what it uses, or to keep at least a target.

use std::time::Duration;

use crate::engine::Engine;
use crate::engine::errors::{Misuse, Refusal, Verb};
use crate::spec::{HoldName, Mib};
use crate::store::side::hold_id;

/// What a trim that was not refused did.
#[derive(Debug, PartialEq, Eq)]
pub enum TrimRequested {
    /// The request is in `trim.json`, for the hold's run to read at its tick.
    Written,
    /// The hold reserves nothing (a run outside the budget): nothing to lower, nothing written.
    ReservesNothing,
}

impl Engine {
    /// Asks the run of the live hold with the id of `hold` (its display is not read) to follow
    /// what it uses, or with `to` to keep at least `to`: in the section, entered within `bound`,
    /// it writes the hold's request into `trim.json`, keeping the requests of the holds `holds/`
    /// still lists and bumping no `gen`. A trim that could do nothing writes nothing: no live
    /// hold of that id and a command that has exited are refused, and a target of 0 or above the
    /// need the hold asked is a usage error. A hold whose body does not parse is found by its
    /// name, and its request is written unbounded.
    pub fn trim(
        &self,
        hold: &HoldName,
        to: Option<Mib>,
        bound: Duration,
    ) -> Result<TrimRequested, Refusal> {
        if to == Some(Mib(0)) {
            return Err(Refusal::Usage(Misuse::TrimToZero));
        }
        let sec = self.store().enter(bound)?;
        sec.reconcile()?;
        let (live, _) = sec.live_holds()?;
        let none = || Refusal::NoSuchHold {
            verb: Verb::Trim,
            hold: hold.clone(),
        };
        let id = hold_id(hold).ok_or_else(none)?;
        let h = live.iter().find(|h| hold_id(&h.name) == Some(id));
        let h = h.ok_or_else(none)?;
        if let Some(b) = &h.body {
            let asked = if b.asked > Mib(0) { b.asked } else { b.need };
            if b.need == Mib(0) {
                return Ok(TrimRequested::ReservesNothing);
            } else if b.child_exited {
                return Err(Refusal::CommandExited(b.label.clone()));
            } else if to.is_some_and(|to| to > asked) {
                return Err(Refusal::Usage(Misuse::TrimAboveAsked(asked)));
            }
        }
        sec.write_trim(&h.name, to)?;
        Ok(TrimRequested::Written)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
pub(crate) mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::engine::ticket::tests::engine;
    use crate::spec::Label;
    use crate::store::policy::tests::{Scratch, ok};
    use crate::store::publish::HoldLock;
    use crate::store::section::tests::{WAIT, alone, entered, hold};
    use crate::wire::bodies::Hold;
    use crate::wire::files::Format;

    /// Publishes `body` in `holds/`; it is live while its lock is kept.
    pub(crate) fn held(e: &Engine, body: &Hold) -> (HoldName, HoldLock) {
        ok(entered(e.store().enter(WAIT)).publish_hold(body))
    }

    /// A hold of 512 MiB started `offset` ns after the store tests' start, changed by `f`.
    pub(crate) fn with(offset: i64, f: impl FnOnce(&mut Hold)) -> Hold {
        let mut b = hold(offset, 512);
        f(&mut b);
        b
    }

    fn trim_json(s: &Scratch) -> Option<Value> {
        let body = std::fs::read(s.state().join("trim.json")).ok()?;
        serde_json::from_slice(&body).ok()
    }

    fn id(h: &HoldName) -> String {
        hold_id(h).unwrap().format()
    }

    /// A trim that could do nothing writes nothing: no live hold of the id (one gone, one dead),
    /// a command that has exited, a target of 0 or above the need asked (usage errors), a hold
    /// that reserves nothing (no refusal), a held section and another format. Mutation: write the
    /// request before the checks, and `trim.json` appears.
    #[test]
    fn a_trim_that_could_do_nothing_writes_nothing() {
        if !alone("engine::trim::tests::a_trim_that_could_do_nothing_writes_nothing") {
            return;
        }
        let s = Scratch::new();
        let e = engine(&s, "");
        let (live, _l) = held(&e, &with(0, |b| b.asked = Mib(1024)));
        let (nothing, _n) = held(&e, &with(1, |b| b.need = Mib(0)));
        let exited_label = Label::new(b"exited".to_vec()).unwrap();
        let exit = |b: &mut Hold| (b.child_exited, b.label) = (true, exited_label.clone());
        let (exited, _x) = held(&e, &with(2, exit));
        let (dead, lock) = held(&e, &with(3, |_| {}));
        drop(lock);
        let gone = HoldName {
            seq: 9,
            ..live.clone()
        };
        let said = |r: Refusal| Err((r.exit().code(), r.text()));
        let none = |h: &HoldName| {
            let (verb, hold) = (Verb::Trim, h.clone());
            said(Refusal::NoSuchHold { verb, hold })
        };
        let trim = |h: &HoldName, to: Option<u64>, bound| {
            let r = e.trim(h, to.map(Mib), bound);
            r.map_err(|r| (r.exit().code(), r.text()))
        };
        let rows = [
            (&gone, None, none(&gone)),
            (&dead, None, none(&dead)),
            (&exited, None, said(Refusal::CommandExited(exited_label))),
            (&live, Some(0), said(Refusal::Usage(Misuse::TrimToZero))),
            (
                &live,
                Some(1025),
                said(Refusal::Usage(Misuse::TrimAboveAsked(Mib(1024)))),
            ),
            (&nothing, Some(1), Ok(TrimRequested::ReservesNothing)),
        ];
        for (n, (h, to, want)) in rows.into_iter().enumerate() {
            assert_eq!(trim(h, to, WAIT), want, "row {n}");
        }
        let sec = entered(e.store().enter(WAIT));
        assert_eq!(
            trim(&live, None, Duration::ZERO),
            said(Refusal::SectionHeld)
        );
        drop(sec);
        std::fs::write(s.state().join("FORMAT"), Format { n: 9 }.encode()).unwrap();
        assert_eq!(trim(&live, None, WAIT), said(Refusal::OtherFormat(9)));
        assert_eq!(trim_json(&s), None);
    }

    /// A trim writes its hold's request, `{}` or its target up to the need asked, over the
    /// hold's earlier one; keeps the request of a hold `holds/` still lists though dead and drops
    /// one whose hold is gone; finds a hold whose body does not parse by its name and bounds
    /// nothing for it; and bumps no `gen`. Mutation: bound the target by the need instead of the
    /// need asked, and the target of 1000 is refused.
    #[test]
    fn a_trim_writes_its_request_beside_those_of_listed_holds() {
        if !alone("engine::trim::tests::a_trim_writes_its_request_beside_those_of_listed_holds") {
            return;
        }
        let s = Scratch::new();
        let e = engine(&s, "");
        ok(entered(e.store().enter(WAIT)).reconcile()); // not due again for 30 s
        let (live, _l) = held(&e, &with(0, |b| b.asked = Mib(1024)));
        let (torn, _t) = held(&e, &with(1, |_| {}));
        let (dead, lock) = held(&e, &with(2, |_| {}));
        drop(lock);
        let gone = HoldName {
            seq: 9,
            ..live.clone()
        };
        let earlier = json!({ "holds": { id(&dead): {}, id(&gone): {} } });
        std::fs::write(s.state().join("trim.json"), earlier.to_string()).unwrap();
        let path = s.state().join("holds").join(torn.format().unwrap());
        std::fs::write(path, br#"{"label":"#).unwrap();
        let generation = ok(e.store().r#gen());
        let trim =
            |h: &HoldName, to: Option<u64>| e.trim(h, to.map(Mib), WAIT).map_err(|r| r.text());
        assert_eq!(trim(&live, Some(1000)), Ok(TrimRequested::Written));
        let want = json!({ id(&dead): {}, id(&live): { "to_mib": 1000 } });
        assert_eq!(trim_json(&s).unwrap()["holds"], want);
        assert_eq!(trim(&live, None), Ok(TrimRequested::Written));
        assert_eq!(trim(&torn, Some(1 << 20)), Ok(TrimRequested::Written));
        let want = json!({ id(&dead): {}, id(&live): {}, id(&torn): { "to_mib": 1 << 20 } });
        assert_eq!(trim_json(&s).unwrap()["holds"], want);
        assert_eq!(ok(e.store().r#gen()), generation, "a trim bumped gen");
    }
}
