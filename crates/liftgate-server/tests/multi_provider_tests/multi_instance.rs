use super::*;

struct InstanceMockBackend {
    tag: String,
    models: Vec<AvailableModel>,
    sessions_created: AtomicUsize,
    aborted_count: Arc<AtomicUsize>,
    prompts: Mutex<Vec<(String, String)>>,
}

impl InstanceMockBackend {
    fn new(tag: &str, models: Vec<AvailableModel>, aborted_count: Arc<AtomicUsize>) -> Self {
        Self {
            tag: tag.to_owned(),
            models,
            sessions_created: AtomicUsize::new(0),
            aborted_count,
            prompts: Mutex::new(Vec::new()),
        }
    }
}

impl liftgate_server::agy_instances::ManagedAgyBackend for InstanceMockBackend {}

impl AcpBackend for InstanceMockBackend {
    fn available_models(&self) -> Vec<AvailableModel> {
        self.models.clone()
    }

    async fn create_session(&self, _system_append: &str) -> Result<SessionNewResult, AcpError> {
        let n = self.sessions_created.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(SessionNewResult {
            session_id: SessionId::try_new(format!("{}_sess_{n}", self.tag)).unwrap(),
            modes: ModesCatalog::default(),
            models: ModelsCatalog {
                available_models: self.models.clone(),
                current_model_id: self.models.first().map(|m| m.model_id.clone()),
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
        session_id: &SessionId,
        prompt: &[AcpPromptBlock],
        updates_tx: mpsc::Sender<SessionUpdatePayload>,
    ) -> Result<PromptTurnResult, AcpError> {
        let text = prompt
            .iter()
            .filter_map(|b| match b {
                AcpPromptBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        self.prompts
            .lock()
            .unwrap()
            .push((session_id.as_str().to_owned(), text.clone()));
        let _ = updates_tx
            .send(SessionUpdatePayload::AgentMessageChunk {
                content: liftgate_types::acp::AcpChunkContent {
                    content_type: "text".to_owned(),
                    text: format!("reply from {}: {text}", self.tag),
                },
            })
            .await;
        Ok(PromptTurnResult {
            stop_reason: "end_turn".to_owned(),
            usage: liftgate_types::acp::AcpUsage {
                input_tokens: 10,
                output_tokens: 5,
                total_tokens: 15,
                ..liftgate_types::acp::AcpUsage::default()
            },
            error: None,
        })
    }

    fn abort_session_nonblocking(&self, _session_id: &SessionId) {
        self.aborted_count.fetch_add(1, Ordering::SeqCst);
    }

    async fn close_session(&self, _session_id: &SessionId) -> Result<(), AcpError> {
        Ok(())
    }

    fn process_telemetry(&self, default_model: &str, acp_mode: &str) -> AcpProcessTelemetry {
        DummyAcpBackend.process_telemetry(default_model, acp_mode)
    }
}

type SpawnLog = Arc<Mutex<Vec<(String, Option<std::path::PathBuf>)>>>;

struct MultiInstanceFixture {
    state: AppState<InstanceMockBackend>,
    default_backend: Arc<InstanceMockBackend>,
    spawn_log: SpawnLog,
    work_aborted: Arc<AtomicUsize>,
}

fn build_multi_instance_state(
    reg_cfg: ProviderRegistryConfig,
    state_root: Option<&std::path::Path>,
) -> MultiInstanceFixture {
    build_multi_instance_state_with_limits(reg_cfg, state_root, GatewayLimits::default())
}

fn build_multi_instance_state_with_limits(
    reg_cfg: ProviderRegistryConfig,
    state_root: Option<&std::path::Path>,
    limits: GatewayLimits,
) -> MultiInstanceFixture {
    let default_aborted = Arc::new(AtomicUsize::new(0));
    let work_aborted = Arc::new(AtomicUsize::new(0));
    let default_backend = Arc::new(InstanceMockBackend::new(
        "default",
        vec![AvailableModel {
            model_id: "gemini-4-carbon-high".to_owned(),
            name: "Default Carbon".to_owned(),
        }],
        Arc::clone(&default_aborted),
    ));
    let spawn_log: SpawnLog = Arc::new(Mutex::new(Vec::new()));
    let spawn_log_cb = Arc::clone(&spawn_log);
    let work_aborted_cb = Arc::clone(&work_aborted);

    let factory: liftgate_server::agy_instances::AgyBackendFactory<InstanceMockBackend> =
        Arc::new(move |profile, data_dir, _proxy| {
            let log = Arc::clone(&spawn_log_cb);
            let aborted = Arc::clone(&work_aborted_cb);
            Box::pin(async move {
                log.lock()
                    .unwrap()
                    .push((profile.id.as_str().to_owned(), data_dir));
                Ok(Arc::new(InstanceMockBackend::new(
                    profile.id.as_str(),
                    vec![
                        AvailableModel {
                            model_id: "gemini-4-carbon-high".to_owned(),
                            name: "Work Carbon".to_owned(),
                        },
                        AvailableModel {
                            model_id: "work-only-model".to_owned(),
                            name: "Work Only".to_owned(),
                        },
                    ],
                    aborted,
                )))
            })
        });

    let registry = match state_root {
        Some(dir) => {
            ProviderRuntimeRegistry::load_from_dir(dir, &ModelId::fallback_primary(), None).unwrap()
        }
        None => ProviderRuntimeRegistry::in_memory(reg_cfg, None),
    };
    let telemetry = Arc::new(TelemetryHub::new());
    telemetry.set_provider_registry(Arc::new(registry));
    let state = AppState {
        backend: Arc::clone(&default_backend),
        agy_backends: Arc::new(
            liftgate_server::agy_instances::AgyBackendPool::with_factory(
                Arc::clone(&default_backend),
                factory,
            ),
        ),
        pool: Arc::new(SessionPool::new(limits)),
        telemetry,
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
    MultiInstanceFixture {
        state,
        default_backend,
        spawn_log,
        work_aborted,
    }
}

#[tokio::test]
async fn two_agy_instances_isolate_backends_session_pool_models_and_telemetry() {
    let mut reg_cfg = ProviderRegistryConfig::default();
    let mut work_prof = ProviderProfileConfig::builtin(
        ProviderId::try_new("agy-work").unwrap(),
        ProviderDriverKind::AgyAcp,
    );
    work_prof.display_name = "Antigravity #2".to_owned();
    work_prof.data_dir = Some(std::path::PathBuf::from("/tmp/agy-work-profile"));
    reg_cfg.upsert(work_prof);

    let MultiInstanceFixture {
        state,
        default_backend,
        spawn_log,
        work_aborted: _,
    } = build_multi_instance_state(reg_cfg, None);
    let app = build_router(state.clone());

    // 1. Same prompt on `agy` and `agy-work` must hit distinct backends & distinct sessions.
    let resp_default = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/agy/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon-high",
                        "stream": false,
                        "input": "hello multi-instance"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_default.status(), StatusCode::OK);
    let body_default: Value =
        serde_json::from_slice(&to_bytes(resp_default.into_body(), 1 << 20).await.unwrap())
            .unwrap();
    let text_default = body_default["output"][0]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(
        text_default.contains("reply from default:"),
        "{text_default}"
    );

    let resp_work = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/agy-work/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon-high",
                        "stream": false,
                        "input": "hello multi-instance"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp_work.status(), StatusCode::OK);
    let body_work: Value =
        serde_json::from_slice(&to_bytes(resp_work.into_body(), 1 << 20).await.unwrap()).unwrap();
    let text_work = body_work["output"][0]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(text_work.contains("reply from agy-work:"), "{text_work}");

    assert_eq!(default_backend.sessions_created.load(Ordering::SeqCst), 1);
    assert_eq!(spawn_log.lock().unwrap().len(), 1);
    assert_eq!(spawn_log.lock().unwrap()[0].0, "agy-work");

    // 2. Follow-up on `agy` and `agy-work` must reuse their own warm session (no cross-hijack).
    for (route, expected_prefix) in [
        ("/p/agy/v1/responses", "reply from default:"),
        ("/p/agy-work/v1/responses", "reply from agy-work:"),
    ] {
        let r2 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(route)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "model": "gemini-4-carbon-high",
                            "stream": false,
                            "input": [
                                { "role": "user", "content": "hello multi-instance" },
                                { "role": "assistant", "content": format!("{expected_prefix} hello multi-instance") },
                                { "role": "user", "content": "follow up" }
                            ]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r2.status(), StatusCode::OK);
        let b2: Value =
            serde_json::from_slice(&to_bytes(r2.into_body(), 1 << 20).await.unwrap()).unwrap();
        let t2 = b2["output"][0]["content"][0]["text"].as_str().unwrap();
        assert!(t2.contains(expected_prefix), "{t2}");
    }
    assert_eq!(default_backend.sessions_created.load(Ordering::SeqCst), 1);

    // 3. `/p/<id>/v1/models` and `/api/telemetry/providers/test` reflect per-instance catalogs.
    let models_default: Value = serde_json::from_slice(
        &to_bytes(
            app.clone()
                .oneshot(
                    Request::builder()
                        .uri("/p/agy/v1/models")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
                .into_body(),
            1 << 20,
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let models_work: Value = serde_json::from_slice(
        &to_bytes(
            app.clone()
                .oneshot(
                    Request::builder()
                        .uri("/p/agy-work/v1/models")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
                .into_body(),
            1 << 20,
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(
        !models_default["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == "work-only-model")
    );
    assert!(
        models_work["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == "work-only-model")
    );

    let test_work: Value = serde_json::from_slice(
        &to_bytes(
            app.clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/telemetry/providers/test")
                        .header("content-type", "application/json")
                        .body(Body::from(json!({ "provider_id": "agy-work" }).to_string()))
                        .unwrap(),
                )
                .await
                .unwrap()
                .into_body(),
            1 << 20,
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(test_work["ok"], true);
    assert_eq!(test_work["models_discovered"], 2);

    // 4. Snapshot reports distinct `provider_id` on each pooled session.
    let snap: Value = serde_json::from_slice(
        &to_bytes(
            app.oneshot(
                Request::builder()
                    .uri("/api/telemetry/snapshot")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
            .into_body(),
            1 << 20,
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let session_pids: Vec<&str> = snap["session_pool"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["provider_id"].as_str())
        .collect();
    assert!(session_pids.contains(&"agy"), "{session_pids:?}");
    assert!(session_pids.contains(&"agy-work"), "{session_pids:?}");
}

#[tokio::test]
async fn upsert_and_remove_evict_agy_backend_and_warm_sessions() {
    let mut reg_cfg = ProviderRegistryConfig::default();
    let mut work_prof = ProviderProfileConfig::builtin(
        ProviderId::try_new("agy-work").unwrap(),
        ProviderDriverKind::AgyAcp,
    );
    work_prof.data_dir = Some(std::path::PathBuf::from("/tmp/agy-work-1"));
    reg_cfg.upsert(work_prof.clone());

    let MultiInstanceFixture {
        state,
        default_backend: _,
        spawn_log,
        work_aborted,
    } = build_multi_instance_state(reg_cfg, None);
    let app = build_router(state.clone());

    // Warm up `agy-work`.
    let r1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/agy-work/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon-high",
                        "stream": false,
                        "input": "warm up"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    assert!(state.agy_backends.cached_backend("agy-work").is_some());
    assert_eq!(spawn_log.lock().unwrap().len(), 1);

    // Upsert with changed `data_dir` -> must evict cached backend and abort warm session.
    work_prof.data_dir = Some(std::path::PathBuf::from("/tmp/agy-work-2"));
    let upsert_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/telemetry/providers/upsert")
                .header("host", "127.0.0.1:8787")
                .header("content-type", "application/json")
                .body(Body::from(json!({ "profile": work_prof }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(upsert_resp.status(), StatusCode::OK);
    assert!(state.agy_backends.cached_backend("agy-work").is_none());
    assert_eq!(work_aborted.load(Ordering::SeqCst), 1);

    // Next request re-spawns with new `data_dir`.
    let r2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/agy-work/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon-high",
                        "stream": false,
                        "input": "warm up again"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    assert_eq!(spawn_log.lock().unwrap().len(), 2);

    // Remove `agy-work` -> evicts backend & session again.
    let rm_resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/telemetry/providers/remove")
                .header("host", "127.0.0.1:8787")
                .header("content-type", "application/json")
                .body(Body::from(json!({ "provider_id": "agy-work" }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rm_resp.status(), StatusCode::OK);
    assert!(state.agy_backends.cached_backend("agy-work").is_none());
    assert_eq!(work_aborted.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn provider_templates_suggest_incremental_ids_and_isolated_dirs() -> std::io::Result<()> {
    let dir = std::env::temp_dir().join(format!("lg-templates-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();

    let MultiInstanceFixture { state, .. } =
        build_multi_instance_state(ProviderRegistryConfig::default(), Some(&dir));
    let app = build_router(state.clone());

    let t1: Value = serde_json::from_slice(
        &to_bytes(
            app.clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/telemetry/provider-templates")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
                .into_body(),
            1 << 20,
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let agy_tpl = t1["templates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["driver"] == "agy_acp")
        .unwrap();
    assert_eq!(agy_tpl["suggested_id"], "agy-2");
    assert_eq!(
        agy_tpl["suggested_display_name"],
        format!("{} #2", ProviderDriverKind::AgyAcp.display_name())
    );
    assert_eq!(agy_tpl["uses_isolated_state_dir"], true);
    assert!(
        agy_tpl["default_data_dir"]
            .as_str()
            .unwrap()
            .contains("agy-2")
    );

    // A retained login directory and an existing profile must both be skipped.
    std::fs::create_dir_all(dir.join("providers/agy-3"))?;
    let agy2 = ProviderProfileConfig::builtin(
        ProviderId::try_new("agy-2").unwrap(),
        ProviderDriverKind::AgyAcp,
    );
    state
        .telemetry
        .provider_registry()
        .upsert_provider(agy2, None)
        .unwrap();

    let t2: Value = serde_json::from_slice(
        &to_bytes(
            app.oneshot(
                Request::builder()
                    .uri("/api/telemetry/provider-templates")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
            .into_body(),
            1 << 20,
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let agy_tpl2 = t2["templates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["driver"] == "agy_acp")
        .unwrap();
    assert_eq!(agy_tpl2["suggested_id"], "agy-4");

    std::fs::remove_dir_all(&dir)
}

#[tokio::test]
async fn idle_reaper_routes_aborts_to_owning_agy_instance_backend() {
    let mut reg_cfg = ProviderRegistryConfig::default();
    let mut work_prof = ProviderProfileConfig::builtin(
        ProviderId::try_new("agy-work").unwrap(),
        ProviderDriverKind::AgyAcp,
    );
    work_prof.data_dir = Some(std::path::PathBuf::from("/tmp/agy-work-reaper"));
    reg_cfg.upsert(work_prof);

    let MultiInstanceFixture {
        state,
        default_backend,
        spawn_log: _,
        work_aborted,
    } = build_multi_instance_state(reg_cfg, None);
    let app = build_router(state.clone());

    for route in ["/p/agy/v1/responses", "/p/agy-work/v1/responses"] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(route)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "model": "gemini-4-carbon-high",
                            "stream": false,
                            "input": "hello reaper"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    let far_future = liftgate_server::telemetry::unix_timestamp_ms()
        + liftgate_server::session_pool::DEFAULT_MAX_IDLE_SESSION_AGE_MS
        + 10_000;
    let reaped = state.pool.reap_expired_idle_sessions_with_pool(
        far_future,
        liftgate_server::session_pool::DEFAULT_MAX_IDLE_SESSION_AGE_MS,
        &state.agy_backends,
    );
    assert_eq!(reaped, 2);
    assert_eq!(default_backend.aborted_count.load(Ordering::SeqCst), 1);
    assert_eq!(work_aborted.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn cross_instance_eviction_aborts_owning_backend_not_incoming() {
    let mut reg_cfg = ProviderRegistryConfig::default();
    let mut agy2_prof = ProviderProfileConfig::builtin(
        ProviderId::try_new("agy-2").unwrap(),
        ProviderDriverKind::AgyAcp,
    );
    agy2_prof.data_dir = Some(std::path::PathBuf::from("/tmp/agy-2-evict-pool"));
    reg_cfg.upsert(agy2_prof);

    let limits = GatewayLimits::try_new(16 * 1024 * 1024, 8 * 1024 * 1024, 128, 1, 32, 60).unwrap();
    let MultiInstanceFixture {
        state,
        default_backend,
        spawn_log: _,
        work_aborted: agy2_aborted,
    } = build_multi_instance_state_with_limits(reg_cfg, None, limits);
    let app = build_router(state.clone());

    // 1. Seed 1 idle session on built-in `agy`.
    let resp1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/agy/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon-high",
                        "stream": false,
                        "input": "first agy turn"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp1.status(), StatusCode::OK);
    assert_eq!(default_backend.aborted_count.load(Ordering::SeqCst), 0);
    assert_eq!(agy2_aborted.load(Ordering::SeqCst), 0);

    // 2. Run a turn on `agy-2`, filling `max_idle_sessions = 1` and evicting `agy`'s idle slot.
    let resp2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/agy-2/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon-high",
                        "stream": false,
                        "input": "evict agy via agy-2"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    assert_eq!(
        default_backend.aborted_count.load(Ordering::SeqCst),
        1,
        "evicting `agy`'s idle session must abort on `agy`'s backend"
    );
    assert_eq!(
        agy2_aborted.load(Ordering::SeqCst),
        0,
        "incoming `agy-2` backend must not receive abort for `agy`'s session"
    );

    // 3. Conversely, running a new turn on `agy` evicts `agy-2`'s slot and aborts on `agy-2`.
    let resp3 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/agy/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon-high",
                        "stream": false,
                        "input": "evict agy-2 via agy"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp3.status(), StatusCode::OK);
    assert_eq!(default_backend.aborted_count.load(Ordering::SeqCst), 1);
    assert_eq!(agy2_aborted.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn telemetry_snapshot_does_not_borrow_default_agy_models_for_unspawned_instance() {
    let mut reg_cfg = ProviderRegistryConfig::default();
    let mut work_prof = ProviderProfileConfig::builtin(
        ProviderId::try_new("agy-work").unwrap(),
        ProviderDriverKind::AgyAcp,
    );
    work_prof.data_dir = Some(std::path::PathBuf::from("/tmp/agy-work-telemetry"));
    reg_cfg.upsert(work_prof);
    reg_cfg.active_provider = ProviderId::try_new("agy-work").unwrap();

    let MultiInstanceFixture {
        state,
        default_backend: _,
        spawn_log: _,
        work_aborted: _,
    } = build_multi_instance_state(reg_cfg, None);
    let app = build_router(state.clone());

    // Before `agy-work` is spawned, telemetry must not borrow `default_backend`'s live catalog.
    assert!(state.agy_backends.cached_backend("agy-work").is_none());
    let before: Value = serde_json::from_slice(
        &to_bytes(
            app.clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri("/api/telemetry/snapshot")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
                .into_body(),
            usize::MAX,
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let before_models = before["available_models"].as_array().unwrap();
    assert!(
        !before_models.iter().any(|m| m["name"] == "Default Carbon"),
        "unspawned custom agy instance must not borrow default agy's live model catalog: {before_models:?}"
    );

    // Once `agy-work` spawns, telemetry surfaces `agy-work`'s own live models.
    let turn = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/agy-work/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon-high",
                        "stream": false,
                        "input": "spawn agy-work"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(turn.status(), StatusCode::OK);

    let after: Value = serde_json::from_slice(
        &to_bytes(
            app.oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/telemetry/snapshot")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
            .into_body(),
            usize::MAX,
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let after_models = after["available_models"].as_array().unwrap();
    assert!(
        after_models
            .iter()
            .any(|m| m["modelId"] == "work-only-model"),
        "spawned agy-work instance should expose its own live models: {after_models:?}"
    );
}
