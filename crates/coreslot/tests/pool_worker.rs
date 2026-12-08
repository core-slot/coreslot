//! A peer's corner of the state directory and `coreslot pool-serve` through the built binary,
//! over a temporary state directory.

#[path = "support/pool.rs"]
mod support;

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use coreslot_core::store::Store;
use serde_json::json;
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

/// `coreslot pool-serve` on `state` with `line` and a newline on its stdin, then end of file:
/// its exit code and stdout. It ends by itself: past 30 s of silence it would read no more.
fn serve(state: &Path, line: &str) -> (i32, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_coreslot"))
        .arg("pool-serve")
        .env("CORESLOT_STATE_DIR", state)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(format!("{line}\n").as_bytes()).unwrap();
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    (out.status.code().unwrap_or(-1), text)
}

/// `pool-serve` answers one request with one line marked with its nonce: an offer, `stage` for a
/// stage request, `protocol` for another pool number whatever its other keys, and `invalid` for
/// one it cannot read; and it removes a killed session's run directory first. Mutation: start
/// the session without the eviction.
#[test]
fn serve_answers_one_offer() {
    let s = Scratch::new("serve");
    let left = s.state().join("pool/run/x");
    std::fs::create_dir_all(&left).unwrap();
    std::fs::write(left.join(".lock"), "").unwrap();
    let nonce = "0123456789abcdef".repeat(2);
    let offer = json!({
        "pool": 2, "nonce": nonce, "caller": "alpha", "repo": "examplemac", "label": "unit",
        "argv": ["sh"], "subdir": "", "restart": "no", "mem_mib": null, "timeout_s": null,
        "age_ms": 0, "needs": [], "prepare": null, "key": null, "stage": false,
    });
    let (mut stage, mut other, mut bad) = (offer.clone(), offer.clone(), offer.clone());
    stage["stage"] = json!(true);
    other["pool"] = json!(3);
    other.as_object_mut().unwrap().remove("label");
    bad["argv"] = json!("sh");
    let withdrawn = |why: &str| format!(r#"{{"ev":"withdrawn","why":"{why}"}}"#);
    let cases = [
        (
            offer,
            r#"{"ev":"offer","eligible":true,"missing":[],"bases":[],"prepared":false}"#.into(),
        ),
        (stage, withdrawn("stage")),
        (other, withdrawn("protocol")),
        (bad, withdrawn("invalid")),
    ];
    for (request, want) in cases {
        let got = serve(&s.state(), &request.to_string());
        assert_eq!(got, (0, format!("\x1ecoreslot-pool {nonce} {want}\n")));
        assert!(!left.exists());
    }
}
