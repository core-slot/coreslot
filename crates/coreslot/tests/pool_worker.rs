//! A peer's corner of the state directory through the built binary, over a temporary state
//! directory.

#[path = "support/pool.rs"]
mod support;

use std::process::Command;

use coreslot_core::store::Store;
use support::Scratch;

/// `doctor --reset` leaves `pool/`, which is no part of the format. Mutation: count `pool` among
/// the leftovers a reset removes.
#[test]
fn reset_leaves_corner() {
    let s = Scratch::new("reset");
    drop(Store::open(&s.state()).ok().unwrap());
    let kept = [
        "pool/repos/examplemac.git/HEAD",
        "pool/ws/examplemac/plain-1.lock",
        "pool/run/x/.lock",
    ];
    for rel in kept {
        let path = s.state().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "").unwrap();
    }
    let out = Command::new(env!("CARGO_BIN_EXE_coreslot"))
        .args(["doctor", "--reset"])
        .env("CORESLOT_STATE_DIR", s.state())
        .env("CORESLOT_TESTHOOK_HEADROOM_MIB", "1536")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("reset: removed "), "{out:?}");
    for rel in kept {
        assert!(s.state().join(rel).exists(), "{rel}");
    }
}
