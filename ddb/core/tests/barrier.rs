#![cfg(unix)]

use std::process::Command;

// Exercise both sides of the client contract against the exact binary under test.
#[test]
fn cooperative_barrier_protocol() {
    let output = Command::new("python3")
        .args(["-B", "../sdk/python/tests/barrier_smoke.py", "-v"])
        .env("PYTHONPATH", "../sdk/python/src")
        .env("DDB", env!("CARGO_BIN_EXE_ddb"))
        .output()
        .expect("python3 for the barrier SDK");
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}
