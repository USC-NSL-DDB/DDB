use std::{fmt, sync::Arc};

use anyhow::{anyhow, bail, Result};
use futures::future::join_all;
use tracing::debug;

use crate::{
    common::Config,
    debugger::{DebuggerBackend, DebuggerSignal},
    feature::proclet_restore::ProcletRestorationMgr,
    state::{GlobalThreadId, LocalThreadId, RuntimeModel, ThreadContext},
};

use super::{
    api::CommandExecutor,
    decoder::Payload,
    input::{CommandMetadata, DispatchGuard, ParsedInputCmd, PrerequisiteGuard},
    router::{
        CommandFanoutError, CommandFanoutReport, SessionCommandFailure, SessionCommandFailureKind,
        Target,
    },
    transaction::{SessionTransaction, TransactionCoordinator},
    CommandOutcome, FinishedCmd, ParsedSessionResponse, Presentation,
};

// MI completion confirms delivery only. Keep admission failures and check
// each accepted target independently, with one concurrent stop deadline.
async fn confirm_interrupts(
    model: &RuntimeModel,
    result: Result<FinishedCmd>,
) -> Result<FinishedCmd> {
    let (completion, mut failures) = match result {
        Ok(reply) => (reply, Vec::new()),
        Err(error) => {
            let fanout = error.downcast::<CommandFanoutError>()?;
            (
                fanout.report().completion().clone(),
                fanout.report().failures().to_vec(),
            )
        }
    };
    let mut confirmed = Vec::new();
    let checks = completion.get_responses().iter().map(|reply| async move {
        let sid = reply.get_sid();
        if reply.get_message() == "error" {
            return Err(SessionCommandFailure::new(
                sid,
                SessionCommandFailureKind::DebuggerRejected,
            ));
        }
        super::transaction::wait_for_stop(model, sid)
            .await
            .map_err(|e| {
                let kind = if e.is::<tokio::time::error::Elapsed>() {
                    SessionCommandFailureKind::ResponseTimeout
                } else {
                    SessionCommandFailureKind::ExecutionFailed
                };
                SessionCommandFailure::new(sid, kind)
            })?;
        Ok(reply.clone())
    });
    for checked in join_all(checks).await {
        match checked {
            Ok(reply) => confirmed.push(reply),
            Err(error) => failures.push(error),
        }
    }
    CommandFanoutReport::new(completion.get_external_token(), confirmed, failures).into_result()
}

pub(crate) struct ExecutionService {
    model: Arc<RuntimeModel>,
    config: Arc<Config>,
    proclet_restoration: Arc<ProcletRestorationMgr>,
    executor: CommandExecutor,
    transactions: TransactionCoordinator,
    backend: Arc<dyn DebuggerBackend>,
}

impl ExecutionService {
    pub(crate) fn new(
        model: Arc<RuntimeModel>,
        config: Arc<Config>,
        proclet_restoration: Arc<ProcletRestorationMgr>,
        executor: CommandExecutor,
        transactions: TransactionCoordinator,
        backend: Arc<dyn DebuggerBackend>,
    ) -> Self {
        Self {
            model,
            config,
            proclet_restoration,
            executor,
            transactions,
            backend,
        }
    }

    pub(crate) async fn continue_command(&self, command: ParsedInputCmd) -> Result<CommandOutcome> {
        if self.config.conf.support_migration {
            if command.metadata.dispatch_guard.is_some() {
                self.proclet_restoration
                    .reset_guarded(&command.metadata, &self.transactions)
                    .await?;
            } else {
                self.proclet_restoration.reset().await;
            }
        }

        let external_token = command.external_token;
        let sessions = self.executor.resolve_session_ids(&command.target)?;
        let continuations = sessions.into_iter().map(|session_id| {
            let command = command.clone();
            async move { (session_id, self.continue_session(command, session_id).await) }
        });
        let mut responses = Vec::<ParsedSessionResponse>::new();
        let mut failures = Vec::<SessionCommandFailure>::new();
        for (session_id, result) in join_all(continuations).await {
            match result {
                Ok(response) => responses.extend(response.get_responses().iter().cloned()),
                Err(error) => {
                    if let Some(fanout) = error.downcast_ref::<CommandFanoutError>() {
                        responses
                            .extend(fanout.report().completion().get_responses().iter().cloned());
                        failures.extend_from_slice(fanout.report().failures());
                    } else {
                        failures.push(SessionCommandFailure::new(
                            session_id,
                            SessionCommandFailureKind::ExecutionFailed,
                        ));
                    }
                }
            }
        }
        let response =
            CommandFanoutReport::new(external_token, responses, failures).into_result()?;
        Ok(CommandOutcome::response(response, Presentation::Unit))
    }

    pub(crate) async fn interrupt(&self, command: ParsedInputCmd) -> Result<CommandOutcome> {
        let command = command.with_prefix("-exec-interrupt-if-running");
        let response =
            confirm_interrupts(&self.model, self.executor.execute_parsed(command).await).await?;
        Ok(CommandOutcome::response(response, Presentation::Plain))
    }

    pub(crate) async fn next(&self, command: ParsedInputCmd) -> Result<CommandOutcome> {
        self.thread_command(command, "exec-next").await
    }

    pub(crate) async fn step(&self, command: ParsedInputCmd) -> Result<CommandOutcome> {
        self.thread_command(command, "exec-step").await
    }

    pub(crate) async fn finish(&self, command: ParsedInputCmd) -> Result<CommandOutcome> {
        self.thread_command(command, "exec-finish").await
    }

    pub(crate) async fn jump(&self, command: ParsedInputCmd) -> Result<CommandOutcome> {
        if !matches!(command.target, Target::Thread(_) | Target::Session(_)) {
            bail!("exec-jump command should specify a thread or session");
        }
        let response = self.executor.execute_parsed(command).await?;
        Ok(CommandOutcome::response(response, Presentation::Plain))
    }

    pub(crate) async fn send_signal(&self, command: ParsedInputCmd) -> Result<CommandOutcome> {
        let signal = signal_argument(&command.args)?;
        let session_id = match command.target {
            Target::Session(session_id) => session_id,
            Target::Thread(thread) => self.thread_session(thread)?,
            _ => bail!("-send-signal command should specify a thread or session"),
        };

        let signal_command = self.backend.signal_command(&signal)?;
        let transaction = self.transactions.begin(session_id).await?;
        let mut response = self
            .executor
            .execute_exclusive(
                &self.backend.interrupt_command(),
                Target::Session(session_id),
                transaction.lease(),
            )
            .await?;
        // A rejected interrupt must not be followed by a command requiring a stop.
        if response
            .get_responses()
            .iter()
            .all(|reply| reply.get_message() != "error")
        {
            transaction.wait_for_all_threads_stopped().await?;
            self.restore_custom_context(session_id, &transaction, None)
                .await?;
            response = self
                .executor
                .execute_exclusive(
                    &signal_command,
                    Target::Session(session_id),
                    transaction.lease(),
                )
                .await?;
        }
        if let Some(token) = command.external_token {
            response.set_external_token(token);
        }
        debug!("-send-signal command completed: {}", signal_command);
        Ok(CommandOutcome::silent(response))
    }

    pub(crate) async fn list_signals(&self, command: ParsedInputCmd) -> Result<CommandOutcome> {
        if !command.args.trim().is_empty() {
            bail!(
                "-list-signals command needs no argument. raw: {}",
                command.args
            );
        }
        let Target::Session(session_id) = command.target else {
            bail!("-list-signals command should specify a session");
        };

        let debugger_command = format!(
            "{}-list-signals",
            command
                .external_token
                .map(|token| token.to_string())
                .unwrap_or_default()
        );
        let response = self
            .executor
            .execute(&debugger_command, Target::Session(session_id))
            .await?;
        debug!("-list-signals command completed: {}", debugger_command);
        Ok(CommandOutcome::response(response, Presentation::Plain))
    }

    async fn continue_session(
        &self,
        command: ParsedInputCmd,
        session_id: u64,
    ) -> Result<FinishedCmd> {
        let transaction = self
            .transactions
            .begin(session_id)
            .await
            .map_err(|error| anyhow!(error.to_string()))?;
        // Continue is idempotent for a known-running session. Broadcasts often
        // mix running peers with newly attached or breakpoint-stopped targets.
        // Check under the lease so queued execution commands cannot both resume
        // the same process. Unknown/empty state still goes through the backend.
        if command.metadata.dispatch_guard.is_none()
            && transaction
                .session_snapshot()
                .await
                .is_some_and(|snapshot| snapshot.all_threads_running && !snapshot.in_custom_context)
        {
            return Ok(FinishedCmd::new(
                command.external_token,
                session_id,
                vec![ParsedSessionResponse::new(
                    session_id,
                    "running".into(),
                    None,
                )],
            ));
        }
        self.restore_custom_context(session_id, &transaction, Some(&command.metadata))
            .await?;

        let execution_target = match command.target {
            Target::Thread(thread_id) => Target::Thread(thread_id),
            _ => Target::Session(session_id),
        };
        let response = self
            .executor
            .execute_parsed_exclusive(command, execution_target, transaction.lease())
            .await?;
        // Running/stopped events own execution state. A fast breakpoint can
        // precede this acknowledgment; synthesizing Running here erases it.
        Ok(response)
    }

    async fn restore_custom_context(
        &self,
        session_id: u64,
        transaction: &SessionTransaction,
        metadata: Option<&CommandMetadata>,
    ) -> Result<()> {
        let snapshot = transaction
            .session_snapshot()
            .await
            .ok_or_else(|| anyhow!("Session {} disappeared during transaction", session_id))?;
        let in_custom_context = snapshot.in_custom_context;
        let current_context = snapshot.current_context;

        if in_custom_context {
            let context = current_context
                .ok_or_else(|| anyhow!("Session {} has no context to restore", session_id))?;
            let mut command: ParsedInputCmd = format!(
                "-switch-context-custom {}",
                prepare_context_switch_args(&context)
            )
            .as_str()
            .try_into()?;
            command.metadata = metadata.cloned().unwrap_or_default();
            command.metadata.dispatch_guard = command
                .metadata
                .dispatch_guard
                .map(|guard| Arc::new(PrerequisiteGuard(guard)) as Arc<dyn DispatchGuard>);
            let restore = self
                .executor
                .execute_parsed_exclusive(command, Target::Thread(context.tid), transaction.lease())
                .await?;
            let restored = restore.get_responses().len() == 1
                && Payload::first(&restore)?.string("message")? == "success";
            transaction.finish_context_restore(restored).await;
            if !restored {
                bail!("Failed to restore context for session {}", session_id);
            }
        }

        Ok(())
    }

    fn thread_session(&self, thread: GlobalThreadId) -> Result<u64> {
        let LocalThreadId(session_id, _) = self
            .model
            .local_thread_id(thread)
            .ok_or_else(|| anyhow!("Unknown global thread {}", thread))?;
        Ok(session_id)
    }

    async fn thread_command(
        &self,
        command: ParsedInputCmd,
        operation: &'static str,
    ) -> Result<CommandOutcome> {
        let thread = require_thread_target(&command.target, operation)?;
        let response = if command.metadata.dispatch_guard.is_some() {
            // A reply queued during stop validation vetoes dispatch. Drain
            // earlier inspections under the same session lease as Continue.
            let transaction = self
                .transactions
                .begin(self.thread_session(thread)?)
                .await?;
            self.executor
                .execute_parsed_exclusive(command, Target::Thread(thread), transaction.lease())
                .await?
        } else {
            self.executor.execute_parsed(command).await?
        };
        Ok(CommandOutcome::silent(response))
    }
}

impl fmt::Debug for ExecutionService {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("ExecutionService").finish()
    }
}

fn prepare_context_switch_args(registers: &ThreadContext) -> String {
    registers
        .ctx
        .iter()
        .map(|(register, value)| format!("{}={}", register, value))
        .collect::<Vec<_>>()
        .join(" ")
}

fn require_thread_target(target: &Target, operation: &str) -> Result<GlobalThreadId> {
    if let Target::Thread(thread) = target {
        Ok(*thread)
    } else {
        bail!(
            "{} command should specify a thread id by --thread <gtid>",
            operation
        )
    }
}

// Typed API commands encode strings as JSON. Decode before shared validation.
fn signal_argument(arguments: &str) -> Result<DebuggerSignal> {
    let argument = arguments.trim();
    let signal = if argument.starts_with('"') {
        serde_json::from_str::<String>(argument)?
    } else {
        argument.to_owned()
    };
    DebuggerSignal::new(&signal)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn interrupt_acknowledgement_requires_a_stop_for_each_session() {
        use crate::state::ThreadStatus;
        let model = RuntimeModel::new();
        for sid in [1, 2] {
            model.register_session(sid, "worker", None).await;
            model.complete_session_activation(sid, None).await;
            model.register_thread_group(sid, "i1").await.unwrap();
            model.register_thread(sid, 1, "i1").await.unwrap();
            model
                .mark_all_threads(sid, ThreadStatus::RUNNING)
                .await
                .unwrap();
        }
        let reply = FinishedCmd::new(
            Some(7),
            1,
            vec![
                ParsedSessionResponse::new(1, "done".into(), None),
                ParsedSessionResponse::new(2, "done".into(), None),
                ParsedSessionResponse::new(3, "error".into(), None),
            ],
        );
        let mut pending = Box::pin(confirm_interrupts(&model, Ok(reply)));
        assert!(futures::poll!(&mut pending).is_pending());
        model
            .mark_all_threads(2, ThreadStatus::STOPPED)
            .await
            .unwrap();
        let failure = pending
            .await
            .unwrap_err()
            .downcast::<CommandFanoutError>()
            .unwrap();
        let report = failure.report();
        assert_eq!(report.completion().get_external_token(), Some(7));
        assert_eq!(report.completion().get_responses().len(), 1);
        assert_eq!(report.completion().get_sid(), 2);
        assert_eq!(
            report.failures(),
            &[
                SessionCommandFailure::new(1, SessionCommandFailureKind::ResponseTimeout),
                SessionCommandFailure::new(3, SessionCommandFailureKind::DebuggerRejected),
            ]
        );
    }

    #[test]
    fn signal_arguments_accept_typed_and_cli_tokens() {
        for signal in ["SIGINT", "SIGKILL", "0", "15", "SIGRTMIN+1"] {
            assert_eq!(signal_argument(signal).unwrap().as_str(), signal);
            assert_eq!(
                signal_argument(&serde_json::to_string(signal).unwrap())
                    .unwrap()
                    .as_str(),
                signal
            );
        }
    }

    #[test]
    fn signal_arguments_reject_multiple_or_malformed_tokens() {
        for argument in [
            "",
            "SIGINT SIGKILL",
            "\"SIGINT",
            "\"\"",
            "\"SIGINT\\nquit\"",
            "SIGINT;quit",
            "\"SIGINT\" \"SIGKILL\"",
        ] {
            assert!(signal_argument(argument).is_err(), "{argument}");
        }
    }

    #[test]
    fn context_switch_arguments_are_space_separated_register_assignments() {
        let context = ThreadContext {
            ctx: HashMap::from([("pc".to_string(), 4096), ("sp".to_string(), 8192)]),
            tid: crate::state::GlobalThreadId::new(7),
        };

        let args = prepare_context_switch_args(&context);

        assert!(args.contains("pc=4096"));
        assert!(args.contains("sp=8192"));
        assert_eq!(args.split_whitespace().count(), 2);
    }

    #[test]
    fn stepping_operations_require_a_thread_target() {
        assert!(require_thread_target(
            &Target::Thread(crate::state::GlobalThreadId::new(9)),
            "exec-step"
        )
        .is_ok());
        assert!(require_thread_target(&Target::Session(2), "exec-step").is_err());
    }
}
