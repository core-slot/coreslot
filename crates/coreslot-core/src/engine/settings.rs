//! This machine's settings, its runtime overrides of the configuration (PROTOCOL.md section 7.15).

use std::time::Duration;

use crate::config::Settings;
use crate::engine::Engine;
use crate::engine::errors::Refusal;

impl Engine {
    /// Changes this machine's settings by `f` in the section, entered within `bound`; a key set
    /// holds until it is set again or cleared (`watch config`, `memory config`), and every reader
    /// reads them through `Engine::config`. It bumps no `gen`. A section held for the whole bound
    /// and another format refuse, having written nothing.
    pub fn update_settings(
        &self,
        f: impl FnOnce(&mut Settings),
        bound: Duration,
    ) -> Result<(), Refusal> {
        let sec = self.store().enter(bound)?;
        sec.reconcile()?;
        Ok(sec.update_settings(f)?)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::config::Mode;
    use crate::engine::ticket::tests::engine;
    use crate::store::policy::tests::{Scratch, ok};
    use crate::store::section::tests::{WAIT, entered};
    use crate::wire::files::Format;

    /// The override the verb writes is the mode every reader gets, over the configuration's, in
    /// either direction, and its removal returns to the configuration's, with no `gen` bump; a
    /// held section and another format refuse and leave the mode as it was. Mutations: write no
    /// override, and the enforce rows read observe; leave the file on a removal, and the removal
    /// row reads enforce.
    #[test]
    fn the_override_is_the_mode_every_reader_gets() {
        let s = Scratch::new();
        let e = engine(&s, "[watch]\nmode = \"observe\"\n");
        let generation = ok(e.store().r#gen());
        let mode = || e.config().map(|c| c.mode).map_err(|e| e.text());
        use Mode::{Enforce, Observe};
        let rows = [
            (Some(Enforce), Enforce),
            (None, Observe),
            (Some(Enforce), Enforce),
        ];
        for (set, want) in rows
            .into_iter()
            .chain([(Some(Observe), Observe), (Some(Enforce), Enforce)])
        {
            let set_mode = |s: &mut Settings| s.watch_mode = set;
            e.update_settings(set_mode, WAIT)
                .map_err(|r| r.text())
                .unwrap();
            assert_eq!(mode(), Ok(want), "{set:?}");
        }
        assert_eq!(ok(e.store().r#gen()).n, generation.n);
        let sec = entered(e.store().enter(WAIT));
        let held = e.update_settings(|s| s.watch_mode = Some(Observe), Duration::ZERO);
        assert!(matches!(held, Err(Refusal::SectionHeld)));
        drop(sec);
        std::fs::write(s.state().join("FORMAT"), Format { n: 9 }.encode()).unwrap();
        let other = e.update_settings(|s| s.watch_mode = None, WAIT);
        assert!(matches!(other, Err(Refusal::OtherFormat(9))));
        assert_eq!(mode(), Ok(Enforce));
    }
}
