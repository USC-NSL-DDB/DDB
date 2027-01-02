//! A provider borrows this capability only while its action is running.
//! Both the public stop and the native dispatch revisions are fixed at admission.

use std::{collections::HashSet, fmt, sync::Arc};

use ddb_api_extension::{
    ExtensionInvocation, InvocationServices, ProviderError, ProviderErrorKind,
};
use ddb_api_types::v2::{self, extension_payload::Payload, target::Selector};
use serde::de::{Error, IgnoredAny, MapAccess, Visitor};
use serde_json::{json, Value};

use super::{
    operation_store::OperationControl,
    stop_policies::{leased_guard, ReadScope},
    ApplicationError, DdbApplicationService, PrincipalContext, ResolvedTarget, ResourceIdKind,
};
use crate::{
    api::read_model::ThreadView,
    cmd_flow::{input::DispatchGuard, router::Target},
};

const MAX_STACK_BYTES: usize = 48 * 1024;

pub(super) struct Inspection {
    service: Arc<DdbApplicationService>,
    guard: Arc<dyn DispatchGuard>,
    global_thread_id: u64,
    session: String,
    thread: String,
    stop: String,
}

// Read the original object before a JSON map can collapse duplicate keys.
// The host owns the typed binding, including when payload.stop is null.
struct ActionFields;

impl<'de> Visitor<'de> for ActionFields {
    type Value = Option<String>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an action object with unique fields")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        let mut fields = HashSet::new();
        let mut stop = None;
        while let Some(key) = map.next_key::<String>()? {
            let is_stop = key == "stop";
            if !fields.insert(key) {
                return Err(M::Error::custom("duplicate action field"));
            }
            if is_stop {
                stop = Some(map.next_value::<String>()?);
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(stop)
    }
}

fn current_stop(
    service: &DdbApplicationService,
    thread: &str,
    view: &ThreadView,
) -> Result<v2::ResourceVersion, ApplicationError> {
    if view.status != "stopped" {
        return Err(stale());
    }
    let target = v2::Target {
        selector: Some(Selector::Thread(v2::ThreadTarget {
            thread_id: thread.to_owned(),
        })),
    };
    let (_, state) = service
        .projection()
        .execution_state(target, std::slice::from_ref(view))?
        .ok_or_else(stale)?;
    Ok(v2::ResourceVersion {
        resource_id: state.execution_state_id,
        revision: state.revision,
    })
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
        preconditions: Option<&v2::Preconditions>,
        control: Arc<OperationControl>,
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
        let legacy = serde::Deserializer::deserialize_map(
            &mut serde_json::Deserializer::from_str(json),
            ActionFields,
        )
        .map_err(|_| {
            ApplicationError::invalid(
                "payload",
                "expected a JSON object with unique fields and a string stop if present",
            )
        })?;
        if let Some(guard) = preconditions.filter(|p| p.resource_version.is_some()) {
            if guard.server_instance_id.is_none() {
                return Err(ApplicationError::invalid(
                    "preconditions.server_instance_id",
                    "is required with an execution state version",
                ));
            }
            if legacy.is_some() {
                return Err(ApplicationError::invalid(
                    "payload.stop",
                    "cannot accompany an execution state version",
                ));
            }
        } else if legacy.as_deref().is_none_or(str::is_empty) {
            return Err(ApplicationError::invalid(
                "preconditions.resource_version",
                "inspection requires an execution state version or legacy payload.stop",
            ));
        }
        let view = service
            .queries
            .thread_by_id(id.value())
            .await
            .ok_or_else(stale)?;
        if resolved.session_ids != [view.session_id] {
            return Err(stale());
        }
        let current = current_stop(service, &thread.thread_id, &view)?;
        service.validate_preconditions(
            preconditions,
            Some((&current.resource_id, current.revision)),
        )?;
        let stop = format!("{}@{}", current.resource_id, current.revision);
        if legacy.is_some_and(|expected| expected != stop) {
            return Err(stale());
        }
        let inspection = Self {
            service: service.clone(),
            guard: service.stop_read_guard(&view, ReadScope::Operation(control)),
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
        if self
            .service
            .ids
            .encode(ResourceIdKind::Session, view.session_id)?
            != self.session
        {
            return Err(stale());
        }
        let current = current_stop(&self.service, &self.thread, &view)?;
        if self.stop != format!("{}@{}", current.resource_id, current.revision) {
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

    async fn read_fields(
        &self,
        fields: &ddb_api_extension::FrameFields,
    ) -> Result<Value, ProviderError> {
        use crate::debugger::protocol::Value as NativeValue;
        let unavailable =
            || ProviderError::new(ProviderErrorKind::Unavailable, "frame fields unavailable");
        self.ensure_current().await.map_err(|_| unavailable())?;
        let paths = fields
            .paths()
            .values()
            .map(|parts| parts.join("."))
            .collect::<Vec<_>>()
            .join(" ");
        let command = format!(
            "-ddb-read-fields --thread {} --frame 0 {} {paths}",
            self.global_thread_id,
            fields.function()
        );
        let target = Target::Thread(crate::state::GlobalThreadId::new(self.global_thread_id));
        let (guard, _lease) = leased_guard(self.guard.clone());
        let outcome = self
            .service
            .command_port
            .execute_guarded_read(&command, target, guard)
            .await
            .map_err(|_| unavailable())?;
        self.ensure_current().await.map_err(|_| unavailable())?;
        let payload = super::debugger_reads::single_done_payload(&outcome, "frame fields")
            .map_err(|_| unavailable())?
            .as_map();
        let Some(NativeValue::String(function)) = payload.get("function") else {
            return Err(unavailable());
        };
        if function != fields.function() {
            return Err(unavailable());
        }
        let mut values = serde_json::Map::new();
        for (i, name) in fields.paths().keys().enumerate() {
            let Some(NativeValue::String(number)) = payload.get(&format!("v{i}")) else {
                return Err(unavailable());
            };
            if number.parse::<i64>().is_err() && number.parse::<u64>().is_err() {
                return Err(unavailable());
            }
            values.insert(name.clone(), Value::String(number.clone()));
        }
        let mut result = self.stop_binding().ok_or_else(unavailable)?;
        result["function"] = json!(function);
        result["values"] = Value::Object(values);
        Ok(result)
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
