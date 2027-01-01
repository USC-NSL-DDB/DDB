#![cfg(unix)]

use serde_json::Value;
use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf, process::Command};

fn provider(dir: &tempfile::TempDir, name: &str, script: &str) -> PathBuf {
    let path = dir.path().join(name);
    fs::write(
        &path,
        format!("#!/bin/sh\nset -eu\nread -r request\n{script}\n"),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

fn observe() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ddb"));
    cmd.args(["observe", "--json", "--provider"]);
    cmd
}

#[test]
fn rejects_oversized_names_before_projecting_targets() {
    let dir = tempfile::tempdir().unwrap();
    let source = format!(
        r#"echo '{{"version":1,"provider":"test.{}","targets":[]}}'"#,
        "x".repeat(251)
    );
    let output = observe()
        .arg(provider(&dir, "oversize", &source))
        .output()
        .unwrap();
    assert!(!output.status.success());
    let capture: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(capture["errors"].as_array().unwrap().len(), 1);
}

#[test]
fn interruption_stops_provider_helpers() {
    use nix::{
        sys::signal::{kill, Signal},
        unistd::Pid,
    };
    use std::{thread::sleep, time::Duration};
    let dir = tempfile::tempdir().unwrap();
    let path = provider(&dir, "slow", "(sleep 1; touch leaked) &\ntouch ready\nwait");
    let mut child = observe().current_dir(dir.path()).arg(path).spawn().unwrap();
    for _ in 0..100 {
        if dir.path().join("ready").exists() {
            break;
        }
        sleep(Duration::from_millis(10));
    }
    assert!(dir.path().join("ready").exists());
    kill(Pid::from_raw(child.id() as i32), Signal::SIGTERM).unwrap();
    assert!(!child.wait().unwrap().success());
    sleep(Duration::from_millis(1100));
    assert!(!dir.path().join("leaked").exists());
}

#[test]
fn compares_only_selected_instances_and_distinguishes_absent_from_null() {
    let dir = tempfile::tempdir().unwrap();
    let path = provider(
        &dir,
        "source",
        r#"echo '{"version":1,"provider":"test.app","targets":[
        {"id":"a","name":"one","attributes":{"role":"worker"},"values":{"x":null},"coordinate":"rev1"},
        {"id":"b","name":"two","attributes":{"role":"worker"},"coordinate":"rev1"},
        {"id":"c","name":"other","coordinate":"rev2"}]}'"#,
    );
    let output = observe()
        .arg(&path)
        .args(["--select", "role=worker"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let capture: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(capture["comparison"], "same-coordinate");
    assert_eq!(capture["differing_fields"], serde_json::json!(["x"]));
    let output = observe().arg(path).output().unwrap();
    let capture: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(capture["comparison"], "incomparable");
    assert_eq!(capture["differing_fields"], serde_json::json!([]));
}

#[test]
fn frozen_selection_never_adopts_a_same_name_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let path = provider(
        &dir,
        "source",
        r#"id=old
if test -f seen; then id=new; fi
touch seen
printf '{"version":1,"provider":"test.app","targets":[{"id":"%s","name":"pod"}]}\n' "$id""#,
    );
    for frozen in [false, true] {
        let mut cmd = observe();
        cmd.current_dir(dir.path())
            .arg(&path)
            .args(["--samples", "2", "--interval-ms", "0"]);
        if frozen {
            fs::remove_file(dir.path().join("seen")).unwrap();
            cmd.arg("--frozen");
        }
        let output = cmd.output().unwrap();
        assert_eq!(output.status.success(), !frozen);
        let stdout = String::from_utf8(output.stdout).unwrap();
        let last: Value = serde_json::from_str(stdout.lines().nth(1).unwrap()).unwrap();
        if frozen {
            assert_eq!(last["missing"], serde_json::json!([["test.app", "old"]]));
            assert_eq!(last["targets"], serde_json::json!([]));
        } else {
            assert_eq!(last["targets"][0]["id"], "new");
        }
    }
}

#[test]
fn failed_providers_do_not_hide_healthy_results() {
    let dir = tempfile::tempdir().unwrap();
    let good = provider(
        &dir,
        "good",
        r#"echo '{"version":1,"provider":"test.ok","targets":[{"id":"1","name":"A"}]}'"#,
    );
    let bad = provider(
        &dir,
        "bad",
        r#"echo '{"version":2,"provider":"test.bad","targets":[]}'"#,
    );
    let slow = provider(&dir, "slow", "sleep 10");
    let output = observe()
        .arg(good)
        .arg("--provider")
        .arg(bad)
        .arg("--provider")
        .arg(slow)
        .args(["--timeout-ms", "500"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let capture: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(capture["targets"][0]["id"], "1");
    assert_eq!(capture["errors"].as_array().unwrap().len(), 2);
}
