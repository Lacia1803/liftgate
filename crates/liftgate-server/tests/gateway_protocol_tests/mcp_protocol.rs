use super::*;

// ============================================================================
// Hybrid Loopback MCP Tool Bridge + XML Coexistence Integration Suite
// ============================================================================

pub(super) async fn test_state_with_mcp(
    backend: Arc<MockAcpBackend>,
    timeout_secs: u64,
    settings_path: Option<std::path::PathBuf>,
) -> AppState<MockAcpBackend> {
    let limits =
        GatewayLimits::try_new(16 * 1024 * 1024, 12 * 1024 * 1024, 64, 16, 64, timeout_secs)
            .unwrap();
    let mcp_srv = liftgate_server::mcp_bridge::LoopbackMcpServer::bind(
        limits.max_body_bytes(),
        limits.channel_capacity(),
    )
    .await
    .unwrap();
    let spill_dir = std::env::temp_dir().join("liftgate-mcp-test-spills");

    AppState {
        backend: Arc::clone(&backend),
        agy_backends: Arc::new(liftgate_server::agy_instances::AgyBackendPool::single(
            Arc::clone(&backend),
        )),
        pool: Arc::new(SessionPool::new(limits)),
        telemetry: Arc::new(TelemetryHub::new()),
        config: GatewayRuntimeConfig {
            title_model_file: None,
            spill_dir: Some(spill_dir),
            settings_path,
            default_model: ModelId::try_new("gemini-4-carbon-high").unwrap(),
            acp_mode: AcpModeId::try_new("auto").unwrap(),
            api_key: None,
            limits,
            vision_offload: Arc::new(AtomicBool::new(false)),
            mcp_tool_bridge: Arc::new(AtomicBool::new(true)),
            mcp_server: Some(mcp_srv),
            isolated_session_cwd: None,
        },
        ui_dist_dir: None,
        embedded_ui: &[],
        admin_shutdown: None,
    }
}

pub(super) fn parse_sse_events(raw_bytes: &[u8]) -> Vec<(String, Value)> {
    let text = String::from_utf8_lossy(raw_bytes);
    let mut out = Vec::new();
    for frame in text.split("\n\n") {
        let mut ev_name = String::new();
        let mut data_str = String::new();
        for line in frame.lines() {
            if let Some(rest) = line.strip_prefix("event: ") {
                ev_name = rest.trim().to_owned();
            } else if let Some(rest) = line.strip_prefix("data: ") {
                data_str = rest.trim().to_owned();
            }
        }
        if !ev_name.is_empty()
            && !data_str.is_empty()
            && let Ok(val) = serde_json::from_str::<Value>(&data_str)
        {
            out.push((ev_name, val));
        }
    }
    out
}

#[tokio::test]
async fn mcp_handshake_discover_fallback_auth_and_session_drop_unregistration() {
    use liftgate_types::{
        canonical::{CanonicalToolKind, CanonicalToolSpec},
        session_key::NoopSpillSink,
    };

    let limits = GatewayLimits::default();
    let srv = liftgate_server::mcp_bridge::LoopbackMcpServer::bind(
        limits.max_body_bytes(),
        limits.channel_capacity(),
    )
    .await
    .unwrap();
    let tools = vec![
        CanonicalToolSpec {
            name: "exec".to_owned(),
            description: Some("declare const tools: { wait(): Promise<void>; };".to_owned()),
            kind: CanonicalToolKind::Custom { format_json: None },
        },
        CanonicalToolSpec {
            name: "apply_patch".to_owned(),
            description: Some("Freeform patch.".to_owned()),
            kind: CanonicalToolKind::Custom { format_json: None },
        },
        CanonicalToolSpec {
            name: "sql_lark".to_owned(),
            description: Some("Arbitrary custom Lark grammar.".to_owned()),
            kind: CanonicalToolKind::Custom { format_json: None },
        },
    ];
    let catalog = liftgate_server::mcp_bridge::partition_tools_for_mcp(&tools, &mut NoopSpillSink);
    let handle = srv.register_session(catalog);
    let url = handle.server_config().url.clone().unwrap();

    // 1. Invalid / forged tokens must return 401 Unauthorized
    let bad_url = format!(
        "http://127.0.0.1:{}/mcp/0000000000000001deadbeefdeadbeefdeadbeef",
        srv.port()
    );
    let (bad_status, _) = post_loopback_mcp_json(
        &bad_url,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }),
    )
    .await;
    assert_eq!(bad_status, 401);

    // 2. `server/discover` -> 200 OK with `-32601 Method not found`
    let (disc_status, disc_json) = post_loopback_mcp_json(
        &url,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "server/discover",
            "params": { "protocolVersion": "2026-07-28" }
        }),
    )
    .await;
    assert_eq!(disc_status, 200);
    assert_eq!(disc_json.unwrap()["error"]["code"], -32601);

    // 3. `tools/list` bridges 100% of custom tools natively (`exec` -> `{code}`,
    //    `apply_patch` -> `{patch}`, `sql_lark` -> `{input}`) plus `call_client_tool` + `search_client_tools`
    let (list_status, list_json) = post_loopback_mcp_json(
        &url,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }),
    )
    .await;
    assert_eq!(list_status, 200);
    let wire_tools = list_json.unwrap()["result"]["tools"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(wire_tools.len(), 5);
    assert_eq!(wire_tools[0]["name"], "exec");
    assert_eq!(
        wire_tools[0]["inputSchema"]["properties"]["code"]["type"],
        "string"
    );
    assert_eq!(wire_tools[1]["name"], "apply_patch");
    assert_eq!(
        wire_tools[1]["inputSchema"]["properties"]["patch"]["type"],
        "string"
    );
    assert_eq!(wire_tools[2]["name"], "sql_lark");
    assert_eq!(
        wire_tools[2]["inputSchema"]["properties"]["input"]["type"],
        "string"
    );
    assert_eq!(wire_tools[3]["name"], "call_client_tool");
    assert_eq!(wire_tools[4]["name"], "search_client_tools");

    // 4. Dropping `McpSessionHandle` immediately revokes the capability token
    drop(handle);
    let (revoked_status, _) = post_loopback_mcp_json(
        &url,
        &json!({ "jsonrpc": "2.0", "id": 3, "method": "ping" }),
    )
    .await;
    assert_eq!(revoked_status, 401);
}

#[tokio::test]
async fn openai_responses_stateful_and_stateless_mcp_multi_step_cascade_and_parallel_siblings() {
    let auth_sum_1 = AcpUsage {
        input_tokens: 10_400,
        output_tokens: 600,
        cached_read_tokens: 19_200,
        cached_write_tokens: 0,
        thought_tokens: 180,
        total_tokens: 30_200,
    };
    let auth_sum_2 = AcpUsage {
        input_tokens: 8_500,
        output_tokens: 300,
        cached_read_tokens: 7_900,
        cached_write_tokens: 0,
        thought_tokens: 80,
        total_tokens: 16_700,
    };

    let backend = Arc::new(MockAcpBackend::new(vec![
        // Session 1: Stateful `previous_response_id` streaming SSE cascade with 2 parallel sibling
        // pops (`U_2 == 0` on second sibling!) + 1 follow-up tool + final reply inside ONE `start_prompt`!
        MockScript::McpInteractive {
            steps: vec![
                McpMockStep::CallTool {
                    usage_used: 9_800,
                    thoughts: vec!["Inspecting Cargo.toml and src/lib.rs in parallel.".to_owned()],
                    pre_text_templates: vec![],
                    mcp_name: "Read".to_owned(),
                    arguments: json!({
                        "file_path": "Cargo.toml",
                        "toolSummary": "Read Cargo.toml"
                    }),
                    expect_reply_substrings: vec!["edition = \"2024\""],
                },
                // Sequential sibling #2 (`maxConcurrent = 1`: `usage_used == 0`, zero LLM call!)
                McpMockStep::CallTool {
                    usage_used: 0,
                    thoughts: vec![],
                    pre_text_templates: vec![],
                    mcp_name: "Read".to_owned(),
                    arguments: json!({
                        "file_path": "src/lib.rs",
                        "toolSummary": "Read src/lib.rs"
                    }),
                    expect_reply_substrings: vec!["pub mod mcp_bridge;"],
                },
                // Step 3: LLM sees both files (`usage_used = 10_900`) and runs `Bash`
                McpMockStep::CallTool {
                    usage_used: 10_900,
                    thoughts: vec!["Running unit tests now.".to_owned()],
                    pre_text_templates: vec![],
                    mcp_name: "Bash".to_owned(),
                    arguments: json!({ "command": "cargo test --locked" }),
                    expect_reply_substrings: vec!["test result: ok. 42 passed"],
                },
                // Step 4: Final answer (`usage_used = 11_800`)
                McpMockStep::FinalReply {
                    usage_used: 11_800,
                    thoughts: vec!["All checks green.".to_owned()],
                    chunks_template: vec!["Workspace verified cleanly.".to_owned()],
                    final_usage: auth_sum_1,
                },
            ],
            cancelled_usage: AcpUsage::default(),
        },
        // Session 2: Stateless `store: false` full-input replay non-streaming cascade
        MockScript::McpInteractive {
            steps: vec![
                McpMockStep::CallTool {
                    usage_used: 8_200,
                    thoughts: vec![],
                    pre_text_templates: vec![],
                    mcp_name: "Read".to_owned(),
                    arguments: json!({ "file_path": "README.md" }),
                    expect_reply_substrings: vec!["# Liftgate"],
                },
                McpMockStep::FinalReply {
                    usage_used: 8_900,
                    thoughts: vec![],
                    chunks_template: vec!["Stateless MCP continuation succeeded.".to_owned()],
                    final_usage: auth_sum_2,
                },
            ],
            cancelled_usage: AcpUsage::default(),
        },
    ]));

    let state = test_state_with_mcp(Arc::clone(&backend), 30, None).await;
    let app = build_router(state.clone());

    let tools_json = json!([
        {
            "type": "function",
            "name": "Read",
            "description": "Read file contents",
            "parameters": {
                "type": "object",
                "properties": { "file_path": { "type": "string" } },
                "required": ["file_path"]
            }
        },
        {
            "type": "function",
            "name": "Bash",
            "description": "Execute shell command",
            "parameters": {
                "type": "object",
                "properties": { "command": { "type": "string" } },
                "required": ["command"]
            }
        }
    ]);

    // --- Part A: Stateful SSE streaming across 4 HTTP requests inside 1 `start_prompt` ---
    let r1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gpt-5.4",
                        "stream": true,
                        "store": true,
                        "instructions": "Inspect workspace and run tests.",
                        "tools": tools_json,
                        "input": "Check Cargo.toml and src/lib.rs, then run tests."
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    let r1_events = parse_sse_events(&r1.into_body().collect().await.unwrap().to_bytes());
    let r1_done = &r1_events
        .iter()
        .find(|(ev, _)| ev == "response.completed")
        .unwrap()
        .1["response"];
    let resp_id_1 = r1_done["id"].as_str().unwrap().to_owned();
    let fc_1 = r1_done["output"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "function_call")
        .expect("expected Read #1 function_call");
    assert_eq!(fc_1["name"], "Read");
    // Injected `toolSummary` must be stripped!
    let fc_1_args: Value = serde_json::from_str(fc_1["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(fc_1_args, json!({ "file_path": "Cargo.toml" }));
    assert_eq!(r1_done["usage"]["input_tokens_details"]["cached_tokens"], 0);

    // Pool must hold 1 `Suspended` session right now!
    let snap_mid = state.pool.snapshot();
    assert_eq!(snap_mid.suspended_mcp_sessions, 1);
    assert_eq!(snap_mid.idle_cached_sessions, 0);
    assert_eq!(
        snap_mid.sessions[0].state,
        liftgate_types::telemetry::SessionSlotState::Suspended
    );

    // HTTP Request 2: Send `function_call_output` for Read #1 -> immediately pops sibling Read #2 (`U_2 == 0`)!
    let call_id_1 = fc_1["call_id"].as_str().unwrap();
    let r2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gpt-5.4",
                        "stream": true,
                        "store": true,
                        "previous_response_id": resp_id_1,
                        "tools": tools_json,
                        "input": [{
                            "type": "function_call_output",
                            "call_id": call_id_1,
                            "output": "[package]\nname = \"liftgate\"\nedition = \"2024\"\n"
                        }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    let r2_events = parse_sse_events(&r2.into_body().collect().await.unwrap().to_bytes());
    let r2_done = &r2_events
        .iter()
        .find(|(ev, _)| ev == "response.completed")
        .unwrap()
        .1["response"];
    let resp_id_2 = r2_done["id"].as_str().unwrap().to_owned();
    let fc_2 = r2_done["output"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "function_call")
        .expect("expected sibling Read #2");
    assert_eq!(fc_2["name"], "Read");
    let fc_2_args: Value = serde_json::from_str(fc_2["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(fc_2_args, json!({ "file_path": "src/lib.rs" }));
    assert_eq!(r2_done["usage"]["output_tokens"], 0);

    // HTTP Request 3: Send `function_call_output` for Read #2 -> LLM emits `Bash` (`cached_tokens > 0`)!
    let call_id_2 = fc_2["call_id"].as_str().unwrap();
    let r3 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gpt-5.4",
                        "stream": false,
                        "store": true,
                        "previous_response_id": resp_id_2,
                        "tools": tools_json,
                        "input": [{
                            "type": "function_call_output",
                            "call_id": call_id_2,
                            "output": "pub mod mcp_bridge;\n"
                        }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r3.status(), StatusCode::OK);
    let r3_json: Value =
        serde_json::from_slice(&r3.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let resp_id_3 = r3_json["id"].as_str().unwrap().to_owned();
    assert!(
        r3_json["usage"]["input_tokens_details"]["cached_tokens"]
            .as_u64()
            .unwrap()
            > 5_000
    );
    let fc_3 = r3_json["output"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "function_call")
        .unwrap();
    assert_eq!(fc_3["name"], "Bash");

    // HTTP Request 4: Send `function_call_output` for `Bash` -> Final prose answer completes `start_prompt`!
    let call_id_3 = fc_3["call_id"].as_str().unwrap();
    let r4 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gpt-5.4",
                        "stream": false,
                        "store": true,
                        "previous_response_id": resp_id_3,
                        "tools": tools_json,
                        "input": [{
                            "type": "function_call_output",
                            "call_id": call_id_3,
                            "output": "\u{1b}[32mtest result: ok. 42 passed\u{1b}[0m\n"
                        }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r4.status(), StatusCode::OK);
    let r4_json: Value =
        serde_json::from_slice(&r4.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let msg_text = r4_json["output"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "message")
        .unwrap()["content"][0]["text"]
        .as_str()
        .unwrap();
    assert_eq!(msg_text, "Workspace verified cleanly.");

    // ALL 4 HTTP requests ran inside ONE `start_prompt` RPC with ZERO token drift!
    assert_eq!(backend.recorded_prompts.lock().unwrap().len(), 1);
    let snap_after_part_a = state.pool.snapshot();
    assert_eq!(snap_after_part_a.suspended_mcp_sessions, 0);
    assert_eq!(snap_after_part_a.idle_cached_sessions, 1);
    assert_eq!(snap_after_part_a.mcp_continuations, 3);
    assert_eq!(snap_after_part_a.total_sessions_created, 1);

    let (metrics_a, _, _, _) = state.telemetry.snapshot_tasks();
    assert_eq!(metrics_a.total_input_tokens, auth_sum_1.input_tokens);
    assert_eq!(metrics_a.total_output_tokens, auth_sum_1.output_tokens);
    assert_eq!(metrics_a.total_cached_tokens, auth_sum_1.cached_read_tokens);
    assert_eq!(metrics_a.total_thought_tokens, auth_sum_1.thought_tokens);

    // --- Part B: Stateless (`store: false`, no `previous_response_id`) full-input replay ---
    let s1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gpt-5.4",
                        "stream": false,
                        "store": false,
                        "instructions": "Read README statelessly.",
                        "tools": tools_json,
                        "input": [{ "role": "user", "content": "Read README.md" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(s1.status(), StatusCode::OK);
    let s1_json: Value =
        serde_json::from_slice(&s1.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let s1_fc = s1_json["output"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "function_call")
        .unwrap();
    let s1_call_id = s1_fc["call_id"].as_str().unwrap();

    let s2 = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gpt-5.4",
                        "stream": false,
                        "store": false,
                        "instructions": "Read README statelessly.",
                        "tools": tools_json,
                        "input": [
                            { "role": "user", "content": "Read README.md" },
                            {
                                "type": "function_call",
                                "call_id": s1_call_id,
                                "name": "Read",
                                "arguments": s1_fc["arguments"]
                            },
                            {
                                "type": "function_call_output",
                                "call_id": s1_call_id,
                                "output": "# Liftgate\nFast ACP gateway.\n"
                            }
                        ]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(s2.status(), StatusCode::OK);
    let s2_json: Value =
        serde_json::from_slice(&s2.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(
        s2_json["output"][0]["content"][0]["text"],
        "Stateless MCP continuation succeeded."
    );
    assert_eq!(backend.recorded_prompts.lock().unwrap().len(), 2);
    assert_eq!(state.pool.snapshot().mcp_continuations, 4);
}
