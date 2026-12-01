//! The tick-loop example over `sleep 5`, which `cargo test` builds next to this test.

use std::fs::File;
use std::process::Command;
use std::time::{Duration, Instant};

/// It exits 0, leaves no hold behind, and rewrote its hold at least four times. Mutation: drop
/// the rewrite from the example's tick, and the count is 0.
#[test]
fn the_tick_loop_over_sleep_5() {
    // The profile's directory holds `examples/`; this test runs from a directory below it.
    let exe = std::env::current_exe().unwrap();
    let mut bins = exe.ancestors().map(|d| d.join("examples").join("tickloop"));
    let bin = bins.find(|b| b.is_file());
    let bin = bin.unwrap_or_else(|| panic!("no examples/tickloop above {}", exe.display()));
    let dir = std::env::temp_dir().join(format!("coreslot-tickloop-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    let (state, err) = (dir.join("state"), dir.join("stderr"));
    let mut child = Command::new(&bin)
        .args(["--", "/bin/sleep", "5"])
        .env("CORESLOT_STATE_DIR", &state)
        .stderr(File::create(&err).unwrap())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("the tick loop ran past 20 s");
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let err = std::fs::read_to_string(&err).unwrap();
    let rewrites = err
        .lines()
        .find_map(|l| l.strip_prefix("tickloop: rewrites "));
    let rewrites: u64 = rewrites.and_then(|n| n.parse().ok()).unwrap_or(0);
    let holds = std::fs::read_dir(state.join("holds")).unwrap().count();
    assert!(
        status.success() && holds == 0 && rewrites >= 4,
        "{status}, {holds} holds: {err}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}
