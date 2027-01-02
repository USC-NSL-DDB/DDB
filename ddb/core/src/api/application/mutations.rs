use std::{collections::HashSet, sync::Arc, time::Duration};

use ddb_api_extension::{
    ExtensionInvocation, ExtensionRegistry, InvocationError, ProviderErrorKind,
};
use ddb_api_types::v2::{
    breakpoint_spec, configure_debugger_request, dynamic_value, operation_result, resource_upsert,
    state_event, target, Breakpoint, BreakpointSpec, CancelOperationRequest,
    ConfigureDebuggerRequest, CreateBreakpointRequest, DdbErrorCode, DeleteBreakpointRequest,
    DistributedBacktraceResult, DistributedBoundaryKind, DistributedFrame, DynamicList,
    DynamicObject, DynamicValue, Empty, EvaluateRequest, EvaluationContext, EvaluationResult,
    ExecuteRawCommandRequest, ExecuteRequest, ExecutionAction, Frame, InvokeExtensionActionRequest,
    InvokeExtensionActionResult, Operation, OperationAdmissionResponse, OperationKind,
    OperationResult, PermissionScope, Preconditions, RawCommandDialect, RawCommandResult,
    RequestContext, ResourceDeleted, ResourceKind, ResourceUpsert, RunDistributedBacktraceRequest,
    SelectThreadRequest, SessionTarget, SetVariableRequest, ShutdownRequest, SourceLocation,
    StateEventKind, Target as PublicTarget, TargetFailure, TargetOutcome, UpdateBreakpointRequest,
    VariableAssignmentResult,
};
use prost::Message;
use tracing::warn;

use crate::{
    cmd_flow::{
        breakpoint::{log_message_argument, logical_breakpoint_insert_command},
        input::ParsedInputCmd,
        router::{
            CommandFanoutReport, SessionCommandFailure, SessionCommandFailureKind,
            Target as CommandTarget,
        },
        CommandOutcome,
    },
    common::config::DebuggerBackendKind,
    debugger::protocol::{Dict, Value as DebuggerValue},
    shutdown::ShutdownCause,
    state::{BkptLoc, BreakpointProperties, BreakpointSnapshot, SubBreakpointSnapshot},
};

use super::extension_inspection::Inspection;
use super::operation_store::OperationControl;
use super::service::StopFrameKey;
use super::{
    ApplicationError, CommandPortError, DdbApplicationService, PrincipalContext, RequestScope,
    ResolvedTarget, ResourceIdKind, StateChange, StateEventContext, TargetPurpose, TargetResolver,
};

const MAX_COMMAND_BYTES: usize = 64 * 1024;
const EXTENSION_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_SIGNAL_BYTES: usize = 128;
const MAX_DYNAMIC_NODES: usize = 2_048;
const MAX_RETAINED_RESULT_BYTES: usize = 48 * 1024;
const DEFAULT_DISTRIBUTED_FRAMES: usize = 256;
const MAX_DISTRIBUTED_FRAMES: usize = 4_096;

/// Deletion targets installation rules, not their current process membership.
/// A session selector cannot remove an inherited group rule or an unrelated rule.
fn deletion_rule_ids(
    breakpoint: &BreakpointSnapshot,
    target: &CommandTarget,
) -> Result<Vec<u64>, ApplicationError> {
    if let CommandTarget::Multiple(targets) = target {
        let mut ids = Vec::new();
        for target in targets {
            ids.extend(deletion_rule_ids(breakpoint, target)?);
        }
        ids.sort_unstable();
        ids.dedup();
        return Ok(ids);
    }
    if let CommandTarget::SessionSet(sessions) = target {
        let mut ids = Vec::new();
        for session in sessions {
            ids.extend(deletion_rule_ids(
                breakpoint,
                &CommandTarget::Session(*session),
            )?);
        }
        ids.sort_unstable();
        ids.dedup();
        return Ok(ids);
    }
    let ids = breakpoint.subbkpts.iter().filter_map(|rule| {
        let (id, matches) = match rule {
            SubBreakpointSnapshot::Session { id, target_session, .. } => (*id,
                matches!(target, CommandTarget::Broadcast)
                    || matches!(target, CommandTarget::Session(session) if session == target_session)),
            SubBreakpointSnapshot::Group { id, target_group, .. } => (*id,
                matches!(target, CommandTarget::Broadcast)
                    || matches!(target, CommandTarget::Group(group) if group.value() == *target_group)),
        };
        matches.then_some(id)
    }).collect::<Vec<_>>();
    if ids.is_empty() {
        return Err(ApplicationError::invalid("target",
            "does not select an installed breakpoint rule; inherited members must be deleted using their group, not a session selector"));
    }
    Ok(ids)
}

#[derive(Clone)]
pub(super) enum CompletionProjection {
    NoContent,
    Execution(Option<Arc<dyn crate::cmd_flow::input::DispatchGuard>>),
    AutomaticExecution(Arc<dyn crate::cmd_flow::input::DispatchGuard>),
    StopPolicy(
        ddb_api_types::v2::StopMode,
        Option<ddb_api_types::v2::ResourceVersion>,
    ),
    Selection,
    Evaluation {
        frame: Option<StopFrameKey>,
        object: Option<Arc<super::variable_objects::VariableObject>>,
        dispatch_guard: Option<Arc<dyn crate::cmd_flow::input::DispatchGuard>>,
    },
    VariableAssignment {
        frame: StopFrameKey,
        _object: Arc<super::variable_objects::VariableObject>,
        variable_id: String,
    },
    CreatedBreakpoint,
    UpdatedBreakpoint(u64),
    DeletedBreakpoint {
        internal_id: u64,
        public_id: String,
        context: StateEventContext,
    },
    RawCommand {
        frame: Option<StopFrameKey>,
    },
    DistributedBacktrace {
        max_frames: usize,
    },
}

struct CommandOperationTask {
    operation_id: String,
    request_id: String,
    target: CommandTarget,
    session_ids: Vec<u64>,
    command: String,
    kind: OperationKind,
    projection: CompletionProjection,
}

struct ExtensionOperationTask {
    operation_id: String,
    request_id: String,
    session_ids: Vec<u64>,
    registry: Arc<ExtensionRegistry>,
    invocation: ExtensionInvocation,
    control: Arc<OperationControl>,
    inspection: Option<Inspection>,
}

impl CompletionProjection {
    fn frame_guard(&self) -> Option<&StopFrameKey> {
        match self {
            Self::Evaluation { frame, .. } | Self::RawCommand { frame } => frame.as_ref(),
            Self::VariableAssignment { frame, .. } => Some(frame),
            _ => None,
        }
    }

    fn requires_concrete_target_completions(&self) -> bool {
        matches!(
            self,
            Self::NoContent
                | Self::Execution(_)
                | Self::AutomaticExecution(_)
                | Self::RawCommand { .. }
        )
    }
}

impl DdbApplicationService {
    pub(crate) async fn execute(
        self: &Arc<Self>,
        principal: &PrincipalContext,
        request: ExecuteRequest,
    ) -> Result<OperationAdmissionResponse, ApplicationError> {
        let scope = RequestScope::begin(request.context.as_ref())?;
        let fingerprint = fingerprint_without_context(&request, |request| request.context = None);
        if let Some(response) =
            self.idempotent_response(principal, &scope, request.context.as_ref(), &fingerprint)?
        {
            return Ok(response);
        }
        if self.config.conf.debugger.backend == DebuggerBackendKind::Adapter
            && matches!(
                ExecutionAction::try_from(request.action),
                Ok(ExecutionAction::Signal | ExecutionAction::Jump)
            )
        {
            return Err(ApplicationError::new(
                DdbErrorCode::Unsupported,
                "unsupported adapter motion",
            ));
        }
        let command = execution_command(&request)?;
        self.validate_preconditions(request.preconditions.as_ref(), None)?;
        let resolved = self
            .target_resolver()
            .resolve(request.target.as_ref(), TargetPurpose::Command)
            .await?;
        validate_execution_target(request.action, &resolved.command)?;
        if request.execution_guard.is_some()
            && !matches!(
                ExecutionAction::try_from(request.action),
                Ok(ExecutionAction::Continue
                    | ExecutionAction::Next
                    | ExecutionAction::StepIn
                    | ExecutionAction::StepOut
                    | ExecutionAction::Jump)
            )
        {
            return Err(ApplicationError::invalid(
                "execution_guard",
                "requires a thread resume action",
            ));
        }
        let guard = self
            .execution_guard(request.execution_guard.as_ref(), &resolved)
            .await?;
        scope.ensure_active()?;
        self.admit_command(
            principal,
            &scope,
            request.context.as_ref(),
            &fingerprint,
            OperationKind::Execute,
            resolved,
            command,
            CompletionProjection::Execution(guard),
        )
    }

    pub(crate) async fn select_thread(
        self: &Arc<Self>,
        principal: &PrincipalContext,
        request: SelectThreadRequest,
    ) -> Result<OperationAdmissionResponse, ApplicationError> {
        let scope = RequestScope::begin(request.context.as_ref())?;
        let fingerprint = fingerprint_without_context(&request, |request| request.context = None);
        if let Some(response) =
            self.idempotent_response(principal, &scope, request.context.as_ref(), &fingerprint)?
        {
            return Ok(response);
        }
        self.validate_preconditions(request.preconditions.as_ref(), None)?;
        let resolved = self
            .target_resolver()
            .resolve(request.target.as_ref(), TargetPurpose::Command)
            .await?;
        let CommandTarget::Thread(thread_id) = resolved.command else {
            return Err(ApplicationError::invalid(
                "target",
                "thread selection requires a thread or current-thread target",
            ));
        };
        let command = format!("-thread-select {}", thread_id.value());
        let resolved = ResolvedTarget {
            command: CommandTarget::Thread(thread_id),
            ..resolved
        };
        scope.ensure_active()?;
        self.admit_command(
            principal,
            &scope,
            request.context.as_ref(),
            &fingerprint,
            OperationKind::SelectThread,
            resolved,
            command,
            CompletionProjection::Selection,
        )
    }

    pub(crate) async fn evaluate(
        self: &Arc<Self>,
        principal: &PrincipalContext,
        request: EvaluateRequest,
    ) -> Result<OperationAdmissionResponse, ApplicationError> {
        self.evaluate_guarded(principal, request, None).await
    }

    pub(super) async fn evaluate_guarded(
        self: &Arc<Self>,
        principal: &PrincipalContext,
        request: EvaluateRequest,
        dispatch_guard: Option<Arc<dyn crate::cmd_flow::input::DispatchGuard>>,
    ) -> Result<OperationAdmissionResponse, ApplicationError> {
        let scope = RequestScope::begin(request.context.as_ref())?;
        let fingerprint = fingerprint_without_context(&request, |request| request.context = None);
        if let Some(response) =
            self.idempotent_response(principal, &scope, request.context.as_ref(), &fingerprint)?
        {
            return Ok(response);
        }
        require_nonempty_bounded("expression", &request.expression, MAX_COMMAND_BYTES)?;
        let evaluation_context =
            EvaluationContext::try_from(request.evaluation_context).map_err(|_| {
                ApplicationError::invalid(
                    "evaluation_context",
                    format!("unknown evaluation context {}", request.evaluation_context),
                )
            })?;
        if evaluation_context == EvaluationContext::Unspecified {
            return Err(ApplicationError::invalid(
                "evaluation_context",
                "UNSPECIFIED is not an evaluation context",
            ));
        }
        self.validate_preconditions(request.preconditions.as_ref(), None)?;
        let mut resolved = self
            .target_resolver()
            .resolve(request.target.as_ref(), TargetPurpose::Command)
            .await?;
        if resolved.resolved_target_count != 1 {
            return Err(ApplicationError::invalid(
                "target",
                "evaluation must resolve to exactly one debugger session",
            ));
        }
        let frame = self
            .bind_frame_target(&mut resolved, request.frame_id.as_deref())
            .await?;
        let frame_option = frame
            .as_ref()
            .map(|frame| {
                format!(
                    " --thread {} --frame {}",
                    frame.global_thread_id, frame.level
                )
            })
            .unwrap_or_default();
        let object = if matches!(
            evaluation_context,
            EvaluationContext::Watch | EvaluationContext::Hover
        ) {
            frame
                .as_ref()
                .map(|frame| {
                    self.variable_objects
                        .reserve(frame.clone(), Arc::clone(&self.command_port))
                })
                .transpose()?
        } else {
            None
        };
        let command = match object.as_ref() {
            Some(object) => format!(
                "-ddb-var-create{frame_option} {} * {}",
                object.name,
                quote(&request.expression)
            ),
            None => format!(
                "-data-evaluate-expression{frame_option} {}",
                quote(&request.expression)
            ),
        };
        scope.ensure_active()?;
        self.admit_command(
            principal,
            &scope,
            request.context.as_ref(),
            &fingerprint,
            OperationKind::Evaluate,
            resolved,
            command,
            CompletionProjection::Evaluation {
                frame,
                object,
                dispatch_guard,
            },
        )
    }

    pub(crate) async fn set_variable(
        self: &Arc<Self>,
        principal: &PrincipalContext,
        request: SetVariableRequest,
    ) -> Result<OperationAdmissionResponse, ApplicationError> {
        let scope = RequestScope::begin(request.context.as_ref())?;
        let fingerprint = fingerprint_without_context(&request, |request| request.context = None);
        if let Some(response) =
            self.idempotent_response(principal, &scope, request.context.as_ref(), &fingerprint)?
        {
            return Ok(response);
        }
        require_nonempty_bounded("value", &request.value, MAX_COMMAND_BYTES)?;
        self.validate_preconditions(request.preconditions.as_ref(), None)?;
        let frame = self.variable_frame(&request.variable_id).await?;
        let frame_id = self.ids.encode(ResourceIdKind::Frame, &frame.internal)?;
        let mut resolved = self
            .target_resolver()
            .resolve(request.target.as_ref(), TargetPurpose::Command)
            .await?;
        self.bind_frame_target(&mut resolved, Some(&frame_id))
            .await?;
        let (object, name) = self
            .prepare_variable_assignment(&scope, &request.variable_id, &frame)
            .await?;
        let command = format!("-var-assign {} {}", quote(&name), quote(&request.value));
        scope.ensure_active()?;
        self.admit_command(
            principal,
            &scope,
            request.context.as_ref(),
            &fingerprint,
            OperationKind::SetVariable,
            resolved,
            command,
            CompletionProjection::VariableAssignment {
                frame,
                _object: object,
                variable_id: request.variable_id,
            },
        )
    }

    pub(crate) async fn configure_debugger(
        self: &Arc<Self>,
        principal: &PrincipalContext,
        request: ConfigureDebuggerRequest,
    ) -> Result<OperationAdmissionResponse, ApplicationError> {
        let scope = RequestScope::begin(request.context.as_ref())?;
        let fingerprint = fingerprint_without_context(&request, |request| request.context = None);
        if let Some(response) =
            self.idempotent_response(principal, &scope, request.context.as_ref(), &fingerprint)?
        {
            return Ok(response);
        }
        if let Some(configure_debugger_request::Setting::StopPolicy(config)) = &request.setting {
            let mode = ddb_api_types::v2::StopMode::try_from(config.mode)
                .ok()
                .filter(|mode| *mode != ddb_api_types::v2::StopMode::Unspecified)
                .ok_or_else(|| {
                    ApplicationError::invalid("stop_policy.mode", "requires a supported stop mode")
                })?;
            let current = self.stop_policy_snapshot()?;
            self.validate_preconditions(
                request.preconditions.as_ref(),
                Some((&current.stop_policy_id, current.revision)),
            )?;
            let target = request
                .target
                .clone()
                .filter(|target| matches!(target.selector, Some(target::Selector::Broadcast(_))))
                .ok_or_else(|| {
                    ApplicationError::invalid("target", "stop policy requires a broadcast target")
                })?;
            scope.ensure_active()?;
            return self.admit_command(
                principal,
                &scope,
                request.context.as_ref(),
                &fingerprint,
                OperationKind::ConfigureDebugger,
                ResolvedTarget {
                    public: target,
                    command: CommandTarget::Broadcast,
                    session_ids: Vec::new(),
                    resolved_target_count: 1,
                },
                String::new(),
                CompletionProjection::StopPolicy(
                    mode,
                    request
                        .preconditions
                        .as_ref()
                        .and_then(|preconditions| preconditions.resource_version.clone()),
                ),
            );
        }
        let command = debugger_setting_command(&request, &self.config.conf.debugger.backend)?;
        self.validate_preconditions(request.preconditions.as_ref(), None)?;
        let resolved = self
            .target_resolver()
            .resolve(request.target.as_ref(), TargetPurpose::Command)
            .await?;
        if !matches!(
            resolved.command,
            CommandTarget::Session(_) | CommandTarget::SessionSet(_) | CommandTarget::Broadcast
        ) {
            return Err(ApplicationError::invalid(
                "target",
                "debugger settings require a session-wide target",
            ));
        }
        scope.ensure_active()?;
        self.admit_command(
            principal,
            &scope,
            request.context.as_ref(),
            &fingerprint,
            OperationKind::ConfigureDebugger,
            resolved,
            command,
            CompletionProjection::NoContent,
        )
    }

    async fn bind_frame_target(
        &self,
        resolved: &mut ResolvedTarget,
        frame_id: Option<&str>,
    ) -> Result<Option<StopFrameKey>, ApplicationError> {
        let frame = match frame_id {
            Some(frame_id) => Some(self.current_frame(frame_id).await?),
            None => None,
        };
        if let Some(frame) = frame.as_ref() {
            let frame_session_id = self
                .queries
                .thread_session_id(frame.global_thread_id)
                .ok_or_else(|| ApplicationError::not_found("frame thread"))?;
            if resolved.session_ids.as_slice() != [frame_session_id] {
                return Err(ApplicationError::invalid(
                    "target",
                    "must resolve to the debugger session that owns frame_id",
                ));
            }
            // Session ownership is checked above. Thread-only selectors must
            // also include this thread, even when nested in a compound target.
            fn contains_thread(target: &CommandTarget, id: u64, session_id: u64) -> bool {
                match target {
                    CommandTarget::Thread(thread) => thread.value() == id,
                    CommandTarget::Session(session) => *session == session_id,
                    CommandTarget::SessionSet(sessions) => sessions.contains(&session_id),
                    CommandTarget::Broadcast => true,
                    CommandTarget::Multiple(targets) => targets
                        .iter()
                        .any(|target| contains_thread(target, id, session_id)),
                    _ => false,
                }
            }
            if !contains_thread(&resolved.command, frame.global_thread_id, frame_session_id) {
                return Err(ApplicationError::invalid(
                    "target",
                    "thread target does not own frame_id",
                ));
            }
            resolved.command =
                CommandTarget::Thread(crate::state::GlobalThreadId::new(frame.global_thread_id));
        }
        Ok(frame)
    }

    pub(crate) async fn create_breakpoint(
        self: &Arc<Self>,
        principal: &PrincipalContext,
        request: CreateBreakpointRequest,
    ) -> Result<OperationAdmissionResponse, ApplicationError> {
        let scope = RequestScope::begin(request.context.as_ref())?;
        let fingerprint = fingerprint_without_context(&request, |request| request.context = None);
        if let Some(response) =
            self.idempotent_response(principal, &scope, request.context.as_ref(), &fingerprint)?
        {
            return Ok(response);
        }
        let spec = request
            .breakpoint
            .as_ref()
            .ok_or_else(|| ApplicationError::invalid("breakpoint", "is required"))?;
        let (location, properties) = breakpoint_definition(spec)?;
        if self.config.conf.debugger.backend == DebuggerBackendKind::Adapter
            && (properties.temporary
                || properties.ignore_count.is_some()
                || properties.log_message.is_some())
        {
            return Err(ApplicationError::new(
                DdbErrorCode::Unsupported,
                "unsupported adapter breakpoint options",
            ));
        }
        if properties.hardware
            && matches!(
                self.config.conf.debugger.backend,
                DebuggerBackendKind::Lldb | DebuggerBackendKind::Adapter
            )
        {
            return Err(ApplicationError::new(
                DdbErrorCode::Unsupported,
                "hardware breakpoints are unavailable through the configured backend",
            )
            .requiring("breakpoints.hardware"));
        }
        self.validate_preconditions(request.preconditions.as_ref(), None)?;
        let resolved = self
            .target_resolver()
            .resolve(request.target.as_ref(), TargetPurpose::Breakpoint)
            .await?;
        let command = logical_breakpoint_insert_command(&location, &properties);
        scope.ensure_active()?;
        self.admit_command(
            principal,
            &scope,
            request.context.as_ref(),
            &fingerprint,
            OperationKind::CreateBreakpoint,
            resolved,
            command,
            CompletionProjection::CreatedBreakpoint,
        )
    }

    pub(crate) async fn update_breakpoint(
        self: &Arc<Self>,
        principal: &PrincipalContext,
        request: UpdateBreakpointRequest,
    ) -> Result<OperationAdmissionResponse, ApplicationError> {
        let scope = RequestScope::begin(request.context.as_ref())?;
        let fingerprint = fingerprint_without_context(&request, |request| request.context = None);
        if let Some(response) =
            self.idempotent_response(principal, &scope, request.context.as_ref(), &fingerprint)?
        {
            return Ok(response);
        }
        let internal_id = self.decode_breakpoint_id(&request.breakpoint_id)?;
        let snapshot = self
            .queries
            .breakpoints()
            .into_iter()
            .find(|breakpoint| breakpoint.id == internal_id)
            .ok_or_else(|| ApplicationError::not_found("breakpoint"))?;
        let current = self.projection().breakpoint(&snapshot)?;
        self.validate_preconditions(
            request.preconditions.as_ref(),
            Some((&request.breakpoint_id, current.revision)),
        )?;
        let spec = request
            .breakpoint
            .as_ref()
            .ok_or_else(|| ApplicationError::invalid("breakpoint", "is required"))?;
        let mask = request
            .update_mask
            .as_ref()
            .ok_or_else(|| ApplicationError::invalid("update_mask", "is required"))?;
        if mask.paths.is_empty() {
            return Err(ApplicationError::invalid(
                "update_mask",
                "must not be empty",
            ));
        }
        let mut fields = HashSet::new();
        for field in &mask.paths {
            if !fields.insert(field.as_str()) {
                return Err(ApplicationError::invalid(
                    "update_mask",
                    format!("contains duplicate field {field:?}"),
                ));
            }
            if !matches!(field.as_str(), "enabled" | "condition" | "log_message") {
                return Err(ApplicationError::new(
                    DdbErrorCode::Unsupported,
                    format!(
                        "breakpoint field {field:?} cannot be updated; supported fields are enabled, condition and log_message"
                    ),
                )
                .requiring(format!("breakpoints.update.{field}")));
            }
        }
        let mut command = format!("-break-update {internal_id}");
        if fields.contains("log_message") {
            match spec.log_message.as_deref() {
                Some(message) => {
                    crate::cmd_flow::logpoint_template::Template::parse(message).map_err(
                        |error| ApplicationError::invalid("breakpoint.log_message", error),
                    )?;
                    command.push_str(" --log-message-json ");
                    command.push_str(&log_message_argument(message));
                }
                None => command.push_str(" --clear-log-message"),
            }
        }
        if fields.contains("enabled") {
            let enabled = spec.enabled.ok_or_else(|| {
                ApplicationError::invalid(
                    "breakpoint.enabled",
                    "must be present when update_mask contains enabled",
                )
            })?;
            command.push_str(if enabled {
                " --enabled true"
            } else {
                " --enabled false"
            });
        }
        if fields.contains("condition") {
            match spec.condition.as_deref() {
                Some(condition) => {
                    require_nonempty_bounded("breakpoint.condition", condition, MAX_COMMAND_BYTES)?;
                    command.push_str(" --condition ");
                    command.push_str(&quote(condition));
                }
                None => command.push_str(" --clear-condition"),
            }
        }
        let resolved = self
            .target_resolver()
            .resolve(request.target.as_ref(), TargetPurpose::Breakpoint)
            .await?;
        scope.ensure_active()?;
        self.admit_command(
            principal,
            &scope,
            request.context.as_ref(),
            &fingerprint,
            OperationKind::UpdateBreakpoint,
            resolved,
            command,
            CompletionProjection::UpdatedBreakpoint(internal_id),
        )
    }

    pub(crate) async fn delete_breakpoint(
        self: &Arc<Self>,
        principal: &PrincipalContext,
        request: DeleteBreakpointRequest,
    ) -> Result<OperationAdmissionResponse, ApplicationError> {
        let scope = RequestScope::begin(request.context.as_ref())?;
        let fingerprint = fingerprint_without_context(&request, |request| request.context = None);
        if let Some(response) =
            self.idempotent_response(principal, &scope, request.context.as_ref(), &fingerprint)?
        {
            return Ok(response);
        }
        let internal_id = self.decode_breakpoint_id(&request.breakpoint_id)?;
        let snapshot = self
            .queries
            .breakpoints()
            .into_iter()
            .find(|breakpoint| breakpoint.id == internal_id)
            .ok_or_else(|| ApplicationError::not_found("breakpoint"))?;
        let current = self.projection().breakpoint(&snapshot)?;
        let deletion_context = StateEventContext::from_resource(
            &resource_upsert::Resource::Breakpoint(current.clone()),
        );
        self.validate_preconditions(
            request.preconditions.as_ref(),
            Some((&request.breakpoint_id, current.revision)),
        )?;
        let resolved = self
            .target_resolver()
            .resolve(request.target.as_ref(), TargetPurpose::Breakpoint)
            .await?;
        let members = deletion_rule_ids(&snapshot, &resolved.command)?;
        let command = format!(
            "-break-delete {internal_id} {}",
            members
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(" ")
        );
        scope.ensure_active()?;
        self.admit_command(
            principal,
            &scope,
            request.context.as_ref(),
            &fingerprint,
            OperationKind::DeleteBreakpoint,
            resolved,
            command,
            CompletionProjection::DeletedBreakpoint {
                internal_id,
                public_id: request.breakpoint_id,
                context: deletion_context,
            },
        )
    }

    pub(crate) async fn execute_raw_command(
        self: &Arc<Self>,
        principal: &PrincipalContext,
        request: ExecuteRawCommandRequest,
    ) -> Result<OperationAdmissionResponse, ApplicationError> {
        let scope = RequestScope::begin(request.context.as_ref())?;
        let fingerprint = fingerprint_without_context(&request, |request| request.context = None);
        if let Some(response) =
            self.idempotent_response(principal, &scope, request.context.as_ref(), &fingerprint)?
        {
            return Ok(response);
        }
        require_nonempty_bounded("command", &request.command, MAX_COMMAND_BYTES)?;
        let dialect = RawCommandDialect::try_from(request.dialect).map_err(|_| {
            ApplicationError::invalid(
                "dialect",
                format!("unknown raw dialect {}", request.dialect),
            )
        })?;
        if dialect == RawCommandDialect::GdbMi && request.frame_id.is_some() {
            return Err(ApplicationError::invalid(
                "frame_id",
                "is supported only for native CLI dialects",
            ));
        }
        let mut command = raw_command_text(
            dialect,
            &self.config.conf.debugger.backend,
            &request.command,
        )?;
        let parsed: ParsedInputCmd = command.as_str().try_into().map_err(|_| {
            ApplicationError::invalid("command", "is not valid debugger command syntax")
        })?;
        self.validate_preconditions(request.preconditions.as_ref(), None)?;
        let target_purpose = if parsed.prefix == "-break-insert" {
            TargetPurpose::Breakpoint
        } else {
            TargetPurpose::Command
        };
        let mut resolved = self
            .target_resolver()
            .resolve(request.target.as_ref(), target_purpose)
            .await?;
        let frame = self
            .bind_frame_target(&mut resolved, request.frame_id.as_deref())
            .await?;
        if let Some(frame) = frame.as_ref() {
            command = format!(
                "-interpreter-exec --thread {} --frame {} console {}",
                frame.global_thread_id,
                frame.level,
                quote(&request.command)
            );
        }
        validate_raw_command_target(&parsed, &resolved.command)?;
        scope.ensure_active()?;
        self.admit_command(
            principal,
            &scope,
            request.context.as_ref(),
            &fingerprint,
            OperationKind::RawCommand,
            resolved,
            command,
            CompletionProjection::RawCommand { frame },
        )
    }

    pub(crate) async fn run_distributed_backtrace(
        self: &Arc<Self>,
        principal: &PrincipalContext,
        request: RunDistributedBacktraceRequest,
    ) -> Result<OperationAdmissionResponse, ApplicationError> {
        let scope = RequestScope::begin(request.context.as_ref())?;
        let fingerprint = fingerprint_without_context(&request, |request| request.context = None);
        if let Some(response) =
            self.idempotent_response(principal, &scope, request.context.as_ref(), &fingerprint)?
        {
            return Ok(response);
        }
        if self.config.conf.debugger.backend == DebuggerBackendKind::Adapter {
            return Err(ApplicationError::new(
                DdbErrorCode::Unsupported,
                "adapter does not provide native caller contexts",
            ));
        }
        let max_frames = if request.max_frames == 0 {
            DEFAULT_DISTRIBUTED_FRAMES
        } else {
            request.max_frames as usize
        };
        if max_frames > MAX_DISTRIBUTED_FRAMES {
            return Err(ApplicationError::invalid(
                "max_frames",
                format!("must not exceed {MAX_DISTRIBUTED_FRAMES}"),
            ));
        }
        self.validate_preconditions(request.preconditions.as_ref(), None)?;
        let resolved = self
            .target_resolver()
            .resolve(request.target.as_ref(), TargetPurpose::Command)
            .await?;
        if !matches!(resolved.command, CommandTarget::Thread(_)) {
            return Err(ApplicationError::invalid(
                "target",
                "distributed backtrace requires a thread or current-thread target",
            ));
        }
        scope.ensure_active()?;
        self.admit_command(
            principal,
            &scope,
            request.context.as_ref(),
            &fingerprint,
            OperationKind::DistributedBacktrace,
            resolved,
            "-bt-remote".to_string(),
            CompletionProjection::DistributedBacktrace { max_frames },
        )
    }

    pub(crate) async fn invoke_extension_action(
        self: &Arc<Self>,
        principal: &PrincipalContext,
        request: InvokeExtensionActionRequest,
    ) -> Result<OperationAdmissionResponse, ApplicationError> {
        let scope = RequestScope::begin(request.context.as_ref())?;
        let registry = self.queries.extension_registry();
        let action = registry
            .action(&request.extension_id, &request.action_id)
            .cloned()
            .ok_or_else(|| {
                if registry.descriptor(&request.extension_id).is_some() {
                    ApplicationError::not_found("extension action")
                } else {
                    ApplicationError::not_found("extension")
                }
            })?;
        let required_scope = PermissionScope::try_from(action.required_scope).map_err(|_| {
            ApplicationError::new(
                DdbErrorCode::Internal,
                "registered extension action has an invalid scope",
            )
        })?;
        if !principal.allows(required_scope) {
            return Err(ApplicationError::new(
                DdbErrorCode::PermissionDenied,
                "the authenticated principal lacks the extension action scope",
            ));
        }
        let fingerprint = fingerprint_without_context(&request, |request| request.context = None);
        if let Some(response) =
            self.idempotent_response(principal, &scope, request.context.as_ref(), &fingerprint)?
        {
            return Ok(response);
        }
        let payload = request
            .payload
            .clone()
            .ok_or_else(|| ApplicationError::invalid("payload", "is required"))?;
        let target = request
            .target
            .clone()
            .ok_or_else(|| ApplicationError::invalid("target", "is required"))?;
        let mut invocation = ExtensionInvocation {
            extension_id: request.extension_id.clone(),
            action_id: request.action_id.clone(),
            payload,
            target,
        };
        registry
            .validate_invocation(&invocation)
            .map_err(extension_invocation_error)?;
        let inspect =
            registry.requires_stopped_thread(&invocation.extension_id, &invocation.action_id);
        if !inspect {
            self.validate_preconditions(request.preconditions.as_ref(), None)?;
        }
        let resolved = scope
            .wait(
                self.target_resolver()
                    .resolve(request.target.as_ref(), TargetPurpose::Command),
            )
            .await??;
        let control = OperationControl::new(scope.bounded_deadline(EXTENSION_TIMEOUT)?);
        let inspection = if inspect {
            Some(
                scope
                    .wait(Inspection::pin(
                        self,
                        principal,
                        &invocation,
                        &resolved,
                        request.preconditions.as_ref(),
                        Arc::clone(&control),
                    ))
                    .await??,
            )
        } else {
            None
        };
        invocation.target = resolved.public.clone();
        let resolved_group_ids = public_target_group_ids(&resolved.public, &self.ids)?;
        scope.ensure_active()?;
        let admission = self.operations.admit(
            request.context.as_ref(),
            principal.id(),
            None,
            scope.request_id(),
            OperationKind::ExtensionAction,
            resolved.public,
            resolved.resolved_target_count,
            &resolved.session_ids,
            &resolved_group_ids,
            registry
                .cancellable(&invocation.extension_id, &invocation.action_id)
                .then(|| Arc::clone(&control)),
            &fingerprint,
        )?;
        if admission.newly_admitted {
            self.publish_operation(&admission.operation)?;
            let service = Arc::clone(self);
            let task = ExtensionOperationTask {
                operation_id: admission.operation.operation_id.clone(),
                request_id: admission.operation.request_id.clone(),
                session_ids: resolved.session_ids,
                registry,
                invocation,
                control,
                inspection,
            };
            tokio::spawn(async move {
                service.run_extension_operation(task).await;
            });
        }
        Ok(OperationAdmissionResponse {
            context: Some(scope.response_context(self.server_instance_id())),
            operation: Some(admission.operation),
        })
    }

    pub(crate) fn cancel_operation(
        &self,
        principal: &PrincipalContext,
        request: CancelOperationRequest,
    ) -> Result<OperationAdmissionResponse, ApplicationError> {
        let scope = RequestScope::begin(request.context.as_ref())?;
        let operation_id = self
            .target_resolver()
            .operation_id(request.target.as_ref())?;
        let fingerprint = fingerprint_without_context(&request, |request| request.context = None);
        let admission = self.operations.cancel(
            &operation_id,
            principal,
            request.context.as_ref(),
            &fingerprint,
            |operation| {
                scope.ensure_active()?;
                self.validate_preconditions(
                    request.preconditions.as_ref(),
                    Some((&operation_id, operation.revision)),
                )
            },
        )?;
        if admission.newly_admitted {
            self.publish_operation(&admission.operation)?;
        }
        Ok(OperationAdmissionResponse {
            context: Some(scope.response_context(self.server_instance_id())),
            operation: Some(admission.operation),
        })
    }

    pub(crate) fn shutdown_request(
        self: &Arc<Self>,
        principal: &PrincipalContext,
        request: ShutdownRequest,
    ) -> Result<OperationAdmissionResponse, ApplicationError> {
        let scope = RequestScope::begin(request.context.as_ref())?;
        let fingerprint = fingerprint_without_context(&request, |request| request.context = None);
        if let Some(response) =
            self.idempotent_response(principal, &scope, request.context.as_ref(), &fingerprint)?
        {
            return Ok(response);
        }
        if request.grace_period.is_some() {
            return Err(ApplicationError::new(
                DdbErrorCode::Unsupported,
                "custom API shutdown grace periods are not available",
            )
            .requiring("admin.shutdown.grace_period"));
        }
        self.validate_preconditions(request.preconditions.as_ref(), None)?;
        let target = request
            .target
            .clone()
            .ok_or_else(|| ApplicationError::invalid("target", "is required"))?;
        if !matches!(target.selector, Some(target::Selector::Broadcast(_))) {
            return Err(ApplicationError::invalid(
                "target",
                "server shutdown requires the broadcast target",
            ));
        }
        scope.ensure_active()?;
        let admission = self.operations.admit(
            request.context.as_ref(),
            principal.id(),
            None,
            scope.request_id(),
            OperationKind::Shutdown,
            target,
            1,
            &[],
            &[],
            None,
            &fingerprint,
        )?;
        if admission.newly_admitted {
            self.publish_operation(&admission.operation)?;
            let service = Arc::clone(self);
            let operation_id = admission.operation.operation_id.clone();
            tokio::spawn(async move {
                service.finish_shutdown_operation(&operation_id);
                tokio::time::sleep(Duration::from_millis(50)).await;
                service
                    .shutdown_ctrl
                    .trigger_once(ShutdownCause::ApiRequest);
            });
        }
        Ok(OperationAdmissionResponse {
            context: Some(scope.response_context(self.server_instance_id())),
            operation: Some(admission.operation),
        })
    }

    pub(super) fn target_resolver(&self) -> TargetResolver<'_> {
        TargetResolver::new(self.queries.as_ref(), &self.ids)
    }

    fn idempotent_response(
        &self,
        principal: &PrincipalContext,
        scope: &RequestScope,
        context: Option<&RequestContext>,
        fingerprint: &[u8],
    ) -> Result<Option<OperationAdmissionResponse>, ApplicationError> {
        self.operations
            .lookup_idempotent(context, principal.id(), fingerprint)
            .map(|operation| {
                operation.map(|operation| OperationAdmissionResponse {
                    context: Some(scope.response_context(self.server_instance_id())),
                    operation: Some(operation),
                })
            })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn admit_command(
        self: &Arc<Self>,
        principal: &PrincipalContext,
        scope: &RequestScope,
        context: Option<&RequestContext>,
        fingerprint: &[u8],
        kind: OperationKind,
        resolved: ResolvedTarget,
        command: String,
        projection: CompletionProjection,
    ) -> Result<OperationAdmissionResponse, ApplicationError> {
        let resolved_group_ids = public_target_group_ids(&resolved.public, &self.ids)?;
        let admission = self.operations.admit_with(
            context,
            principal.id(),
            None,
            scope.request_id(),
            kind,
            resolved.public,
            resolved.resolved_target_count,
            &resolved.session_ids,
            &resolved_group_ids,
            None,
            fingerprint,
            || {
                scope.ensure_active()?;
                // Store -> policy -> execution admission. Dispatch releases the
                // execution gate before its callback acquires policy state, and
                // policy reconciliation never calls the store while locked.
                let automatic = match &projection {
                    CompletionProjection::AutomaticExecution(_) => true,
                    CompletionProjection::Evaluation {
                        dispatch_guard: Some(guard),
                        ..
                    } => guard.is_automatic(),
                    _ => false,
                };
                let invalidates_automation = matches!(
                    kind,
                    OperationKind::Execute
                        | OperationKind::SetVariable
                        | OperationKind::UpdateBreakpoint
                        | OperationKind::DeleteBreakpoint
                        | OperationKind::RawCommand
                ) || (kind == OperationKind::Evaluate
                    && command.starts_with("-data-evaluate-expression"));
                if invalidates_automation && !automatic {
                    if kind == OperationKind::Execute && command == "-exec-interrupt" {
                        self.retire_stop_automation_for_pauses(&resolved.session_ids);
                    } else if matches!(kind, OperationKind::Execute | OperationKind::RawCommand) {
                        self.retire_stop_automation_for_resumes(&resolved.session_ids);
                    } else {
                        self.retire_stop_automation();
                    }
                }
                Ok(())
            },
        )?;
        if admission.newly_admitted {
            if let Err(error) = self.publish_operation(&admission.operation) {
                let error = error.with_operation_id(&admission.operation.operation_id);
                let _ = self.operations.fail(
                    &admission.operation.operation_id,
                    error.to_contract(scope.request_id()),
                    Vec::new(),
                );
                return Err(error);
            }
            let service = Arc::clone(self);
            let task = CommandOperationTask {
                operation_id: admission.operation.operation_id.clone(),
                request_id: admission.operation.request_id.clone(),
                target: resolved.command,
                session_ids: resolved.session_ids,
                command,
                kind,
                projection,
            };
            tokio::spawn(async move {
                service.run_command_operation(task).await;
            });
        }
        Ok(OperationAdmissionResponse {
            context: Some(scope.response_context(self.server_instance_id())),
            operation: Some(admission.operation),
        })
    }

    async fn run_command_operation(self: Arc<Self>, task: CommandOperationTask) {
        let CommandOperationTask {
            operation_id,
            request_id,
            target,
            session_ids,
            command,
            kind,
            projection,
        } = task;
        let running = match self.operations.mark_running(&operation_id) {
            Ok(operation) => operation,
            Err(_) => return,
        };
        if let Err(error) = self.publish_operation(&running) {
            warn!(
                operation_id,
                code = ?error.code(),
                "operation running event could not be published"
            );
        }

        if let Some(frame) = projection.frame_guard() {
            if let Err(error) = self.ensure_frame_current(frame).await {
                self.fail_operation(&operation_id, &request_id, error, &session_ids);
                return;
            }
        }

        if let CompletionProjection::StopPolicy(mode, ref expected) = projection {
            match self.configure_stop_policy_checked(mode, expected.as_ref()) {
                Ok(()) => {
                    if let Ok(operation) = self.operations.complete(
                        &operation_id,
                        Some(OperationResult {
                            value: Some(operation_result::Value::NoContent(Empty {})),
                        }),
                        Vec::new(),
                        None,
                        None,
                    ) {
                        let _ = self.publish_operation(&operation);
                    }
                }
                Err(error) => self.fail_operation(&operation_id, &request_id, error, &session_ids),
            }
            return;
        }

        let retained_object_name = match &projection {
            CompletionProjection::Evaluation {
                object: Some(object),
                ..
            } => {
                object.mark_creation_started();
                Some(object.name.clone())
            }
            _ => None,
        };
        let guard = match &projection {
            CompletionProjection::Execution(guard) => guard.clone(),
            CompletionProjection::AutomaticExecution(guard) => Some(guard.clone()),
            CompletionProjection::Evaluation { dispatch_guard, .. } => dispatch_guard.clone(),
            _ => None,
        };
        let outcome = self
            .command_port
            .execute_guarded(&command, target, &operation_id, kind, guard.clone())
            .await;
        if let Some(guard) = &guard {
            if let (Err(error), [session_id]) = (&outcome, session_ids.as_slice()) {
                if error.is_debugger_rejection_for(*session_id) {
                    guard.rejected();
                }
            }
            guard.finished();
        }
        match outcome {
            Ok(outcome) => {
                if projection.requires_concrete_target_completions() {
                    if let Some(report) = missing_target_completion_report(&session_ids, &outcome) {
                        self.fail_command_operation(
                            &operation_id,
                            &request_id,
                            CommandPortError::from_fanout(report),
                            &projection,
                            &session_ids,
                        );
                        return;
                    }
                }
                // A console command may intentionally resume execution. Its frame
                // must be current before dispatch, not after the command completes.
                if let CompletionProjection::Evaluation {
                    frame: Some(frame), ..
                }
                | CompletionProjection::VariableAssignment { frame, .. } = &projection
                {
                    if let Err(error) = self.ensure_frame_current(frame).await {
                        self.fail_operation(&operation_id, &request_id, error, &session_ids);
                        return;
                    }
                }
                match self
                    .project_completion(&operation_id, &request_id, projection, &outcome)
                    .await
                {
                    Ok(result) => {
                        let outcomes = self.success_outcomes(&session_ids, &outcome);
                        match self.operations.complete(
                            &operation_id,
                            Some(result),
                            outcomes,
                            None,
                            None,
                        ) {
                            Ok(operation) => {
                                if let Err(error) = self.publish_operation(&operation) {
                                    warn!(
                                        operation_id,
                                        code = ?error.code(),
                                        "operation completion event could not be published"
                                    );
                                }
                            }
                            Err(error) => {
                                if let Some(name) = retained_object_name.as_deref() {
                                    self.variable_objects.remove(name);
                                }
                                warn!(operation_id, code = ?error.code(), "operation completion could not be retained");
                            }
                        }
                    }
                    Err(error) => {
                        self.fail_operation(&operation_id, &request_id, error, &session_ids)
                    }
                }
            }
            Err(error) => {
                self.fail_command_operation(
                    &operation_id,
                    &request_id,
                    error,
                    &projection,
                    &session_ids,
                );
            }
        }
    }

    async fn run_extension_operation(self: Arc<Self>, task: ExtensionOperationTask) {
        let ExtensionOperationTask {
            operation_id,
            request_id,
            session_ids,
            registry,
            invocation,
            control,
            inspection,
        } = task;
        let running = match self.operations.mark_running(&operation_id) {
            Ok(operation) => operation,
            Err(_) => return,
        };
        let _ = self.publish_operation(&running);

        let deadline = control.deadline;
        let invoke = async {
            let result = if let Some(inspection) = &inspection {
                inspection.ensure_current().await?;
                let result = registry
                    .invoke_with_services(invocation, MAX_RETAINED_RESULT_BYTES, inspection)
                    .await;
                inspection.ensure_current().await?;
                result
            } else {
                registry.invoke(invocation, MAX_RETAINED_RESULT_BYTES).await
            };
            result.map_err(extension_invocation_error)
        };
        let result = tokio::select! {
            biased;
            _ = control.cancelled() => return,
            _ = tokio::time::sleep_until(deadline) => Err(ApplicationError::deadline_exceeded()),
            result = invoke => {
                if tokio::time::Instant::now() >= deadline {
                    Err(ApplicationError::deadline_exceeded())
                } else {
                    result
                }
            }
        };
        let payload = match result {
            Ok(payload) => payload,
            Err(error) => {
                self.fail_operation(&operation_id, &request_id, error, &session_ids);
                return;
            }
        };
        let result = OperationResult {
            value: Some(operation_result::Value::ExtensionAction(
                InvokeExtensionActionResult {
                    payload: Some(payload),
                },
            )),
        };
        let outcomes = self.successful_session_outcomes(&session_ids);
        match self
            .operations
            .complete(&operation_id, Some(result), outcomes, None, None)
        {
            Ok(operation) => {
                let _ = self.publish_operation(&operation);
            }
            Err(error) => warn!(
                operation_id,
                code = ?error.code(),
                "extension operation completion could not be retained"
            ),
        }
    }

    fn fail_command_operation(
        &self,
        operation_id: &str,
        request_id: &str,
        error: CommandPortError,
        projection: &CompletionProjection,
        admitted_session_ids: &[u64],
    ) {
        if error.is_stale_execution() {
            self.fail_operation(
                operation_id,
                request_id,
                ApplicationError::new(
                    DdbErrorCode::FailedPrecondition,
                    "execution stop was superseded or already consumed",
                ),
                admitted_session_ids,
            );
            return;
        }
        let Some(report) = error.fanout_report() else {
            self.fail_operation(
                operation_id,
                request_id,
                ApplicationError::backend("debugger command failed"),
                admitted_session_ids,
            );
            return;
        };

        let successful_sessions = report
            .completion()
            .get_responses()
            .iter()
            .map(|response| response.get_sid())
            .filter(|sid| *sid != 0)
            .collect::<HashSet<_>>();
        let mut sessions = admitted_session_ids.iter().copied().collect::<HashSet<_>>();
        sessions.extend(successful_sessions.iter().copied());
        sessions.extend(report.failures().iter().map(|failure| failure.sid()));
        let mut sessions = sessions.into_iter().collect::<Vec<_>>();
        sessions.sort_unstable();

        let mut outcomes = Vec::with_capacity(sessions.len());
        let mut target_failures = Vec::new();
        let mut has_success = false;
        let mut has_failure = false;
        let mut failures_are_timeouts = true;
        let mut failures_are_evaluation_rejections =
            matches!(projection, CompletionProjection::Evaluation { .. });
        for sid in sessions {
            let failure = report
                .failures()
                .iter()
                .find(|failure| failure.sid() == sid);
            let succeeded = failure.is_none() && successful_sessions.contains(&sid);
            let Ok(target) = self.session_target(sid) else {
                continue;
            };
            if succeeded {
                has_success = true;
                outcomes.push(TargetOutcome {
                    target: Some(target),
                    succeeded: true,
                    error: None,
                });
                continue;
            }

            has_failure = true;
            let kind = failure
                .map(|failure| failure.kind())
                .unwrap_or(SessionCommandFailureKind::ExecutionFailed);
            failures_are_timeouts &= matches!(
                kind,
                SessionCommandFailureKind::AdmissionTimeout
                    | SessionCommandFailureKind::ResponseTimeout
            );
            failures_are_evaluation_rejections &=
                kind == SessionCommandFailureKind::DebuggerRejected;
            let target_error = command_target_error(kind, projection)
                .with_operation_id(operation_id)
                .to_contract(request_id);
            target_failures.push(TargetFailure {
                target: Some(target.clone()),
                error: Some(target_error.clone()),
            });
            outcomes.push(TargetOutcome {
                target: Some(target),
                succeeded: false,
                error: Some(target_error),
            });
        }

        if !has_failure {
            self.fail_operation(
                operation_id,
                request_id,
                ApplicationError::backend("debugger command failed"),
                admitted_session_ids,
            );
            return;
        }

        let (code, message, retryable) = if has_success {
            (
                DdbErrorCode::PartialFailure,
                "debugger command failed for one or more targets",
                false,
            )
        } else if failures_are_timeouts {
            (
                DdbErrorCode::DeadlineExceeded,
                "debugger command timed out",
                true,
            )
        } else if failures_are_evaluation_rejections {
            (DdbErrorCode::BackendFailed, EVALUATION_UNAVAILABLE, false)
        } else {
            (
                DdbErrorCode::BackendFailed,
                "debugger command failed",
                false,
            )
        };
        let contract = ApplicationError::new(code, message)
            .retryable(retryable)
            .with_operation_id(operation_id)
            .with_target_failures(target_failures)
            .to_contract(request_id);
        let result = if has_success {
            match self.retained_partial_result(operation_id, request_id, projection, report) {
                Ok(result) => result,
                Err(error) => {
                    warn!(
                        operation_id,
                        code = ?error.code(),
                        "partial command result could not be projected"
                    );
                    None
                }
            }
        } else {
            None
        };
        self.retain_failed_operation(operation_id, contract, outcomes, result);
    }

    fn retained_partial_result(
        &self,
        operation_id: &str,
        request_id: &str,
        projection: &CompletionProjection,
        report: &CommandFanoutReport,
    ) -> Result<Option<OperationResult>, ApplicationError> {
        let internal_id = match projection {
            CompletionProjection::CreatedBreakpoint => {
                let outcome = CommandOutcome::silent(report.completion().clone());
                response_string(&outcome, "id")
                    .or_else(|| nested_response_string(&outcome, "bkpt", "id"))
                    .and_then(|id| id.parse::<u64>().ok())
                    .ok_or_else(|| {
                        ApplicationError::backend(
                            "partial breakpoint creation returned no logical breakpoint identity",
                        )
                    })?
            }
            CompletionProjection::DeletedBreakpoint { internal_id, .. } => *internal_id,
            _ => return Ok(basic_retained_partial_result(projection, report)),
        };
        let breakpoint = self.project_breakpoint(internal_id)?;
        self.publish_breakpoint_upsert(request_id, operation_id, &breakpoint)?;
        Ok(Some(OperationResult {
            value: Some(operation_result::Value::Breakpoint(breakpoint)),
        }))
    }

    fn fail_operation(
        &self,
        operation_id: &str,
        request_id: &str,
        error: ApplicationError,
        session_ids: &[u64],
    ) {
        let error = error.with_operation_id(operation_id);
        let contract = error.to_contract(request_id);
        let outcomes = session_ids
            .iter()
            .filter_map(|sid| {
                self.session_target(*sid).ok().map(|target| TargetOutcome {
                    target: Some(target),
                    succeeded: false,
                    error: Some(contract.clone()),
                })
            })
            .collect();
        self.retain_failed_operation(operation_id, contract, outcomes, None);
    }

    fn retain_failed_operation(
        &self,
        operation_id: &str,
        contract: ddb_api_types::v2::DdbError,
        outcomes: Vec<TargetOutcome>,
        result: Option<OperationResult>,
    ) {
        match self
            .operations
            .fail_with_result(operation_id, contract, outcomes, result)
        {
            Ok(operation) => {
                if let Err(publish_error) = self.publish_operation(&operation) {
                    warn!(
                        operation_id,
                        code = ?publish_error.code(),
                        "operation failure event could not be published"
                    );
                }
            }
            Err(store_error) => warn!(
                operation_id,
                code = ?store_error.code(),
                "operation failure could not be retained"
            ),
        }
    }

    async fn project_completion(
        &self,
        operation_id: &str,
        request_id: &str,
        projection: CompletionProjection,
        outcome: &CommandOutcome,
    ) -> Result<OperationResult, ApplicationError> {
        let value = match projection {
            CompletionProjection::NoContent
            | CompletionProjection::Execution(_)
            | CompletionProjection::AutomaticExecution(_)
            | CompletionProjection::StopPolicy(_, _) => {
                operation_result::Value::NoContent(Empty {})
            }
            CompletionProjection::Selection => {
                let snapshot = self.queries.snapshot().await;
                let selection = self.selection(
                    snapshot.selected_session_id,
                    snapshot.selected_thread_id,
                    &snapshot.groups,
                )?;
                self.publish_upsert(
                    request_id,
                    operation_id,
                    StateEventKind::SelectionChanged,
                    ResourceKind::Selection,
                    selection.selection_id.clone(),
                    selection.revision,
                    resource_upsert::Resource::Selection(selection.clone()),
                )?;
                operation_result::Value::Selection(selection)
            }
            CompletionProjection::Evaluation {
                object: Some(object),
                ..
            } => {
                let decoded = super::debugger_reads::decode_variable_object(outcome)?;
                if decoded.object_name != object.name {
                    return Err(ApplicationError::backend(
                        "debugger returned an unexpected variable object name",
                    ));
                }
                // Leaf evaluations cannot be expanded, so retaining their roots
                // would exhaust the stop-scoped budget on watch/hover refreshes.
                let variable_id = if decoded.has_children {
                    Some(self.retain_evaluation_object(object).await?)
                } else {
                    self.ensure_frame_current(&object.frame).await?;
                    None
                };
                operation_result::Value::Evaluation(EvaluationResult {
                    expression: "<redacted>".to_string(),
                    value: decoded.value,
                    type_name: decoded.type_name,
                    variable_id,
                    address: decoded.address,
                    has_children: decoded.has_children,
                    child_count: decoded.child_count,
                    presentation_hint: decoded.presentation_hint,
                })
            }
            CompletionProjection::Evaluation { object: None, .. } => {
                let value = response_string(outcome, "value")
                    .ok_or_else(|| ApplicationError::backend("evaluation returned no value"))?;
                let type_name = response_string(outcome, "type");
                operation_result::Value::Evaluation(EvaluationResult {
                    expression: "<redacted>".to_string(),
                    value,
                    type_name,
                    variable_id: None,
                    address: None,
                    has_children: false,
                    child_count: None,
                    presentation_hint: None,
                })
            }
            CompletionProjection::VariableAssignment { variable_id, .. } => {
                let value = response_string(outcome, "value")
                    .ok_or_else(|| ApplicationError::backend("assignment returned no value"))?;
                operation_result::Value::VariableAssignment(VariableAssignmentResult {
                    variable_id,
                    value,
                })
            }
            CompletionProjection::CreatedBreakpoint => {
                let internal_id = response_string(outcome, "id")
                    .or_else(|| nested_response_string(outcome, "bkpt", "id"))
                    .and_then(|id| id.parse::<u64>().ok())
                    .ok_or_else(|| {
                        ApplicationError::backend(
                            "breakpoint creation returned no logical breakpoint identity",
                        )
                    })?;
                let breakpoint = self.project_breakpoint(internal_id)?;
                self.publish_breakpoint_upsert(request_id, operation_id, &breakpoint)?;
                operation_result::Value::Breakpoint(breakpoint)
            }
            CompletionProjection::UpdatedBreakpoint(internal_id) => {
                let breakpoint = self.project_breakpoint(internal_id)?;
                self.publish_breakpoint_upsert(request_id, operation_id, &breakpoint)?;
                operation_result::Value::Breakpoint(breakpoint)
            }
            CompletionProjection::DeletedBreakpoint {
                internal_id,
                public_id,
                context,
            } => {
                if self
                    .queries
                    .breakpoints()
                    .iter()
                    .any(|bp| bp.id == internal_id)
                {
                    let breakpoint = self.project_breakpoint(internal_id)?;
                    self.publish_breakpoint_upsert(request_id, operation_id, &breakpoint)?;
                    return Ok(OperationResult {
                        value: Some(operation_result::Value::Breakpoint(breakpoint)),
                    });
                }
                let revision = self
                    .resources
                    .bump(ResourceIdKind::Breakpoint, internal_id)?
                    .revision;
                self.journal.publish(StateChange {
                    request_id: Some(request_id.to_string()),
                    operation_id: Some(operation_id.to_string()),
                    kind: StateEventKind::ResourceDeleted,
                    resource_kind: ResourceKind::Breakpoint,
                    resource_id: public_id.clone(),
                    resource_revision: revision,
                    payload: state_event::Payload::Deleted(ResourceDeleted {
                        resource_kind: ResourceKind::Breakpoint as i32,
                        resource_id: public_id,
                        resource_revision: revision,
                    }),
                    extension_details: Vec::new(),
                    context,
                })?;
                operation_result::Value::NoContent(Empty {})
            }
            CompletionProjection::RawCommand { .. } => {
                operation_result::Value::RawCommand(raw_command_result(outcome))
            }
            CompletionProjection::DistributedBacktrace { max_frames } => {
                operation_result::Value::DistributedBacktrace(
                    self.distributed_backtrace_result(outcome, max_frames)
                        .await?,
                )
            }
        };
        Ok(OperationResult { value: Some(value) })
    }

    fn project_breakpoint(&self, internal_id: u64) -> Result<Breakpoint, ApplicationError> {
        let snapshot = self
            .queries
            .breakpoints()
            .into_iter()
            .find(|breakpoint| breakpoint.id == internal_id)
            .ok_or_else(|| ApplicationError::not_found("breakpoint"))?;
        self.projection().breakpoint(&snapshot)
    }

    fn publish_breakpoint_upsert(
        &self,
        request_id: &str,
        operation_id: &str,
        breakpoint: &Breakpoint,
    ) -> Result<(), ApplicationError> {
        self.publish_upsert(
            request_id,
            operation_id,
            StateEventKind::ResourceUpserted,
            ResourceKind::Breakpoint,
            breakpoint.breakpoint_id.clone(),
            breakpoint.revision,
            resource_upsert::Resource::Breakpoint(breakpoint.clone()),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn publish_upsert(
        &self,
        request_id: &str,
        operation_id: &str,
        event_kind: StateEventKind,
        resource_kind: ResourceKind,
        resource_id: String,
        revision: u64,
        resource: resource_upsert::Resource,
    ) -> Result<(), ApplicationError> {
        let context = StateEventContext::from_resource(&resource);
        self.journal.publish(StateChange {
            request_id: Some(request_id.to_string()),
            operation_id: Some(operation_id.to_string()),
            kind: event_kind,
            resource_kind,
            resource_id,
            resource_revision: revision,
            payload: state_event::Payload::Upsert(ResourceUpsert {
                resource: Some(resource),
            }),
            extension_details: Vec::new(),
            context,
        })?;
        Ok(())
    }

    fn publish_operation(&self, operation: &Operation) -> Result<(), ApplicationError> {
        // Another caller may cancel an extension between its store transition
        // and this publication. Never append an earlier revision after it.
        let _order = (operation.kind == OperationKind::ExtensionAction as i32).then(|| {
            self.extension_events
                .lock()
                .unwrap_or_else(|err| err.into_inner())
        });
        if operation.cancellable
            && self.operations.get(&operation.operation_id)?.revision != operation.revision
        {
            return Ok(());
        }
        let resource = resource_upsert::Resource::Operation(operation.clone());
        let mut context = StateEventContext::from_resource(&resource);
        let (session_ids, group_ids) = self.operations.target_context(&operation.operation_id)?;
        for session_id in session_ids {
            context.add_session(self.ids.encode(ResourceIdKind::Session, session_id)?);
        }
        for group_id in group_ids {
            context.add_group(self.ids.encode(ResourceIdKind::Group, group_id)?);
        }
        self.journal.publish(StateChange {
            request_id: Some(operation.request_id.clone()),
            operation_id: Some(operation.operation_id.clone()),
            kind: StateEventKind::OperationChanged,
            resource_kind: ResourceKind::Operation,
            resource_id: operation.operation_id.clone(),
            resource_revision: operation.revision,
            payload: state_event::Payload::Upsert(ResourceUpsert {
                resource: Some(resource),
            }),
            extension_details: Vec::new(),
            context,
        })?;
        Ok(())
    }

    fn success_outcomes(
        &self,
        admitted_session_ids: &[u64],
        outcome: &CommandOutcome,
    ) -> Vec<TargetOutcome> {
        let mut sessions = admitted_session_ids.iter().copied().collect::<HashSet<_>>();
        if let Some(response) = outcome.response_ref() {
            sessions.extend(
                response
                    .get_responses()
                    .iter()
                    .map(|response| response.get_sid())
                    .filter(|sid| *sid != 0),
            );
        }
        let mut sessions = sessions.into_iter().collect::<Vec<_>>();
        sessions.sort_unstable();
        self.successful_session_outcomes(&sessions)
    }

    fn successful_session_outcomes(&self, session_ids: &[u64]) -> Vec<TargetOutcome> {
        session_ids
            .iter()
            .filter_map(|sid| {
                self.session_target(*sid).ok().map(|target| TargetOutcome {
                    target: Some(target),
                    succeeded: true,
                    error: None,
                })
            })
            .collect()
    }

    pub(super) fn session_target(&self, sid: u64) -> Result<PublicTarget, ApplicationError> {
        Ok(PublicTarget {
            selector: Some(target::Selector::Session(SessionTarget {
                session_id: self.ids.encode(ResourceIdKind::Session, sid)?,
            })),
        })
    }

    async fn distributed_backtrace_result(
        &self,
        outcome: &CommandOutcome,
        max_frames: usize,
    ) -> Result<DistributedBacktraceResult, ApplicationError> {
        let stack = first_payload(outcome)
            .and_then(|payload| payload.as_map().get("stack"))
            .and_then(|value| match value {
                DebuggerValue::List(values) => Some(values),
                _ => None,
            })
            .ok_or_else(|| ApplicationError::backend("distributed backtrace returned no stack"))?;
        let truncated = stack.len() > max_frames;
        let mut frames = Vec::with_capacity(stack.len().min(max_frames));
        for (index, value) in stack.iter().take(max_frames).enumerate() {
            let DebuggerValue::Dict(frame) = value else {
                return Err(ApplicationError::backend(
                    "distributed backtrace returned a malformed frame",
                ));
            };
            let sid = dict_string(frame, "session")
                .and_then(|value| value.parse::<u64>().ok())
                .ok_or_else(|| ApplicationError::backend("distributed frame has no session"))?;
            let thread = dict_string(frame, "thread")
                .and_then(|value| value.parse::<u64>().ok())
                .ok_or_else(|| ApplicationError::backend("distributed frame has no thread"))?;
            let level = dict_string(frame, "level")
                .and_then(|value| value.parse::<u32>().ok())
                .unwrap_or(index as u32);
            let session_id = self.ids.encode(ResourceIdKind::Session, sid)?;
            let thread_id = self.ids.encode(ResourceIdKind::Thread, thread)?;
            let boundary = dict_string(frame, "boundary_frame").is_some();
            if boundary {
                frames.push(DistributedFrame {
                    index: index as u32,
                    session_id,
                    thread_id,
                    frame: None,
                    boundary: Some(DistributedBoundaryKind::Call as i32),
                    boundary_label: Some("distributed call boundary".to_string()),
                });
                continue;
            }
            let thread_view = self
                .queries
                .thread_by_id(thread)
                .await
                .ok_or_else(|| ApplicationError::not_found("thread"))?;
            if thread_view.status != "stopped" {
                return Err(ApplicationError::new(
                    DdbErrorCode::Expired,
                    "distributed frame owner is no longer stopped",
                )
                .retryable(true));
            }
            let frame_key = format!("{thread}:{}:{level}", thread_view.execution_revision);
            let location = source_location(frame);
            frames.push(DistributedFrame {
                index: index as u32,
                session_id,
                thread_id: thread_id.clone(),
                frame: Some(Frame {
                    frame_id: self.ids.encode(ResourceIdKind::Frame, frame_key)?,
                    thread_id,
                    level,
                    function_name: dict_string(frame, "func").map(str::to_string),
                    location,
                    module: dict_string(frame, "from").map(str::to_string),
                    synthetic: false,
                }),
                boundary: None,
                boundary_label: None,
            });
        }
        Ok(DistributedBacktraceResult {
            frames,
            truncated,
            truncation_reason: truncated.then(|| "max_frames limit reached".to_string()),
        })
    }

    pub(super) fn validate_preconditions(
        &self,
        preconditions: Option<&Preconditions>,
        resource: Option<(&str, u64)>,
    ) -> Result<(), ApplicationError> {
        let Some(preconditions) = preconditions else {
            return Ok(());
        };
        if preconditions
            .server_instance_id
            .as_deref()
            .is_some_and(|id| id != self.server_instance_id())
        {
            return Err(ApplicationError::new(
                DdbErrorCode::FailedPrecondition,
                "backend instance precondition does not match",
            ));
        }
        if let Some(expected) = preconditions.state_revision {
            let (_, current) = self.journal.checkpoint();
            if expected != current {
                return Err(ApplicationError::new(
                    DdbErrorCode::FailedPrecondition,
                    format!(
                        "state revision precondition does not match the current revision {current}"
                    ),
                ));
            }
        }
        if let Some(expected) = preconditions.resource_version.as_ref() {
            let Some((resource_id, revision)) = resource else {
                return Err(ApplicationError::invalid(
                    "preconditions.resource_version",
                    "is not applicable to this operation",
                ));
            };
            if expected.resource_id != resource_id || expected.revision != revision {
                return Err(ApplicationError::new(
                    DdbErrorCode::FailedPrecondition,
                    "resource version precondition does not match",
                ));
            }
        }
        Ok(())
    }

    fn decode_breakpoint_id(&self, public_id: &str) -> Result<u64, ApplicationError> {
        if public_id.trim().is_empty() {
            return Err(ApplicationError::invalid(
                "breakpoint_id",
                "must not be empty",
            ));
        }
        self.ids
            .decode(ResourceIdKind::Breakpoint, public_id)?
            .parse::<u64>()
            .map_err(|_| ApplicationError::not_found("breakpoint"))
    }

    fn finish_shutdown_operation(&self, operation_id: &str) {
        let Ok(running) = self.operations.mark_running(operation_id) else {
            return;
        };
        let _ = self.publish_operation(&running);
        let result = OperationResult {
            value: Some(operation_result::Value::NoContent(Empty {})),
        };
        let outcomes = running
            .target
            .as_ref()
            .and_then(|summary| summary.target.clone())
            .map(|target| TargetOutcome {
                target: Some(target),
                succeeded: true,
                error: None,
            })
            .into_iter()
            .collect();
        if let Ok(completed) =
            self.operations
                .complete(operation_id, Some(result), outcomes, None, None)
        {
            let _ = self.publish_operation(&completed);
        }
    }
}

fn fingerprint_without_context<M: Message + Clone>(
    request: &M,
    clear_context: impl FnOnce(&mut M),
) -> Vec<u8> {
    let mut canonical = request.clone();
    clear_context(&mut canonical);
    canonical.encode_to_vec()
}

fn extension_invocation_error(error: InvocationError) -> ApplicationError {
    match error {
        InvocationError::ExtensionNotFound => ApplicationError::not_found("extension"),
        InvocationError::ActionNotFound => ApplicationError::not_found("extension action"),
        InvocationError::InvalidPayload(reason) => ApplicationError::invalid("payload", reason),
        InvocationError::Provider(ProviderErrorKind::InvalidRequest) => {
            ApplicationError::invalid("payload", "extension provider rejected the request")
        }
        InvocationError::Provider(ProviderErrorKind::Unsupported) => ApplicationError::new(
            DdbErrorCode::Unsupported,
            "extension provider does not support the declared action",
        ),
        InvocationError::Provider(ProviderErrorKind::Unavailable) => ApplicationError::new(
            DdbErrorCode::Unavailable,
            "extension provider is unavailable",
        )
        .retryable(true),
        InvocationError::Provider(ProviderErrorKind::Failed)
        | InvocationError::InvalidResult(_) => ApplicationError::backend("extension action failed"),
    }
}

fn require_nonempty_bounded(
    field: &'static str,
    value: &str,
    max_bytes: usize,
) -> Result<(), ApplicationError> {
    if value.trim().is_empty() {
        return Err(ApplicationError::invalid(field, "must not be empty"));
    }
    if value.len() > max_bytes {
        return Err(ApplicationError::invalid(
            field,
            format!("must not exceed {max_bytes} UTF-8 bytes"),
        ));
    }
    Ok(())
}

fn debugger_setting_command(
    request: &ConfigureDebuggerRequest,
    backend: &DebuggerBackendKind,
) -> Result<String, ApplicationError> {
    if matches!(
        backend,
        DebuggerBackendKind::Unknown | DebuggerBackendKind::Adapter
    ) {
        return Err(ApplicationError::new(
            DdbErrorCode::Unsupported,
            "debugger settings are unsupported by this backend",
        ));
    }
    match request
        .setting
        .as_ref()
        .ok_or_else(|| ApplicationError::invalid("setting", "is required"))?
    {
        configure_debugger_request::Setting::StopPolicy(_) => Err(ApplicationError::invalid(
            "setting",
            "stop policy is a backend setting",
        )),
        configure_debugger_request::Setting::EnablePrettyPrinting(_) => {
            Ok("-enable-pretty-printing".to_string())
        }
        configure_debugger_request::Setting::SourceMapping(mapping) => {
            for (field, value) in [
                ("source_mapping.from", &mapping.from),
                ("source_mapping.to", &mapping.to),
            ] {
                require_nonempty_bounded(field, value, 4_096)?;
                if value.chars().any(char::is_control) {
                    return Err(ApplicationError::invalid(
                        field,
                        "must not contain control characters",
                    ));
                }
            }
            let prefix = if matches!(backend, DebuggerBackendKind::Lldb) {
                "settings append target.source-map"
            } else {
                "set substitute-path"
            };
            raw_command_text(
                RawCommandDialect::BackendNative,
                backend,
                &format!("{prefix} {} {}", quote(&mapping.from), quote(&mapping.to)),
            )
        }
    }
}

fn raw_command_text(
    dialect: RawCommandDialect,
    backend: &DebuggerBackendKind,
    command: &str,
) -> Result<String, ApplicationError> {
    match dialect {
        RawCommandDialect::GdbMi => return Ok(command.to_owned()),
        RawCommandDialect::BackendNative
            if matches!(
                backend,
                DebuggerBackendKind::Gdb | DebuggerBackendKind::Lldb | DebuggerBackendKind::Mock
            ) => {}
        RawCommandDialect::GdbCli
            if matches!(
                backend,
                DebuggerBackendKind::Gdb | DebuggerBackendKind::Mock
            ) => {}
        RawCommandDialect::LldbCli if matches!(backend, DebuggerBackendKind::Lldb) => {}
        RawCommandDialect::Unspecified => {
            return Err(ApplicationError::invalid(
                "dialect",
                "a command dialect is required",
            ))
        }
        _ => {
            return Err(ApplicationError::new(
                DdbErrorCode::Unsupported,
                "command dialect does not match the configured debugger",
            ))
        }
    }
    Ok(format!("-interpreter-exec console {}", quote(command)))
}

fn execution_command(request: &ExecuteRequest) -> Result<String, ApplicationError> {
    let action = ExecutionAction::try_from(request.action).map_err(|_| {
        ApplicationError::invalid(
            "action",
            format!("unknown execution action {}", request.action),
        )
    })?;
    match action {
        ExecutionAction::Continue => no_execution_argument(
            request,
            crate::debugger::operations::Motion::Continue.command(),
        ),
        ExecutionAction::Interrupt => no_execution_argument(
            request,
            crate::debugger::operations::Motion::Pause.command(),
        ),
        ExecutionAction::Next => {
            no_execution_argument(request, crate::debugger::operations::Motion::Next.command())
        }
        ExecutionAction::StepIn => no_execution_argument(
            request,
            crate::debugger::operations::Motion::StepIn.command(),
        ),
        ExecutionAction::StepOut => no_execution_argument(
            request,
            crate::debugger::operations::Motion::StepOut.command(),
        ),
        ExecutionAction::Jump => {
            if request.signal_name.is_some() {
                return Err(ApplicationError::invalid(
                    "signal_name",
                    "is valid only for SIGNAL",
                ));
            }
            let location = request.jump_location.as_ref().ok_or_else(|| {
                ApplicationError::invalid("jump_location", "is required for JUMP")
            })?;
            Ok(format!("-exec-jump {}", quote(&jump_location(location)?)))
        }
        ExecutionAction::Signal => {
            if request.jump_location.is_some() {
                return Err(ApplicationError::invalid(
                    "jump_location",
                    "is valid only for JUMP",
                ));
            }
            let signal = request.signal_name.as_deref().ok_or_else(|| {
                ApplicationError::invalid("signal_name", "is required for SIGNAL")
            })?;
            require_nonempty_bounded("signal_name", signal, MAX_SIGNAL_BYTES)?;
            Ok(format!("-send-signal {}", quote(signal)))
        }
        ExecutionAction::ReverseContinue
        | ExecutionAction::ReverseNext
        | ExecutionAction::ReverseStepIn => Err(ApplicationError::new(
            DdbErrorCode::Unsupported,
            "reverse execution is not supported by the configured command service",
        )
        .requiring("execution.reverse")),
        ExecutionAction::Unspecified => Err(ApplicationError::invalid(
            "action",
            "UNSPECIFIED is not an execution action",
        )),
    }
}

fn validate_execution_target(action: i32, target: &CommandTarget) -> Result<(), ApplicationError> {
    let action = ExecutionAction::try_from(action).map_err(|_| {
        ApplicationError::invalid("action", format!("unknown execution action {action}"))
    })?;
    match action {
        ExecutionAction::Next | ExecutionAction::StepIn | ExecutionAction::StepOut
            if !matches!(target, CommandTarget::Thread(_)) =>
        {
            Err(ApplicationError::invalid(
                "target",
                "step, next, and step-out actions require a thread target",
            ))
        }
        ExecutionAction::Jump | ExecutionAction::Signal
            if !matches!(target, CommandTarget::Thread(_) | CommandTarget::Session(_)) =>
        {
            Err(ApplicationError::invalid(
                "target",
                "jump and signal actions require a thread or session target",
            ))
        }
        ExecutionAction::Continue
        | ExecutionAction::Interrupt
        | ExecutionAction::Next
        | ExecutionAction::StepIn
        | ExecutionAction::StepOut
        | ExecutionAction::Jump
        | ExecutionAction::Signal => Ok(()),
        ExecutionAction::ReverseContinue
        | ExecutionAction::ReverseNext
        | ExecutionAction::ReverseStepIn
        | ExecutionAction::Unspecified => Ok(()),
    }
}

fn validate_raw_command_target(
    command: &ParsedInputCmd,
    target: &CommandTarget,
) -> Result<(), ApplicationError> {
    fn is_breakpoint_scope(target: &CommandTarget) -> bool {
        match target {
            CommandTarget::Session(_) | CommandTarget::Group(_) => true,
            CommandTarget::Multiple(targets) => {
                !targets.is_empty() && targets.iter().all(is_breakpoint_scope)
            }
            _ => false,
        }
    }

    if command.prefix == "-break-insert" && !is_breakpoint_scope(target) {
        return Err(ApplicationError::invalid(
            "target",
            "DDB/MI break-insert requires a session, group, or multiple target containing only sessions and groups",
        ));
    }
    Ok(())
}

fn no_execution_argument(
    request: &ExecuteRequest,
    command: &'static str,
) -> Result<String, ApplicationError> {
    if request.jump_location.is_some() || request.signal_name.is_some() {
        Err(ApplicationError::invalid(
            "jump_location",
            "jump_location and signal_name are action-specific",
        ))
    } else {
        Ok(command.to_string())
    }
}

fn public_target_group_ids(
    target: &PublicTarget,
    ids: &super::OpaqueIdRegistry,
) -> Result<Vec<u64>, ApplicationError> {
    fn collect(
        target: &PublicTarget,
        ids: &super::OpaqueIdRegistry,
        groups: &mut HashSet<u64>,
    ) -> Result<(), ApplicationError> {
        match target.selector.as_ref() {
            Some(target::Selector::Group(group)) => {
                let internal = ids
                    .decode(ResourceIdKind::Group, &group.group_id)?
                    .parse::<u64>()
                    .map_err(|_| ApplicationError::not_found("group"))?;
                groups.insert(internal);
            }
            Some(target::Selector::Multiple(multiple)) => {
                for target in &multiple.targets {
                    collect(target, ids, groups)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    let mut groups = HashSet::new();
    collect(target, ids, &mut groups)?;
    let mut groups = groups.into_iter().collect::<Vec<_>>();
    groups.sort_unstable();
    Ok(groups)
}

fn jump_location(location: &SourceLocation) -> Result<String, ApplicationError> {
    if location.column != 0 {
        return Err(ApplicationError::new(
            DdbErrorCode::Unsupported,
            "column-specific jump locations are not supported",
        )
        .requiring("execution.jump.column"));
    }
    if let Some(address) = location.address.as_deref() {
        require_nonempty_bounded("jump_location.address", address, MAX_COMMAND_BYTES)?;
        return Ok(address.to_string());
    }
    if let Some(path) = location.path.as_deref() {
        require_nonempty_bounded("jump_location.path", path, MAX_COMMAND_BYTES)?;
        if location.line == 0 {
            return Err(ApplicationError::invalid(
                "jump_location.line",
                "must be greater than zero with a path",
            ));
        }
        return Ok(format!("{path}:{}", location.line));
    }
    if let Some(function) = location.function_name.as_deref() {
        require_nonempty_bounded("jump_location.function_name", function, MAX_COMMAND_BYTES)?;
        return Ok(function.to_string());
    }
    Err(ApplicationError::invalid(
        "jump_location",
        "must contain an address, path and line, or function name",
    ))
}

fn breakpoint_definition(
    spec: &BreakpointSpec,
) -> Result<(BkptLoc, BreakpointProperties), ApplicationError> {
    if let Some(message) = &spec.log_message {
        crate::cmd_flow::logpoint_template::Template::parse(message)
            .map_err(|error| ApplicationError::invalid("breakpoint.log_message", error))?;
    }
    if let Some(condition) = spec.condition.as_deref() {
        require_nonempty_bounded("breakpoint.condition", condition, MAX_COMMAND_BYTES)?;
    }
    let location = match spec.location.as_ref() {
        Some(breakpoint_spec::Location::Source(source)) => {
            require_nonempty_bounded(
                "breakpoint.location.source.source",
                &source.source,
                MAX_COMMAND_BYTES,
            )?;
            if source.line == 0 {
                return Err(ApplicationError::invalid(
                    "breakpoint.location.source.line",
                    "must be greater than zero",
                ));
            }
            if source.column != 0 {
                return Err(ApplicationError::new(
                    DdbErrorCode::Unsupported,
                    "column-specific source breakpoints are not supported",
                )
                .requiring("breakpoints.source.column"));
            }
            BkptLoc::new(&source.source, u64::from(source.line))
        }
        Some(breakpoint_spec::Location::Function(function)) => {
            require_nonempty_bounded(
                "breakpoint.location.function.function_name",
                &function.function_name,
                MAX_COMMAND_BYTES,
            )?;
            BkptLoc::function(&function.function_name)
        }
        Some(breakpoint_spec::Location::Address(_)) => {
            return Err(ApplicationError::new(
                DdbErrorCode::Unsupported,
                "address breakpoints are not currently supported",
            )
            .requiring("breakpoints.address"))
        }
        None => {
            return Err(ApplicationError::invalid(
                "breakpoint.location",
                "is required",
            ))
        }
    };
    Ok((
        location,
        BreakpointProperties {
            enabled: spec.enabled.unwrap_or(true),
            condition: spec.condition.clone(),
            temporary: spec.temporary,
            hardware: spec.hardware,
            ignore_count: spec.ignore_count,
            log_message: spec.log_message.clone(),
        },
    ))
}

fn quote(value: &str) -> String {
    serde_json::to_string(value).expect("serializing a string cannot fail")
}

fn first_payload(outcome: &CommandOutcome) -> Option<&Dict> {
    outcome
        .response_ref()?
        .get_responses()
        .iter()
        .find_map(|response| response.get_payload())
}

fn response_string(outcome: &CommandOutcome, key: &str) -> Option<String> {
    first_payload(outcome)
        .and_then(|payload| dict_string(payload, key))
        .map(str::to_string)
}

fn nested_response_string(outcome: &CommandOutcome, outer: &str, inner: &str) -> Option<String> {
    let payload = first_payload(outcome)?;
    let DebuggerValue::Dict(nested) = payload.as_map().get(outer)? else {
        return None;
    };
    dict_string(nested, inner).map(str::to_string)
}

fn dict_string<'a>(dict: &'a Dict, key: &str) -> Option<&'a str> {
    match dict.as_map().get(key)? {
        DebuggerValue::String(value) => Some(value),
        _ => None,
    }
}

fn source_location(frame: &Dict) -> Option<SourceLocation> {
    let path = dict_string(frame, "fullname")
        .or_else(|| dict_string(frame, "file"))
        .map(str::to_string);
    let line = dict_string(frame, "line")
        .and_then(|line| line.parse::<u32>().ok())
        .unwrap_or(0);
    let address = dict_string(frame, "addr").map(str::to_string);
    (path.is_some() || address.is_some()).then(|| SourceLocation {
        source_reference: None,
        path,
        line,
        column: 0,
        address,
        function_name: dict_string(frame, "func").map(str::to_string),
    })
}

fn raw_command_result(outcome: &CommandOutcome) -> RawCommandResult {
    let text = outcome.response_ref().and_then(|response| {
        let joined = response
            .get_responses()
            .iter()
            .map(|response| response.get_message().as_str())
            .collect::<Vec<_>>()
            .join("\n");
        (!joined.is_empty()).then_some(joined)
    });
    let mut nodes = 0;
    let value = first_payload(outcome).and_then(|payload| dynamic_dict(payload, 0, &mut nodes));
    let mut result = RawCommandResult {
        value,
        text,
        truncated: false,
    };
    if result.encoded_len() > MAX_RETAINED_RESULT_BYTES {
        result = RawCommandResult {
            value: None,
            text: None,
            truncated: true,
        };
    }
    result
}

fn basic_retained_partial_result(
    projection: &CompletionProjection,
    report: &CommandFanoutReport,
) -> Option<OperationResult> {
    let outcome = CommandOutcome::silent(report.completion().clone());
    let value = match projection {
        CompletionProjection::NoContent
        | CompletionProjection::Execution(_)
        | CompletionProjection::AutomaticExecution(_)
        | CompletionProjection::StopPolicy(_, _) => operation_result::Value::NoContent(Empty {}),
        CompletionProjection::RawCommand { .. } => {
            operation_result::Value::RawCommand(raw_command_result(&outcome))
        }
        CompletionProjection::Selection
        | CompletionProjection::Evaluation { .. }
        | CompletionProjection::VariableAssignment { .. }
        | CompletionProjection::CreatedBreakpoint
        | CompletionProjection::UpdatedBreakpoint(_)
        | CompletionProjection::DeletedBreakpoint { .. }
        | CompletionProjection::DistributedBacktrace { .. } => return None,
    };
    Some(OperationResult { value: Some(value) })
}

fn missing_target_completion_report(
    admitted_session_ids: &[u64],
    outcome: &CommandOutcome,
) -> Option<CommandFanoutReport> {
    let completion = outcome.response_ref()?;
    let completed_sessions = completion
        .get_responses()
        .iter()
        .map(|response| response.get_sid())
        .filter(|sid| *sid != 0)
        .collect::<HashSet<_>>();
    if completed_sessions.is_empty() {
        return None;
    }
    let failures = admitted_session_ids
        .iter()
        .copied()
        .filter(|sid| !completed_sessions.contains(sid))
        .map(|sid| SessionCommandFailure::new(sid, SessionCommandFailureKind::ExecutionFailed))
        .collect::<Vec<_>>();
    (!failures.is_empty()).then(|| {
        CommandFanoutReport::new(
            completion.get_external_token(),
            completion.get_responses().clone(),
            failures,
        )
    })
}

const EVALUATION_UNAVAILABLE: &str = "Cannot evaluate this expression in the selected frame";

fn command_target_error(
    kind: SessionCommandFailureKind,
    projection: &CompletionProjection,
) -> ApplicationError {
    match kind {
        SessionCommandFailureKind::StaleExecution => ApplicationError::new(
            DdbErrorCode::FailedPrecondition,
            "execution stop was superseded or already consumed",
        ),
        SessionCommandFailureKind::AdmissionTimeout
        | SessionCommandFailureKind::ResponseTimeout => ApplicationError::new(
            DdbErrorCode::DeadlineExceeded,
            "debugger command timed out for target",
        ),
        SessionCommandFailureKind::AdmissionRejected => ApplicationError::new(
            DdbErrorCode::Unavailable,
            "debugger session was unavailable for command admission",
        ),
        // Missing locals, optimized-out values and invalid expressions are
        // evaluation failures, not failures to control the target. Keep the
        // failed operation and avoid guessing which expression error occurred.
        SessionCommandFailureKind::DebuggerRejected
            if matches!(projection, CompletionProjection::Evaluation { .. }) =>
        {
            ApplicationError::backend(EVALUATION_UNAVAILABLE)
        }
        SessionCommandFailureKind::DebuggerRejected => ApplicationError::new(
            DdbErrorCode::BackendFailed,
            "debugger rejected command for target",
        ),
        SessionCommandFailureKind::ResponseFailed | SessionCommandFailureKind::ExecutionFailed => {
            ApplicationError::new(
                DdbErrorCode::BackendFailed,
                "debugger command failed for target",
            )
        }
    }
}

#[test]
fn evaluation_rejection_has_context_without_masking_command_failures() {
    let evaluation = CompletionProjection::Evaluation {
        frame: None,
        object: None,
        dispatch_guard: None,
    };
    let rejected = command_target_error(SessionCommandFailureKind::DebuggerRejected, &evaluation);
    assert_eq!(rejected.code(), DdbErrorCode::BackendFailed);
    assert_eq!(rejected.to_string(), EVALUATION_UNAVAILABLE);
    for kind in [
        SessionCommandFailureKind::AdmissionTimeout,
        SessionCommandFailureKind::ResponseTimeout,
        SessionCommandFailureKind::AdmissionRejected,
        SessionCommandFailureKind::ResponseFailed,
        SessionCommandFailureKind::ExecutionFailed,
    ] {
        let actual = command_target_error(kind, &evaluation);
        let control = command_target_error(kind, &CompletionProjection::NoContent);
        assert_eq!(actual.code(), control.code());
        assert_eq!(actual.to_string(), control.to_string());
        assert_ne!(actual.to_string(), EVALUATION_UNAVAILABLE);
    }
    let control = command_target_error(
        SessionCommandFailureKind::DebuggerRejected,
        &CompletionProjection::RawCommand { frame: None },
    );
    assert_eq!(control.to_string(), "debugger rejected command for target");
}

fn dynamic_dict(dict: &Dict, depth: usize, nodes: &mut usize) -> Option<DynamicValue> {
    if depth > 32 || *nodes >= MAX_DYNAMIC_NODES {
        return None;
    }
    *nodes += 1;
    let mut fields = std::collections::HashMap::new();
    for (key, value) in dict.as_map() {
        fields.insert(key.clone(), dynamic_value(value, depth + 1, nodes)?);
    }
    Some(DynamicValue {
        kind: Some(dynamic_value::Kind::ObjectValue(DynamicObject { fields })),
    })
}

fn dynamic_value(value: &DebuggerValue, depth: usize, nodes: &mut usize) -> Option<DynamicValue> {
    if depth > 32 || *nodes >= MAX_DYNAMIC_NODES {
        return None;
    }
    *nodes += 1;
    let kind = match value {
        DebuggerValue::String(value) => dynamic_value::Kind::StringValue(value.clone()),
        DebuggerValue::List(values) => dynamic_value::Kind::ListValue(DynamicList {
            values: values
                .iter()
                .map(|value| dynamic_value(value, depth + 1, nodes))
                .collect::<Option<Vec<_>>>()?,
        }),
        DebuggerValue::Dict(dict) => {
            let mut fields = std::collections::HashMap::new();
            for (key, value) in dict.as_map() {
                fields.insert(key.clone(), dynamic_value(value, depth + 1, nodes)?);
            }
            dynamic_value::Kind::ObjectValue(DynamicObject { fields })
        }
    };
    Some(DynamicValue { kind: Some(kind) })
}

#[cfg(test)]
mod tests {
    use crate::cmd_flow::{FinishedCmd, ParsedSessionResponse};

    use super::*;

    #[test]
    fn deletion_scope_distinguishes_group_rules_from_independent_sessions() {
        use crate::state::{GroupId, RuntimeModel, SubBkptSpec};
        let model = RuntimeModel::new();
        let breakpoint = model
            .insert_breakpoint(
                BkptLoc::new("main.rs", 10),
                BreakpointProperties::default(),
                vec![
                    SubBkptSpec::Session {
                        sid: 1,
                        local_id: 11,
                    },
                    SubBkptSpec::Session {
                        sid: 2,
                        local_id: 22,
                    },
                    SubBkptSpec::Group {
                        group_id: GroupId::new(7),
                        locals: vec![(3, 33)],
                    },
                ],
            )
            .unwrap();
        let snapshot = BreakpointSnapshot::from(&breakpoint);
        let one = deletion_rule_ids(&snapshot, &CommandTarget::Session(1)).unwrap();
        let group = deletion_rule_ids(&snapshot, &CommandTarget::Group(GroupId::new(7))).unwrap();
        assert_eq!(one.len(), 1);
        assert_eq!(group.len(), 1);
        assert_ne!(one, group);
        assert!(deletion_rule_ids(&snapshot, &CommandTarget::Session(3)).is_err());
        assert!(deletion_rule_ids(&snapshot, &CommandTarget::Group(GroupId::new(8))).is_err());
        assert_eq!(
            deletion_rule_ids(
                &snapshot,
                &CommandTarget::Multiple(vec![
                    CommandTarget::Session(1),
                    CommandTarget::Group(GroupId::new(7)),
                ])
            )
            .unwrap()
            .len(),
            2
        );
        assert_eq!(
            deletion_rule_ids(&snapshot, &CommandTarget::Broadcast)
                .unwrap()
                .len(),
            3
        );
    }

    #[test]
    fn missing_concrete_completion_becomes_a_target_failure() {
        let outcome = CommandOutcome::silent(FinishedCmd::new(
            Some(51),
            7,
            vec![ParsedSessionResponse::new(7, "done".to_string(), None)],
        ));

        let report = missing_target_completion_report(&[7, 8], &outcome)
            .expect("the missing admitted session must not be treated as success");
        assert_eq!(report.completion().get_external_token(), Some(51));
        assert_eq!(report.completion().get_responses().len(), 1);
        assert_eq!(
            report.failures(),
            &[SessionCommandFailure::new(
                8,
                SessionCommandFailureKind::ExecutionFailed
            )]
        );
    }

    #[test]
    fn exact_concrete_completions_need_no_synthetic_failure() {
        let outcome = CommandOutcome::silent(FinishedCmd::new(
            None,
            7,
            vec![
                ParsedSessionResponse::new(7, "done".to_string(), None),
                ParsedSessionResponse::new(8, "done".to_string(), None),
            ],
        ));

        assert!(missing_target_completion_report(&[7, 8], &outcome).is_none());
    }

    #[test]
    fn raw_breakpoint_insert_requires_a_breakpoint_scope() {
        let command: ParsedInputCmd = "-break-insert /tmp/main.rs:7".try_into().unwrap();

        assert!(validate_raw_command_target(&command, &CommandTarget::Session(3)).is_ok());
        assert!(validate_raw_command_target(
            &command,
            &CommandTarget::Multiple(vec![
                CommandTarget::Session(3),
                CommandTarget::Group(crate::state::GroupId::new(4)),
            ]),
        )
        .is_ok());
        assert!(validate_raw_command_target(
            &command,
            &CommandTarget::Thread(crate::state::GlobalThreadId::new(9)),
        )
        .is_err());
    }
}
#[test]
fn typed_execution_defaults_to_ddb_history_recording() {
    for (action, expected) in [
        (ExecutionAction::Continue, "-record-time-and-continue"),
        (ExecutionAction::Next, "-record-time-and-next"),
        (ExecutionAction::StepIn, "-record-time-and-step"),
        (ExecutionAction::StepOut, "-record-time-and-finish"),
    ] {
        let request = ExecuteRequest {
            action: action as i32,
            ..Default::default()
        };
        assert_eq!(execution_command(&request).unwrap(), expected);
    }
    let interrupt = ExecuteRequest {
        action: ExecutionAction::Interrupt as i32,
        ..Default::default()
    };
    assert_eq!(execution_command(&interrupt).unwrap(), "-exec-interrupt");
}

#[test]
fn lldb_source_mapping_uses_settings_append_without_an_option_separator() {
    let request = ConfigureDebuggerRequest {
        setting: Some(configure_debugger_request::Setting::SourceMapping(
            ddb_api_types::v2::SourcePathMapping {
                from: "/build with spaces".into(),
                to: "/source with spaces".into(),
            },
        )),
        ..Default::default()
    };
    let command = debugger_setting_command(&request, &DebuggerBackendKind::Lldb).unwrap();
    let encoded = command.strip_prefix("-interpreter-exec console ").unwrap();
    assert_eq!(
        serde_json::from_str::<String>(encoded).unwrap(),
        "settings append target.source-map \"/build with spaces\" \"/source with spaces\""
    );
}

#[test]
fn native_console_preserves_text_and_rejects_other_backend_dialects() {
    let command = "set variable message = \"hello world\"";
    let native = raw_command_text(
        RawCommandDialect::BackendNative,
        &DebuggerBackendKind::Gdb,
        command,
    )
    .unwrap();
    let encoded = native.strip_prefix("-interpreter-exec console ").unwrap();
    assert_eq!(serde_json::from_str::<String>(encoded).unwrap(), command);
    assert_eq!(
        raw_command_text(
            RawCommandDialect::GdbCli,
            &DebuggerBackendKind::Gdb,
            command
        )
        .unwrap(),
        native
    );
    assert!(raw_command_text(
        RawCommandDialect::LldbCli,
        &DebuggerBackendKind::Gdb,
        command
    )
    .is_err());
    assert!(raw_command_text(
        RawCommandDialect::GdbCli,
        &DebuggerBackendKind::Lldb,
        command
    )
    .is_err());
    assert_eq!(
        raw_command_text(
            RawCommandDialect::GdbMi,
            &DebuggerBackendKind::Gdb,
            "-thread-info"
        )
        .unwrap(),
        "-thread-info"
    );
}
