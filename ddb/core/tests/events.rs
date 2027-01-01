#![cfg(unix)]

use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

use serde_json::{json, Value};

fn program(dir: &Path, name: &str, op: &str, script: &str) {
    let path = dir.join(name);
    fs::write(&path,format!("#!/bin/sh\nset -eu\nread -r request\ntest \"$request\" = '{{\"version\":1,\"operation\":\"{op}\"}}'\n{script}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn event(seq: u64) -> Value {
    json!({"version":1,"provider":"test.workers","epoch":"run","seq":seq,"kind":"slow","context":"request","target":"worker-1","values":{"depth":4}})
}

fn feed(dir: &Path, events: &[Value]) -> Command {
    let data = events
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    program(dir, "feed", "events", &format!("cat <<'EOF'\n{data}\nEOF"));
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ddb"));
    cmd.current_dir(dir)
        .args(["events", "--provider", "./feed", "--json"]);
    cmd
}

fn capture(dir: &Path, name: &str, id: &str) {
    let data = json!({"version":1,"provider":name,"targets":[{"id":id,"name":"worker","values":{"queue":42}}]});
    program(
        dir,
        "state",
        "snapshot",
        &format!("echo read >> reads\necho '{data}'"),
    );
}

const MATCH: [&str; 4] = ["--on", "slow", "--capture", "./state"];

#[test]
fn rejected_replays_and_out_of_order_frames_never_trigger_another_sample() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    capture(root, "test.workers", "worker-1");
    let mut one = event(1);
    one["key"] = json!("warning-1");
    let mut repeat = one.clone();
    repeat["seq"] = json!(2);
    let mut ignored = event(3);
    ignored["kind"] = json!("healthy");
    let result = feed(
        root,
        &[one.clone(), one, repeat, ignored, event(1), event(4)],
    )
    .args(MATCH)
    .output()
    .unwrap();
    assert!(result.status.success(), "{:?}", result.stderr);
    assert_eq!(
        fs::read_to_string(root.join("reads")).unwrap(),
        "read\nread\n"
    );
    let stdout = String::from_utf8(result.stdout).unwrap();
    let records = stdout
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(records.len(), 2);
    assert_eq!(records[1]["event"]["seq"], 4);
    assert_eq!(records[0]["capture"]["target"]["values"]["queue"], 42);
}

#[test]
fn delayed_event_never_samples_a_replacement_or_another_namespace() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for (name, id, status) in [
        ("test.workers", "worker-2", "missing"),
        ("other.workers", "worker-1", "provider_mismatch"),
    ] {
        capture(root, name, id);
        let result = feed(root, &[event(1)]).args(MATCH).output().unwrap();
        assert!(!result.status.success());
        let record: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(record["capture"]["status"], status);
        assert!(record["capture"].get("target").is_none());
    }
}

#[test]
fn stale_rule_is_skipped_before_invoking_the_provider() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    capture(root, "test.workers", "worker-1");
    let mut old = event(1);
    old["occurred_ms"] = json!(1);
    let result = feed(root, &[old])
        .args(MATCH)
        .args(["--max-age-ms", "1000"])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(!root.join("reads").exists());
    let record: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(record["capture"]["status"], "stale");
}

#[test]
fn gap_survives_filtering_and_epoch_switch_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let mut first = event(3);
    first["kind"] = json!("ignored");
    let mut reset = event(1);
    reset["epoch"] = json!("new");
    let result = feed(dir.path(), &[first, event(4), reset])
        .args(["--on", "slow"])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("epoch changed"));
    let record: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(record["gap"], 2);
}

#[test]
fn bounds_frames_and_cancels_descendants_on_limit_and_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for (source, success) in [
        ("head -c 70000 /dev/zero".into(), false),
        ("(sleep 1; touch timeout-leak) & wait".into(), false),
        (
            format!("(sleep 1; touch limit-leak) & echo '{}'; wait", event(1)),
            true,
        ),
    ] {
        let mut cmd = feed(root, &[]);
        program(root, "feed", "events", &source);
        let output = cmd
            .args(["--timeout-ms", "250", "--limit", "1"])
            .output()
            .unwrap();
        assert_eq!(output.status.success(), success);
    }
    std::thread::sleep(std::time::Duration::from_millis(1100));
    for name in ["timeout-leak", "limit-leak"] {
        assert!(!root.join(name).exists());
    }
}
