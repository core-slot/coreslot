//! A run inside another run's command (PROTOCOL.md section 18): one that passes through, and
//! what an ordinary run does with a hold descriptor it inherited.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::os::fd::OwnedFd;

use coreslot_core::spec::{Request, Untrusted, format_mib};
use coreslot_core::wire::escape::escape_human;

use super::child::Launch;
use crate::exit::{ExitStatus, Io};

/// Runs the command of a pass-through, inside its parent's reservation, or under a parent that
/// runs outside the budget for `unbudgeted`, which a notice says: it takes no ticket and writes
/// nothing, and the command of `launch` gets the environment `inherited` unchanged and the
/// parent's descriptor, which the run kept, at 3.
pub fn pass_through(
    io: &mut Io,
    launch: &mut Launch<'_>,
    unbudgeted: Option<&OsStr>,
    req: &Request,
    inherited: &[(OsString, OsString)],
) -> ExitStatus {
    if let Some(reason) = unbudgeted {
        let reason = escape_human(&Untrusted::new(reason.as_encoded_bytes().to_vec()));
        let need = format_mib(req.need);
        let line = format!(
            "coreslot: the parent run is unbudgeted ({reason}); running unbudgeted with mem={need}"
        );
        if let Err(status) = io.err(&line) {
            return status;
        }
    }
    super::start_command(io, launch, inherited, None)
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
