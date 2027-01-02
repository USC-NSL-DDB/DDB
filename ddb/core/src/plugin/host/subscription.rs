//! A subscription conveys evidence only. Project detached debugger views through
//! the same identity and revision catalogs used by the public inspection API.
use std::{collections::BTreeSet, sync::Arc};

use ddb_api_types::v2::{target::Selector, SessionStatus, Target, ThreadTarget};
use serde_json::{json, Value};
use tokio::sync::{broadcast, watch};

use crate::{
    api::{application::DdbApplicationService, read_model::ApiQueries},
    shutdown::ShutdownCtrl,
    state::RuntimeChange,
};

// Leave room in the 64 KiB frame for the envelope, sequence and server ID.
const MAX_BYTES: usize = 60 * 1024;
const MAX_ROWS: usize = 512;

#[derive(Default)]
pub(crate) struct Subscriptions(Vec<(BTreeSet<String>, watch::Sender<Option<Value>>)>);

impl Subscriptions {
    pub(super) fn register(&mut self, scope: BTreeSet<String>) -> Updates {
        let (tx, rx) = watch::channel(None);
        self.0.push((scope, tx));
        Updates { rx, sequence: 0 }
    }

    pub(crate) fn start(
        self,
        service: &Arc<DdbApplicationService>,
        queries: &Arc<ApiQueries>,
        shutdown: &ShutdownCtrl,
    ) {
        for (scope, tx) in self.0 {
            start(service, queries, shutdown, scope, tx);
        }
    }
}

pub(super) struct Updates {
    rx: watch::Receiver<Option<Value>>,
    sequence: u64,
}

pub(super) async fn next(updates: &mut Option<Updates>, epoch: &str) -> Option<Value> {
    let Some(updates) = updates else {
        return std::future::pending().await;
    };
    updates.rx.changed().await.ok()?;
    let mut event = updates.rx.borrow_and_update().clone()?;
    let sequence = event["sequence"].as_u64()?;
    if sequence != updates.sequence + 1 {
        event["resync"] = true.into();
        if event["gap"].is_null() {
            event["gap"] = "coalesced".into();
        }
    }
    updates.sequence = sequence;
    event["type"] = "execution".into();
    event["epoch"] = epoch.into();
    Some(event)
}

fn start(
    service: &Arc<DdbApplicationService>,
    queries: &Arc<ApiQueries>,
    shutdown: &ShutdownCtrl,
    scope: BTreeSet<String>,
    tx: watch::Sender<Option<Value>>,
) {
    // Subscribe before sampling, and never keep the provider registry alive
    // while waiting for work. The wire task owns the only receiver.
    let mut changes = queries.subscribe_runtime_changes();
    let mut quit = shutdown.subscribe();
    let service = Arc::downgrade(service);
    let queries = Arc::downgrade(queries);
    tokio::spawn(async move {
        if *quit.borrow() {
            return;
        }
        let pump = async {
            let mut sequence = 0_u64;
            loop {
                let gap = if sequence == 0 {
                    None
                } else {
                    let Ok(gap) = refresh(&mut changes).await else {
                        return;
                    };
                    gap
                };
                let (Some(service), Some(queries)) = (service.upgrade(), queries.upgrade()) else {
                    return;
                };
                let (sessions, gap) = match snapshot(&service, &queries, &scope).await {
                    Ok(sessions) => (sessions, gap),
                    Err(reason) => (Value::Null, Some(reason)),
                };
                // Extension publications also trigger topology hints. Compare
                // only the authorized projection to avoid feeding them back.
                let resync = match tx.borrow().as_ref() {
                    Some(old) if old["sessions"] == sessions && gap != Some("lagged") => continue,
                    Some(old) => old["sessions"].is_null() || gap.is_some(),
                    None => true,
                };
                sequence += 1;
                let event = json!({
                    "server": service.server_instance_id(),
                    "sequence": sequence,
                    "resync": resync,
                    "gap": gap,
                    "sessions": sessions,
                });
                if tx.send(Some(event)).is_err() {
                    return;
                }
            }
        };
        tokio::select! {
            biased;
            _ = quit.changed() => (),
            _ = tx.closed() => (),
            _ = pump => (),
        }
    });
}

// Runtime changes are hints. Drain a bounded burst, then resample even if
// writers are still active. Lag always requires a fresh complete snapshot.
async fn refresh(
    changes: &mut broadcast::Receiver<RuntimeChange>,
) -> Result<Option<&'static str>, broadcast::error::RecvError> {
    let mut gap = loop {
        match changes.recv().await {
            Ok(change) if change.topology => break None,
            Ok(_) => continue,
            Err(broadcast::error::RecvError::Lagged(_)) => break Some("lagged"),
            Err(closed) => return Err(closed),
        }
    };
    for _ in 0..changes.len().min(4096) {
        match changes.try_recv() {
            Ok(change) if change.topology && gap.is_none() => gap = Some("coalesced"),
            Ok(_) => (),
            Err(broadcast::error::TryRecvError::Lagged(_)) => gap = Some("lagged"),
            Err(_) => break,
        }
    }
    Ok(gap)
}

async fn snapshot(
    service: &DdbApplicationService,
    queries: &ApiQueries,
    scope: &BTreeSet<String>,
) -> Result<Value, &'static str> {
    let projection = service.projection();
    let mut sessions = Vec::new();
    let mut rows = MAX_ROWS;
    let mut tag_bytes = MAX_BYTES;
    for view in queries.sessions().await {
        if !scope.contains("*") && !scope.contains(&view.tag) {
            continue;
        }
        tag_bytes = tag_bytes.checked_sub(view.tag.len()).ok_or("oversize")?;
        let views = queries.threads_for_sessions(&[view.sid]).await;
        rows = rows.checked_sub(1 + views.len()).ok_or("oversize")?;
        let session = projection.session(&view).map_err(|_| "unavailable")?;
        let status = match session.status() {
            SessionStatus::Starting => "starting",
            SessionStatus::Running => "running",
            SessionStatus::Stopped => "stopped",
            SessionStatus::Exited => "exited",
            _ => "failed",
        };
        let mut threads = Vec::with_capacity(views.len());
        for thread in views {
            let id = projection
                .thread(&thread)
                .map_err(|_| "unavailable")?
                .thread_id;
            let stop = if thread.status == "stopped" {
                let target = Target {
                    selector: Some(Selector::Thread(ThreadTarget {
                        thread_id: id.clone(),
                    })),
                };
                let (_, state) = projection
                    .execution_state(target, std::slice::from_ref(&thread))
                    .map_err(|_| "unavailable")?
                    .ok_or("unavailable")?;
                Some(format!("{}@{}", state.execution_state_id, state.revision))
            } else {
                None
            };
            threads.push(json!({
                "thread": id,
                "backend_thread_id": thread.backend_thread_id.parse::<u64>().ok(),
                "status": thread.status,
                "stop": stop,
            }));
        }
        sessions.push(json!({
            "session": session.session_id,
            "tag": session.tag,
            "status": status,
            "threads": threads,
        }));
    }
    // Never represent a partial list as a complete replacement, including
    // when a tag expands during JSON escaping.
    serde_json::to_writer(&mut vec![0; MAX_BYTES][..], &sessions).map_err(|_| "oversize")?;
    Ok(Value::Array(sessions))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        api::application::{DdbApplicationConfig, NoopCommandPort},
        cmd_flow::{api::CommandExecutor, output_hub::OutputHub, router::Router},
        common::Config,
        plugin::resolve_framework_plugin,
        shutdown::ShutdownCause,
        source::{
            catalog::SourceCatalog,
            resolver::{SourceResolutionPolicy, SourceResolver},
        },
        state::{RuntimeModel, ThreadLocation, ThreadStatus},
        status::RuntimeStatus,
    };
    use ddb_api_types::v2::GetExecutionStateRequest;
    use tokio::time::{timeout, Duration};

    fn fixture(
        model: Arc<RuntimeModel>,
        shutdown: Arc<ShutdownCtrl>,
    ) -> (Arc<DdbApplicationService>, Arc<ApiQueries>) {
        let router = Arc::new(Router::new(model.clone()));
        let resolver = SourceResolver::new(
            Arc::new(SourceCatalog::new()),
            model.clone(),
            CommandExecutor::new(router.clone()),
            SourceResolutionPolicy::OnDemand,
        );
        let config = Arc::new(Config::default());
        let plugin = resolve_framework_plugin(&config);
        let queries = ApiQueries::new(model, router, resolver, config.clone(), plugin).unwrap();
        let api = DdbApplicationConfig::http(
            "/api/v2",
            false,
            "bearer",
            crate::api::server::V2_MAX_REQUEST_BYTES,
            &config.conf.api_limits,
        );
        let service = DdbApplicationService::new(
            queries.clone(),
            Arc::new(NoopCommandPort),
            OutputHub::new(Default::default()),
            config,
            Arc::new(RuntimeStatus::new()),
            shutdown,
            api,
        )
        .unwrap();
        (service, queries)
    }

    async fn next(rx: &mut watch::Receiver<Option<Value>>) -> Value {
        timeout(Duration::from_secs(2), rx.changed())
            .await
            .unwrap()
            .unwrap();
        rx.borrow_and_update().clone().unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn scoped_stops_match_api_and_publications_do_not_echo() {
        let model = RuntimeModel::new();
        model.register_session(42, "worker", None).await;
        model.complete_session_activation(42, None).await;
        model.register_thread_group(42, "i1").await.unwrap();
        model.register_thread(42, 11, "i1").await.unwrap();
        let location = ThreadLocation {
            path: Some("/internal/source.rs".into()),
            function_name: Some("sensitive".into()),
            ..Default::default()
        };
        model
            .update_thread_statuses_with_details(
                42,
                &[11],
                ThreadStatus::STOPPED,
                Some((11, location)),
                None,
            )
            .await
            .unwrap();
        let shutdown = Arc::new(ShutdownCtrl::new());
        let (service, queries) = fixture(model.clone(), shutdown.clone());
        let (tx, mut rx) = watch::channel(None);
        start(
            &service,
            &queries,
            &shutdown,
            BTreeSet::from(["worker".into()]),
            tx,
        );
        let initial = next(&mut rx).await;
        let session = &initial["sessions"][0];
        let thread = &session["threads"][0];
        let state = service
            .get_execution_state(GetExecutionStateRequest {
                target: Some(Target {
                    selector: Some(Selector::Thread(ThreadTarget {
                        thread_id: thread["thread"].as_str().unwrap().into(),
                    })),
                }),
                ..Default::default()
            })
            .await
            .unwrap()
            .execution_state
            .unwrap();
        assert_eq!(
            initial,
            json!({
                "server": service.server_instance_id(), "sequence": 1, "resync": true, "gap": null,
                "sessions": [{
                    "session": session["session"], "tag": "worker", "status": "stopped",
                    "threads": [{
                        "thread": thread["thread"], "backend_thread_id": 11, "status": "stopped",
                        "stop": format!("{}@{}", state.execution_state_id, state.revision),
                    }],
                }],
            })
        );

        model.register_session(43, "private", None).await;
        model.extension_state_changed();
        assert!(timeout(Duration::from_secs(1), rx.changed()).await.is_err());
        model
            .update_thread_statuses(42, &[11], ThreadStatus::RUNNING)
            .await
            .unwrap();
        let running = next(&mut rx).await;
        assert_eq!(running["sequence"], 2);
        assert_eq!(running["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(running["sessions"][0]["threads"][0]["status"], "running");
        assert!(running["sessions"][0]["threads"][0]["stop"].is_null());
        model
            .update_thread_statuses(42, &[11], ThreadStatus::STOPPED)
            .await
            .unwrap();
        let again = next(&mut rx).await;
        assert_ne!(again["sessions"][0]["threads"][0]["stop"], thread["stop"]);
        drop(model.begin_session_retirement(42).await.finish().await);
        assert_eq!(next(&mut rx).await["sessions"], json!([]));
        shutdown.trigger_once(ShutdownCause::UserExit);
        assert!(timeout(Duration::from_secs(1), rx.changed())
            .await
            .unwrap()
            .is_err());
    }

    #[tokio::test]
    async fn oversized_snapshot_invalidates_all_rows_and_recovers() {
        let model = RuntimeModel::new();
        model.register_session(1, "worker", None).await;
        model
            .register_session(2, &"\n".repeat(MAX_BYTES / 2), None)
            .await;
        let shutdown = Arc::new(ShutdownCtrl::new());
        let (service, queries) = fixture(model.clone(), shutdown.clone());
        let (tx, mut rx) = watch::channel(None);
        start(
            &service,
            &queries,
            &shutdown,
            BTreeSet::from(["*".into()]),
            tx,
        );
        let gap = next(&mut rx).await;
        assert!(gap["sessions"].is_null());
        assert_eq!(gap["gap"], "oversize");
        drop(model.begin_session_retirement(2).await.finish().await);
        let recovered = next(&mut rx).await;
        assert_eq!(recovered["resync"], true);
        assert_eq!(recovered["sessions"][0]["tag"], "worker");
    }

    #[tokio::test]
    async fn distinguishes_coalesced_hints_from_lost_history() {
        let (tx, mut changes) = broadcast::channel(2);
        let change = RuntimeChange {
            topology: true,
            breakpoints: false,
            removed: vec![],
        };
        tx.send(change.clone()).unwrap();
        tx.send(change.clone()).unwrap();
        assert_eq!(refresh(&mut changes).await.unwrap(), Some("coalesced"));
        for _ in 0..3 {
            tx.send(change.clone()).unwrap();
        }
        assert_eq!(refresh(&mut changes).await.unwrap(), Some("lagged"));
        assert!(changes.is_empty());
    }

    #[tokio::test]
    async fn stalled_writer_resyncs_from_latest_snapshot_without_hiding_source_gaps() {
        let mut pending = Subscriptions::default();
        let mut updates = Some(pending.register(BTreeSet::from(["*".into()])));
        let tx = &pending.0[0].1;
        for sequence in 1..=50 {
            tx.send(Some(
                json!({"sequence":sequence,"sessions":[],"gap":null,"resync":false}),
            ))
            .unwrap();
        }
        let event = super::next(&mut updates, "epoch-1").await.unwrap();
        assert_eq!(
            event,
            json!({"sequence":50,"gap":"coalesced","resync":true,"sessions":[],"epoch":"epoch-1","type":"execution"})
        );
        tx.send(Some(
            json!({"sequence":52,"sessions":null,"gap":"oversize","resync":true}),
        ))
        .unwrap();
        assert_eq!(
            super::next(&mut updates, "epoch-1").await.unwrap()["gap"],
            "oversize"
        );
        drop(pending);
        assert!(super::next(&mut updates, "epoch-1").await.is_none());
    }
}
