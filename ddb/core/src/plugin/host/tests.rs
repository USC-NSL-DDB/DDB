use super::*;

async fn load(
    packages: &[Package],
    shutdown: &ShutdownCtrl,
) -> Result<Vec<Arc<dyn ExtensionProvider>>> {
    Ok(
        super::load(packages, shutdown, &crate::state::RuntimeModel::new())
            .await?
            .providers,
    )
}
use ddb_api_extension::{ExtensionRegistry, InvocationError};
use serde_json::json;
use std::{
    fs,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

const PROVIDER: &str = "example.probe.worker";

// This independent peer can deliberately violate the protocol. The packaged
// SDK example exercises the public HTTP service and a native debugger.
const PEER: &str = r#"#!/usr/bin/python3 -I
import json, os, sys, time
def send(**data):
    print(json.dumps(data), flush=True)
hello = json.loads(input())
assert hello["versions"] == [1]
assert set(os.environ) <= {"PATH","LANG","LC_CTYPE"}
epoch = hello["epoch"]
schema = {"type":"object"}
action = dict(id="inspect",title="Inspect",services=["list_frames"],
              request={"type":"object","required":["stop"]},response=schema)
worker = dict(id="example.probe.worker",title="Worker",description="Test provider",
              state_schema=schema,state={"active": True},actions=[action])
other = dict(worker, id="example.probe.info", actions=[dict(action, id="ping", services=[])])
send(type="register",version=1,epoch=epoch,id="example.probe",release="1",
     providers=[worker,other])
for line in sys.stdin:
    msg = json.loads(line)
    call = msg["call"]
    mode = msg["payload"].get("mode")
    if mode == "stalled":
        time.sleep(60)
    if mode == "huge":
        print("x" * 65537, flush=True)
        continue
    if msg["action"] == "ping" and mode != "escalate":
        send(type="result",call=call,epoch=epoch,value={"ok":True})
        continue
    request = dict(type="list_frames",call=call,epoch=epoch,limit=2)
    if mode == "old":
        request["epoch"] = "expired"
    if mode == "wrong":
        request["call"] = "previous"
    if mode == "retarget":
        request["thread"] = "another thread"
    if mode == "unbounded":
        request["limit"] = 1000
    send(**request)
    page = json.loads(input())
    assert page["call"] == call and page["epoch"] == epoch
    if page["type"] == "frames_error":
        send(type="error",call=call,epoch=epoch)
        continue
    if mode == "duplicate":
        send(**request)
        continue
    send(type="result",call=call,epoch=epoch,value=page["value"] if mode!="invalid" else 42)
"#;

fn package(path: &std::path::Path, peer: &str) -> Package {
    fs::write(path, peer).unwrap();
    Package {
        id: "example.probe".into(),
        protocol: 1,
        execution_tags: Default::default(),
        field_sets: Default::default(),
        read_inspections: Default::default(),
        path: path.into(),
        roles: default_roles(),
        attach: None,
        settings: Default::default(),
        sha256: format!("{:x}", Sha256::digest(peer)),
        services: BTreeSet::from([Service::ListFrames]),
    }
}

async fn registry(shutdown: &ShutdownCtrl) -> ExtensionRegistry {
    let dir = tempfile::tempdir().unwrap();
    let pkg = package(&dir.path().join("test"), PEER);
    let providers = load(&[pkg], shutdown).await.unwrap();
    ExtensionRegistry::new(providers, 65536).unwrap()
}

#[derive(Default)]
struct Reads(AtomicUsize);

#[async_trait]
impl InvocationServices for Reads {
    fn stop_binding(&self) -> Option<Value> {
        Some(json!({"server":"ddb","session":"worker","thread":"thread","stop":"s@1"}))
    }
    async fn read_fields(
        &self,
        fields: &ddb_api_extension::FrameFields,
    ) -> Result<Value, ProviderError> {
        assert_eq!(fields.function(), "Queue::accept");
        assert_eq!(fields.paths()["number"], ["message", "number"]);
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"values":{"number":"-42"}}))
    }
    async fn list_frames(&self, limit: u32) -> Result<Value, ProviderError> {
        assert_eq!(limit, 2);
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"frames":[{"function":"worker"}]}))
    }
}

fn request(mode: &str) -> ExtensionInvocation {
    let (provider, action) = if matches!(mode, "escalate" | "ping") {
        ("example.probe.info", "ping")
    } else {
        (PROVIDER, "inspect")
    };
    ExtensionInvocation {
        extension_id: provider.into(),
        action_id: action.into(),
        target: Default::default(),
        payload: ExtensionPayload {
            extension_id: provider.into(),
            schema_version: "1".into(),
            schema_uri: format!("urn:ddb:{provider}:{action}:request"),
            media_type: "application/json".into(),
            payload: Some(Payload::PayloadJson(
                json!({"stop":"s@1","mode":mode}).to_string(),
            )),
        },
    }
}

#[tokio::test]
async fn negotiated_services_are_bound_to_one_action_and_one_epoch() {
    let shutdown = ShutdownCtrl::new();
    let api = registry(&shutdown).await;
    let reads = Reads::default();
    assert_eq!(api.descriptors().len(), 2);
    assert_eq!(api.collect_states().states.len(), 2);
    assert!(api.invoke(request("normal"), 65536).await.is_err());
    assert!(api.invoke(request("ping"), 65536).await.is_ok());
    let mut bad = request("normal");
    bad.payload.payload = Some(Payload::PayloadJson("{}".into()));
    assert!(api.invoke_with_services(bad, 65536, &reads).await.is_err());
    let page = api
        .invoke_with_services(request("normal"), 65536, &reads)
        .await
        .unwrap();
    assert_eq!(
        page.payload,
        Some(Payload::PayloadJson(
            json!({"frames":[{"function":"worker"}]}).to_string()
        ))
    );
    assert_eq!(reads.0.load(Ordering::SeqCst), 1);
    assert!(api
        .invoke_with_services(request("invalid"), 65536, &reads)
        .await
        .is_err());
}

#[tokio::test]
async fn invalid_envelopes_and_ungranted_reads_retire_the_connection() {
    let shutdown = ShutdownCtrl::new();
    for mode in [
        "old",
        "wrong",
        "retarget",
        "unbounded",
        "escalate",
        "huge",
        "duplicate",
    ] {
        let api = registry(&shutdown).await;
        let reads = Reads::default();
        assert!(
            api.invoke_with_services(request(mode), 65536, &reads)
                .await
                .is_err(),
            "{mode}"
        );
        assert_eq!(
            reads.0.load(Ordering::SeqCst),
            usize::from(mode == "duplicate"),
            "{mode}"
        );
        assert!(api.invoke(request("ping"), 65536).await.is_err());
    }
}

#[tokio::test]
async fn cancelling_a_busy_call_revokes_its_peer_and_preserves_other_plugins() {
    let shutdown = ShutdownCtrl::new();
    let api = registry(&shutdown).await;
    let other = registry(&shutdown).await;
    let reads = Reads::default();
    let mut blocked = Box::pin(api.invoke_with_services(request("stalled"), 65536, &reads));
    assert!(
        tokio::time::timeout(Duration::from_millis(25), &mut blocked)
            .await
            .is_err()
    );
    assert!(matches!(
        api.invoke(request("ping"), 65536).await,
        Err(InvocationError::Provider(ProviderErrorKind::Unavailable))
    ));
    drop(blocked);
    tokio::time::timeout(Duration::from_secs(2), async {
        while !api.collect_states().states.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    other.invoke(request("ping"), 65536).await.unwrap();
}

#[tokio::test]
async fn reject_tampered_incompatible_or_unauthorized_installations() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("peer");
    let shutdown = ShutdownCtrl::new();
    let pkg = package(&path, PEER);
    fs::write(&path, b"replaced").unwrap();
    assert!(load(&[pkg], &shutdown).await.is_err());
    for bad in [
        PEER.replace("version=1,", "version=2,"),
        PEER.replace("example.probe.worker", "other.company.worker"),
        PEER.replace("epoch=epoch,id=", "epoch='expired',id="),
    ] {
        assert!(load(&[package(&path, &bad)], &shutdown).await.is_err());
    }
    let mut denied = package(&path, PEER);
    denied.services.clear();
    assert!(load(&[denied], &shutdown).await.is_err());
    let duplicate = package(&path, &PEER.replace("example.probe.info", PROVIDER));
    let providers = load(&[duplicate], &shutdown).await.unwrap();
    assert!(ExtensionRegistry::new(providers, 65536).is_err());
}

#[tokio::test]
async fn debugger_read_failure_does_not_disable_other_actions() {
    let shutdown = ShutdownCtrl::new();
    let api = registry(&shutdown).await;
    assert!(api
        .invoke_with_services(request("normal"), 65536, &NoCallbacks)
        .await
        .is_err());
    api.invoke(request("ping"), 65536).await.unwrap();
}

#[tokio::test]
async fn shutdown_drops_an_outstanding_callback_before_the_exchange_deadline() {
    use crate::shutdown::ShutdownCause;

    struct Blocked(tokio::sync::Notify);
    #[async_trait]
    impl InvocationServices for Blocked {
        async fn list_frames(&self, _: u32) -> Result<Value, ProviderError> {
            self.0.notify_one();
            std::future::pending().await
        }
    }

    let shutdown = ShutdownCtrl::new();
    let api = registry(&shutdown).await;
    let reads = Blocked(tokio::sync::Notify::new());
    let mut call = Box::pin(api.invoke_with_services(request("normal"), 65536, &reads));
    tokio::select! {
        _ = reads.0.notified() => {},
        result = &mut call => panic!("expected a blocked callback: {result:?}"),
    }
    shutdown.trigger_once(ShutdownCause::UserExit);
    let result = tokio::time::timeout(Duration::from_secs(2), call)
        .await
        .unwrap();
    assert!(matches!(
        result,
        Err(InvocationError::Provider(ProviderErrorKind::Unavailable))
    ));
}

fn live_peer() -> String {
    let (intro, _) = PEER.split_once("for line in sys.stdin:").unwrap();
    let intro = intro
        .replace("[1]", "[2]")
        .replace("version=1,", "version=2,");
    intro
        + r#"
assert hello["max_callbacks"]==4 and hello["max_in_flight"]==4
assert hello["settings"]=={"group":"workers"}
waiting = None
for line in sys.stdin:
    msg=json.loads(line)
    call=msg["call"]
    if msg["type"]=="cancel":
        send(type="error",call=call,epoch=epoch)
        continue
    mode=msg["payload"]["mode"]
    if mode=="stalled":
        continue
    if mode=="first":
        waiting=call
        continue
    if mode=="ping":
        assert msg["binding"] is None
        send(type="result",call=call,epoch=epoch,value={"id":2})
        if waiting:
            send(type="result",call=waiting,epoch=epoch,value={"id":1})
            waiting=None
        continue
    if mode=="escalate":
        send(type="list_frames",call=call,epoch=epoch,limit=2)
        continue
    if mode in ("skip","invalid","foreign","duplicate"):
        update=dict(type="publish",epoch=epoch,provider=worker["id"],seq=1,value={})
        if mode=="skip": update["seq"]=2
        if mode=="invalid": update["value"]=42
        if mode=="foreign": update["provider"]="other.provider"
        if mode=="duplicate": send(**update)
        send(**update)
        continue
    assert msg["binding"]["stop"]=="s@1"
    for i in range(5 if mode=="fifth" else 2):
        send(type="list_frames",epoch=epoch,call=call,limit=2)
        answer=json.loads(input())
        assert answer["call"]==call and answer["type"]=="frames"
    send(type="publish",epoch=epoch,provider=other["id"],seq=1,value={"reads":2})
    send(type="result",call=call,epoch=epoch,value={"ok":True})
"#
}

async fn live_registry(shutdown: &ShutdownCtrl) -> ExtensionRegistry {
    let dir = tempfile::tempdir().unwrap();
    let mut pkg = package(&dir.path().join("peer"), &live_peer());
    pkg.protocol = 2;
    pkg.settings.insert("group".into(), "workers".into());
    ExtensionRegistry::new(load(&[pkg], shutdown).await.unwrap(), 65536).unwrap()
}

#[tokio::test]
async fn overlapping_providers_reverse_replies_and_share_live_state() {
    let shutdown = ShutdownCtrl::new();
    let api = live_registry(&shutdown).await;
    let reads = Reads::default();
    let mut first = Box::pin(api.invoke_with_services(request("first"), 65536, &reads));
    assert!(futures::poll!(&mut first).is_pending());
    let second = api.invoke(request("ping"), 65536).await.unwrap();
    assert_eq!(
        second.payload,
        Some(Payload::PayloadJson(json!({"id":2}).to_string()))
    );
    assert_eq!(
        first.await.unwrap().payload,
        Some(Payload::PayloadJson(json!({"id":1}).to_string()))
    );
    api.invoke_with_services(request("normal"), 65536, &reads)
        .await
        .unwrap();
    assert_eq!(reads.0.load(Ordering::SeqCst), 2);
    let states = api.collect_states().states;
    let info = states
        .iter()
        .find(|s| s.extension_id == "example.probe.info")
        .unwrap();
    assert_eq!(
        info.payloads[0].payload,
        Some(Payload::PayloadJson(json!({"reads":2}).to_string()))
    );
}

#[tokio::test]
async fn saturation_rejects_new_calls_and_cancellation_recovers_capacity() {
    let shutdown = ShutdownCtrl::new();
    let api = live_registry(&shutdown).await;
    let reads = Reads::default();
    let mut pending = Vec::new();
    for _ in 0..duplex::MAX_CALLS {
        let mut call = Box::pin(api.invoke_with_services(request("stalled"), 65536, &reads));
        assert!(futures::poll!(&mut call).is_pending());
        pending.push(call);
    }
    assert!(api.invoke(request("ping"), 65536).await.is_err());
    pending.pop();
    tokio::time::timeout(Duration::from_secs(2), async {
        while api.invoke(request("ping"), 65536).await.is_err() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(pending);
    assert_eq!(reads.0.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn invalid_publications_and_out_of_budget_calls_retire_only_the_offending_peer() {
    let shutdown = ShutdownCtrl::new();
    let healthy = live_registry(&shutdown).await;
    for mode in [
        "skip",
        "duplicate",
        "invalid",
        "foreign",
        "escalate",
        "fifth",
    ] {
        let api = live_registry(&shutdown).await;
        let reads = Reads::default();
        assert!(
            api.invoke_with_services(request(mode), 65536, &reads)
                .await
                .is_err(),
            "{mode}"
        );
        assert_eq!(
            reads.0.load(Ordering::SeqCst),
            if mode == "fifth" { 4 } else { 0 },
            "{mode}"
        );
        assert!(api.collect_states().states.is_empty());
        healthy.invoke(request("ping"), 65536).await.unwrap();
    }
}

#[tokio::test]
async fn execution_subscription_needs_explicit_operator_scope_and_protocol() {
    let dir = tempfile::tempdir().unwrap();
    let peer = live_peer().replace(
        "providers=[worker,other]",
        "providers=[worker,other],subscriptions=['execution']",
    );
    let mut pkg = package(&dir.path().join("peer"), &peer);
    pkg.protocol = 2;
    pkg.settings.insert("group".into(), "workers".into());
    let shutdown = ShutdownCtrl::new();
    let model = crate::state::RuntimeModel::new();
    for (tags, valid) in [
        (vec![], false),
        (vec![""], false),
        (vec!["*", "worker"], false),
        (vec!["worker"], true),
    ] {
        pkg.execution_tags = tags.into_iter().map(String::from).collect();
        assert_eq!(
            super::load(std::slice::from_ref(&pkg), &shutdown, &model)
                .await
                .is_ok(),
            valid
        );
    }
    pkg.protocol = 1;
    assert!(super::load(&[pkg], &shutdown, &model).await.is_err());
}

#[tokio::test]
async fn read_authority_needs_an_explicit_list_frames_contract_and_operator_approval() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("peer");
    let shutdown = ShutdownCtrl::new();
    let peer = live_peer();
    let mut pkg = package(&path, &peer);
    pkg.protocol = 2;
    pkg.read_inspections
        .insert(PROVIDER.into(), BTreeSet::from(["inspect".into()]));
    assert!(load(&[pkg.clone()], &shutdown).await.is_err());
    let marked = peer
        .replace("title=\"Inspect\"", "title=\"Inspect\",read_only=True")
        .replace(
            "id=\"ping\", services=[]",
            "id=\"ping\", read_only=False, services=[]",
        );
    fs::write(&path, &marked).unwrap();
    pkg.sha256 = format!("{:x}", Sha256::digest(&marked));
    pkg.services.clear();
    assert!(load(&[pkg.clone()], &shutdown).await.is_err());
    pkg.services.insert(Service::ListFrames);
    let invalid = marked.replace("services=[\"list_frames\"]", "services=[]");
    fs::write(&path, &invalid).unwrap();
    pkg.sha256 = format!("{:x}", Sha256::digest(&invalid));
    assert!(load(&[pkg], &shutdown).await.is_err());
}

#[tokio::test]
async fn expanded_invocation_fails_locally_without_retiring_the_worker() {
    let shutdown = ShutdownCtrl::new();
    let api = live_registry(&shutdown).await;
    // Short exponent notation expands when a parsed number is written to JSON.
    let mut expanded = request("ping");
    let values = vec!["1e10"; 6000].join(",");
    expanded.payload.payload = Some(Payload::PayloadJson(format!(
        r#"{{"stop":"s@1","mode":"ping","values":[{values}]}}"#
    )));
    assert!(matches!(
        api.invoke(expanded, 65536).await,
        Err(InvocationError::Provider(ProviderErrorKind::InvalidRequest))
    ));
    api.invoke(request("ping"), 65536).await.unwrap();
    assert_eq!(api.collect_states().states.len(), 2);
}

#[tokio::test]
async fn field_reads_require_a_named_set_and_an_action_grant() {
    let shutdown = ShutdownCtrl::new();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("peer");
    for (declared, set, allowed) in [
        ("read_fields", "input", true),
        ("list_frames", "input", false),
        ("read_fields", "missing", false),
    ] {
        let peer = live_peer();
        let (register, _) = peer.split_once("waiting = None").unwrap();
        let peer = register.replace(
            "services=[\"list_frames\"]",
            &format!("services=[\"{declared}\"]"),
        ) + r#"
msg = json.loads(input())
call = msg["call"]
send(type="read_fields", epoch=epoch, call=call, set=msg["payload"]["mode"])
reply = json.loads(input())
assert reply["type"] == "fields" and reply["value"]["values"]["number"] == "-42"
send(type="result", epoch=epoch, call=call, value={"ok":True})
for _ in sys.stdin:
    pass
"#;
        let mut pkg = package(&path, &peer);
        pkg.protocol = 2;
        pkg.settings.insert("group".into(), "workers".into());
        pkg.services.insert(Service::ReadFields);
        assert!(load(&[pkg.clone()], &shutdown).await.is_err());
        pkg.field_sets.insert(
            "input".into(),
            FieldSet {
                reader: None,
                function: "Queue::accept".into(),
                fields: BTreeMap::from([(
                    "number".into(),
                    vec!["message".into(), "number".into()],
                )]),
            },
        );
        let api = ExtensionRegistry::new(load(&[pkg], &shutdown).await.unwrap(), 65536).unwrap();
        let reads = Reads::default();
        assert_eq!(
            api.invoke_with_services(request(set), 65536, &reads)
                .await
                .is_ok(),
            allowed
        );
        assert_eq!(reads.0.load(Ordering::SeqCst), usize::from(allowed));
    }
}
