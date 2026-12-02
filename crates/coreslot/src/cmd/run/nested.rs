//! A run inside another run's command (PROTOCOL.md section 18): one that passes through, and
//! what an ordinary run does with a hold descriptor it inherited.

use std::ffi::OsString;
use std::fs::File;
use std::os::fd::OwnedFd;

use coreslot_core::engine::nested::Nested;
use coreslot_core::spec::{Mib, Request, Untrusted, format_mib};
use coreslot_core::store::Store;
use coreslot_core::wire::escape::escape_human;

use super::child::Launch;
use super::record::{Of, Record};
use crate::exit::{ExitStatus, Io};

/// Runs the command of a pass-through, inside its parent's reservation, or under a parent that
/// runs outside the budget, which a notice says, as `nested` decided: it takes no ticket and
/// writes nothing in the state directory `store` but its events, when its parent's run records
/// them, and the command of `launch` gets the environment `inherited` unchanged and the parent's
/// descriptor, which the run kept, at 3.
pub fn pass_through(
    io: &mut Io,
    launch: &mut Launch<'_>,
    nested: &Nested,
    (store, req): (Option<&Store>, &Request),
    inherited: &[(OsString, OsString)],
) -> ExitStatus {
    let (parent, code) = match nested {
        Nested::PassThrough { parent } => (Some(parent), "parent_hold"),
        Nested::Unbudgeted { .. } | Nested::Own { .. } => (None, "parent_unbudgeted"),
    };
    if let Nested::Unbudgeted { reason } = nested {
        let reason = escape_human(&Untrusted::new(reason.as_encoded_bytes().to_vec()));
        let need = format_mib(req.need);
        let line = format!(
            "coreslot: the parent run is unbudgeted ({reason}); running unbudgeted with mem={need}"
        );
        if let Err(status) = io.err(&line) {
            return status;
        }
    }
    let marked = inherited
        .iter()
        .rev()
        .find(|(k, _)| k == "CORESLOT_TELEMETRY");
    let on = marked.is_some_and(|(_, v)| v == "1");
    let mut rec = store.map(|s| Record::new(s, &req.label, on));
    if let Some(r) = &mut rec {
        r.outside("pass_through", code, req.need, parent);
    }
    let e = super::start_ticking(io, launch, inherited, None, (None, None));
    if let Some(r) = &mut rec {
        let outside = parent.is_none().then(|| (String::new(), code));
        let of = Of {
            hold: None,
            need: Mib(0),
            stops: 0,
            outside,
            log: false,
        };
        r.ended(io, &e, of);
    }
    e.status
}

/// Closes the inherited hold descriptor `fd` of a run that is not a pass-through when it is a
/// regular file. It stops a command from keeping alive the hold of a run that is not its parent,
/// which a stale `CORESLOT_HOLD` names; its anchor is this close, before the run starts anything
/// that could inherit the descriptor. A descriptor that is not a regular file cannot be a hold's
/// (a launcher closed the original and its number was reused) and stays open.
pub fn close_inherited(fd: &mut Option<OwnedFd>) {
    let regular = |fd: &mut OwnedFd| {
        let meta = fd.try_clone().and_then(|fd| File::from(fd).metadata());
        meta.is_ok_and(|m| m.is_file())
    };
    drop(fd.take_if(regular));
}
