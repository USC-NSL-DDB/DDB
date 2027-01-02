mod extension_inspection {
    use super::*;
    use ddb_api_extension::{
        ExtensionInvocation, ExtensionSchema, InvocationServices, ProviderError, ProviderErrorKind,
    };
    use ddb_api_types::v2::{self, extension_payload::Payload};
    use serde_json::json;

    #[derive(Debug, Default, Clone)]
    struct Probe {
        snapshot: Arc<Mutex<Option<serde_json::Value>>>,
        read: Arc<tokio::sync::Notify>,
        finish: Arc<tokio::sync::Notify>,
    }

    impl FrameworkPlugin for Probe {
        fn command_adapter(&self) -> Arc<dyn FrameworkCommandAdapter> {
            Arc::new(GrpcAdapter)
        }

        fn api_extensions(
            &self,
            _: &Config,
            _: Arc<RuntimeModel>,
        ) -> Vec<Arc<dyn ExtensionProvider>> {
            vec![Arc::new(self.clone())]
        }
    }

    #[async_trait]
    impl ExtensionProvider for Probe {
        fn descriptor(&self) -> v2::ExtensionDescriptor {
            SampleWorkersExtension::default().descriptor()
        }

        fn schemas(&self) -> Vec<ExtensionSchema> {
            SampleWorkersExtension::default().schemas()
        }

        fn requires_stopped_thread(&self, action_id: &str) -> bool {
            action_id == MOVE_ACTION_ID
        }

        async fn invoke_with_services(
            &self,
            invocation: ExtensionInvocation,
            services: &dyn InvocationServices,
        ) -> Result<v2::ExtensionPayload, ProviderError> {
            for limit in [0, 33] {
                assert_eq!(
                    services.list_frames(limit).await.unwrap_err().kind,
                    ProviderErrorKind::InvalidRequest
                );
            }
            let snapshot = services.list_frames(1).await?;
            assert_eq!(
                services.stop_binding(),
                Some(json!({
                    "server": snapshot["server"], "session": snapshot["session"],
                    "thread": snapshot["thread"], "stop": snapshot["stop"],
                }))
            );
            *self.snapshot.lock().unwrap() = Some(snapshot);
            self.read.notify_one();
            self.finish.notified().await;
            let mut payload = invocation.payload;
            payload.schema_uri = ddb_sample_extension::MOVE_RESULT_SCHEMA_URI.into();
            Ok(payload)
        }
    }

    struct Fixture {
        service: Arc<DdbApplicationService>,
        model: Arc<RuntimeModel>,
        port: Arc<PolicyTestPort>,
        probe: Arc<Probe>,
        owner: PrincipalContext,
        request: InvokeExtensionActionRequest,
        thread: u64,
        stop: String,
    }

    impl Fixture {
        async fn new() -> Self {
            let (model, _, port, thread) = policy_fixture().await;
            policy_stop(&model, thread, None).await;
            let probe = Arc::new(Probe::default());
            let service = service_with_components(
                model.clone(),
                port.clone(),
                OutputHub::new(Default::default()),
                Arc::new(Config::default()),
                probe.clone(),
                Arc::new(SourceCatalog::new()),
            );
            let target = service_thread_target(&service, thread);
            let state = guarded_request(&service, target.clone(), "test")
                .await
                .execution_guard
                .unwrap();
            let stop = format!("{}@{}", state.execution_state_id, state.revision);
            let mut payload = move_worker_payload("alpha", "test");
            payload.payload = Some(Payload::PayloadJson(json!({"stop":stop}).to_string()));
            let request = InvokeExtensionActionRequest {
                target: Some(target),
                context: Some(RequestContext {
                    idempotency_key: Some("probe".into()),
                    ..Default::default()
                }),
                extension_id: EXTENSION_ID.into(),
                action_id: MOVE_ACTION_ID.into(),
                payload: Some(payload),
                preconditions: None,
            };
            let owner = PrincipalContext::with_scope("owner", PermissionScope::Control).unwrap();
            Self {
                service,
                model,
                port,
                probe,
                owner,
                request,
                thread,
                stop,
            }
        }

        async fn start(&self) -> String {
            let operation = self
                .service
                .invoke_extension_action(&self.owner, self.request.clone())
                .await
                .unwrap()
                .operation
                .unwrap();
            assert!(operation.cancellable);
            operation.operation_id
        }

        async fn typed() -> Self {
            let mut f = Self::new().await;
            let target = f.request.target.clone().unwrap();
            let state = guarded_request(&f.service, target, "test")
                .await
                .execution_guard
                .unwrap();
            f.request.preconditions = Some(v2::Preconditions {
                server_instance_id: Some(state.server_instance_id),
                resource_version: Some(v2::ResourceVersion {
                    resource_id: state.execution_state_id,
                    revision: state.revision,
                }),
                state_revision: None,
            });
            f.request.payload = Some(move_worker_payload("alpha", "test"));
            f
        }

        async fn rejects(&self, request: InvokeExtensionActionRequest, expected: DdbErrorCode) {
            let error = self
                .service
                .invoke_extension_action(&self.owner, request)
                .await
                .unwrap_err();
            assert_eq!(error.code(), expected);
            assert!(self.service.operations.list_with_context().is_empty());
            assert!(self.port.calls.lock().unwrap().is_empty());
        }

        async fn resume(&self) {
            self.model
                .update_thread_statuses(42, &[11], ThreadStatus::RUNNING)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn typed_inspection_enforces_all_preconditions_before_dispatch() {
        let f = Fixture::typed().await;
        let valid = f.request.preconditions.clone().unwrap();
        let mut absent = f.request.clone();
        absent.preconditions.as_mut().unwrap().server_instance_id = None;
        f.rejects(absent, DdbErrorCode::InvalidArgument).await;

        let mut server = valid.clone();
        server.server_instance_id = Some("other".into());
        let mut state = valid.clone();
        state.state_revision = Some(u64::MAX);
        let mut revision = valid;
        revision.resource_version.as_mut().unwrap().revision += 1;
        for guard in [server, state, revision] {
            let mut request = f.request.clone();
            request.preconditions = Some(guard);
            f.rejects(request, DdbErrorCode::FailedPrecondition).await;
        }
        let peer = f.model.global_thread_ids_for_session(43)[0].value();
        policy_stop_in_session(&f.model, 43, peer, None).await;
        let mut redirected = f.request.clone();
        redirected.target = Some(service_thread_target(&f.service, peer));
        f.rejects(redirected, DdbErrorCode::FailedPrecondition)
            .await;
        f.resume().await;
        f.rejects(f.request.clone(), DdbErrorCode::FailedPrecondition)
            .await;
        policy_stop(&f.model, f.thread, None).await;
        f.rejects(f.request.clone(), DdbErrorCode::FailedPrecondition)
            .await;
    }

    #[tokio::test]
    async fn resource_version_stays_inapplicable_to_ordinary_actions() {
        let f = Fixture::typed().await;
        let service = service_with_plugin(f.model, Arc::new(SampleExtensionPlugin));
        let mut request = f.request;
        request.target = Some(service_thread_target(&service, f.thread));
        request.preconditions.as_mut().unwrap().server_instance_id =
            Some(service.server_instance_id().into());
        let error = service
            .invoke_extension_action(&f.owner, request)
            .await
            .unwrap_err();
        assert_eq!(error.code(), DdbErrorCode::InvalidArgument);
    }

    #[tokio::test]
    async fn payload_cannot_shadow_the_host_binding() {
        let f = Fixture::typed().await;
        let duplicate = format!(r#"{{"stop":"other","\u0073top":"{}"}}"#, f.stop);
        for payload in [
            json!({"stop":f.stop}).to_string(),
            r#"{"stop":"other"}"#.into(),
            r#"{"stop":null}"#.into(),
            r#"{"limit":1,"limit":2}"#.into(),
            duplicate.clone(),
            "[]".into(),
        ] {
            let mut request = f.request.clone();
            request.payload.as_mut().unwrap().payload = Some(Payload::PayloadJson(payload));
            f.rejects(request, DdbErrorCode::InvalidArgument).await;
        }
        let mut legacy = f.request.clone();
        legacy.preconditions = None;
        legacy.payload.as_mut().unwrap().payload = Some(Payload::PayloadJson(duplicate));
        f.rejects(legacy, DdbErrorCode::InvalidArgument).await;
    }

    #[tokio::test]
    async fn explicit_thread_and_exact_stop_required_before_admission() {
        let f = Fixture::new().await;
        let mut request = f.request.clone();
        request.target = Some(session_target(
            f.service.ids.encode(ResourceIdKind::Session, 42).unwrap(),
        ));
        let mut missing = f.request.clone();
        missing.payload = Some(move_worker_payload("alpha", "test"));
        let mut array = f.request.clone();
        array.payload.as_mut().unwrap().payload =
            Some(Payload::PayloadJson(json!([f.stop]).to_string()));
        for invalid in [request, missing, array] {
            assert_eq!(
                f.service
                    .invoke_extension_action(&f.owner, invalid)
                    .await
                    .unwrap_err()
                    .code(),
                DdbErrorCode::InvalidArgument
            );
        }
        f.resume().await;
        policy_stop(&f.model, f.thread, None).await;
        assert_eq!(
            f.service
                .invoke_extension_action(&f.owner, f.request)
                .await
                .unwrap_err()
                .code(),
            DdbErrorCode::FailedPrecondition
        );
        assert!(f.port.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn bounded_snapshot_and_late_result_after_resume() {
        for (typed, resume) in [(false, false), (true, false), (true, true)] {
            let f = if typed {
                Fixture::typed().await
            } else {
                Fixture::new().await
            };
            let id = f.start().await;
            tokio::time::timeout(Duration::from_secs(2), f.probe.read.notified())
                .await
                .unwrap();
            let ids = &f.service.ids;
            let expected = json!({
                "server": f.service.server_instance_id(),
                "session": ids.encode(ResourceIdKind::Session, 42).unwrap(),
                "thread": ids.encode(ResourceIdKind::Thread, f.thread).unwrap(),
                "stop": f.stop,
                "frames": [{"level":0, "function":"main"}],
                "truncated":false
            });
            assert_eq!(f.probe.snapshot.lock().unwrap().as_ref(), Some(&expected));
            assert_eq!(f.port.calls.lock().unwrap()[0].0, "-stack-list-frames 0 1");
            if resume {
                f.resume().await;
            }
            f.probe.finish.notify_one();
            let terminal = terminal_operation(&f.service, &id).await;
            if resume {
                assert_eq!(
                    terminal.error.unwrap().code,
                    DdbErrorCode::FailedPrecondition as i32
                );
                assert!(terminal.result.is_none());
            } else {
                assert_eq!(terminal.state, OperationState::Completed as i32);
                assert!(terminal.result.is_some());
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn request_deadline_retires_queued_read() {
        let mut f = Fixture::new().await;
        f.request.context.as_mut().unwrap().deadline = Some(
            crate::api::application::timestamp_after(Duration::from_secs(1)),
        );
        f.port.block_frames.store(true, Ordering::SeqCst);
        let id = f.start().await;
        tokio::time::timeout(Duration::from_secs(1), f.port.frames_queued.notified())
            .await
            .unwrap();
        tokio::time::advance(Duration::from_secs(2)).await;
        let terminal = terminal_operation(&f.service, &id).await;
        assert_eq!(
            terminal.error.unwrap().code,
            DdbErrorCode::DeadlineExceeded as i32
        );
        f.port.release_frames.notify_one();
        tokio::time::timeout(Duration::from_secs(1), f.port.frames_finished.notified())
            .await
            .unwrap();
        assert!(f.port.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn queued_read_cannot_follow_a_thread_to_its_next_stop() {
        let f = Fixture::new().await;
        f.port.block_frames.store(true, Ordering::SeqCst);
        let id = f.start().await;
        tokio::time::timeout(Duration::from_secs(2), f.port.frames_queued.notified())
            .await
            .unwrap();
        f.resume().await;
        policy_stop(&f.model, f.thread, None).await;
        f.port.release_frames.notify_one();
        let terminal = terminal_operation(&f.service, &id).await;
        assert_eq!(
            terminal.error.unwrap().code,
            DdbErrorCode::FailedPrecondition as i32
        );
        assert!(f.port.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn authorized_cancel_retires_queued_read_and_stays_terminal() {
        let f = Fixture::new().await;
        assert!(f
            .service
            .capabilities()
            .unwrap()
            .cancellable_operation_kinds
            .contains(&(OperationKind::ExtensionAction as i32)));
        f.port.block_frames.store(true, Ordering::SeqCst);
        let id = f.start().await;
        tokio::time::timeout(Duration::from_secs(2), f.port.frames_queued.notified())
            .await
            .unwrap();
        let cancel = v2::CancelOperationRequest {
            context: Some(RequestContext {
                idempotency_key: Some("cancel".into()),
                ..Default::default()
            }),
            target: Some(PublicTarget {
                selector: Some(target::Selector::Operation(v2::OperationTarget {
                    operation_id: id.clone(),
                })),
            }),
            preconditions: None,
        };
        for (name, scope) in [
            ("other", PermissionScope::Control),
            ("owner", PermissionScope::Read),
        ] {
            let denied = PrincipalContext::with_scope(name, scope).unwrap();
            assert_eq!(
                f.service
                    .cancel_operation(&denied, cancel.clone())
                    .unwrap_err()
                    .code(),
                DdbErrorCode::PermissionDenied
            );
        }
        let mut invalid = cancel.clone();
        invalid.context = None;
        assert_eq!(
            f.service
                .cancel_operation(&f.owner, invalid)
                .unwrap_err()
                .code(),
            DdbErrorCode::InvalidArgument
        );
        let mut stale = cancel.clone();
        stale.preconditions = Some(v2::Preconditions {
            server_instance_id: Some("other".into()),
            ..Default::default()
        });
        assert_eq!(
            f.service
                .cancel_operation(&f.owner, stale)
                .unwrap_err()
                .code(),
            DdbErrorCode::FailedPrecondition
        );
        let terminal = f
            .service
            .cancel_operation(&f.owner, cancel.clone())
            .unwrap()
            .operation
            .unwrap();
        assert_eq!(terminal.state, OperationState::Cancelled as i32);
        assert_eq!(
            f.service
                .cancel_operation(&f.owner, cancel)
                .unwrap()
                .operation
                .unwrap(),
            terminal
        );
        f.port.release_frames.notify_one();
        tokio::time::timeout(Duration::from_secs(2), f.port.frames_finished.notified())
            .await
            .unwrap();
        assert!(f.port.calls.lock().unwrap().is_empty());
        assert_eq!(f.service.operations.get(&id).unwrap(), terminal);
    }
}
