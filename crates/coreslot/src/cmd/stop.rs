//! `coreslot stop`.

use coreslot_core::engine::stop::Stopped;
use coreslot_core::memsample::Sampler;
use coreslot_core::spec::HoldName;
use coreslot_core::store::side::hold_id;

use crate::cmd::cancel::{opened, said};
use crate::exit::{ExitStatus, Io};
use crate::support::refusal;

/// Sends SIGTERM to the run of the live hold `hold`, through the engine, which signals only the
/// process the listing just confirmed. It writes nothing; a refusal sends nothing, 75.
pub fn run(hold: HoldName, io: &mut Io) -> ExitStatus {
    let engine = match opened(io, "stop", "so no hold is live") {
        Ok(engine) => engine,
        Err(status) => return status,
    };
    match engine.stop(&hold, &mut Sampler::new()) {
        Ok(Stopped { pid }) => {
            let id = hold_id(&hold).map_or_else(|| "?".into(), |id| id.format());
            let line = format!(
                "coreslot: sent SIGTERM to pid {}, the run of hold {id}",
                pid.get()
            );
            said(io, &line)
        }
        Err(r) => refusal(io, "stop", &r, Some(&engine)),
    }
}
