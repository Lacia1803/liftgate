use super::*;

#[tokio::test]
async fn suspended_mcp_graceful_unwind_on_user_interrupt_model_switch_compact_close_and_runtime_toggle()
 {
    let tmp_dir =
        std::env::temp_dir().join(format!("liftgate-mcp-unwind-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let settings_path = tmp_dir.join("settings.json");
    let subtest_e_cancel = Arc::new(tokio::sync::Notify::new());

    let backend = Arc::new(MockAcpBackend::new(vec![
        // 1. Subtest A: Suspends on `Bash`, then unwound on `Esc` user interrupt (no `ToolResult`)
        MockScript::McpInteractive {
            steps: vec![McpMockStep::CallTool {
                usage_used: 6_000,
                thoughts: vec![],
                pre_text_templates: vec![],
                mcp_name: "Bash".to_owned(),
                arguments: json!({ "command": "sleep 60" }),
                expect_reply_substrings: vec![],
            }],
            cancelled_usage: AcpUsage {
                input_tokens: 5_900,
                output_tokens: 100,
                cached_read_tokens: 0,
                cached_write_tokens: 0,
                thought_tokens: 0,
                total_tokens: 6_000,
            },
        },
        // Warm prompt on same `sess_1` after `Esc` interrupt -> suspends on `Read` for Subtest B (model switch)!
        MockScript::McpInteractive {
            steps: vec![McpMockStep::CallTool {
                usage_used: 6_800,
                thoughts: vec![],
                pre_text_templates: vec![],
                mcp_name: "Read".to_owned(),
                arguments: json!({ "file_path": "AGENTS.md" }),
                expect_reply_substrings: vec![],
            }],
            cancelled_usage: AcpUsage {
                input_tokens: 800,
                output_tokens: 90,
                cached_read_tokens: 5_910,
                cached_write_tokens: 0,
                thought_tokens: 0,
                total_tokens: 6_800,
            },
        },
        // Warm prompt on same `sess_1` after model switch (`claude-opus-4-6-thinking`) -> suspends on `Read` for Subtest C (`/compact`)!
        MockScript::McpInteractive {
            steps: vec![McpMockStep::CallTool {
                usage_used: 7_500,
                thoughts: vec![],
                pre_text_templates: vec![],
                mcp_name: "Read".to_owned(),
                arguments: json!({ "file_path": "Cargo.toml" }),
                expect_reply_substrings: vec![],
            }],
            cancelled_usage: AcpUsage {
                input_tokens: 700,
                output_tokens: 80,
                cached_read_tokens: 6_720,
                cached_write_tokens: 0,
                thought_tokens: 0,
                total_tokens: 7_500,
            },
        },
        // Warm `/compact` summarization turn on same `sess_1` (retires `sess_1` on completion!)
        MockScript::Immediate {
            thoughts: vec![],
            chunks_template: vec!["<summary>Compacted conversation summary.</summary>".to_owned()],
        },
        // 2. Subtest D1 (`sess_2`): Suspends on `Bash`, then manually closed via `POST /api/telemetry/sessions/sess_2/close`
        MockScript::McpInteractive {
            steps: vec![McpMockStep::CallTool {
                usage_used: 5_000,
                thoughts: vec![],
                pre_text_templates: vec![],
                mcp_name: "Bash".to_owned(),
                arguments: json!({ "command": "echo hold" }),
                expect_reply_substrings: vec![],
            }],
            cancelled_usage: AcpUsage::default(),
        },
        // 3. Subtest D2 (`sess_3`): Runtime toggle `POST /api/telemetry/mcp-tool-bridge` -> pure XML!
        MockScript::Immediate {
            thoughts: vec![],
            chunks_template: vec![
                "<agy_tool_call_{NONCE}>{\"name\":\"Bash\",\"arguments\":{\"command\":\"pwd\"}}</agy_tool_call_{NONCE}>".to_owned(),
            ],
        },
        // 4. Subtest E (`sess_4`): Streaming SSE client disconnect mid-MCP-turn cleanly soft-cancels & releases active lease!
        MockScript::SoftCancellableHang {
            cancel_rx: Arc::clone(&subtest_e_cancel),
            cancelled_usage: AcpUsage {
                input_tokens: 4_000,
                output_tokens: 40,
                cached_read_tokens: 0,
                cached_write_tokens: 0,
                thought_tokens: 20,
                total_tokens: 4_060,
            },
            initial_updates: vec![SessionUpdatePayload::AgentMessageChunk {
                content: AcpChunkContent {
                    content_type: "text".to_owned(),
                    text: "Starting MCP streaming step...".to_owned(),
                },
            }],
        },
    ]));
    backend.enable_soft_cancel();

    let state = test_state_with_mcp(Arc::clone(&backend), 30, Some(settings_path.clone())).await;
    let app = build_router(state.clone());

    let tools = json!([
        {
            "name": "Bash",
            "description": "Run shell command",
            "input_schema": {
                "type": "object",
                "properties": { "command": { "type": "string" } },
                "required": ["command"]
            }
        },
        {
            "name": "Read",
            "description": "Read file",
            "input_schema": {
                "type": "object",
                "properties": { "file_path": { "type": "string" } },
                "required": ["file_path"]
            }
        }
    ]);

    // --- Subtest A: User `Esc` interrupt (discards assistant `tool_use` and sends replacement user prompt) ---
    let a1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon-high",
                        "max_tokens": 1024,
                        "system": "Coding assistant.",
                        "tools": tools,
                        "messages": [{ "role": "user", "content": "Run a slow command." }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(a1.status(), StatusCode::OK);
    assert_eq!(state.pool.snapshot().suspended_mcp_sessions, 1);

    // User presses Esc while `sleep 60` runs -> harness discards assistant turn and sends `[user_1, user_2]`!
    let a2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon-high",
                        "max_tokens": 1024,
                        "system": "Coding assistant.",
                        "tools": tools,
                        "messages": [
                            { "role": "user", "content": "Run a slow command." },
                            { "role": "user", "content": "Actually read AGENTS.md instead." }
                        ]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(a2.status(), StatusCode::OK);
    let a2_json: Value =
        serde_json::from_slice(&a2.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let read_toolu_id = a2_json["content"][0]["id"].as_str().unwrap().to_owned();
    assert_eq!(a2_json["content"][0]["name"], "Read");
    // Unwound and reused `sess_1` (zero new sessions created)!
    assert_eq!(state.pool.snapshot().total_sessions_created, 1);
    assert_eq!(
        backend.recorded_prompts.lock().unwrap()[1].session_id,
        "sess_1"
    );

    // --- Subtest B: Mid-suspension model switch (`gemini-4-carbon-high` -> `claude-opus-4-6-thinking`) ---
    let b1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "claude-opus-4-6",
                        "max_tokens": 2048,
                        "thinking": { "type": "enabled", "budget_tokens": 1024 },
                        "system": "Coding assistant.",
                        "tools": tools,
                        "messages": [
                            { "role": "user", "content": "Run a slow command." },
                            { "role": "user", "content": "Actually read AGENTS.md instead." },
                            {
                                "role": "assistant",
                                "content": [{
                                    "type": "tool_use",
                                    "id": read_toolu_id,
                                    "name": "Read",
                                    "input": { "file_path": "AGENTS.md" }
                                }]
                            },
                            {
                                "role": "user",
                                "content": [{
                                    "type": "tool_result",
                                    "tool_use_id": read_toolu_id,
                                    "content": "# Repository Guidelines\n"
                                }]
                            }
                        ]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(b1.status(), StatusCode::OK);
    let b1_json: Value =
        serde_json::from_slice(&b1.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let cargo_toolu_id = b1_json["content"][0]["id"].as_str().unwrap().to_owned();
    assert_eq!(state.pool.snapshot().total_sessions_created, 1);
    assert!(
        backend
            .recorded_models
            .lock()
            .unwrap()
            .iter()
            .any(|m| m.contains("claude-opus-5-5-high"))
    );

    // --- Subtest C: `/compact` summarization while `sess_1` is suspended on `Read(Cargo.toml)` ---
    let c1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "claude-opus-4-6",
                        "max_tokens": 2048,
                        "system": "You are a helpful AI assistant tasked with summarizing conversations.",
                        "messages": [
                            { "role": "user", "content": "Run a slow command." },
                            { "role": "user", "content": "Actually read AGENTS.md instead." },
                            {
                                "role": "assistant",
                                "content": [{
                                    "type": "tool_use",
                                    "id": read_toolu_id,
                                    "name": "Read",
                                    "input": { "file_path": "AGENTS.md" }
                                }]
                            },
                            {
                                "role": "user",
                                "content": [{
                                    "type": "tool_result",
                                    "tool_use_id": read_toolu_id,
                                    "content": "# Repository Guidelines\n"
                                }]
                            },
                            {
                                "role": "assistant",
                                "content": [{
                                    "type": "tool_use",
                                    "id": cargo_toolu_id,
                                    "name": "Read",
                                    "input": { "file_path": "Cargo.toml" }
                                }]
                            },
                            {
                                "role": "user",
                                "content": "Your task is to create a detailed summary of the conversation so far, paying close attention to the user's explicit requests and your previous actions."
                            }
                        ]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(c1.status(), StatusCode::OK);
    let c1_json: Value =
        serde_json::from_slice(&c1.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert!(
        c1_json["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Compacted conversation summary")
    );
    // Compaction reused `sess_1` and then retired it!
    assert_eq!(state.pool.snapshot().total_sessions_created, 1);
    assert_eq!(state.pool.snapshot().suspended_mcp_sessions, 0);
    assert_eq!(state.pool.snapshot().idle_cached_sessions, 0);

    // --- Subtest D: Manual close of `Suspended` session + runtime toggle `/api/telemetry/mcp-tool-bridge` ---
    let d1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon-high",
                        "max_tokens": 1024,
                        "tools": tools,
                        "messages": [{ "role": "user", "content": "Hold suspended." }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(d1.status(), StatusCode::OK);

    // Check `/api/telemetry/snapshot` JSON contract (`mcp_tool_bridge_enabled: true`, `state: "suspended"`)
    let snap_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/telemetry/snapshot")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let snap_json: Value =
        serde_json::from_slice(&snap_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(snap_json["mcp_tool_bridge_enabled"], true);
    assert_eq!(snap_json["session_pool"]["suspended_mcp_sessions"], 1);
    assert_eq!(
        snap_json["session_pool"]["sessions"][0]["state"],
        "suspended"
    );
    let susp_sid = snap_json["session_pool"]["sessions"][0]["session_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Manually close the `Suspended` session via `/api/telemetry/sessions/{id}/close`
    let close_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/telemetry/sessions/{susp_sid}/close"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(close_resp.status(), StatusCode::OK);
    let close_json: Value =
        serde_json::from_slice(&close_resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(close_json["closed"], true);
    assert_eq!(state.pool.snapshot().suspended_mcp_sessions, 0);

    // Toggle MCP Tool Bridge OFF at runtime and verify `settings.json` persistence + pure XML fallback!
    let toggle_off = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/telemetry/mcp-tool-bridge")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(toggle_off.status(), StatusCode::OK);
    let toggle_json: Value =
        serde_json::from_slice(&toggle_off.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(toggle_json["mcp_tool_bridge_enabled"], false);
    let persisted_settings: Value =
        serde_json::from_slice(&std::fs::read(&settings_path).unwrap()).unwrap();
    assert_eq!(persisted_settings["mcp_tool_bridge"], false);

    let xml_turn = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon-high",
                        "max_tokens": 1024,
                        "tools": tools,
                        "messages": [{ "role": "user", "content": "Run pwd in XML mode." }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(xml_turn.status(), StatusCode::OK);
    let xml_json: Value =
        serde_json::from_slice(&xml_turn.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(xml_json["stop_reason"], "tool_use");
    assert_eq!(xml_json["content"][0]["name"], "Bash");
    // Session 3 must have been created with `mcp_servers == []`!
    {
        let recorded_mcp = backend.session_mcp_servers.lock().unwrap();
        assert!(
            recorded_mcp
                .iter()
                .find(|(sid, _)| sid == "sess_3")
                .unwrap()
                .1
                .is_empty()
        );
    }

    // --- Subtest E: Toggle MCP Tool Bridge back ON and drop an in-flight SSE stream (client disconnect) ---
    let toggle_on = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/telemetry/mcp-tool-bridge?enabled=true")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(toggle_on.status(), StatusCode::OK);
    backend.enable_soft_cancel_with_notify(subtest_e_cancel);

    let sse_resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon-high",
                        "stream": true,
                        "max_tokens": 1024,
                        "tools": tools,
                        "messages": [{ "role": "user", "content": "Stream and disconnect." }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);
    let mut sse_body = sse_resp.into_body();
    // Wait until the first SSE data frame arrives (proving `sess_4` MCP driver is actively mid-turn)
    let first_frame = sse_body.frame().await.expect("first SSE frame").unwrap();
    assert!(!first_frame.into_data().unwrap().is_empty());
    // Simulate client disconnect by dropping the SSE body stream!
    drop(sse_body);

    // Driver must immediately cancel and release its active lease cleanly (zero leaked active sessions)
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let snap = state.pool.snapshot();
        if snap.active_leased_sessions == 0 {
            assert_eq!(snap.idle_cached_sessions, 2);
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for disconnected MCP SSE turn to release active session lease: snap={snap:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn dropping_session_pool_with_parked_mcp_session_breaks_cycle_and_revokes_token() {
    let backend = Arc::new(MockAcpBackend::new(vec![
        MockScript::McpInteractive {
            steps: vec![McpMockStep::CallTool {
                usage_used: 4_000,
                thoughts: vec![],
                pre_text_templates: vec![],
                mcp_name: "Bash".to_owned(),
                arguments: json!({ "command": "pwd" }),
                expect_reply_substrings: vec![],
            }],
            cancelled_usage: AcpUsage::default(),
        },
        MockScript::McpInteractive {
            steps: vec![McpMockStep::CallTool {
                usage_used: 4_200,
                thoughts: vec![],
                pre_text_templates: vec![],
                mcp_name: "Bash".to_owned(),
                arguments: json!({ "command": "ls" }),
                expect_reply_substrings: vec![],
            }],
            cancelled_usage: AcpUsage::default(),
        },
    ]));

    let tools = json!([{
        "name": "Bash",
        "description": "Execute shell command",
        "input_schema": {
            "type": "object",
            "properties": { "command": { "type": "string" } },
            "required": ["command"]
        }
    }]);

    // Part 1: Dropping the sole external `Arc<SessionPool>` with a parked `SuspendedMcpEntry`
    // must break cleanly with zero cycle and unregister `McpSessionHandle`.
    let state = test_state_with_mcp(Arc::clone(&backend), 30, None).await;
    let weak_pool = Arc::downgrade(&state.pool);
    let _mcp_server_keepalive = state.config.mcp_server.clone().expect("mcp server bound");
    let app = build_router(state);

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon-high",
                        "max_tokens": 1024,
                        "tools": tools,
                        "messages": [{ "role": "user", "content": "Park on MCP tool." }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let _ = resp.into_body().collect().await.unwrap();

    let sess1_mcp_url = {
        let servers = backend.session_mcp_servers.lock().unwrap();
        servers
            .iter()
            .find(|(sid, _)| sid == "sess_1")
            .and_then(|(_, cfgs)| cfgs.first())
            .and_then(|c| c.url.clone())
            .expect("sess_1 MCP capability URL")
    };
    let (alive_status, _) = post_loopback_mcp_json(
        &sess1_mcp_url,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {} }),
    )
    .await;
    assert_eq!(alive_status, 200);

    // Drop router (the final external owner of `Arc<SessionPool>`).
    drop(app);
    assert!(
        weak_pool.upgrade().is_none(),
        "parked run_mcp_session_driver must not hold a strong Arc<SessionPool> cycle"
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let (status, _) = post_loopback_mcp_json(
            &sess1_mcp_url,
            &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
        )
        .await;
        if status == 401 && backend.aborted_count.load(Ordering::SeqCst) >= 1 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for parked MCP session handle unregistration: last_status={status}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Part 2: `SessionPool::clear_for_shutdown()` drains parked entries and zeroes retained bytes.
    let state2 = test_state_with_mcp(Arc::clone(&backend), 30, None).await;
    let app2 = build_router(state2.clone());
    let resp2 = app2
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon-high",
                        "max_tokens": 1024,
                        "tools": tools,
                        "messages": [{ "role": "user", "content": "Park second session." }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    let _ = resp2.into_body().collect().await.unwrap();
    assert_eq!(state2.pool.snapshot().suspended_mcp_sessions, 1);
    assert!(state2.pool.retained_memory_bytes().0 > 0);

    let sess2_mcp_url = {
        let servers = backend.session_mcp_servers.lock().unwrap();
        servers
            .iter()
            .find(|(sid, _)| sid == "sess_2")
            .and_then(|(_, cfgs)| cfgs.first())
            .and_then(|c| c.url.clone())
            .expect("sess_2 MCP capability URL")
    };
    state2.pool.clear_for_shutdown();
    assert_eq!(state2.pool.snapshot().suspended_mcp_sessions, 0);
    assert_eq!(state2.pool.retained_memory_bytes().0, 0);

    let deadline2 = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let (status, _) = post_loopback_mcp_json(
            &sess2_mcp_url,
            &json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {} }),
        )
        .await;
        if status == 401 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline2,
            "timed out waiting for clear_for_shutdown MCP unregistration"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn mcp_warm_session_silent_first_token_stall_replays_onto_fresh_session() {
    let warm_stalled = Arc::new(tokio::sync::Notify::new());

    let backend = Arc::new(MockAcpBackend::new(vec![
        // 1) Turn 1 (`sess_1`): warms MCP session
        MockScript::McpInteractive {
            steps: vec![McpMockStep::FinalReply {
                usage_used: 42_000,
                thoughts: vec![],
                chunks_template: vec!["索引路径由优化器统一评估。".to_owned()],
                final_usage: AcpUsage {
                    input_tokens: 42_000,
                    output_tokens: 40,
                    cached_read_tokens: 0,
                    cached_write_tokens: 0,
                    thought_tokens: 0,
                    total_tokens: 42_040,
                },
            }],
            cancelled_usage: AcpUsage::default(),
        },
        // 2) Turn 2 on warm `sess_1`: emits pre-LLM `UsageUpdate` + `Unknown` then stalls silently
        MockScript::McpInteractive {
            steps: vec![McpMockStep::StallUntilCancelled {
                pre_updates: vec![
                    SessionUpdatePayload::UsageUpdate {
                        used: 42_300,
                        size: 1_048_576,
                    },
                    SessionUpdatePayload::Unknown,
                ],
                entered_stall: Some(Arc::clone(&warm_stalled)),
            }],
            cancelled_usage: AcpUsage::default(),
        },
        // 3) Turn 2 cold replay onto `sess_2`: streams answer cleanly
        MockScript::McpInteractive {
            steps: vec![McpMockStep::FinalReply {
                usage_used: 42_500,
                thoughts: vec!["Comparing inverted index and projection costs.".to_owned()],
                chunks_template: vec![
                    "是的，走倒排和走 projection 会在同一阶段比较代价。".to_owned(),
                ],
                final_usage: AcpUsage {
                    input_tokens: 42_500,
                    output_tokens: 60,
                    cached_read_tokens: 0,
                    cached_write_tokens: 0,
                    thought_tokens: 20,
                    total_tokens: 42_580,
                },
            }],
            cancelled_usage: AcpUsage::default(),
        },
        // 4) Turn 3 on warm `sess_2`: reuses `sess_2` warmly with delta only
        MockScript::McpInteractive {
            steps: vec![McpMockStep::FinalReply {
                usage_used: 43_100,
                thoughts: vec![],
                chunks_template: vec!["后续过滤条件也会纳入代价模型。".to_owned()],
                final_usage: AcpUsage {
                    input_tokens: 600,
                    output_tokens: 40,
                    cached_read_tokens: 42_500,
                    cached_write_tokens: 0,
                    thought_tokens: 0,
                    total_tokens: 43_140,
                },
            }],
            cancelled_usage: AcpUsage::default(),
        },
    ]));

    let state = test_state_with_mcp(Arc::clone(&backend), 1_800, None).await;
    let app = build_router(state);
    let tools = json!([
        {
            "type": "function",
            "name": "exec_command",
            "description": "Execute shell command",
            "parameters": {
                "type": "object",
                "properties": { "cmd": { "type": "string" } },
                "required": ["cmd"]
            }
        }
    ]);

    // Turn 1 (`sess_1`)
    let r1 = post_turn(
        &app,
        "/v1/responses",
        json!({
            "model": "gemini-4-carbon-high",
            "stream": false,
            "tools": tools,
            "input": [{
                "type": "message",
                "role": "user",
                "content": "优化器怎么选索引？"
            }],
        }),
    )
    .await;
    assert_eq!(r1.status(), StatusCode::OK);
    let b1: Value =
        serde_json::from_slice(&r1.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let resp1_id = b1["id"].as_str().unwrap().to_owned();

    // Turn 2 (`previous_response_id: resp1_id`) on warm `sess_1` -> stalls before first token
    let r2 = post_turn(
        &app,
        "/v1/responses",
        json!({
            "model": "gemini-4-carbon-high",
            "stream": true,
            "previous_response_id": resp1_id,
            "tools": tools,
            "input": [{
                "type": "message",
                "role": "user",
                "content": "所以优化器是会把走倒排和走 projection 的方式放在一起比较是吧？"
            }],
        }),
    )
    .await;
    assert_eq!(r2.status(), StatusCode::OK);

    warm_stalled.notified().await;
    tokio::task::yield_now().await;
    tokio::time::pause();
    // At 55s (< 60s warm budget), `sess_1` must still be alive so sub-minute retry jitter keeps cache.
    tokio::time::advance(Duration::from_secs(55)).await;
    tokio::task::yield_now().await;
    assert_eq!(
        backend.aborted_count.load(Ordering::SeqCst),
        0,
        "55s pre-token wait must not prematurely abort warm session"
    );
    // Crossing 60s triggers retirement of `sess_1` and cold replay onto `sess_2`.
    tokio::time::advance(Duration::from_secs(6)).await;
    tokio::time::resume();

    let r2_events =
        mcp_protocol::parse_sse_events(&r2.into_body().collect().await.unwrap().to_bytes());
    let r2_completed = r2_events
        .iter()
        .find(|(ev, _)| ev == "response.completed")
        .map(|(_, val)| &val["response"])
        .expect("Turn 2 must complete after replaying onto sess_2");
    let resp2_id = r2_completed["id"].as_str().unwrap().to_owned();
    let r2_text = serde_json::to_string(r2_completed).unwrap();
    assert!(r2_text.contains("走倒排和走 projection 会在同一阶段比较代价"));
    assert_eq!(backend.aborted_count.load(Ordering::SeqCst), 1);

    // Turn 3 (`previous_response_id: resp2_id`) reuses `sess_2` warmly (delta-only).
    let r3 = post_turn(
        &app,
        "/v1/responses",
        json!({
            "model": "gemini-4-carbon-high",
            "stream": false,
            "previous_response_id": resp2_id,
            "tools": tools,
            "input": [{
                "type": "message",
                "role": "user",
                "content": "那过滤条件呢？"
            }],
        }),
    )
    .await;
    assert_eq!(r3.status(), StatusCode::OK);

    let registrations = backend.session_mcp_servers.lock().unwrap();
    let [(_, old), (_, fresh)] = registrations.as_slice() else {
        panic!("expected exactly two registered workers");
    };
    assert_ne!(old.first().unwrap().url, fresh.first().unwrap().url);
    let prompts = backend.recorded_prompts.lock().unwrap();
    assert_eq!(prompts.len(), 4);
    assert_eq!(prompts[0].session_id, "sess_1");
    assert_eq!(prompts[1].session_id, "sess_1");
    assert_eq!(prompts[2].session_id, "sess_2");
    assert!(prompts[2].text_joined.contains("### Current Caller Input"));
    assert!(prompts[2].text_joined.contains("优化器怎么选索引"));
    assert_eq!(prompts[3].session_id, "sess_2");
    assert!(!prompts[3].text_joined.contains("### Current Caller Input"));
}

#[tokio::test]
async fn mcp_resumed_continuation_silent_first_token_stall_replays_onto_fresh_session() {
    let resumed_stalled = Arc::new(tokio::sync::Notify::new());

    let backend = Arc::new(MockAcpBackend::new(vec![
        // 1) `sess_1`: Step 0 calls `exec_command` (parking `sess_1`), then when tool output
        //    resumes `sess_1` (sending trailing `ToolCallUpdate` + `UsageUpdate`), Step 1 stalls!
        MockScript::McpInteractive {
            steps: vec![
                McpMockStep::CallTool {
                    usage_used: 43_100,
                    thoughts: vec![],
                    pre_text_templates: vec![],
                    mcp_name: "exec_command".to_owned(),
                    arguments: json!({ "cmd": "rg cost_model src/" }),
                    expect_reply_substrings: vec!["src/planner/cost_model.rs:88"],
                },
                McpMockStep::StallUntilCancelled {
                    pre_updates: vec![SessionUpdatePayload::UsageUpdate {
                        used: 43_400,
                        size: 1_048_576,
                    }],
                    entered_stall: Some(Arc::clone(&resumed_stalled)),
                },
            ],
            cancelled_usage: AcpUsage::default(),
        },
        // 2) Resumed continuation cold replay onto `sess_2`: receives full history including
        //    `exec_command` call + `src/planner/cost_model.rs:88` output and finishes the turn!
        MockScript::McpInteractive {
            steps: vec![McpMockStep::FinalReply {
                usage_used: 43_800,
                thoughts: vec![],
                chunks_template: vec![
                    "已在 `src/planner/cost_model.rs:88` 确认两者的代价比较逻辑。".to_owned(),
                ],
                final_usage: AcpUsage {
                    input_tokens: 43_800,
                    output_tokens: 55,
                    cached_read_tokens: 0,
                    cached_write_tokens: 0,
                    thought_tokens: 0,
                    total_tokens: 43_855,
                },
            }],
            cancelled_usage: AcpUsage::default(),
        },
    ]));

    let state = test_state_with_mcp(Arc::clone(&backend), 1_800, None).await;
    let app = build_router(state);
    let tools = json!([
        {
            "type": "function",
            "name": "exec_command",
            "description": "Execute shell command",
            "parameters": {
                "type": "object",
                "properties": { "cmd": { "type": "string" } },
                "required": ["cmd"]
            }
        }
    ]);

    // Step 0 (`sess_1` calls `exec_command` and suspends)
    let r1 = post_turn(
        &app,
        "/v1/responses",
        json!({
            "model": "gemini-4-carbon-high",
            "stream": false,
            "tools": tools,
            "input": [{
                "type": "message",
                "role": "user",
                "content": "帮我在代码里找一下代价比较实现。"
            }],
        }),
    )
    .await;
    assert_eq!(r1.status(), StatusCode::OK);
    let b1: Value =
        serde_json::from_slice(&r1.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let resp1_id = b1["id"].as_str().unwrap().to_owned();
    let call_id = b1["output"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call")
        .and_then(|item| item["call_id"].as_str())
        .expect("Step 0 must emit exec_command function_call")
        .to_owned();

    // Resumed continuation (`previous_response_id: resp1_id`) stalls on `sess_1` after receiving
    // tool result -> watchdog retires `sess_1` at 60s and cold-replays full history onto `sess_2`!
    let r2 = post_turn(
        &app,
        "/v1/responses",
        json!({
            "model": "gemini-4-carbon-high",
            "stream": true,
            "previous_response_id": resp1_id,
            "tools": tools,
            "input": [{
                "type": "function_call_output",
                "call_id": call_id,
                "output": "src/planner/cost_model.rs:88: fn compare_access_paths()"
            }],
        }),
    )
    .await;
    assert_eq!(r2.status(), StatusCode::OK);

    resumed_stalled.notified().await;
    tokio::task::yield_now().await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(61)).await;
    tokio::time::resume();

    let r2_events =
        mcp_protocol::parse_sse_events(&r2.into_body().collect().await.unwrap().to_bytes());
    let r2_completed = r2_events
        .iter()
        .find(|(ev, _)| ev == "response.completed")
        .map(|(_, val)| &val["response"])
        .expect("Resumed continuation must complete after replaying onto sess_2");
    let r2_text = serde_json::to_string(r2_completed).unwrap();
    assert!(r2_text.contains("src/planner/cost_model.rs:88"));
    assert_eq!(backend.aborted_count.load(Ordering::SeqCst), 1);

    let prompts = backend.recorded_prompts.lock().unwrap();
    assert_eq!(prompts.len(), 2);
    assert_eq!(prompts[0].session_id, "sess_1");
    assert_eq!(prompts[1].session_id, "sess_2");
    assert!(prompts[1].text_joined.contains("### Current Caller Input"));
    assert!(prompts[1].text_joined.contains("rg cost_model src/"));
    assert!(
        prompts[1]
            .text_joined
            .contains("src/planner/cost_model.rs:88")
    );
}

#[tokio::test]
async fn mcp_multistep_cancel_clamps_cumulative_usage_without_false_compaction_retire() {
    let backend = Arc::new(MockAcpBackend::new(vec![
        // 1) `sess_1` runs Step 0 (`Bash` at 51,804 context tokens), then on Step 1 streams text
        //    without a new `UsageUpdate` and gets soft-cancelled with cumulative `220,893` tokens.
        MockScript::McpInteractive {
            steps: vec![
                McpMockStep::CallTool {
                    usage_used: 51_804,
                    thoughts: vec![],
                    pre_text_templates: vec![],
                    mcp_name: "Bash".to_owned(),
                    arguments: json!({ "command": "ls -la" }),
                    expect_reply_substrings: vec!["Cargo.toml"],
                },
                McpMockStep::StallUntilCancelled {
                    pre_updates: vec![SessionUpdatePayload::AgentMessageChunk {
                        content: AcpChunkContent {
                            content_type: "text".to_owned(),
                            text: "Inspecting workspace files...".to_owned(),
                        },
                    }],
                    entered_stall: None,
                },
            ],
            cancelled_usage: AcpUsage {
                input_tokens: 10_000,
                output_tokens: 893,
                cached_read_tokens: 210_000,
                cached_write_tokens: 0,
                thought_tokens: 0,
                total_tokens: 220_893,
            },
        },
        // 2) Next warm turn on `sess_1` reports real single-window `UsageUpdate { used: 52_829 }`:
        //    must NOT be misclassified as post-turn compaction (`52_829 + 16_384 >= clamped / 2`)!
        MockScript::McpInteractive {
            steps: vec![McpMockStep::FinalReply {
                usage_used: 52_829,
                thoughts: vec![],
                chunks_template: vec!["Workspace check finished.".to_owned()],
                final_usage: AcpUsage {
                    input_tokens: 1_025,
                    output_tokens: 30,
                    cached_read_tokens: 51_804,
                    cached_write_tokens: 0,
                    thought_tokens: 0,
                    total_tokens: 52_859,
                },
            }],
            cancelled_usage: AcpUsage::default(),
        },
        // 3) Third warm turn proves `sess_1` stayed cached in `SessionPool` (not retired)!
        MockScript::McpInteractive {
            steps: vec![McpMockStep::FinalReply {
                usage_used: 53_100,
                thoughts: vec![],
                chunks_template: vec!["Still on warm sess_1.".to_owned()],
                final_usage: AcpUsage {
                    input_tokens: 271,
                    output_tokens: 20,
                    cached_read_tokens: 52_829,
                    cached_write_tokens: 0,
                    thought_tokens: 0,
                    total_tokens: 53_120,
                },
            }],
            cancelled_usage: AcpUsage::default(),
        },
    ]));
    backend.enable_soft_cancel();

    let state = test_state_with_mcp(Arc::clone(&backend), 120, None).await;
    let app = build_router(state.clone());
    let tools = json!([
        {
            "name": "Bash",
            "description": "Run shell command",
            "input_schema": {
                "type": "object",
                "properties": { "command": { "type": "string" } },
                "required": ["command"]
            }
        }
    ]);

    let mut messages = vec![json!({ "role": "user", "content": "List workspace files." })];

    // Step 0 (`sess_1` suspends on `Bash`)
    let r1 = post_turn(
        &app,
        "/v1/messages",
        json!({
            "model": "gemini-4-carbon-high",
            "max_tokens": 1024,
            "tools": tools,
            "messages": messages,
        }),
    )
    .await;
    assert_eq!(r1.status(), StatusCode::OK);
    let b1: Value =
        serde_json::from_slice(&r1.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let tool_use = b1["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["type"] == "tool_use")
        .expect("must emit Bash tool_use")
        .clone();
    let tool_id = tool_use["id"].as_str().unwrap().to_owned();

    messages.push(json!({ "role": "assistant", "content": [tool_use] }));
    messages.push(json!({
        "role": "user",
        "content": [{
            "type": "tool_result",
            "tool_use_id": tool_id,
            "content": "Cargo.toml\ncrates/\n"
        }]
    }));

    // Step 1 streams text on `sess_1`, then client disconnects mid-stream (soft-cancel with 220,893 total_tokens).
    let sse_resp = post_turn(
        &app,
        "/v1/messages",
        json!({
            "model": "gemini-4-carbon-high",
            "stream": true,
            "max_tokens": 1024,
            "tools": tools,
            "messages": messages,
        }),
    )
    .await;
    assert_eq!(sse_resp.status(), StatusCode::OK);
    let mut sse_body = sse_resp.into_body();
    let mut saw_text_delta = false;
    while let Some(Ok(frame)) = sse_body.frame().await {
        if let Ok(bytes) = frame.into_data()
            && String::from_utf8_lossy(&bytes).contains("Inspecting workspace files...")
        {
            saw_text_delta = true;
            break;
        }
    }
    assert!(
        saw_text_delta,
        "must receive streaming text delta before disconnecting"
    );
    drop(sse_body);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let snap = state.pool.snapshot();
        if snap.active_leased_sessions == 0 && snap.idle_cached_sessions == 1 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for soft-cancelled sess_1 to return to idle pool: {snap:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Follow-up warm turn after `Esc` (discards partial assistant text, appends user prompt).
    messages.push(json!({ "role": "user", "content": "Continue workspace summary." }));
    let r2 = post_turn(
        &app,
        "/v1/messages",
        json!({
            "model": "gemini-4-carbon-high",
            "max_tokens": 1024,
            "tools": tools,
            "messages": messages,
        }),
    )
    .await;
    assert_eq!(r2.status(), StatusCode::OK);
    let b2: Value =
        serde_json::from_slice(&r2.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(b2["content"][0]["text"], "Workspace check finished.");
    assert_eq!(
        state.pool.snapshot().idle_cached_sessions,
        1,
        "clamped cancel context must not trigger false compaction retirement of sess_1"
    );

    // Third warm turn confirms `sess_1` is still reused!
    messages.push(json!({
        "role": "assistant",
        "content": [{ "type": "text", "text": "Workspace check finished." }]
    }));
    messages.push(json!({ "role": "user", "content": "One more check." }));
    let r3 = post_turn(
        &app,
        "/v1/messages",
        json!({
            "model": "gemini-4-carbon-high",
            "max_tokens": 1024,
            "tools": tools,
            "messages": messages,
        }),
    )
    .await;
    assert_eq!(r3.status(), StatusCode::OK);
    let prompts = backend.recorded_prompts.lock().unwrap();
    assert!(
        prompts.iter().all(|p| p.session_id == "sess_1"),
        "all turns must stay on warm sess_1 without false compaction retirement: {:?}",
        prompts.iter().map(|p| &p.session_id).collect::<Vec<_>>()
    );
}
