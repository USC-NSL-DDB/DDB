//! A provider borrows this capability only while its action is running.
//! Both the public stop and the native dispatch revisions are fixed at admission.

use std::sync::Arc;

use ddb_api_extension::{
    ExtensionInvocation, InvocationServices, ProviderError, ProviderErrorKind,
};
use ddb_api_types::v2::{self, extension_payload::Payload, target::Selector};
use serde_json::{json, Value};

use super::{
    operation_store::OperationControl,
    stop_policies::{leased_guard, ReadScope},
    ApplicationError, DdbApplicationService, PrincipalContext, ResolvedTarget, ResourceIdKind,
};
use crate::cmd_flow::{input::DispatchGuard, router::Target};

const MAX_STACK_BYTES: usize = 48 * 1024;

pub(super) struct Inspection {
    pub(super) control: Arc<OperationControl>,
    service: Arc<DdbApplicationService>,
    guard: Arc<dyn DispatchGuard>,
    global_thread_id: u64,
    session: String,
    thread: String,
    stop: String,
}

#[derive(serde::Deserialize)]
struct Binding {
    stop: String,
}

fn stale() -> ApplicationError {
    ApplicationError::new(
        v2::DdbErrorCode::FailedPrecondition,
        "extension inspection stop was superseded",
    )
}

impl Inspection {
    pub(super) async fn pin(
        service: &Arc<DdbApplicationService>,
        principal: &PrincipalContext,
        invocation: &ExtensionInvocation,
        resolved: &ResolvedTarget,
        deadline: tokio::time::Instant,
    ) -> Result<Self, ApplicationError> {
        if !principal.allows(v2::PermissionScope::Read) {
            return Err(ApplicationError::new(
                v2::DdbErrorCode::PermissionDenied,
                "extension inspection requires read access",
            ));
        }
        // The resolver also turns a current-thread selector into a concrete
        // thread. Require the caller to have supplied the ID explicitly.
        let (Some(Selector::Thread(thread)), Target::Thread(id)) =
            (&invocation.target.selector, &resolved.command)
        else {
            return Err(ApplicationError::invalid(
                "target",
                "inspection requires an explicit thread",
            ));
        };
        let Some(Payload::PayloadJson(json)) = &invocation.payload.payload else {
            return Err(ApplicationError::invalid(
                "payload",
                "inspection requires JSON",
            ));
        };
        // Serde otherwise permits a positional array when decoding a struct.
        // Decoding the struct directly also rejects duplicate stop fields.
        let Binding { stop } = serde_json::from_str::<Binding>(json)
            .ok()
            .filter(|binding| json.trim_start().starts_with('{') && !binding.stop.is_empty())
            .ok_or_else(|| {
                ApplicationError::invalid("payload.stop", "expected a nonempty stop identifier")
            })?;
        let view = service
            .queries
            .thread_by_id(id.value())
            .await
            .ok_or_else(stale)?;
        if resolved.session_ids != [view.session_id] {
            return Err(stale());
        }
        let control = OperationControl::new(deadline);
        let inspection = Self {
            service: service.clone(),
            guard: service.stop_read_guard(&view, ReadScope::Operation(control.clone())),
            control,
            global_thread_id: id.value(),
            session: service
                .ids
                .encode(ResourceIdKind::Session, view.session_id)?,
            thread: thread.thread_id.clone(),
            stop,
        };
        inspection.ensure_current().await?;
        Ok(inspection)
    }

    pub(super) async fn ensure_current(&self) -> Result<(), ApplicationError> {
        let view = self
            .service
            .queries
            .thread_by_id(self.global_thread_id)
            .await
            .ok_or_else(stale)?;
        if view.status != "stopped"
            || self
                .service
                .ids
                .encode(ResourceIdKind::Session, view.session_id)?
                != self.session
        {
            return Err(stale());
        }
        let target = v2::Target {
            selector: Some(Selector::Thread(v2::ThreadTarget {
                thread_id: self.thread.clone(),
            })),
        };
        let (_, state) = self
            .service
            .projection()
            .execution_state(target, &[view])?
            .ok_or_else(stale)?;
        if self.stop != format!("{}@{}", state.execution_state_id, state.revision) {
            return Err(stale());
        }
        self.guard.check().await.map_err(|_| stale())
    }
}

#[async_trait::async_trait]
impl InvocationServices for Inspection {
    fn stop_binding(&self) -> Option<Value> {
        Some(json!({
            "server": self.service.server_instance_id(),
            "session": self.session,
            "thread": self.thread,
            "stop": self.stop,
        }))
    }

    async fn list_frames(&self, limit: u32) -> Result<Value, ProviderError> {
        if !(1..=32).contains(&limit) {
            return Err(ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                "frame limit must be 1..=32",
            ));
        }
        let unavailable =
            |_| ProviderError::new(ProviderErrorKind::Unavailable, "stopped stack unavailable");
        self.ensure_current().await.map_err(unavailable)?;
        let (guard, _lease) = leased_guard(self.guard.clone());
        let response = self
            .service
            .list_frames_guarded(
                v2::ListFramesRequest {
                    thread_id: self.thread.clone(),
                    page: Some(v2::PageRequest {
                        page_size: limit,
                        page_token: None,
                    }),
                    context: None,
                },
                Some(guard),
            )
            .await
            .map_err(unavailable)?;
        let frames: Vec<_> = response
            .frames
            .into_iter()
            .map(|frame| {
                let mut row = json!({"level": frame.level});
                row["function"] = frame.function_name.into();
                if let Some(location) = frame.location {
                    if let Some(path) = location.path {
                        row["file"] = Value::String(path);
                    }
                    if location.line != 0 {
                        row["line"] = location.line.into();
                    }
                }
                row
            })
            .collect();
        let mut snapshot = json!({
            "server": self.service.server_instance_id(),
            "session": self.session,
            "thread": self.thread,
            "stop": self.stop,
            "truncated": response.page.and_then(|page| page.next_page_token).is_some(),
        });
        snapshot["frames"] = Value::Array(frames);
        if serde_json::to_writer(&mut vec![0; MAX_STACK_BYTES][..], &snapshot).is_err() {
            return Err(ProviderError::new(
                ProviderErrorKind::Failed,
                "stack exceeds inspection size limit",
            ));
        }
        self.ensure_current().await.map_err(unavailable)?;
        Ok(snapshot)
    }
}
