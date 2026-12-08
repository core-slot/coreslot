//! A peer's answer to an offer: whether it can take the run, what its store already has, and
//! whether a workspace is prepared for it.

use std::ffi::OsStr;

use coreslot_core::spec::{Label, PoolName};
use coreslot_sys::spawn::{Search, is_executable, resolve};

use super::corner::{Corner, class};
use super::wire::{OfferRequest, POOL, PeerEvent, valid_key, valid_relative};

/// Validates the offer and answers it, reading only: `missing` names each need not found on
/// `PATH`, and the command's program when it has no slash; `bases` are the store's of `repo`
/// when there is one; `prepared` says a free workspace is stamped with the key.
pub fn answer_offer(req: &OfferRequest, corner: &Corner) -> Result<PeerEvent, PeerEvent> {
    let withdrawn = |why: &str| PeerEvent::Withdrawn { why: why.into() };
    if req.pool != POOL {
        return Err(withdrawn("protocol"));
    }
    // Checks against a caller bug, not an adversary: names and paths that stay in the corner, a
    // key of 64 lowercase hex or none, and the label as `coreslot run` takes it.
    let valid = PoolName::new(&req.caller).is_some()
        && PoolName::new(&req.repo).is_some()
        && valid_relative(&req.subdir)
        && matches!(req.restart.as_str(), "yes" | "no")
        && Label::new(req.label.clone().into_bytes()).is_ok()
        && req.key.as_deref().is_none_or(valid_key);
    let Some(program) = req.argv.first().filter(|_| valid) else {
        return Err(withdrawn("invalid"));
    };
    let mut missing: Vec<String> = req.needs.iter().filter(|n| !found(n)).cloned().collect();
    if !program.contains('/') && !found(program) && !missing.contains(program) {
        missing.push(program.clone());
    }
    let class = class(req.prepare.as_deref());
    let key = req.key.as_deref();
    let prepared = key.is_some_and(|key| corner.prepared(&req.repo, &class, key));
    let bases = corner.bases(&req.repo).unwrap_or_default();
    Ok(PeerEvent::Offer {
        eligible: missing.is_empty(),
        missing,
        bases,
        prepared,
    })
}

/// Whether `name` is found as the spawn primitive finds a program, and is executable.
fn found(name: &str) -> bool {
    resolve(OsStr::new(name), Search::NoRelativeEntries).is_ok_and(|p| is_executable(&p))
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsFd;
    use std::path::Path;

    use super::super::corner::fixture::{Scratch, until};
    use super::super::corner::{Want, class};
    use super::super::wire::POOL;
    use super::*;

    const REPO: &str = "examplemac";

    fn offer() -> OfferRequest {
        OfferRequest {
            pool: POOL,
            nonce: "ab".repeat(16),
            caller: "alpha".into(),
            repo: REPO.into(),
            label: "unit".into(),
            argv: vec!["sh".into()],
            subdir: String::new(),
            restart: "no".into(),
            mem_mib: None,
            timeout_s: None,
            age_ms: 0,
            needs: vec![],
            prepare: Some("make deps".into()),
            key: Some("ab".repeat(32)),
            stage: false,
        }
    }

    /// The offer's `missing`, `bases` and `prepared`; it panics on another answer.
    fn read(req: &OfferRequest, corner: &Corner) -> (Vec<String>, Vec<String>, bool) {
        match answer_offer(req, corner) {
            Ok(PeerEvent::Offer {
                eligible,
                missing,
                bases,
                prepared,
            }) => {
                assert_eq!(eligible, missing.is_empty());
                (missing, bases, prepared)
            }
            other => panic!("{other:?}"),
        }
    }

    /// A need missing from `PATH` is named, and so is a command whose program has no slash; a
    /// program with one is not looked up. Mutation: look up no need.
    #[test]
    fn missing_need_named() {
        let s = Scratch::new("missing");
        let corner = Corner::new(&s.state());
        let mut req = offer();
        req.needs = vec!["sh".into(), "no-such-need".into()];
        req.argv = vec!["no-such-program".into()];
        assert_eq!(read(&req, &corner).0, ["no-such-need", "no-such-program"]);
        (req.needs, req.argv) = (vec!["sh".into()], vec!["./no-such-program".into()]);
        assert!(read(&req, &corner).0.is_empty());
    }

    /// No bases for a new repository, whose directory is not made, and the store's for a known
    /// one; `prepared` only for a free workspace stamped with the key. Mutations: open the store
    /// to read it; count a held workspace.
    #[test]
    fn bases_and_prepared() {
        let s = Scratch::new("answer");
        let corner = Corner::new(&s.state());
        let req = offer();
        assert_eq!(read(&req, &corner), (vec![], vec![], false));
        assert!(!s.state().exists());
        let repo = s.repo();
        let snap = repo.snapshot(&[("a", "1")]);
        let store = corner.store(REPO).unwrap();
        let (pack, n) = repo.pack(&snap, &[]);
        store.add_pack(pack.as_fd(), n, "alpha", &snap).unwrap();
        let ws = corner.take(REPO, &class(Some("make deps")), Want::default());
        let ws = ws.unwrap();
        std::fs::write(&ws.stamp, format!("{} 3\n", "ab".repeat(32))).unwrap();
        assert_eq!(read(&req, &corner), (vec![], vec![snap.clone()], false));
        ws.release();
        until(|| read(&req, &corner) == (vec![], vec![snap.clone()], true));
        let other = OfferRequest {
            key: Some("cd".repeat(32)),
            ..offer()
        };
        assert!(!read(&other, &corner).2);
    }

    /// Another pool number is `protocol`; a caller, subdir, key or label that `coreslot run`
    /// would not take is `invalid`. Mutations: compare no pool number; take a key unchecked.
    #[test]
    fn offer_answers_its_protocol() {
        let corner = Corner::new(Path::new("/nonexistent"));
        let why = |change: fn(&mut OfferRequest)| {
            let mut req = offer();
            change(&mut req);
            match answer_offer(&req, &corner) {
                Err(PeerEvent::Withdrawn { why }) => why,
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(why(|r| r.pool = POOL + 1), "protocol");
        let invalid: [fn(&mut OfferRequest); 4] = [
            |r| r.caller = "../x".into(),
            |r| r.subdir = "/a".into(),
            |r| r.key = Some(format!("-x{}", "0".repeat(62))),
            |r| r.label = "x".repeat(129),
        ];
        for change in invalid {
            assert_eq!(why(change), "invalid");
        }
    }
}
