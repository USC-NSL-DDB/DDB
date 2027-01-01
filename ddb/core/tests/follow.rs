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
    replay(&journal(records), args)
}

fn replay(file: &tempfile::NamedTempFile, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ddb"))
        .args(["follow", "--json", "--from"])
        .arg(file.path())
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
    assert_eq!(trace["incomplete"], false);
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
    assert_eq!(attempt["links"][3]["status"], "resolved");
    assert_eq!(attempt["truncated"], false);
    let limited = view(&records, &["--context", "a", "--depth", "0"]);
    assert_eq!(limited["truncated"], true);
    assert_eq!(limited["links"][0]["status"], "depth_limit");
}

#[test]
fn provider_defined_cycles_preserve_history_and_source_sequences() {
    let records = [
        event(
            "a",
            json!([{"kind":"batch.next","to":"b","evidence":"observed"}]),
        ),
        event(
            "b",
            json!([{"kind":"batch.retry","to":"a","evidence":"observed"}]),
        ),
        event("a", json!([])),
    ];
    for (args, order) in [
        (&["--context", "a"][..], [1, 2]),
        (&["--context", "a", "--reverse"][..], [2, 1]),
    ] {
        let graph = view(&records, args);
        assert_eq!(graph["contexts"].as_array().unwrap().len(), 2);
        let history = &graph["contexts"][0]["events"];
        assert_eq!(history[0]["seq"], 1);
        assert_eq!(history[0]["occurred_ms"], 100);
        assert_eq!(history[1]["seq"], 3);
        assert!(history[1].get("links").is_none());
        let links = graph["links"].as_array().unwrap();
        assert_eq!(links.len(), 2);
        for (link, seq) in links.iter().zip(order) {
            assert_eq!(link["seq"], seq);
            let source = &records[seq - 1];
            assert_eq!(link["from"], source["context"]);
            assert_eq!(link["to"], source["links"][0]["to"]);
            assert_eq!(link["kind"], source["links"][0]["kind"]);
            assert_eq!(link["evidence"], "observed");
            assert_eq!(link["status"], "resolved");
        }
    }
}

#[test]
fn sequence_jumps_gaps_and_filters_mark_history_incomplete() {
    for (seq, gap, filtered) in [(2, 0, false), (1, 1, false), (1, 0, true)] {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        let mut record = event("a", json!([]));
        record["seq"] = json!(seq);
        writeln!(
            file,
            "{}",
            json!({"event":record,"gap":gap,"filtered":filtered})
        )
        .unwrap();
        let output = replay(&file, &["--list"]);
        assert!(output.status.success());
        let graph: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(graph["incomplete"], true);
        assert_eq!(graph["truncated"], false);
        assert_eq!(graph["roots"], json!(["a"]));
    }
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
