#![cfg(unix)]

use serde_json::{json, Value};
use std::{
    io::Write,
    process::{Command, Output},
};

fn event(context: &str, links: Value) -> Value {
    json!({"version":1,"provider":"test.calls","epoch":"run","kind":"sample","trace":"trace",
        "target":"process","context":context,"links":links,"occurred_ms":100})
}

fn journal(events: &[Value]) -> tempfile::NamedTempFile {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    for (index, mut record) in events.iter().cloned().enumerate() {
        record["seq"] = json!(index + 1);
        writeln!(file, "{}", json!({"event":record,"gap":0})).unwrap();
    }
    file
}

fn follow(records: &[Value], args: &[&str]) -> Output {
    let path = journal(records);
    Command::new(env!("CARGO_BIN_EXE_ddb"))
        .args(["follow", "--json", "--from"])
        .arg(path.path())
        .args(args)
        .output()
        .unwrap()
}

fn view(records: &[Value], args: &[&str]) -> Value {
    let output = follow(records, args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn trace_siblings_and_missing_receivers_are_never_substituted() {
    let events = [
        event(
            "a",
            json!([{"kind":"calls","to":"one","evidence":"observed"}]),
        ),
        event(
            "b",
            json!([{"kind":"calls","to":"two","evidence":"observed"}]),
        ),
        event("one", json!([])),
    ];
    let attempt = view(&events, &["--context", "b"]);
    assert_eq!(attempt["contexts"].as_array().unwrap().len(), 1);
    assert_eq!(attempt["links"][0]["status"], "missing");
    let reverse = view(&events, &["--context", "one", "--reverse"]);
    assert_eq!(reverse["contexts"][1]["id"], "a");
    let trace = view(&events, &["--trace", "trace"]);
    assert_eq!(trace["roots"], json!(["a", "b", "one"]));
    assert_eq!(trace["wait_cycles"], json!([]));
}

#[test]
fn bindings_preserve_ambiguity_across_migration_and_reused_threads() {
    let mut first = event("task", json!([]));
    first["binding"] = json!({"server":"backend","session":"s1","thread":"t","stop":"e1"});
    let mut moved = first.clone();
    moved["binding"]["session"] = json!("s2");
    moved["target"] = json!("replacement");
    let mut sibling = first.clone();
    sibling["context"] = json!("child");
    let mut reused = first.clone();
    reused["context"] = json!("new");
    reused["binding"]["stop"] = json!("e2");
    let records = [first, moved, sibling, reused];
    let old = view(&records, &["--at", "backend", "s1", "t", "e1"]);
    assert_eq!(old["roots"], json!(["child", "task"]));
    assert_eq!(old["contexts"][1]["events"][1]["target"], "replacement");
    let next = view(&records, &["--at", "backend", "s1", "t", "e2"]);
    assert_eq!(next["roots"], json!(["new"]));
    assert!(!follow(&records, &["--at", "backend", "s2", "t", "e2"])
        .status
        .success());
}

#[test]
fn traversal_bounds_fanout_and_stops_at_uncertain_edges() {
    let records = [
        event(
            "a",
            json!([
                {"kind":"calls","to":"b","evidence":"observed"},
                {"kind":"calls","to":"c","evidence":"inferred"},
                {"kind":"calls","to":"d","evidence":"observed","expires_ms":1}
            ]),
        ),
        event(
            "b",
            json!([{"kind":"calls","to":"a","evidence":"observed"}]),
        ),
        event("c", json!([])),
        event("d", json!([])),
    ];
    let attempt = view(&records, &["--context", "a"]);
    assert_eq!(attempt["contexts"].as_array().unwrap().len(), 2);
    assert_eq!(attempt["links"][1]["status"], "inferred");
    assert_eq!(attempt["links"][2]["status"], "expired");
    assert_eq!(attempt["wait_cycles"], json!([]));
    let limited = view(&records, &["--context", "a", "--depth", "0"]);
    assert_eq!(limited["truncated"], true);
    assert_eq!(limited["links"][0]["status"], "depth_limit");
}

#[test]
fn wait_diagnosis_requires_one_complete_observed_checkpoint() {
    let mut records = vec![];
    for (from, kind, to) in [
        ("a", "waits_for", "lock2"),
        ("lock2", "owned_by", "b"),
        ("b", "waits_for", "lock1"),
        ("lock1", "owned_by", "a"),
    ] {
        records.push(event(
            from,
            json!([{"kind":kind,"to":to,"evidence":"observed","expires_ms":9999999999999_u64}]),
        ));
    }
    assert_eq!(
        view(&records, &["--list"])["wait_cycles"],
        json!([["a", "lock2", "b", "lock1"]])
    );
    for (key, value) in [
        ("evidence", json!("inferred")),
        ("expires_ms", json!(1)),
        ("kind", json!("calls")),
    ] {
        let mut changed = records.clone();
        changed[0]["links"][0][key] = value;
        assert_eq!(view(&changed, &["--list"])["wait_cycles"], json!([]));
    }
    records[0]["occurred_ms"] = json!(101);
    assert_eq!(view(&records, &["--list"])["wait_cycles"], json!([]));
    records[0]["occurred_ms"] = json!(100);
    records.push(event("a", json!([])));
    assert_eq!(view(&records, &["--list"])["wait_cycles"], json!([]));
}

#[test]
fn refuse_mixed_epochs_and_duplicate_keys() {
    let first = event("a", json!([]));
    let mut second = event("b", json!([]));
    second["epoch"] = json!("other");
    assert!(!follow(&[first, second], &["--list"]).status.success());
    let mut repeated = event("task", json!([]));
    repeated["key"] = json!("dedup");
    assert!(!follow(&[repeated.clone(), repeated], &["--list"])
        .status
        .success());
}
