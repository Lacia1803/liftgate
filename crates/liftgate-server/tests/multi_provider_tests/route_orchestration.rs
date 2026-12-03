use liftgate_types::route::{
    FallbackCondition, RouteConfig, RouteId, RouteMemberConfig, RouteMemberRole, RouteStrategy,
};

use super::*;

#[derive(Clone)]
enum MockPromptBehavior {
    Succeed(String),
    FailBeforeFirstByte(MockFailureKind),
    EmitThenFail {
        chunk: String,
        failure: MockFailureKind,
    },
}

#[derive(Clone, Copy)]
enum MockFailureKind {
    QuotaExhausted,
    RateLimited,
}

impl MockFailureKind {
    fn into_acp_error(self) -> AcpError {
        match self {
            Self::QuotaExhausted => AcpError::UpstreamQuotaExhausted {
                model: "gemini-4-carbon-high".to_owned(),
                detail: "account quota exhausted".to_owned(),
            },
            Self::RateLimited => AcpError::UpstreamRateLimited {
                model: "gemini-4-carbon-high".to_owned(),
                detail: "429 capacity exhausted".to_owned(),
            },
        }
    }
}

struct RouteMockBackend {
    tag: String,
    behavior: MockPromptBehavior,
    sessions_created: AtomicUsize,
    prompt_calls: Arc<AtomicUsize>,
}

impl RouteMockBackend {
    fn new(tag: &str, behavior: MockPromptBehavior, prompt_calls: Arc<AtomicUsize>) -> Self {
        Self {
            tag: tag.to_owned(),
            behavior,
            sessions_created: AtomicUsize::new(0),
            prompt_calls,
        }
    }
}

impl liftgate_server::agy_instances::ManagedAgyBackend for RouteMockBackend {}

impl AcpBackend for RouteMockBackend {
    fn available_models(&self) -> Vec<AvailableModel> {
        vec![AvailableModel {
            model_id: "gemini-4-carbon-high".to_owned(),
            name: "Gemini 4 Carbon (High)".to_owned(),
        }]
    }

    async fn create_session(&self, _system_append: &str) -> Result<SessionNewResult, AcpError> {
        let n = self.sessions_created.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(SessionNewResult {
            session_id: SessionId::try_new(format!("{}_sess_{n}", self.tag)).unwrap(),
            modes: ModesCatalog::default(),
            models: ModelsCatalog {
                available_models: self.available_models(),
                current_model_id: Some("gemini-4-carbon-high".to_owned()),
            },
        })
    }

    async fn set_session_mode(
        &self,
        _session_id: &SessionId,
        _mode_id: &AcpModeId,
    ) -> Result<(), AcpError> {
        Ok(())
    }

    async fn set_session_model(
        &self,
        _session_id: &SessionId,
        _model_id: &ModelId,
    ) -> Result<(), AcpError> {
        Ok(())
    }

    async fn start_prompt(
        &self,
        _session_id: &SessionId,
        _prompt: &[AcpPromptBlock],
        updates_tx: mpsc::Sender<SessionUpdatePayload>,
    ) -> Result<PromptTurnResult, AcpError> {
        self.prompt_calls.fetch_add(1, Ordering::SeqCst);
        match &self.behavior {
            MockPromptBehavior::Succeed(reply) => {
                let _ = updates_tx
                    .send(SessionUpdatePayload::AgentMessageChunk {
                        content: liftgate_types::acp::AcpChunkContent {
                            content_type: "text".to_owned(),
                            text: reply.clone(),
                        },
                    })
                    .await;
                Ok(PromptTurnResult {
                    stop_reason: "end_turn".to_owned(),
                    usage: liftgate_types::acp::AcpUsage::default(),
                    error: None,
                })
            }
            MockPromptBehavior::FailBeforeFirstByte(kind) => Err(kind.into_acp_error()),
            MockPromptBehavior::EmitThenFail { chunk, failure } => {
                let _ = updates_tx
                    .send(SessionUpdatePayload::AgentMessageChunk {
                        content: liftgate_types::acp::AcpChunkContent {
                            content_type: "text".to_owned(),
                            text: chunk.clone(),
                        },
                    })
                    .await;
                // Yield briefly so the turn runner forwards the chunk before the failure arrives.
                tokio::task::yield_now().await;
                Err(failure.into_acp_error())
            }
        }
    }

    fn abort_session_nonblocking(&self, _session_id: &SessionId) {}

    async fn close_session(&self, _session_id: &SessionId) -> Result<(), AcpError> {
        Ok(())
    }

    fn process_telemetry(&self, default_model: &str, acp_mode: &str) -> AcpProcessTelemetry {
        DummyAcpBackend.process_telemetry(default_model, acp_mode)
    }
}

fn build_two_member_route_router(
    primary_behavior: MockPromptBehavior,
    fallback_behavior: MockPromptBehavior,
    fallback_on: Vec<FallbackCondition>,
) -> (
    axum::Router,
    Arc<TelemetryHub>,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
) {
    let mut cfg = ProviderRegistryConfig::default();
    let backup_id = ProviderId::try_new("agy-backup").unwrap();
    let backup_profile =
        ProviderProfileConfig::builtin(backup_id.clone(), ProviderDriverKind::AgyAcp);
    cfg.upsert(backup_profile);
    let registry = ProviderRuntimeRegistry::in_memory(cfg, None);
    let route = RouteConfig {
        id: RouteId::try_new("coding").unwrap(),
        strategy: RouteStrategy::Priority,
        members: vec![
            RouteMemberConfig {
                provider: ProviderId::agy(),
                model: None,
                weight: 1,
                role: RouteMemberRole::Primary,
                budget: None,
            },
            RouteMemberConfig {
                provider: backup_id,
                model: None,
                weight: 1,
                role: RouteMemberRole::Fallback,
                budget: None,
            },
        ],
        fallback_on,
        optimization: None,
        cooldown_secs: 300,
        enabled: true,
    };
    registry.upsert_route(route).unwrap();

    let telemetry = Arc::new(TelemetryHub::with_telemetry_config(TelemetryConfig {
        cache: CacheTelemetryConfig::default(),
        tool_calls: ToolCallLimits::default(),
        context_capture: ContextCaptureConfig::default(),
        pricing_path: None,
        usage_path: None,
        ..Default::default()
    }));
    telemetry.set_provider_registry(Arc::new(registry));

    let primary_calls = Arc::new(AtomicUsize::new(0));
    let fallback_calls = Arc::new(AtomicUsize::new(0));
    let primary_backend = Arc::new(RouteMockBackend::new(
        "agy",
        primary_behavior,
        Arc::clone(&primary_calls),
    ));
    let fallback_backend = Arc::new(RouteMockBackend::new(
        "agy-backup",
        fallback_behavior,
        Arc::clone(&fallback_calls),
    ));

    let p_clone = Arc::clone(&primary_backend);
    let f_clone = Arc::clone(&fallback_backend);
    let factory: liftgate_server::agy_instances::AgyBackendFactory<RouteMockBackend> =
        Arc::new(move |profile, _data_dir, _proxy| {
            let b = if profile.id.as_str() == "agy-backup" {
                Arc::clone(&f_clone)
            } else {
                Arc::clone(&p_clone)
            };
            Box::pin(async move { Ok(b) })
        });
    let agy_backends = Arc::new(
        liftgate_server::agy_instances::AgyBackendPool::with_factory(
            Arc::clone(&primary_backend),
            factory,
        ),
    );

    let limits = GatewayLimits::default();
    let state = AppState {
        backend: Arc::clone(&primary_backend),
        agy_backends,
        pool: Arc::new(SessionPool::new(limits)),
        telemetry: Arc::clone(&telemetry),
        config: GatewayRuntimeConfig {
            title_model_file: None,
            spill_dir: None,
            settings_path: None,
            default_model: ModelId::fallback_primary(),
            acp_mode: AcpModeId::try_new("agent").unwrap(),
            api_key: None,
            limits,
            vision_offload: Arc::new(AtomicBool::new(false)),
            mcp_tool_bridge: Arc::new(AtomicBool::new(true)),
            mcp_server: None,
            isolated_session_cwd: None,
        },
        ui_dist_dir: None,
        embedded_ui: &[],
        admin_shutdown: None,
    };
    (
        build_router(state),
        telemetry,
        primary_calls,
        fallback_calls,
    )
}

#[tokio::test]
async fn route_pre_first_byte_failover_recovers_records_cooldown_and_repins_session() {
    let (router, telemetry, primary_calls, fallback_calls) = build_two_member_route_router(
        MockPromptBehavior::FailBeforeFirstByte(MockFailureKind::QuotaExhausted),
        MockPromptBehavior::Succeed("hello from fallback".to_owned()),
        vec![FallbackCondition::QuotaExhausted],
    );

    // Turn 1: primary fails pre-first-byte with QuotaExhausted; fallback answers seamlessly.
    let resp1 = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/route:coding/v1/responses")
                .header("content-type", "application/json")
                .header("x-liftgate-session-id", "sess-failover-1")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon-high",
                        "input": "hi",
                        "stream": false
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp1.status(), StatusCode::OK);
    let body1: Value =
        serde_json::from_slice(&to_bytes(resp1.into_body(), 1 << 20).await.unwrap()).unwrap();
    let text1 = body1["output"][0]["content"][0]["text"]
        .as_str()
        .unwrap_or("");
    assert_eq!(text1, "hello from fallback");
    assert_eq!(primary_calls.load(Ordering::SeqCst), 1);
    assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);

    // Verify fallback event and passive cooldown were recorded.
    let fallbacks = telemetry.provider_registry().recent_route_fallbacks();
    assert_eq!(fallbacks.len(), 1);
    assert_eq!(fallbacks[0].route_id.as_str(), "coding");
    assert_eq!(fallbacks[0].from_provider.as_str(), "agy");
    assert_eq!(fallbacks[0].to_provider.as_str(), "agy-backup");
    assert_eq!(fallbacks[0].reason, FallbackCondition::QuotaExhausted);

    let cooldowns = telemetry.provider_registry().active_route_cooldowns();
    assert_eq!(cooldowns.len(), 1);
    assert_eq!(cooldowns[0].provider.as_str(), "agy");
    assert_eq!(cooldowns[0].reason, FallbackCondition::QuotaExhausted);

    // Clear the cooldown so Turn 2 proves session affinity re-pinning (not just cooldown avoidance).
    telemetry
        .provider_registry()
        .clear_route_cooldown(&ProviderId::agy(), None);
    assert!(
        telemetry
            .provider_registry()
            .active_route_cooldowns()
            .is_empty()
    );

    // Turn 2 on the same session routes directly to agy-backup without hitting primary again.
    let resp2 = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/route:coding/v1/responses")
                .header("content-type", "application/json")
                .header("x-liftgate-session-id", "sess-failover-1")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon-high",
                        "input": "follow-up",
                        "stream": false
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    assert_eq!(primary_calls.load(Ordering::SeqCst), 1);
    assert_eq!(fallback_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn route_does_not_fail_over_on_429_with_default_fallback_conditions() {
    let (router, telemetry, primary_calls, fallback_calls) = build_two_member_route_router(
        MockPromptBehavior::FailBeforeFirstByte(MockFailureKind::RateLimited),
        MockPromptBehavior::Succeed("should not be used".to_owned()),
        vec![
            FallbackCondition::QuotaExhausted,
            FallbackCondition::BudgetExceeded,
        ],
    );

    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/route:coding/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon-high",
                        "input": "hi",
                        "stream": false
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(primary_calls.load(Ordering::SeqCst), 1);
    assert_eq!(fallback_calls.load(Ordering::SeqCst), 0);
    assert!(
        telemetry
            .provider_registry()
            .recent_route_fallbacks()
            .is_empty()
    );
}

#[tokio::test]
async fn route_does_not_fail_over_after_first_content_byte() {
    let (router, telemetry, primary_calls, fallback_calls) = build_two_member_route_router(
        MockPromptBehavior::EmitThenFail {
            chunk: "hello ".to_owned(),
            failure: MockFailureKind::QuotaExhausted,
        },
        MockPromptBehavior::Succeed("fallback should not run".to_owned()),
        vec![FallbackCondition::QuotaExhausted],
    );

    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/route:coding/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon-high",
                        "input": "hi",
                        "stream": true
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body =
        String::from_utf8(to_bytes(resp.into_body(), 1 << 20).await.unwrap().to_vec()).unwrap();
    assert!(
        body.contains("hello "),
        "expected streamed first byte: {body}"
    );
    assert!(
        !body.contains("fallback should not run"),
        "must not fail over after first byte: {body}"
    );
    assert_eq!(primary_calls.load(Ordering::SeqCst), 1);
    assert_eq!(fallback_calls.load(Ordering::SeqCst), 0);
    assert!(
        telemetry
            .provider_registry()
            .recent_route_fallbacks()
            .is_empty()
    );
}

#[tokio::test]
async fn route_http_crud_and_snapshot_endpoints_enforce_origin_and_persist_state() {
    let mut cfg = ProviderRegistryConfig::default();
    let backup_id = ProviderId::try_new("agy-backup").unwrap();
    cfg.upsert(ProviderProfileConfig::builtin(
        backup_id,
        ProviderDriverKind::AgyAcp,
    ));
    let (router, telemetry) =
        build_test_router(ProviderRuntimeRegistry::in_memory(cfg, None), None);

    let call = |method: &str, uri: &str, origin: Option<&str>, body: Value| {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "127.0.0.1:8787")
            .header("content-type", "application/json");
        if let Some(o) = origin {
            req = req.header("origin", o);
        }
        req.body(if method == "GET" {
            Body::empty()
        } else {
            Body::from(body.to_string())
        })
        .unwrap()
    };
    let read = |resp: axum::response::Response| async move {
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        (
            status,
            serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
        )
    };

    let route_json = json!({
        "id": "coding",
        "strategy": "priority",
        "members": [
            { "provider": "agy", "role": "primary", "weight": 1 },
            { "provider": "agy-backup", "role": "fallback", "weight": 1 }
        ],
        "fallback_on": ["quota_exhausted"],
        "cooldown_secs": 300,
        "enabled": true
    });

    // Cross-origin POST is rejected with 403.
    let (status, _) = read(
        router
            .clone()
            .oneshot(call(
                "POST",
                "/api/telemetry/routes/upsert",
                Some("https://evil.example"),
                route_json.clone(),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Same-origin upsert succeeds.
    let (status, body) = read(
        router
            .clone()
            .oneshot(call(
                "POST",
                "/api/telemetry/routes/upsert",
                Some("http://127.0.0.1:8787"),
                route_json,
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], true);
    assert_eq!(body["route"]["id"], "coding");

    // GET /api/telemetry/routes lists the new route.
    let (status, list) = read(
        router
            .clone()
            .oneshot(call("GET", "/api/telemetry/routes", None, Value::Null))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["routes"].as_array().unwrap().len(), 1);

    // GET /api/telemetry/routes/coding returns detail; unknown returns 404.
    let (status, detail) = read(
        router
            .clone()
            .oneshot(call(
                "GET",
                "/api/telemetry/routes/coding",
                None,
                Value::Null,
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["route"]["id"], "coding");

    let (status, _) = read(
        router
            .clone()
            .oneshot(call(
                "GET",
                "/api/telemetry/routes/does-not-exist",
                None,
                Value::Null,
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Seed a cooldown and verify GET /api/telemetry/snapshot surfaces routes + cooldowns.
    let _ = telemetry.provider_registry().resolve_route_fallback(
        &RouteId::try_new("coding").unwrap(),
        &ProviderId::agy(),
        None,
        FallbackCondition::QuotaExhausted,
        &[],
        None,
    );
    let (status, snap) = read(
        router
            .clone()
            .oneshot(call("GET", "/api/telemetry/snapshot", None, Value::Null))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(snap["routes"].as_array().unwrap().len(), 1);
    assert_eq!(snap["route_cooldowns"].as_array().unwrap().len(), 1);

    // Clear cooldown via HTTP endpoint.
    let (status, body) = read(
        router
            .clone()
            .oneshot(call(
                "POST",
                "/api/telemetry/routes/cooldown/clear",
                Some("http://127.0.0.1:8787"),
                json!({ "provider_id": "agy" }),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        telemetry
            .provider_registry()
            .active_route_cooldowns()
            .is_empty()
    );

    // Disable route via HTTP endpoint.
    let (status, body) = read(
        router
            .clone()
            .oneshot(call(
                "POST",
                "/api/telemetry/routes/enabled",
                Some("http://127.0.0.1:8787"),
                json!({ "route_id": "coding", "enabled": false }),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["enabled"], false);
    assert!(
        !telemetry
            .provider_registry()
            .route(&RouteId::try_new("coding").unwrap())
            .unwrap()
            .enabled
    );

    // Remove route via HTTP endpoint.
    let (status, body) = read(
        router
            .clone()
            .oneshot(call(
                "POST",
                "/api/telemetry/routes/remove",
                Some("http://127.0.0.1:8787"),
                json!({ "route_id": "coding" }),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["removed"], true);
    assert!(telemetry.provider_registry().routes().is_empty());
}
