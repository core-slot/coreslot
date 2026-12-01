//! `gen` (PROTOCOL.md section 7.8), and the wall clock the store's writers stamp.

use std::ffi::OsStr;

use crate::errors::StateError;
use crate::hooks::{point, realtime_offset_ns};
use crate::spec::WallNs;
use crate::store::Store;
use crate::store::layout::Entry;
use crate::store::policy::unusable;
use crate::wire::files;
use crate::wire::strict::MAX_BODY_BYTES;

/// The body of `gen`: the generation, 0 to `GEN_MAX`, and when the directory was last reconciled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gen {
    pub n: u64,
    pub reconciled_ns: WallNs,
}

/// The largest generation; a bump from it writes 0.
pub const GEN_MAX: u64 = (1 << 63) - 1;

/// What a missing or malformed `gen` reads as.
const ZERO: Gen = Gen {
    n: 0,
    reconciled_ns: WallNs(0),
};

impl Store {
    /// Reads `gen`. A missing or malformed `gen` reads as generation 0 reconciled at 0; one that
    /// fails the filesystem policy is a state error.
    pub fn r#gen(&self) -> Result<Gen, StateError> {
        let Some(body) = self.read_small(Entry::Gen, MAX_BODY_BYTES)? else {
            return Ok(ZERO);
        };
        let read = files::Gen::decode(&body).ok().and_then(|g| {
            let n = u64::try_from(g.value).ok()?;
            Some(Gen {
                n,
                reconciled_ns: g.reconciled_ns,
            })
        });
        Ok(read.unwrap_or(ZERO))
    }

    /// The wall clock, shifted by the test hook's offset in a test build.
    pub fn now_ns(&self) -> WallNs {
        let now = coreslot_sys::host::wall_ns();
        WallNs(now.saturating_add(realtime_offset_ns()))
    }

    /// Writes `g` as `gen`, replacing it. Inside the section only.
    pub fn write_gen(&self, g: Gen) -> Result<(), StateError> {
        let path = self.path.join(Entry::Gen.row().name);
        let value = i64::try_from(g.n).map_err(|_| unusable(&path, "gen above 2^63 - 1"))?;
        let reconciled_ns = g.reconciled_ns;
        let body = files::Gen {
            value,
            reconciled_ns,
        };
        let body = body.encode().map_err(|m| unusable(&path, m.0))?;
        self.replace(Entry::Gen, OsStr::new(""), &body)
    }

    /// Bumps `gen`: the generation increased by one, or 0 after `GEN_MAX`, and `reconciled_ns`
    /// unchanged. Inside the section only.
    pub fn bump_gen(&self) -> Result<(), StateError> {
        point("gen.before-bump");
        let g = self.r#gen()?;
        let n = if g.n >= GEN_MAX { 0 } else { g.n + 1 };
        self.write_gen(Gen { n, ..g })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::store::policy::tests::{Scratch, ok, open, state_error};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    fn gen_of(n: u64, ns: i64) -> Gen {
        Gen {
            n,
            reconciled_ns: WallNs(ns),
        }
    }

    /// A missing or malformed `gen` reads as generation 0; one that fails the filesystem policy
    /// is a state error. A bump replaces the file by rename and keeps `reconciled_ns`. Mutation:
    /// return the decoder's error for a malformed `gen`.
    #[test]
    fn gen_reads_missing_and_malformed_as_zero() {
        let s = Scratch::new();
        let store = open(&s);
        let p = s.state().join("gen");
        assert_eq!(ok(store.r#gen()), ZERO);
        for body in [
            "",
            "{",
            r#"{"gen":1}"#,
            r#"{"gen":1,"reconciled_ns":2,"gen":3}"#,
            r#"{"gen":1.0,"reconciled_ns":2}"#,
            r#"{"gen":-1,"reconciled_ns":2}"#,
            "[1,2]",
            r#"{"gen":1,"reconciled_ns":"2"}"#,
        ] {
            std::fs::write(&p, body).unwrap();
            assert_eq!(ok(store.r#gen()), ZERO, "{body}");
        }
        let body = r#" {"gen":41,"reconciled_ns":1791719990000000000,"x":{"y":[1]}} "#;
        std::fs::write(&p, body).unwrap();
        assert_eq!(ok(store.r#gen()), gen_of(41, 1_791_719_990_000_000_000));
        let before = std::fs::metadata(&p).unwrap().ino();
        ok(store.bump_gen());
        assert_eq!(ok(store.r#gen()), gen_of(42, 1_791_719_990_000_000_000));
        let after = std::fs::metadata(&p).unwrap();
        assert_ne!(after.ino(), before, "gen was rewritten in place");
        assert_eq!(after.permissions().mode() & 0o777, 0o600);
        std::fs::remove_file(&p).unwrap();
        std::os::unix::fs::symlink(s.state().join("admit.lock"), &p).unwrap();
        assert!(matches!(
            state_error(store.r#gen()),
            StateError::Symlink { .. }
        ));
    }

    /// A bump from the maximum writes 0, never a value no reader accepts. Mutation: bump without
    /// the wrap, `g.n + 1`.
    #[test]
    fn a_bump_wraps_to_zero_past_the_maximum() {
        let s = Scratch::new();
        let store = open(&s);
        ok(store.write_gen(gen_of(GEN_MAX - 1, 1_791_719_990_000_000_000)));
        ok(store.bump_gen());
        assert_eq!(
            ok(store.r#gen()),
            gen_of(GEN_MAX, 1_791_719_990_000_000_000)
        );
        ok(store.bump_gen());
        assert_eq!(ok(store.r#gen()), gen_of(0, 1_791_719_990_000_000_000));
        let body = std::fs::read(s.state().join("gen")).unwrap();
        assert!(files::Gen::decode(&body).is_ok());
        // An empty directory bumps from 0 to 1, with the temporary gone.
        let t = Scratch::new();
        let store = open(&t);
        ok(store.bump_gen());
        assert_eq!(ok(store.r#gen()), gen_of(1, 0));
        assert_eq!(std::fs::read_dir(t.state()).unwrap().count(), 2);
    }

    #[test]
    fn now_is_the_wall_clock() {
        let s = Scratch::new();
        let since = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();
        let now = i128::from(open(&s).now_ns().0);
        assert!((now - i128::try_from(since).unwrap()).abs() < 5_000_000_000);
    }
}
