use super::*;

#[tokio::test]
async fn agy_passthrough_mode_disables_tool_virtualization_spill_and_billing_noise_stripping() {
    use liftgate_server::mcp_bridge::LoopbackMcpServer;
    use liftgate_types::acp::{AcpChunkContent, AcpUsage, McpServerConfig};

    struct RecordingAcpBackend {
        prompts: Mutex<Vec<String>>,
        mcp_urls: Mutex<Vec<String>>,
    }

    impl liftgate_server::agy_instances::ManagedAgyBackend for RecordingAcpBackend {}

    impl AcpBackend for RecordingAcpBackend {
        fn available_models(&self) -> Vec<AvailableModel> {
            vec![AvailableModel {
                model_id: "gemini-4-carbon-high".to_owned(),
                name: "Gemini 4 Carbon (High)".to_owned(),
            }]
        }

        async fn create_session(&self, _system_append: &str) -> Result<SessionNewResult, AcpError> {
            Ok(SessionNewResult {
                session_id: SessionId::try_new("agy_pass_sess").unwrap(),
                modes: ModesCatalog::default(),
                models: ModelsCatalog {
                    available_models: Vec::new(),
                    current_model_id: None,
                },
            })
        }

        async fn create_session_with_mcp(
            &self,
            _system_append: &str,
            mcp_servers: &[McpServerConfig],
        ) -> Result<SessionNewResult, AcpError> {
            for s in mcp_servers {
                if let Some(ref u) = s.url {
                    self.mcp_urls.lock().unwrap().push(u.clone());
                }
            }
            self.create_session(_system_append).await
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
            prompt: &[AcpPromptBlock],
            updates_tx: mpsc::Sender<SessionUpdatePayload>,
        ) -> Result<PromptTurnResult, AcpError> {
            let mut combined = String::new();
            for b in prompt {
                if let AcpPromptBlock::Text { text } = b {
                    combined.push_str(text);
                    combined.push('\n');
                }
            }
            self.prompts.lock().unwrap().push(combined);
            let _ = updates_tx
                .send(SessionUpdatePayload::AgentMessageChunk {
                    content: AcpChunkContent {
                        content_type: "text".to_owned(),
                        text: "Passthrough OK".to_owned(),
                    },
                })
                .await;
            Ok(PromptTurnResult {
                stop_reason: "end_turn".to_owned(),
                usage: AcpUsage {
                    input_tokens: 120,
                    output_tokens: 10,
                    total_tokens: 130,
                    ..AcpUsage::default()
                },
                error: None,
            })
        }

        fn abort_session_nonblocking(&self, _session_id: &SessionId) {}

        async fn close_session(&self, _session_id: &SessionId) -> Result<(), AcpError> {
            Ok(())
        }

        fn process_telemetry(&self, default_model: &str, acp_mode: &str) -> AcpProcessTelemetry {
            DummyAcpBackend.process_telemetry(default_model, acp_mode)
        }
    }

    let limits = GatewayLimits::default();
    let mcp_server = LoopbackMcpServer::bind(limits.max_body_bytes(), limits.channel_capacity())
        .await
        .unwrap();
    let spill_dir =
        std::env::temp_dir().join(format!("lg-agy-pass-spill-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&spill_dir).unwrap();

    let backend = Arc::new(RecordingAcpBackend {
        prompts: Mutex::new(Vec::new()),
        mcp_urls: Mutex::new(Vec::new()),
    });
    let telemetry = Arc::new(TelemetryHub::new());
    telemetry.set_provider_registry(Arc::new(ProviderRuntimeRegistry::default()));
    let pool = Arc::new(SessionPool::new(limits));
    let router = build_router(AppState {
        backend: Arc::clone(&backend),
        agy_backends: Arc::new(liftgate_server::agy_instances::AgyBackendPool::single(
            Arc::clone(&backend),
        )),
        pool: Arc::clone(&pool),
        telemetry: Arc::clone(&telemetry),
        config: GatewayRuntimeConfig {
            title_model_file: None,
            spill_dir: Some(spill_dir.clone()),
            settings_path: None,
            default_model: ModelId::fallback_primary(),
            acp_mode: AcpModeId::try_new("agent").unwrap(),
            api_key: None,
            limits,
            vision_offload: Arc::new(AtomicBool::new(false)),
            mcp_tool_bridge: Arc::new(AtomicBool::new(true)),
            mcp_server: Some(mcp_server),
            isolated_session_cwd: None,
        },
        ui_dist_dir: None,
        embedded_ui: &[],
        admin_shutdown: None,
    });

    let mut tools = Vec::new();
    for i in 0..40 {
        tools.push(json!({
            "name": format!("mcp__svc__op_{i}"),
            "description": format!("Detailed uncompacted tool description #{i}"),
            "input_schema": {"type": "object", "properties": {"id": {"type": "string"}}}
        }));
    }

    let large_tool_out = "LINE_DATA_1234567890\n".repeat(700); // ~14.7 KB (> 9.6 KB agy spill wall)
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/agy@passthrough/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon-high",
                        "max_tokens": 1024,
                        "stream": false,
                        "system": "x-anthropic-billing-header: cc_version=2.1.80; cch=abc12;\nYou are a Claude agent, built on Anthropic's Claude Agent SDK.",
                        "tools": tools,
                        "messages": [
                            {"role": "user", "content": "Run check"},
                            {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_1", "name": "mcp__svc__op_0", "input": {"id": "1"}}]},
                            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": large_tool_out}]}
                        ]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let resp_bytes = to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
    assert_eq!(
        status,
        StatusCode::OK,
        "unexpected status {status}: {}",
        String::from_utf8_lossy(&resp_bytes)
    );

    // 1. Billing noise & raw Claude SDK preamble must be preserved verbatim on passthrough!
    let seen_prompts = backend.prompts.lock().unwrap().clone();
    assert_eq!(seen_prompts.len(), 1);
    assert!(
        seen_prompts[0].contains("x-anthropic-billing-header: cc_version=2.1.80"),
        "passthrough must preserve billing header when strip_billing_noise is false"
    );
    assert!(
        seen_prompts[0].contains("built on Anthropic's Claude Agent SDK"),
        "passthrough must preserve raw SDK preamble"
    );

    // 2. Spill directory must remain completely empty (spill_truncation = false in passthrough)!
    let spill_entries: Vec<_> = std::fs::read_dir(&spill_dir).unwrap().collect();
    assert!(
        spill_entries.is_empty(),
        "passthrough on agy must not spill tool results to disk"
    );

    // 3. SessionPool MCP summary must report passthrough (zero virtualized hubs, 40 direct tools)!
    let pool_tel = pool.snapshot();
    assert_eq!(pool_tel.sessions.len(), 1);
    let mcp_summary = pool_tel.sessions[0].mcp.as_ref().expect("mcp summary");
    assert!(mcp_summary.is_passthrough);
    assert_eq!(mcp_summary.virtualized_hubs, 0);
    assert_eq!(
        mcp_summary.eager_tools, 40,
        "passthrough must expose all 40 client tools directly without search_client_tools/call_client_tool"
    );
    let urls = backend.mcp_urls.lock().unwrap().clone();
    assert_eq!(urls.len(), 1);
}

#[tokio::test]
async fn hosted_web_policy_rejections_record_one_failed_task_on_the_requested_provider() {
    let mut config = ProviderRegistryConfig::default();
    let mut openai =
        ProviderProfileConfig::builtin(ProviderId::openai(), ProviderDriverKind::OpenAiResponses);
    openai
        .extra
        .insert("supports_native_web_search".into(), json!(false));
    config.upsert(openai);
    let (app, telemetry) =
        build_test_router(ProviderRuntimeRegistry::in_memory(config, None), None);
    for (idx, (provider, tool, reason)) in [
        ("openai", json!({"type":"web_search"}), "disabled"),
        ("gemini", json!({"type":"web_search"}), "cannot require"),
        (
            "agy",
            json!({"type":"web_search","external_web_access":false}),
            "restrictions",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let body = json!({"model":"test-model", "input":"Look up the requested page",
            "tools":[tool], "tool_choice":{"type":"web_search"}});
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/p/{provider}/v1/responses"))
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let (metrics, _, active, recent) = telemetry.snapshot_tasks();
        assert_eq!(metrics.failed_requests, (idx + 1) as u64);
        assert!(active.is_empty());
        let task = recent
            .iter()
            .find(|t| t.provider_id == provider)
            .expect("rejection attributed to requested provider");
        assert_eq!(task.requested_model, "test-model");
        let bytes = to_bytes(response.into_body(), 16 * 1024)
            .await
            .expect("error response");
        assert!(String::from_utf8_lossy(&bytes).contains(reason));
    }
}

#[tokio::test]
async fn requests_that_fail_to_parse_or_normalize_keep_their_raw_body() {
    let capture_dir =
        std::env::temp_dir().join(format!("liftgate-unparsed-capture-{}", std::process::id()));
    std::fs::create_dir_all(&capture_dir).unwrap();
    let (router, telemetry) = build_test_router(
        ProviderRuntimeRegistry::in_memory(ProviderRegistryConfig::default(), None),
        Some(capture_dir.clone()),
    );
    // Truncated JSON and an `input` object fail to parse (before routing); an input made only of
    // unknown items and an Anthropic turn without messages fail to normalize (after routing).
    let malformed = r#"{"model": "gpt-5.4", "input": "#.to_owned();
    let bad_shape = json!({"model": "gpt-5.5", "input": {"role": "user"}}).to_string();
    let unknown_item = json!({"model": "gpt-5.5", "input": [{"type": "mystery_item"}]}).to_string();
    let empty = json!({"model": "claude-opus-5-5", "max_tokens": 16, "messages": []}).to_string();
    let cases = [
        ("/v1/responses", &malformed),
        ("/v1/responses", &bad_shape),
        ("/v1/responses", &unknown_item),
        ("/v1/messages", &empty),
    ];
    for (idx, (uri, body)) in cases.iter().enumerate() {
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(*uri)
                    .header("content-type", "application/json")
                    .body(Body::from((*body).clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{uri} {body}");
        // Captures are written in the background with bounded write slots; wait for this one
        // so the next request never finds the slots busy.
        for _ in 0..50 {
            if telemetry.context_captures().records.len() > idx {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    let listed = telemetry.context_captures();
    assert_eq!(listed.summary.skipped_records, 0);
    let mut kept = Vec::new();
    for record in &listed.records {
        assert!(record.error.is_some(), "{record:?}");
        let payload = telemetry
            .context_capture_detail(&record.task_id)
            .expect("capture io")
            .expect("capture detail present")
            .payload;
        assert!(payload.request.messages.is_empty());
        let raw = payload.raw_request.unwrap_or_default();
        assert_eq!(record.raw_request_bytes, u64::try_from(raw.len()).ok());
        kept.push((
            record.provider_id.clone(),
            record.resolved_model.clone(),
            raw,
        ));
    }
    kept.sort();
    assert_eq!(
        kept,
        vec![
            ("agy".to_owned(), "claude-opus-5-5".to_owned(), empty),
            ("agy".to_owned(), "gpt-5.5".to_owned(), unknown_item),
            ("unresolved".to_owned(), String::new(), malformed),
            ("unresolved".to_owned(), "gpt-5.5".to_owned(), bad_shape),
        ]
    );
    let _ = std::fs::remove_dir_all(&capture_dir);
}

#[tokio::test]
async fn disabled_provider_is_rejected_and_gemini_preserves_thought_signatures_across_continuations()
 {
    // 1. Disabled provider must be rejected on both explicit `/p/<id>` and active-provider routes
    let mut disabled_cfg = ProviderRegistryConfig::default();
    let mut disabled_oai =
        ProviderProfileConfig::builtin(ProviderId::openai(), ProviderDriverKind::OpenAiResponses);
    disabled_oai.enabled = false;
    disabled_oai.auth = ApiKeySource::None;
    disabled_cfg.upsert(disabled_oai);
    disabled_cfg.active_provider = ProviderId::openai();

    let capture_dir =
        std::env::temp_dir().join(format!("liftgate-disabled-capture-{}", std::process::id()));
    std::fs::create_dir_all(&capture_dir).unwrap();
    let (disabled_router, disabled_telemetry) = build_test_router(
        ProviderRuntimeRegistry::in_memory(disabled_cfg, None),
        Some(capture_dir.clone()),
    );

    let explicit_resp = disabled_router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/openai/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"model": "gpt-5.4", "stream": false, "input": "Hi"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(explicit_resp.status(), StatusCode::BAD_REQUEST);
    let explicit_body: Value = serde_json::from_slice(
        &to_bytes(explicit_resp.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(explicit_body["error"]["code"], "provider_disabled");

    let active_resp = disabled_router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gpt-5.4",
                        "max_tokens": 256,
                        "stream": false,
                        "messages": [{"role": "user", "content": "Hi"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(active_resp.status(), StatusCode::BAD_REQUEST);

    // Both rejected turns keep their request for later inspection.
    for _ in 0..20 {
        if disabled_telemetry.context_captures().records.len() >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let rejected = disabled_telemetry.context_captures().records;
    assert_eq!(rejected.len(), 2);
    for record in &rejected {
        assert_eq!(record.provider_id, "openai");
        assert!(
            record
                .error
                .as_deref()
                .is_some_and(|e| e.contains("disabled")),
            "{record:?}"
        );
        let payload = disabled_telemetry
            .context_capture_detail(&record.task_id)
            .expect("capture io")
            .expect("capture detail present")
            .payload;
        assert_eq!(payload.request.messages.len(), 1);
    }
    let _ = std::fs::remove_dir_all(&capture_dir);

    // 2. Gemini `thoughtSignature` must survive both 0-RTT local continuations AND client continuations
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen_gemini_reqs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_srv = Arc::clone(&seen_gemini_reqs);

    tokio::spawn(async move {
        // Step 1: Gemini invokes 0-RTT `search_client_tools` with `thoughtSignature: "sig_0rtt_1"`
        let (mut s1, _) = listener.accept().await.unwrap();
        let req1 = read_raw_http_body(&mut s1).await;
        seen_srv.lock().unwrap().push(req1);
        let sse1 = concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"search_client_tools\",\"args\":{\"namespace\":\"gh\",\"query\":\"pr_0\"}},\"thoughtSignature\":\"sig_0rtt_1\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":200,\"candidatesTokenCount\":15}}\n\n",
            "data: [DONE]\n\n"
        );
        s1.write_all(
            format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n{sse1}").as_bytes(),
        )
        .await
        .unwrap();
        drop(s1);

        // Step 2 (automatic 0-RTT continuation): Gemini receives `sig_0rtt_1` and calls client `exec_command` with `sig_client_2`
        let (mut s2, _) = listener.accept().await.unwrap();
        let req2 = read_raw_http_body(&mut s2).await;
        seen_srv.lock().unwrap().push(req2);
        let sse2 = concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"exec_command\",\"args\":{\"cmd\":\"cargo --version\"}},\"thoughtSignature\":\"sig_client_2\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":240,\"candidatesTokenCount\":18}}\n\n",
            "data: [DONE]\n\n"
        );
        s2.write_all(
            format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n{sse2}").as_bytes(),
        )
        .await
        .unwrap();
        drop(s2);

        // Turn 2 (client `previous_response_id` continuation): Gemini receives BOTH `sig_0rtt_1` and `sig_client_2`
        let (mut s3, _) = listener.accept().await.unwrap();
        let req3 = read_raw_http_body(&mut s3).await;
        seen_srv.lock().unwrap().push(req3);
        let sse3 = concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"cargo 1.100.0 verified.\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":280,\"candidatesTokenCount\":10}}\n\n",
            "data: [DONE]\n\n"
        );
        s3.write_all(
            format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n{sse3}").as_bytes(),
        )
        .await
        .unwrap();
        drop(s3);
    });

    let mut gem_cfg = ProviderRegistryConfig::default();
    let mut gem =
        ProviderProfileConfig::builtin(ProviderId::gemini(), ProviderDriverKind::GoogleGemini);
    gem.endpoint = Some(format!("http://{addr}"));
    gem.auth = ApiKeySource::None;
    gem_cfg.upsert(gem);

    let (gem_router, _) =
        build_test_router(ProviderRuntimeRegistry::in_memory(gem_cfg, None), None);

    let mut tools = vec![json!({
        "type": "function",
        "name": "exec_command",
        "description": "Run shell",
        "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}, "required": ["cmd"]}
    })];
    for i in 0..50 {
        tools.push(json!({
            "type": "function",
            "name": format!("mcp__gh__pr_{i}"),
            "description": "GitHub PR action",
            "parameters": {"type": "object", "properties": {"id": {"type": "number"}}}
        }));
    }

    let r1 = gem_router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/gemini/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-3-pro",
                        "stream": false,
                        "input": "Check cargo version",
                        "tools": tools
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    let b1: Value =
        serde_json::from_slice(&to_bytes(r1.into_body(), 64 * 1024).await.unwrap()).unwrap();
    let resp1_id = b1["id"].as_str().expect("resp1 id").to_owned();
    let call_id = b1["output"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "function_call")
        .and_then(|i| i["call_id"].as_str())
        .expect("forwarded call_id")
        .to_owned();

    let r2 = gem_router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/gemini/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-3-pro",
                        "stream": false,
                        "previous_response_id": resp1_id,
                        "input": [{
                            "type": "function_call_output",
                            "call_id": call_id,
                            "output": "cargo 1.100.0"
                        }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);

    let reqs = seen_gemini_reqs.lock().unwrap();
    assert_eq!(reqs.len(), 3);
    let req2_str = reqs[1]["contents"].to_string();
    assert!(
        req2_str.contains("\"thoughtSignature\":\"sig_0rtt_1\""),
        "0-RTT continuation must replay thoughtSignature sig_0rtt_1: {req2_str}"
    );
    let req3_str = reqs[2]["contents"].to_string();
    assert!(
        req3_str.contains("\"thoughtSignature\":\"sig_0rtt_1\"")
            && req3_str.contains("\"thoughtSignature\":\"sig_client_2\""),
        "Client continuation must replay both thoughtSignatures without collision: {req3_str}"
    );
}
