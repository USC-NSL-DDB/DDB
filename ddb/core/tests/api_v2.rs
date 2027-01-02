mod support;

use std::{
    io::{BufRead, BufReader},
    thread,
    time::{Duration, Instant},
};

use reqwest::StatusCode;
use serde_json::{json, Value};
use support::{
    DdbProcess, SessionSpec, V2_TEST_ADMIN_TOKEN, V2_TEST_CONTROL_TOKEN, V2_TEST_READ_TOKEN,
};

const RPC_ROOT: &str = "/api/v2/rpc";
const WAIT_TIMEOUT: Duration = Duration::from_secs(5);

fn mock_session() -> SessionSpec<'static> {
    SessionSpec {
        tag: "api-v2",
        alias: "frontend",
        hash: "api-v2-group",
        pid: 702,
        start_delay_ms: 0,
        source_file: "tests/api_v2.rs",
        source_line: 20,
        function: "mock_session",
        exit_on_continue: false,
    }
}

fn rpc(service: &str, method: &str) -> String {
    format!("{RPC_ROOT}/ddb.api.v2.{service}/{method}")
}

fn source_config(path: &std::path::Path, id: &str, role: &str) -> String {
    use sha2::{Digest, Sha256};
    let content = std::fs::read_to_string(path)
        .unwrap()
        .replace("$0", path.to_str().unwrap());
    std::fs::write(path, &content).unwrap();
    let digest = format!("{:x}", Sha256::digest(content));
    format!(
        "  plugins: {}",
        json!([{"id":id,"path":path,"sha256":digest,"roles":[role]}])
    )
}

#[test]
fn execution_window_serves_live_and_partial_history_to_readers() {
    use std::{fs, os::unix::fs::PermissionsExt, process::Command};
    let dir = tempfile::tempdir().unwrap();
    let executable = dir.path().join("source");
    fs::write(
        &executable,
        r#"#!/bin/sh
set -eu
read -r request
test "$request" = '{"version":1,"operation":"events"}'
printf '%s' '{"version":1,"provider":"demo.app","epoch":"live","seq":1,"kind":"send",'
printf '%s' '"target":"a","context":"call","values":{"ok":true,"time":null},"links":['
printf '%s' '{"kind":"calls","to":"handler","evidence":"observed"},'
echo '{"kind":"prior","to":"handler","evidence":"observed","expires_ms":1}]}'
printf '%s' '{"version":1,"provider":"demo.app","epoch":"live","seq":3'
while ! test -f "$0.ready"; do sleep 0.05; done
echo ',"kind":"receive","target":"b","context":"handler"}'
exit 1
"#,
    )
    .unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let mut ddb = DdbProcess::spawn_with_v2_conf(
        &[mock_session()],
        &source_config(&executable, "demo.app", "events"),
    );
    ddb.wait_for_sessions_len(1);
    let query = |token: &str| {
        Command::new(env!("CARGO_BIN_EXE_ddb"))
            .args([
                "follow",
                "--endpoint",
                &ddb.api_endpoint(),
                "--context",
                "call",
                "--json",
            ])
            .env("DDB_API_TOKEN", token)
            .output()
            .unwrap()
    };
    let state = wait_for_extension(&ddb, "ddb.executions", "live");
    let first = &state["records"][0];
    assert_eq!(state["records"].as_array().unwrap().len(), 1);
    assert_eq!(state["evicted"], 0);
    assert_eq!(state["gaps"], 0);
    assert_eq!(first["event"]["provider"], "demo.app");
    assert_eq!(first["event"]["epoch"], "live");
    assert_eq!(first["event"]["seq"], 1);
    assert_eq!(first["event"]["values"], json!({"ok":true,"time":null}));
    assert_eq!(first["event"]["links"][1]["expires_ms"], 1);
    assert!(first["received_ms"].as_u64().unwrap() > 0);
    assert_eq!(first["gap"], 0);
    assert_eq!(first["filtered"], false);
    assert!(!query("invalid").status.success());
    let output = query(V2_TEST_READ_TOKEN);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let before: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(before["links"][0]["status"], "missing");
    assert_eq!(before["links"][1]["status"], "expired");
    assert_eq!(before["incomplete"], false);
    fs::write(dir.path().join("source.ready"), "").unwrap();
    let failed = wait_for_extension(&ddb, "ddb.executions", "failed");
    assert_eq!(failed["gaps"], 1);
    assert_eq!(failed["records"][0], *first);
    assert_eq!(failed["records"][1]["gap"], 1);
    assert_eq!(failed["records"][1]["event"]["seq"], 3);
    assert_eq!(failed["records"][1]["event"]["context"], "handler");
    let output = query(V2_TEST_READ_TOKEN);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let after: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(after["links"][0]["status"], "resolved");
    assert_eq!(after["links"][1]["status"], "expired");
    assert_eq!(after["incomplete"], true);
}

fn wait_for_extension(ddb: &DdbProcess, id: &str, expected: &str) -> Value {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    loop {
        let (status, response) = ddb.api_post_json_with_bearer(
            &rpc("DebuggerService", "ListExtensionStates"),
            &json!({"extensionId": id}),
            V2_TEST_READ_TOKEN,
        );
        assert_eq!(status, StatusCode::OK);
        let payload = &response["extensionStates"][0]["payloads"][0];
        if let Some(data) = payload["payloadJson"].as_str() {
            assert_eq!(payload["extensionId"], id);
            let state: Value = serde_json::from_str(data).unwrap();
            if state["status"] == expected {
                return state;
            }
        }
        assert!(Instant::now() < deadline, "{response}");
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn observations_preserve_typed_values_and_replace_failed_samples() {
    use std::{fs, os::unix::fs::PermissionsExt};
    let dir = tempfile::tempdir().unwrap();
    let executable = dir.path().join("provider");
    fs::write(
        &executable,
        r#"#!/bin/sh
read -r request
test -z "${DDB_API_TOKEN:-}" || exit 1
test ! -f "$0.failed" || exit 1
cat <<'JSON'
{"version":1,"provider":"example.workers","targets":[
  {"id":"a-1","name":"worker","coordinate":"rev-9","attributes":{"role":"writer"},
   "values":{"depth":17,"pending":null,"nested":[true,{"ok":false}]}},
  {"id":"a-2","name":"worker","error":"not ready"}
]}
JSON
"#,
    )
    .unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let mut ddb = DdbProcess::spawn_with_v2_conf(
        &[mock_session()],
        &source_config(&executable, "example.workers", "observations"),
    );
    ddb.wait_for_sessions_len(1);
    let state = wait_for_extension(&ddb, "ddb.observations", "partial");
    assert_eq!(
        state,
        json!({
            "status":"partial","provider":"example.workers","targets":[
                {"provider":"example.workers","id":"a-1","name":"worker",
                 "coordinate":"rev-9","attributes":{"role":"writer"},
                 "values":{"depth":17,"pending":null,"nested":[true,{"ok":false}]}},
                {"provider":"example.workers","id":"a-2","name":"worker",
                 "attributes":{},"values":{},"error":"not ready"}
            ]
        })
    );
    // Replacing the package on disk must not affect an active installation.
    fs::write(&executable, "#!/bin/sh\nexit 1").unwrap();
    thread::sleep(Duration::from_millis(2200));
    wait_for_extension(&ddb, "ddb.observations", "partial");
    fs::write(dir.path().join("provider.failed"), "").unwrap();
    assert_eq!(
        wait_for_extension(&ddb, "ddb.observations", "failed"),
        json!({"status":"failed","provider":null,"targets":[]})
    );
}

fn proto_u64(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|value| value.parse().ok()))
}

fn wait_for_terminal_operation(ddb: &DdbProcess, operation_id: &str, token: &str) -> Value {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    loop {
        let (status, response) = ddb.api_post_json_with_bearer(
            &rpc("DebuggerService", "GetOperation"),
            &json!({"operationId": operation_id}),
            token,
        );
        assert_eq!(status, StatusCode::OK, "{response:?}");
        match response["operation"]["state"].as_str() {
            Some("OPERATION_STATE_COMPLETED")
            | Some("OPERATION_STATE_FAILED")
            | Some("OPERATION_STATE_CANCELLED") => return response["operation"].clone(),
            _ if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            state => panic!("operation {operation_id} did not become terminal: {state:?}"),
        }
    }
}

fn wait_for_frames(ddb: &DdbProcess, thread_id: &str, token: &str) -> Value {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    loop {
        let (status, response) = ddb.api_post_json_with_bearer(
            &rpc("DebuggerService", "ListFrames"),
            &json!({"threadId": thread_id, "page": {"pageSize": 20}}),
            token,
        );
        match status {
            StatusCode::OK => return response,
            StatusCode::PRECONDITION_FAILED if Instant::now() < deadline => {
                assert_eq!(response["code"], "DDB_ERROR_CODE_FAILED_PRECONDITION");
                thread::sleep(Duration::from_millis(10));
            }
            _ => panic!("thread did not become readable before timeout: {status} {response:?}"),
        }
    }
}

#[test]
fn distributed_backtrace_frames_are_ordinary_inspectable_frames() {
    let mut ddb = DdbProcess::spawn_with_v2_auth(&[mock_session()]);
    ddb.wait_for_sessions_len(1);
    ddb.wait_for_stdout_count("thread-created", 1);
    ddb.wait_for_stdout_count("*stopped", 1);

    let (status, sessions) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "ListSessions"),
        &json!({}),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(status, StatusCode::OK, "{sessions:?}");
    let session_id = sessions["sessions"][0]["sessionId"]
        .as_str()
        .expect("session id should be present");

    let (status, threads) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "ListThreads"),
        &json!({"target": {"session": {"sessionId": session_id}}}),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(status, StatusCode::OK, "{threads:?}");
    let thread_id = threads["threads"][0]["threadId"]
        .as_str()
        .expect("thread id should be present");

    let (status, admission) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerControlService", "RunDistributedBacktrace"),
        &json!({
            "context": {"idempotencyKey": "v2-dbt-inspectable-frame"},
            "target": {"thread": {"threadId": thread_id}},
            "maxFrames": 32
        }),
        V2_TEST_CONTROL_TOKEN,
    );
    assert_eq!(status, StatusCode::OK, "{admission:?}");
    let operation_id = admission["operation"]["operationId"]
        .as_str()
        .expect("distributed backtrace should be admitted");
    let completed = wait_for_terminal_operation(&ddb, operation_id, V2_TEST_READ_TOKEN);
    assert_eq!(
        completed["state"], "OPERATION_STATE_COMPLETED",
        "{completed:?}"
    );
    let frame_id = completed["result"]["distributedBacktrace"]["frames"][0]["frame"]["frameId"]
        .as_str()
        .expect("distributed frame should have an inspectable frame id");

    let (status, scopes) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "ListScopes"),
        &json!({"frameId": frame_id}),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(
        status,
        StatusCode::OK,
        "distributed frames must compose with ordinary inspection APIs: {scopes:?}"
    );
    assert!(scopes["scopes"]
        .as_array()
        .is_some_and(|scopes| !scopes.is_empty()));
}

#[test]
fn capabilities_report_effective_configured_resource_limits() {
    let ddb = DdbProcess::spawn_with_v2_conf(
        &[],
        "  ApiLimits:\n    state_replay_events: 37\n    state_replay_bytes: 65536\n    state_replay_retention_millis: 1234\n    state_subscriber_queue: 7\n    output_subscriber_queue: 9\n    max_subscribers: 3\n    operation_records: 11\n    operation_bytes: 131072\n    operation_record_bytes: 8192\n    operation_retention_millis: 4321\n    output_event_bytes: 4096",
    );

    let (status, response) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "GetCapabilities"),
        &json!({}),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(status, StatusCode::OK, "{response:?}");
    let limits = &response["capabilities"]["limits"];
    assert_eq!(proto_u64(&limits["maxStateReplayEvents"]), Some(37));
    assert_eq!(proto_u64(&limits["maxStateReplayBytes"]), Some(65_536));
    assert_eq!(
        proto_u64(&limits["stateReplayRetentionMillis"]),
        Some(1_234)
    );
    assert_eq!(limits["stateSubscriberQueue"], 7);
    assert_eq!(limits["outputSubscriberQueue"], 9);
    assert_eq!(limits["maxSubscribers"], 3);
    assert_eq!(limits["maxOperationRecords"], 11);
    assert_eq!(proto_u64(&limits["maxOperationBytes"]), Some(131_072));
    assert_eq!(proto_u64(&limits["maxOperationRecordBytes"]), Some(8_192));
    assert_eq!(proto_u64(&limits["operationRetentionMillis"]), Some(4_321));
    assert_eq!(proto_u64(&limits["maxOutputEventBytes"]), Some(4_096));
    assert_eq!(proto_u64(&limits["maxSourceBytes"]), Some(2_097_152));
}

#[test]
fn v2_protojson_is_fail_closed_scope_checked_and_idempotent_end_to_end() {
    let mut ddb = DdbProcess::spawn_with_v2_auth(&[mock_session()]);
    ddb.wait_for_sessions_len(1);
    ddb.wait_for_stdout_count("thread-created", 1);
    ddb.wait_for_stdout_count("*stopped", 1);

    let (status, server_info) =
        ddb.api_post_json(&rpc("DebuggerService", "GetServerInfo"), &json!({}));
    assert_eq!(status, StatusCode::OK, "{server_info:?}");
    assert_eq!(server_info["serverInfo"]["name"], "ddb");

    let (status, health) = ddb.api_post_json(&rpc("DdbAdminService", "GetHealth"), &json!({}));
    assert_eq!(status, StatusCode::OK, "{health:?}");
    assert!(health["health"]["components"].is_array());

    let (status, unauthenticated) =
        ddb.api_post_json(&rpc("DebuggerService", "GetCapabilities"), &json!({}));
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(unauthenticated["code"], "DDB_ERROR_CODE_UNAUTHENTICATED");

    let (status, invalid_token) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "GetCapabilities"),
        &json!({}),
        "invalid-invalid-invalid-invalid-invalid-token",
    );
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(invalid_token["code"], "DDB_ERROR_CODE_UNAUTHENTICATED");

    let (status, capabilities) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "GetCapabilities"),
        &json!({}),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(status, StatusCode::OK, "{capabilities:?}");
    assert_eq!(capabilities["capabilities"]["authenticationMode"], "bearer");
    assert!(capabilities["capabilities"]["supportedOperations"]
        .as_array()
        .unwrap()
        .iter()
        .any(|kind| kind == "OPERATION_KIND_EXECUTE"));
    assert!(capabilities["capabilities"]["supportedResources"]
        .as_array()
        .unwrap()
        .iter()
        .any(|kind| kind == "RESOURCE_KIND_PROCESS"));
    assert!(capabilities["capabilities"]["supportedResources"]
        .as_array()
        .unwrap()
        .iter()
        .any(|kind| kind == "RESOURCE_KIND_PENDING_COMMAND"));
    assert!(capabilities["capabilities"]["outputStreamKinds"]
        .as_array()
        .unwrap()
        .iter()
        .any(|kind| kind == "OUTPUT_STREAM_KIND_CONSOLE"));

    let (status, unauthenticated_output) = ddb.api_post_json(
        &rpc("DdbEventService", "SubscribeOutput"),
        &json!({
            "filter": {"threadIds": ["thr_invalid"]}
        }),
    );
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        unauthenticated_output["code"],
        "DDB_ERROR_CODE_UNAUTHENTICATED"
    );
    let (status, invalid_output_filter) = ddb.api_post_json_with_bearer(
        &rpc("DdbEventService", "SubscribeOutput"),
        &json!({"filter": {"threadIds": ["thr_invalid"]}}),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(invalid_output_filter["code"], "DDB_ERROR_CODE_NOT_FOUND");

    let (status, pending) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "ListPendingCommands"),
        &json!({}),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(status, StatusCode::OK, "{pending:?}");
    for command in pending["pendingCommands"].as_array().into_iter().flatten() {
        assert!(command["pendingCommandId"]
            .as_str()
            .is_some_and(|id| id.starts_with("cmd_")));
        assert!(command["sessionId"].as_str().is_some());
        assert!(command.get("command").is_none());
    }

    let (status, sessions) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "ListSessions"),
        &json!({}),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(status, StatusCode::OK, "{sessions:?}");
    let session_id = sessions["sessions"][0]["sessionId"]
        .as_str()
        .expect("session id should be an opaque string")
        .to_string();
    let (status, processes) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "ListProcesses"),
        &json!({"target": {"session": {"sessionId": session_id}}}),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(status, StatusCode::OK, "{processes:?}");
    assert_eq!(processes["processes"].as_array().map(Vec::len), Some(1));
    let process_id = processes["processes"][0]["processId"]
        .as_str()
        .expect("process id should be an opaque string")
        .to_string();
    assert!(process_id.starts_with("prc_"));
    assert_eq!(processes["processes"][0]["systemProcessId"], "702");
    let (status, process) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "GetProcess"),
        &json!({"processId": process_id}),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(status, StatusCode::OK, "{process:?}");
    assert_eq!(process["process"]["processId"], process_id);

    let (status, threads) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "ListThreads"),
        &json!({"target": {"session": {"sessionId": session_id}}}),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(status, StatusCode::OK, "{threads:?}");
    let thread_id = threads["threads"][0]["threadId"]
        .as_str()
        .expect("thread id should be an opaque string")
        .to_string();
    assert!(thread_id.starts_with("thr_"));
    assert_eq!(threads["threads"][0]["processId"], process_id);

    let (status, topology) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "GetSnapshot"),
        &json!({"sections": ["SNAPSHOT_SECTION_TOPOLOGY"]}),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(status, StatusCode::OK, "{topology:?}");
    assert_eq!(
        topology["snapshot"]["processes"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(
        topology["snapshot"]["threads"].as_array().map(Vec::len),
        Some(1)
    );

    let (status, thread) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "GetThread"),
        &json!({"threadId": thread_id}),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(status, StatusCode::OK, "{thread:?}");
    assert_eq!(thread["thread"]["threadId"], thread_id);

    let (status, execution_before) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "GetExecutionState"),
        &json!({"target": {"thread": {"threadId": thread_id}}}),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(status, StatusCode::OK, "{execution_before:?}");
    assert!(!execution_before["executionState"]["running"]
        .as_bool()
        .unwrap_or(false));
    let execution_state_id = execution_before["executionState"]["executionStateId"]
        .as_str()
        .expect("execution state should have an opaque identity")
        .to_string();
    assert!(execution_state_id.starts_with("exe_"));
    let execution_revision_before = proto_u64(&execution_before["executionState"]["revision"])
        .expect("execution state should be revisioned");

    let (status, frames_before) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "ListFrames"),
        &json!({"threadId": thread_id, "page": {"pageSize": 20}}),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(status, StatusCode::OK, "{frames_before:?}");
    let frame_id_before = frames_before["frames"][0]["frameId"]
        .as_str()
        .expect("frame id should be an opaque string")
        .to_string();
    assert!(frame_id_before.starts_with("frm_"));
    assert_eq!(frames_before["frames"][0]["location"]["line"], 20);

    let (status, scopes) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "ListScopes"),
        &json!({"frameId": frame_id_before}),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(status, StatusCode::OK, "{scopes:?}");
    let scope_id = scopes["scopes"][0]["scopeId"]
        .as_str()
        .expect("scope id should be opaque")
        .to_string();
    assert!(scope_id.starts_with("scp_"));
    assert_eq!(scopes["scopes"][0]["kind"], "SCOPE_KIND_LOCALS");

    let (status, variables) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "ListVariables"),
        &json!({"scopeId": scope_id}),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(status, StatusCode::OK, "{variables:?}");
    assert_eq!(variables["variables"].as_array().map(Vec::len), Some(2));
    assert_eq!(variables["variables"][0]["name"], "counter");
    assert_eq!(variables["variables"][0]["value"], "42");
    assert_eq!(variables["variables"][1]["name"], "request");
    assert_eq!(variables["variables"][1]["hasChildren"], true);
    let request_variable_id = variables["variables"][1]["variableId"]
        .as_str()
        .expect("expandable variable should have an opaque identity")
        .to_string();

    let (status, variable_page_one) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "ExpandVariable"),
        &json!({"variableId": request_variable_id, "page": {"pageSize": 2}}),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(status, StatusCode::OK, "{variable_page_one:?}");
    assert_eq!(
        variable_page_one["variables"].as_array().map(Vec::len),
        Some(2)
    );
    assert_eq!(variable_page_one["variables"][0]["name"], "headers");
    assert_eq!(variable_page_one["variables"][0]["hasChildren"], true);
    assert_eq!(variable_page_one["variables"][1]["name"], "payload");
    let headers_variable_id = variable_page_one["variables"][0]["variableId"]
        .as_str()
        .expect("child variable should have an opaque identity")
        .to_string();
    let variable_page_token = variable_page_one["page"]["nextPageToken"]
        .as_str()
        .expect("first child page should have a continuation token")
        .to_string();

    let (status, nested_variables) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "ExpandVariable"),
        &json!({"variableId": headers_variable_id}),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(status, StatusCode::OK, "{nested_variables:?}");
    assert_eq!(nested_variables["variables"][0]["name"], "trace_id");
    assert_eq!(nested_variables["variables"][0]["value"], "abc123");
    assert_eq!(nested_variables["variables"][1]["name"], "span_id");

    let (status, variable_page_two) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "ExpandVariable"),
        &json!({
            "variableId": request_variable_id,
            "page": {"pageSize": 2, "pageToken": variable_page_token}
        }),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(status, StatusCode::OK, "{variable_page_two:?}");
    assert_eq!(
        variable_page_two["variables"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(variable_page_two["variables"][0]["name"], "flags");
    assert!(variable_page_two["page"]["nextPageToken"].is_null());

    let (status, register_page_one) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "ListRegisters"),
        &json!({
            "frameId": frame_id_before,
            "format": "REGISTER_FORMAT_HEXADECIMAL",
            "page": {"pageSize": 2}
        }),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(status, StatusCode::OK, "{register_page_one:?}");
    assert_eq!(
        register_page_one["registers"].as_array().map(Vec::len),
        Some(2)
    );
    assert_eq!(register_page_one["registers"][0]["name"], "rax");
    assert_eq!(register_page_one["registers"][0]["value"], "42");
    assert_eq!(register_page_one["registers"][0]["formattedValue"], "0x2a");
    let register_page_token = register_page_one["page"]["nextPageToken"]
        .as_str()
        .expect("first register page should have a continuation token")
        .to_string();
    let (status, register_page_two) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "ListRegisters"),
        &json!({
            "frameId": frame_id_before,
            "format": "REGISTER_FORMAT_HEXADECIMAL",
            "page": {"pageSize": 2, "pageToken": register_page_token}
        }),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(status, StatusCode::OK, "{register_page_two:?}");
    assert_eq!(
        register_page_two["registers"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(register_page_two["registers"][0]["name"], "rip");
    assert!(register_page_two["page"]["nextPageToken"].is_null());

    let thread_target = json!({"thread": {"threadId": thread_id}});
    let (status, denied_memory) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "ReadMemory"),
        &json!({"target": thread_target, "address": "0x1000", "byteCount": "8"}),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(status, StatusCode::FORBIDDEN, "{denied_memory:?}");
    assert_eq!(denied_memory["code"], "DDB_ERROR_CODE_PERMISSION_DENIED");

    let (status, memory) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "ReadMemory"),
        &json!({"target": thread_target, "address": "0x1000", "byteCount": "8"}),
        V2_TEST_CONTROL_TOKEN,
    );
    assert_eq!(status, StatusCode::OK, "{memory:?}");
    assert_eq!(memory["memory"]["address"], "0x1000");
    assert_eq!(memory["memory"]["data"], "KgAAAAAAAAA=");
    assert!(memory["memory"]["unreadableBytes"].is_null());

    let (status, invalid_memory) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "ReadMemory"),
        &json!({"target": thread_target, "address": "0x1000", "byteCount": "0"}),
        V2_TEST_CONTROL_TOKEN,
    );
    assert_eq!(status, StatusCode::BAD_REQUEST, "{invalid_memory:?}");
    assert_eq!(invalid_memory["code"], "DDB_ERROR_CODE_INVALID_ARGUMENT");

    let (status, evaluation) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerControlService", "Evaluate"),
        &json!({
            "context": {"idempotencyKey": "frame-evaluation-before-step"},
            "target": thread_target,
            "expression": "counter",
            "frameId": frame_id_before,
            "evaluationContext": "EVALUATION_CONTEXT_WATCH"
        }),
        V2_TEST_CONTROL_TOKEN,
    );
    assert_eq!(status, StatusCode::OK, "{evaluation:?}");
    let evaluation_id = evaluation["operation"]["operationId"]
        .as_str()
        .expect("evaluation should be admitted");
    let evaluation = wait_for_terminal_operation(&ddb, evaluation_id, V2_TEST_READ_TOKEN);
    assert_eq!(evaluation["state"], "OPERATION_STATE_COMPLETED");
    assert_eq!(
        evaluation["result"]["evaluation"]["expression"],
        "<redacted>"
    );
    assert_eq!(evaluation["result"]["evaluation"]["value"], "42");

    let (status, resolved_source) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "ResolveSource"),
        &json!({
            "target": {"session": {"sessionId": session_id}},
            "location": frames_before["frames"][0]["location"]
        }),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(status, StatusCode::OK, "{resolved_source:?}");
    let source_reference = resolved_source["source"]["sourceReference"]
        .as_str()
        .expect("source reference should be opaque")
        .to_string();
    assert!(source_reference.starts_with("src_"));

    let (status, source) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "ReadSource"),
        &json!({
            "sourceReference": source_reference,
            "startLine": 18,
            "maxLines": 6
        }),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(status, StatusCode::OK, "{source:?}");
    assert_eq!(source["source"]["startLine"], 18);
    assert_eq!(source["source"]["lineCount"], 6);
    assert!(source["source"]["content"]
        .as_str()
        .is_some_and(|text| !text.is_empty()));
    assert!(source["source"]["source"]["contentHash"]
        .as_str()
        .is_some_and(|hash| hash.starts_with("sha256:")));

    let (status, unknown_source) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "ResolveSource"),
        &json!({"location": {"path": "/etc/passwd", "line": 1}}),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(status, StatusCode::NOT_FOUND, "{unknown_source:?}");
    assert_eq!(unknown_source["code"], "DDB_ERROR_CODE_NOT_FOUND");

    let invalid_step = json!({
        "context": {"idempotencyKey": "invalid-session-step"},
        "target": {"session": {"sessionId": session_id}},
        "action": "EXECUTION_ACTION_NEXT"
    });

    let (status, forbidden) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerControlService", "Execute"),
        &invalid_step,
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(forbidden["code"], "DDB_ERROR_CODE_PERMISSION_DENIED");

    let (status, forbidden) = ddb.api_post_json_with_bearer(
        &rpc("DdbAdminService", "Shutdown"),
        &json!({}),
        V2_TEST_CONTROL_TOKEN,
    );
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(forbidden["code"], "DDB_ERROR_CODE_PERMISSION_DENIED");

    let (status, admin_reached_handler) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerControlService", "Execute"),
        &json!({}),
        V2_TEST_ADMIN_TOKEN,
    );
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        admin_reached_handler["code"],
        "DDB_ERROR_CODE_INVALID_ARGUMENT"
    );

    let (status, invalid_target) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerControlService", "Execute"),
        &invalid_step,
        V2_TEST_CONTROL_TOKEN,
    );
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(invalid_target["code"], "DDB_ERROR_CODE_INVALID_ARGUMENT");

    let execute = json!({
        "context": {"idempotencyKey": "http-v2-next"},
        "target": {"thread": {"threadId": thread_id}},
        "action": "EXECUTION_ACTION_NEXT"
    });

    let events = ddb.api_post_stream_with_bearer(
        &rpc("DdbEventService", "SubscribeStateEvents"),
        &json!({
            "filter": {
                "kinds": ["STATE_EVENT_KIND_OPERATION_CHANGED"],
                "resourceKinds": ["RESOURCE_KIND_OPERATION"]
            }
        }),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(events.status(), StatusCode::OK);
    assert_eq!(
        events.headers()[reqwest::header::CONTENT_TYPE],
        "application/x-ndjson"
    );

    let (status, admitted) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerControlService", "Execute"),
        &execute,
        V2_TEST_CONTROL_TOKEN,
    );
    assert_eq!(status, StatusCode::OK, "{admitted:?}");
    let operation_id = admitted["operation"]["operationId"]
        .as_str()
        .expect("admission should return an operation id")
        .to_string();

    let mut events = BufReader::new(events);
    let mut event_line = String::new();
    events
        .read_line(&mut event_line)
        .expect("state event should be readable");
    let event: Value = serde_json::from_str(event_line.trim())
        .expect("state stream should contain one ProtoJSON object per line");
    assert_eq!(event["kind"], "STATE_EVENT_KIND_OPERATION_CHANGED");
    assert_eq!(event["resourceKind"], "RESOURCE_KIND_OPERATION");
    assert_eq!(event["resourceId"], operation_id);
    assert_eq!(event["operationId"], operation_id);
    assert!(event["cursor"]["sequence"].as_str().is_some());
    let accepted_cursor = event["cursor"].clone();
    drop(events);

    let completed = wait_for_terminal_operation(&ddb, &operation_id, V2_TEST_READ_TOKEN);
    assert_eq!(completed["state"], "OPERATION_STATE_COMPLETED");
    assert_eq!(completed["kind"], "OPERATION_KIND_EXECUTE");

    let replay = ddb.api_post_stream_with_bearer(
        &rpc("DdbEventService", "SubscribeStateEvents"),
        &json!({
            "afterCursor": accepted_cursor,
            "filter": {
                "kinds": ["STATE_EVENT_KIND_OPERATION_CHANGED"],
                "resourceKinds": ["RESOURCE_KIND_OPERATION"]
            }
        }),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(replay.status(), StatusCode::OK);
    let mut replay = BufReader::new(replay);
    let mut replay_line = String::new();
    replay
        .read_line(&mut replay_line)
        .expect("replayed state event should be readable");
    let replayed: Value =
        serde_json::from_str(replay_line.trim()).expect("replayed event should be ProtoJSON");
    assert_eq!(replayed["operationId"], operation_id);
    assert!(
        proto_u64(&replayed["cursor"]["sequence"]) > proto_u64(&event["cursor"]["sequence"]),
        "replay must begin strictly after the supplied cursor"
    );

    let frames_after = wait_for_frames(&ddb, &thread_id, V2_TEST_READ_TOKEN);
    assert_eq!(frames_after["frames"][0]["location"]["line"], 21);
    assert_ne!(
        frames_after["frames"][0]["frameId"], frame_id_before,
        "frame identities must expire after execution changes"
    );
    let (status, stale_scope) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "ListVariables"),
        &json!({"scopeId": scope_id}),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(status, StatusCode::GONE, "{stale_scope:?}");
    assert_eq!(stale_scope["code"], "DDB_ERROR_CODE_EXPIRED");
    let (status, stale_variable) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "ExpandVariable"),
        &json!({"variableId": request_variable_id}),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(status, StatusCode::GONE, "{stale_variable:?}");
    assert_eq!(stale_variable["code"], "DDB_ERROR_CODE_EXPIRED");
    let (status, stale_registers) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "ListRegisters"),
        &json!({"frameId": frame_id_before}),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(status, StatusCode::GONE, "{stale_registers:?}");
    assert_eq!(stale_registers["code"], "DDB_ERROR_CODE_EXPIRED");
    let (status, stale_console) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerControlService", "ExecuteRawCommand"),
        &json!({
            "context": {"idempotencyKey": "stale-frame-console"},
            "target": thread_target,
            "command": "print counter",
            "dialect": "RAW_COMMAND_DIALECT_BACKEND_NATIVE",
            "frameId": frame_id_before
        }),
        V2_TEST_CONTROL_TOKEN,
    );
    assert_eq!(status, StatusCode::GONE, "{stale_console:?}");
    assert_eq!(stale_console["code"], "DDB_ERROR_CODE_EXPIRED");

    let (status, stale_evaluation) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerControlService", "Evaluate"),
        &json!({
            "context": {"idempotencyKey": "stale-frame-evaluation"},
            "target": thread_target,
            "expression": "counter",
            "frameId": frame_id_before,
            "evaluationContext": "EVALUATION_CONTEXT_WATCH"
        }),
        V2_TEST_CONTROL_TOKEN,
    );
    assert_eq!(status, StatusCode::GONE, "{stale_evaluation:?}");
    assert_eq!(stale_evaluation["code"], "DDB_ERROR_CODE_EXPIRED");

    let (status, execution_after) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "GetExecutionState"),
        &json!({"target": {"thread": {"threadId": thread_id}}}),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(status, StatusCode::OK, "{execution_after:?}");
    assert_eq!(
        execution_after["executionState"]["stopReason"]["kind"], "STOP_REASON_KIND_STEP",
        "canonical execution state must preserve the debugger stop reason"
    );
    assert_eq!(
        execution_after["executionState"]["stopReason"]["threadId"],
        thread_id
    );
    assert!(!execution_after["executionState"]["running"]
        .as_bool()
        .unwrap_or(false));
    assert_eq!(
        execution_after["executionState"]["executionStateId"],
        execution_state_id
    );
    assert!(
        proto_u64(&execution_after["executionState"]["revision"])
            .is_some_and(|revision| revision > execution_revision_before),
        "execution-state revision should advance after stepping"
    );

    let (status, replay) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerControlService", "Execute"),
        &execute,
        V2_TEST_CONTROL_TOKEN,
    );
    assert_eq!(status, StatusCode::OK, "{replay:?}");
    assert_eq!(replay["operation"]["operationId"], operation_id);

    let conflicting_execute = json!({
        "context": {"idempotencyKey": "http-v2-next"},
        "target": {"thread": {"threadId": thread_id}},
        "action": "EXECUTION_ACTION_CONTINUE"
    });
    let (status, conflict) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerControlService", "Execute"),
        &conflicting_execute,
        V2_TEST_CONTROL_TOKEN,
    );
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(conflict["code"], "DDB_ERROR_CODE_CONFLICT");
}

fn install_python_plugin(dir: &std::path::Path, entry: &str) -> (String, String) {
    use sha2::{Digest, Sha256};
    use std::process::Command;

    let source = dir.join("plugin");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("__main__.py"), entry).unwrap();
    std::fs::write(
        source.join("ddb_plugin.py"),
        include_bytes!("../../sdk/plugin-python/ddb_plugin.py"),
    )
    .unwrap();
    let package = dir.join("plugin.pyz");
    let built = Command::new("/usr/bin/python3")
        .args(["-I", "-m", "zipapp"])
        .arg(&source)
        .args(["-p", "/usr/bin/python3 -I", "-o"])
        .arg(&package)
        .output()
        .unwrap();
    assert!(built.status.success(), "{built:?}");
    let sha = format!("{:x}", Sha256::digest(std::fs::read(&package).unwrap()));
    let installed = Command::new(env!("CARGO_BIN_EXE_ddb"))
        .args(["plugin", "install"])
        .arg(&package)
        .args(["--sha256", &sha, "--dir"])
        .arg(dir)
        .output()
        .unwrap();
    assert!(installed.status.success(), "{installed:?}");
    let path = String::from_utf8(installed.stdout).unwrap();
    (path.trim().to_owned(), sha)
}

#[test]
fn installed_package_can_call_back_during_a_public_action() {
    exercise_inspection(false);
}

#[test]
fn read_token_inspects_only_the_operator_approved_action_at_a_typed_stop() {
    exercise_inspection(true);
}

fn exercise_inspection(live: bool) {
    let dir = tempfile::tempdir().unwrap();
    let (path, sha) = install_python_plugin(
        dir.path(),
        &(String::from(if live {
            "live = True\n"
        } else {
            "live = False\n"
        }) + r#"
from ddb_plugin import Action, Provider, serve
schema = {"type":"object"}
def inspect(grant, payload):
    if live:
        assert payload == {}
        assert grant.list_frames(1)["stop"] == grant.binding.stop
    return grant.list_frames(1)
def action(name):
    return Action(name,name,schema,schema,inspect,("list_frames",),read_only=live)
serve("lab.probe","1",[
    Provider("lab.probe.read","Read","Scoped frames",schema,{},(action('stack'), action('other'))),
    Provider("lab.probe.info","Info","Build metadata",schema,{"version":1}),
],protocol=2 if live else 1)
"#),
    );
    let mut config =
        json!([{"id":"lab.probe","path":path,"sha256":sha,"services":["list_frames"]}]);
    if live {
        config[0]["protocol"] = json!(2);
        config[0]["read_inspections"] = json!({"lab.probe.read":["stack"]});
    }
    let mut ddb =
        DdbProcess::spawn_with_v2_conf(&[mock_session()], &format!("  plugins: {config}"));
    ddb.wait_for_sessions_len(1);
    ddb.wait_for_stdout_count("thread-created", 1);
    ddb.wait_for_stdout_count("*stopped", 1);
    let read = |method: &str, params: Value| {
        let (status, data) = ddb.api_post_json_with_bearer(
            &rpc("DebuggerService", method),
            &params,
            V2_TEST_READ_TOKEN,
        );
        assert_eq!(status, StatusCode::OK, "{data:?}");
        data
    };
    let caps = read("GetCapabilities", json!({}));
    let providers = caps["capabilities"]["extensions"].as_array().unwrap();
    assert!(providers
        .iter()
        .any(|p| p["extensionId"] == "lab.probe.info"));
    let provider = providers
        .iter()
        .find(|p| p["extensionId"] == "lab.probe.read")
        .unwrap();
    let action = &provider["actions"][0];
    let session = read("ListSessions", json!({}))["sessions"][0]["sessionId"].clone();
    let thread = read(
        "ListThreads",
        json!({"target":{"session":{"sessionId":session}}}),
    )["threads"][0]["threadId"]
        .clone();
    wait_for_frames(&ddb, thread.as_str().unwrap(), V2_TEST_READ_TOKEN);
    let target = json!({"thread":{"threadId":thread}});
    let execution = read("GetExecutionState", json!({"target":target}));
    let state = &execution["executionState"];
    let stop = format!(
        "{}@{}",
        state["executionStateId"].as_str().unwrap(),
        proto_u64(&state["revision"]).unwrap()
    );
    let mut request = json!({
        "context":{"idempotencyKey":"stack-read"},
        "extensionId":provider["extensionId"],"actionId":action["id"],"target":target,
        "payload":{"extensionId":provider["extensionId"],"schemaVersion":provider["version"],
        "schemaUri":action["requestSchemaUri"],"mediaType":"application/json",
        "payloadJson":json!({"stop":stop}).to_string()}
    });
    let method = rpc("DebuggerControlService", "InvokeExtensionAction");
    let token = if live {
        request["preconditions"] = json!({
            "serverInstanceId":execution["context"]["serverInstanceId"],
            "resourceVersion":{"resourceId":state["executionStateId"],"revision":state["revision"]}
        });
        request["payload"]["payloadJson"] = json!("{}");
        let mut other = request.clone();
        other["actionId"] = json!("other");
        other["payload"]["schemaUri"] = provider["actions"][1]["requestSchemaUri"].clone();
        assert_eq!(
            ddb.api_post_json_with_bearer(&method, &other, V2_TEST_READ_TOKEN)
                .0,
            StatusCode::FORBIDDEN
        );
        V2_TEST_READ_TOKEN
    } else {
        assert_eq!(
            ddb.api_post_json_with_bearer(&method, &request, V2_TEST_READ_TOKEN)
                .0,
            StatusCode::FORBIDDEN
        );
        V2_TEST_CONTROL_TOKEN
    };
    let (status, admission) = ddb.api_post_json_with_bearer(&method, &request, token);
    assert!(status.is_success(), "{admission}");
    let op = wait_for_terminal_operation(
        &ddb,
        admission["operation"]["operationId"].as_str().unwrap(),
        token,
    );
    assert_eq!(op["state"], "OPERATION_STATE_COMPLETED", "{op}");
    let payload = &op["result"]["extensionAction"]["payload"];
    assert_eq!(payload["schemaUri"], action["responseSchemaUri"]);
    let page: Value = serde_json::from_str(payload["payloadJson"].as_str().unwrap()).unwrap();
    assert_eq!(page["thread"], thread);
    assert_eq!(page["session"], session);
    assert_eq!(page["stop"], stop);
    assert_eq!(page["frames"].as_array().unwrap().len(), 1);
}

#[test]
fn cancelling_an_ordinary_action_releases_its_worker_and_preserves_a_sibling() {
    let dir = tempfile::tempdir().unwrap();
    let (path, sha) = install_python_plugin(
        dir.path(),
        r#"
from threading import Event, Lock
from ddb_plugin import Action, Provider, serve
resource, released = Lock(), Event()
schema = {"type":"object"}

def start(runtime):
    global publish
    publish = runtime.publish

def work(invocation, _):
    with resource:
        publish("lab.cancel.worker", {"status":"waiting"})
        if not invocation.cancelled.wait(timeout=4):
            raise TimeoutError()
    released.set()
    return {"late": True}

def check(invocation, _):
    publish("lab.cancel.sibling", {"status":"waiting"})
    return {"released": released.wait(timeout=4) and not resource.locked()}

def provider(name, handler):
    action = Action("run", "Run", schema, schema, handler)
    return Provider("lab.cancel." + name, name, name, schema, {}, (action,))

serve("lab.cancel", "1", [provider("worker", work), provider("sibling", check)],
      protocol=2, on_start=start)
"#,
    );
    let config = json!([{
        "id":"lab.cancel", "path":path, "sha256":sha, "protocol":2, "services":[]
    }]);
    let mut ddb =
        DdbProcess::spawn_with_v2_conf(&[mock_session()], &format!("  plugins: {config}"));
    ddb.wait_for_sessions_len(1);
    ddb.wait_for_stdout_count("*stopped", 1);
    let start = |provider: &str| {
        let (status, admission) = ddb.api_post_json_with_bearer(
            &rpc("DebuggerControlService", "InvokeExtensionAction"),
            &json!({
                "context":{"idempotencyKey":provider}, "target":{"broadcast":{}},
                "extensionId":provider, "actionId":"run",
                "payload":{"extensionId":provider, "schemaVersion":"1",
                    "schemaUri":format!("urn:ddb:{provider}:run:request"),
                    "mediaType":"application/json", "payloadJson":"{}"}
            }),
            V2_TEST_CONTROL_TOKEN,
        );
        assert_eq!(status, StatusCode::OK, "{admission}");
        assert_eq!(admission["operation"]["cancellable"], true);
        wait_for_extension(&ddb, provider, "waiting");
        admission["operation"]["operationId"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    // Both handlers have started in the same package before cancellation.
    let worker = start("lab.cancel.worker");
    let sibling = start("lab.cancel.sibling");
    let (status, response) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerControlService", "CancelOperation"),
        &json!({
            "context":{"idempotencyKey":"cancel-worker"},
            "target":{"operation":{"operationId":worker}}
        }),
        V2_TEST_CONTROL_TOKEN,
    );
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["operation"]["state"], "OPERATION_STATE_CANCELLED");
    let completed = wait_for_terminal_operation(&ddb, &sibling, V2_TEST_CONTROL_TOKEN);
    assert_eq!(
        completed["state"], "OPERATION_STATE_COMPLETED",
        "{completed}"
    );
    let payload = &completed["result"]["extensionAction"]["payload"]["payloadJson"];
    assert_eq!(
        serde_json::from_str::<Value>(payload.as_str().unwrap()).unwrap(),
        json!({"released":true})
    );
    let cancelled = wait_for_terminal_operation(&ddb, &worker, V2_TEST_CONTROL_TOKEN);
    assert_eq!(cancelled["state"], "OPERATION_STATE_CANCELLED");
    assert!(cancelled["result"].is_null());
}

#[test]
fn passive_plugin_tracks_native_stop_and_resume_without_debugger_services() {
    use support::{build_real_loop_example, real_test_guard, BinarySessionSpec};

    if matches!(std::process::Command::new("gdb").arg("--version").output(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound)
    {
        eprintln!("Skipping native subscription test because GDB is absent");
        return;
    }
    let _guard = real_test_guard();
    let fixture = build_real_loop_example();
    let dir = tempfile::tempdir().unwrap();
    let (path, sha) = install_python_plugin(
        dir.path(),
        r#"
from ddb_plugin import Provider, serve
worker = Provider("lab.observe.worker", "Worker", "Visible thread", {"type":"object"}, {})
def observe(runtime, event):
    state = {"sequence": event["sequence"], "server": event["server"]}
    for session in event["sessions"] or []:
        for thread in session["threads"]:
            state.update(session=session["session"], thread=thread["thread"],
                         status=thread["status"], stop=thread["stop"])
    runtime.publish(worker.id, state)
serve("lab.observe", "1", [worker], protocol=2, on_execution=observe)
"#,
    );
    let config = json!([{
        "id":"lab.observe", "path":path, "sha256":sha, "protocol":2,
        "execution_tags":["*"], "services":[]
    }]);
    let mut ddb = DdbProcess::spawn_real_binary_with_v2_conf(
        &[BinarySessionSpec {
            tag: "observer",
            alias: "observer",
            hash: "observer",
            pid: 9305,
            ip: "127.0.0.1",
            start_delay_ms: 0,
            binary_path: fixture.binary_path.to_str().unwrap(),
            binary_args: vec!["--sleep-ms".into(), "25".into()],
            stop_at_entry: true,
        }],
        &format!("  plugins: {config}"),
    );
    ddb.wait_for_sessions_len(1);
    ddb.wait_for_stdout_count("*stopped", 1);
    let stopped = wait_for_extension(&ddb, "lab.observe.worker", "stopped");
    let (status, response) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerService", "GetExecutionState"),
        &json!({"target":{"thread":{"threadId":stopped["thread"]}}}),
        V2_TEST_READ_TOKEN,
    );
    assert_eq!(status, StatusCode::OK, "{response}");
    let state = &response["executionState"];
    let key = format!(
        "{}@{}",
        state["executionStateId"].as_str().unwrap(),
        proto_u64(&state["revision"]).unwrap()
    );
    assert_eq!(stopped["stop"], key);

    // The client alone has control. The plugin receives a replacement snapshot.
    let (status, admission) = ddb.api_post_json_with_bearer(
        &rpc("DebuggerControlService", "Execute"),
        &json!({
            "context":{"idempotencyKey":"observer-resume"},
            "target":{"session":{"sessionId":stopped["session"]}},
            "action":"EXECUTION_ACTION_CONTINUE"
        }),
        V2_TEST_CONTROL_TOKEN,
    );
    assert_eq!(status, StatusCode::OK, "{admission}");
    let op = wait_for_terminal_operation(
        &ddb,
        admission["operation"]["operationId"].as_str().unwrap(),
        V2_TEST_CONTROL_TOKEN,
    );
    assert_eq!(op["state"], "OPERATION_STATE_COMPLETED", "{op}");
    let running = wait_for_extension(&ddb, "lab.observe.worker", "running");
    for field in ["server", "session", "thread"] {
        assert_eq!(running[field], stopped[field]);
    }
    assert!(running["sequence"].as_u64().unwrap() > stopped["sequence"].as_u64().unwrap());
    assert_eq!(running.get("stop"), Some(&Value::Null));
}
