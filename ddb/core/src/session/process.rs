use anyhow::{Context, Result};
use std::{sync::Arc, time::Duration};
use tracing::debug;

use super::{gdb_pipe::GdbPipe, SessionMode, SessionRequest, SessionStart};
use crate::{
    cmd_flow::{
        event::DebuggerEventReducer,
        session_runtime::{CompletionConsistency, SessionCommand, SessionHandle, COMMAND_TIMEOUT},
    },
    common::{config::OnExit, Config},
    dbg_ctrl::DebuggerTransportHandle,
    debugger::{DebuggerBackend, DebuggerSessionContext},
    plugin::FrameworkPlugin,
    session::lifecycle::SessionTerminationReporter,
};

/// Owns the debugger transport and its command runtime for one session.
#[derive(Debug)]
pub struct SessionProcess {
    sid: u64,
    request: SessionRequest,
    transport: DebuggerTransportHandle,
    remote: Option<GdbPipe>,
    runtime: Option<SessionHandle>,
    runtime_task: Option<tokio::task::JoinHandle<()>>,
    shutdown_complete: bool,
    config: Arc<Config>,
    backend: Arc<dyn DebuggerBackend>,
    plugin: Arc<dyn FrameworkPlugin>,
    reducer: Arc<DebuggerEventReducer>,
}

impl SessionProcess {
    pub fn new(
        sid: u64,
        request: SessionRequest,
        transport: DebuggerTransportHandle,
        config: Arc<Config>,
        backend: Arc<dyn DebuggerBackend>,
        plugin: Arc<dyn FrameworkPlugin>,
        reducer: Arc<DebuggerEventReducer>,
    ) -> Self {
        Self {
            sid,
            request,
            transport,
            remote: None,
            runtime: None,
            runtime_task: None,
            shutdown_complete: false,
            config,
            backend,
            plugin,
            reducer,
        }
    }

    pub fn sid(&self) -> u64 {
        self.sid
    }

    pub fn request(&self) -> &SessionRequest {
        &self.request
    }

    pub async fn launch(
        &mut self,
        termination: SessionTerminationReporter,
    ) -> Result<SessionHandle> {
        let config = self.config.as_ref();
        let backend = self.backend.as_ref();
        let plugin = self.plugin.as_ref();
        let plugin_bootstrap = plugin.debugger_bootstrap(config);
        let launch_command = backend.build_start_command(self.request.sudo);
        let mut context = DebuggerSessionContext::new();
        if let SessionMode::Local(SessionStart::GdbPipe { argv, .. }) = &self.request.mode {
            let (endpoint, pipe) = GdbPipe::listen(argv, termination.clone())?;
            context.gdb_endpoint = Some(endpoint);
            self.remote = Some(pipe);
        }

        let running = if let Some(path) = backend.adapter_program() {
            anyhow::ensure!(
                !self.request.sudo && matches!(self.request.mode, SessionMode::Local(_)),
                "installed adapters require a local unprivileged transport"
            );
            self.transport.launch_adapter(path).await?
        } else {
            self.transport.launch(&launch_command).await?
        };
        let (handle, task) = SessionHandle::spawn(
            self.sid,
            running,
            self.backend.create_protocol(&context),
            termination,
            Arc::clone(&self.reducer),
        );
        self.runtime = Some(handle.clone());
        self.runtime_task = Some(task);

        let bootstrap = match &self.request.mode {
            SessionMode::Remote(SessionStart::Attach(_))
            | SessionMode::Local(SessionStart::GdbPipe { .. })
            | SessionMode::Local(SessionStart::Attach(_)) => backend.build_remote_attach_commands(
                config,
                &self.request,
                plugin,
                &plugin_bootstrap,
                &context,
            )?,
            SessionMode::Local(SessionStart::Binary { .. }) => backend
                .build_local_binary_commands(
                    config,
                    &self.request,
                    plugin,
                    &plugin_bootstrap,
                    &context,
                )?,
            SessionMode::Remote(SessionStart::GdbPipe { .. }) => {
                anyhow::bail!("GDB pipe transport requires a local debugger")
            }
            SessionMode::Remote(SessionStart::Binary { .. }) => {
                anyhow::bail!("remote binary launch is not implemented")
            }
        };

        if !bootstrap.protocol_prelude.is_empty() {
            handle.write_raw(bootstrap.protocol_prelude).await?;
        }
        match tokio::time::timeout(COMMAND_TIMEOUT, handle.wait_until_ready()).await {
            Ok(result) => result.context("debugger protocol failed during bootstrap")?,
            Err(_) => anyhow::bail!(
                "debugger protocol did not become ready within {:?}",
                COMMAND_TIMEOUT
            ),
        }
        for command in bootstrap.commands {
            Self::execute_bootstrap_command(&handle, command).await?;
        }
        Ok(handle)
    }

    pub async fn finish_bootstrap(&self) -> Result<()> {
        let actions = self
            .plugin
            .debugger_bootstrap(self.config.as_ref())
            .post_start_actions;
        let handle = self
            .runtime
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("session runtime is not started"))?;
        for action in &actions {
            Self::execute_bootstrap_command(handle, self.backend.bootstrap_action_command(action)?)
                .await?;
        }
        Ok(())
    }

    async fn execute_bootstrap_command(handle: &SessionHandle, command: String) -> Result<()> {
        let description = if command.starts_with("-ddb-install-reader ") {
            "install debugger reader"
        } else {
            command.trim()
        };
        let response = handle
            .execute(SessionCommand {
                command: command.clone(),
                thread_id: None,
                consistency: CompletionConsistency::StateConsistent,
                metadata: Default::default(),
            })
            .await
            .with_context(|| format!("debugger bootstrap command failed: {}", description))?;
        if response.get_message() == "error" {
            let detail = response
                .get_payload()
                .and_then(|payload| payload.get("msg"))
                .and_then(|message| message.expect_string_ref().ok())
                .unwrap_or("debugger returned an error without a message");
            anyhow::bail!(
                "debugger rejected bootstrap command '{}': {}",
                description,
                detail
            );
        }
        Ok(())
    }

    pub(super) fn confirm_target_exit(&self) {
        if let Some(pipe) = &self.remote {
            pipe.confirm_release();
        }
    }

    pub async fn shutdown(&mut self) -> Result<()> {
        if self.shutdown_complete {
            return Ok(());
        }

        debug!(sid = self.sid, "shutting down debugger session process");
        let mut first_error = if self
            .remote
            .as_ref()
            .is_some_and(|pipe| !pipe.needs_detach())
        {
            None
        } else if self.remote.as_ref().is_some_and(GdbPipe::exited) {
            Some(anyhow::anyhow!("GDB remote helper exited before detach"))
        } else if let Some(runtime) = self.runtime.as_ref().filter(|_| self.transport.is_open()) {
            self.request_shutdown(runtime).await.err()
        } else if self.remote.is_some() {
            Some(anyhow::anyhow!("GDB closed before remote detach"))
        } else if self.backend.adapter_program().is_some() && self.runtime.is_some() {
            Some(anyhow::anyhow!(
                "adapter closed before disconnect confirmation"
            ))
        } else {
            None
        };
        if self.remote.as_ref().is_some_and(GdbPipe::needs_detach) {
            self.report_unconfirmed().await;
        } else if self.runtime.is_some() {
            let mut retries = 0;
            while self.transport.is_open() && retries < 10 {
                tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
                retries += 1;
            }
        }

        if let Err(error) = self.transport.close().await {
            if first_error.is_none() {
                first_error = Some(error.context("Failed to close debugger transport"));
            }
        }

        if let Some(remote) = self.remote.take() {
            remote.close().await;
        }
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown().await;
        }
        if let Some(task) = self.runtime_task.take() {
            let _ = task.await;
        }

        self.shutdown_complete = true;
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    async fn report_unconfirmed(&self) {
        const WARNING: &str = "GDB remote cleanup is unconfirmed. Verify the original process and its breakpoints before reattaching.";
        tracing::warn!(sid = self.sid, "{WARNING}");
        self.reducer
            .project_stream(
                self.sid,
                crate::debugger::protocol::StreamKind::Log,
                WARNING.into(),
            )
            .await;
    }

    async fn request_shutdown(&self, runtime: &SessionHandle) -> Result<()> {
        if self.backend.adapter_program().is_some() {
            let command = self.backend.shutdown_commands(&self.request.on_exit);
            let reply = tokio::time::timeout(
                Duration::from_secs(5),
                runtime.execute(SessionCommand {
                    command,
                    thread_id: None,
                    consistency: CompletionConsistency::ProtocolComplete,
                    metadata: Default::default(),
                }),
            )
            .await
            .context("adapter disconnect timed out")?
            .context("adapter disconnect unconfirmed")?;
            anyhow::ensure!(reply.get_message() == "done", "adapter rejected disconnect");
            return Ok(());
        }
        if !matches!(
            (&self.request.mode, &self.request.on_exit),
            (
                SessionMode::Local(SessionStart::GdbPipe { .. }),
                OnExit::DETACH
            )
        ) {
            return runtime
                .write_raw(self.backend.shutdown_commands(&self.request.on_exit))
                .await
                .context("Failed to shut down debugger");
        }

        // The model is already retired. Require GDB's correlated detach
        // result before exit, even if the target was running when removed.
        tokio::time::timeout(Duration::from_secs(3), async {
            let lease = runtime.exclusive().await?;
            let response = lease
                .execute(SessionCommand {
                    command: "-target-detach".into(),
                    thread_id: None,
                    consistency: CompletionConsistency::ProtocolComplete,
                    metadata: Default::default(),
                })
                .await
                .context("GDB remote detach was not confirmed")?;
            if response.get_message() != "done" {
                let detail = response
                    .get_payload()
                    .and_then(|payload| payload.get("msg"))
                    .and_then(|message| message.expect_string_ref().ok())
                    .unwrap_or(response.get_message());
                anyhow::bail!("GDB remote detach was not confirmed: {detail}");
            }
            if let Some(pipe) = &self.remote {
                pipe.confirm_release();
            }
            runtime
                .write_raw("-gdb-exit\n")
                .await
                .context("GDB exit failed after remote detach")
        })
        .await
        .context("timed out waiting for GDB remote detach and exit")?
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    use async_trait::async_trait;
    use bytes::Bytes;

    use super::*;
    use crate::{
        cmd_flow::breakpoint::BreakpointEventPublisher,
        connection::{RunningTransport, TransportEvent, TransportRequest},
        dbg_ctrl::{DebuggerTransport, TransportSpec},
        debugger::{
            protocol::DebuggerProtocol, BundledDebuggerAsset, DebuggerBootstrapPlan,
            DebuggerCapabilities, DebuggerSessionContext,
        },
        notification::NotificationManager,
        plugin::{FrameworkDebuggerBootstrap, FrameworkPlugin},
        session::{lifecycle, SessionRequestBuilder},
        state::RuntimeModel,
    };

    #[derive(Debug)]
    struct FailingBootstrapBackend;

    impl DebuggerBackend for FailingBootstrapBackend {
        fn name(&self) -> &'static str {
            "failing-bootstrap"
        }

        fn capabilities(&self) -> DebuggerCapabilities {
            DebuggerCapabilities::default()
        }

        fn create_protocol(&self, _context: &DebuggerSessionContext) -> Box<dyn DebuggerProtocol> {
            Box::new(crate::debugger::gdb::protocol::GdbMiProtocol::default())
        }

        fn bundled_assets(&self, _config: &Config) -> Vec<BundledDebuggerAsset> {
            Vec::new()
        }

        fn build_start_command(&self, _sudo: bool) -> String {
            "failing-debugger".to_string()
        }

        fn build_remote_attach_commands(
            &self,
            _config: &Config,
            _session: &SessionRequest,
            _plugin: &dyn FrameworkPlugin,
            _plugin_bootstrap: &FrameworkDebuggerBootstrap,
            _context: &DebuggerSessionContext,
        ) -> Result<DebuggerBootstrapPlan> {
            Ok(DebuggerBootstrapPlan::commands(vec![
                "-bootstrap-fail\n".to_string()
            ]))
        }

        fn build_local_binary_commands(
            &self,
            config: &Config,
            session: &SessionRequest,
            plugin: &dyn FrameworkPlugin,
            plugin_bootstrap: &FrameworkDebuggerBootstrap,
            context: &DebuggerSessionContext,
        ) -> Result<DebuggerBootstrapPlan> {
            self.build_remote_attach_commands(config, session, plugin, plugin_bootstrap, context)
        }

        fn interrupt_command(&self) -> String {
            "-exec-interrupt".to_string()
        }

        fn console_exec_command(&self, command: &str) -> String {
            command.to_string()
        }

        fn signal_command(&self, signal: &crate::debugger::DebuggerSignal) -> Result<String> {
            Ok(signal.as_str().to_owned())
        }

        fn shutdown_commands(&self, _on_exit: &OnExit) -> String {
            String::new()
        }
    }

    #[derive(Debug)]
    struct FailingBootstrapTransport {
        open: Arc<AtomicBool>,
        task: Option<tokio::task::JoinHandle<()>>,
    }

    impl FailingBootstrapTransport {
        fn new() -> Self {
            Self {
                open: Arc::new(AtomicBool::new(false)),
                task: None,
            }
        }
    }

    #[async_trait]
    impl DebuggerTransport for FailingBootstrapTransport {
        async fn launch(&mut self, _cmd: &str) -> Result<RunningTransport> {
            let (requests, request_rx) = flume::bounded(4);
            let (event_tx, events) = flume::bounded(4);
            self.open.store(true, Ordering::Release);
            let open = Arc::clone(&self.open);
            self.task = Some(tokio::spawn(async move {
                if let Ok(TransportRequest::Write { data, written }) = request_rx.recv_async().await
                {
                    let text = String::from_utf8_lossy(&data);
                    let token = text
                        .chars()
                        .take_while(char::is_ascii_digit)
                        .collect::<String>();
                    let _ = written.send(Ok(()));
                    let _ = event_tx
                        .send_async(TransportEvent::Stdout(Bytes::from(format!(
                            "{token}^error,msg=\"bootstrap rejected\"\n"
                        ))))
                        .await;
                }
                open.store(false, Ordering::Release);
            }));
            Ok(RunningTransport::new(requests, events))
        }

        fn is_open(&self) -> bool {
            self.open.load(Ordering::Acquire)
        }

        async fn close(&mut self) -> Result<()> {
            self.open.store(false, Ordering::Release);
            if let Some(task) = self.task.take() {
                let _ = task.await;
            }
            Ok(())
        }
    }

    fn test_reducer() -> Arc<DebuggerEventReducer> {
        DebuggerEventReducer::new(
            RuntimeModel::new(),
            BreakpointEventPublisher::new(
                Arc::new(NotificationManager::new()),
                crate::cmd_flow::event_publisher::EventPublisher::spawn().0,
                crate::cmd_flow::output_hub::OutputHub::new(Default::default()),
            ),
        )
    }

    #[tokio::test(start_paused = true)]
    async fn pipe_shutdown_requires_matching_detach_confirmation_and_always_closes() {
        for (reply, expected_error) in [
            (Some("done"), None),
            (Some(r#"error,msg="still running""#), Some("still running")),
            (Some("running"), Some("not confirmed")),
            (None, Some("timed out")),
        ] {
            let config = Arc::new(Config::default());
            let request = SessionRequestBuilder::from_config(&config)
                .mode(SessionMode::Local(SessionStart::GdbPipe {
                    argv: vec!["helper".into()],
                    symbols: String::new(),
                }))
                .on_exit(OnExit::DETACH)
                .transport(TransportSpec::Local)
                .build()
                .unwrap();
            // Start at retirement with a live MI runtime and no model entry.
            let transport = FailingBootstrapTransport::new();
            transport.open.store(true, Ordering::Release);
            let mut process = SessionProcess::new(
                1,
                request,
                Box::new(transport),
                config.clone(),
                Arc::new(crate::debugger::gdb::GdbBackend),
                crate::plugin::resolve_framework_plugin(&config),
                test_reducer(),
            );
            let (requests, rx) = flume::bounded(4);
            let (tx, events) = flume::bounded(4);
            let (lifecycle, _terminations) = lifecycle::channel();
            let (handle, task) = SessionHandle::spawn(
                1,
                RunningTransport::new(requests, events),
                process
                    .backend
                    .create_protocol(&DebuggerSessionContext::new()),
                lifecycle.bind(1),
                process.reducer.clone(),
            );
            process.runtime = Some(handle);
            process.runtime_task = Some(task);
            let peer = async {
                let TransportRequest::Write { data, written } = rx.recv_async().await.unwrap();
                let token = std::str::from_utf8(&data)
                    .unwrap()
                    .strip_suffix("-target-detach\n")
                    .unwrap()
                    .parse::<u64>()
                    .unwrap();
                written.send(Ok(())).unwrap();
                // A late or untagged response cannot acknowledge this detach.
                let mut output = format!("^done\n{}^done\n", token + 1);
                if let Some(reply) = reply {
                    output.push_str(&format!("{token}^{reply}\n"));
                }
                tx.send_async(TransportEvent::Stdout(output.into()))
                    .await
                    .unwrap();
                if expected_error.is_none() {
                    let TransportRequest::Write { data, written } = rx.recv_async().await.unwrap();
                    assert_eq!(data.as_ref(), b"-gdb-exit\n");
                    written.send(Ok(())).unwrap();
                }
            };
            let (result, ()) = tokio::time::timeout(Duration::from_secs(6), async {
                tokio::join!(process.shutdown(), peer)
            })
            .await
            .unwrap();
            match expected_error {
                Some(reason) => assert!(result.unwrap_err().to_string().contains(reason)),
                None => result.unwrap(),
            }
            assert!(rx.is_empty());
            assert!(!process.transport.is_open());
            assert!(process.runtime.is_none() && process.runtime_task.is_none());
        }
    }

    #[tokio::test]
    async fn bootstrap_error_response_fails_session_launch() {
        let config = Arc::new(Config::default());
        let plugin = crate::plugin::resolve_framework_plugin(config.as_ref());
        let request = SessionRequestBuilder::from_config(config.as_ref())
            .mode(SessionMode::Local(SessionStart::Attach(42)))
            .transport(TransportSpec::Local)
            .build()
            .unwrap();
        let mut process = SessionProcess::new(
            1,
            request,
            Box::new(FailingBootstrapTransport::new()),
            config,
            Arc::new(FailingBootstrapBackend),
            plugin,
            test_reducer(),
        );
        let (lifecycle, _terminations) = lifecycle::channel();

        let result = process.launch(lifecycle.bind(1)).await;
        if result.is_ok() {
            process.shutdown().await.unwrap();
        }

        let error = result.expect_err("bootstrap error should reject session launch");
        assert!(error.to_string().contains("bootstrap rejected"));
    }
}
