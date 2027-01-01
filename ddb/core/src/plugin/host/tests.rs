use super::*;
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
