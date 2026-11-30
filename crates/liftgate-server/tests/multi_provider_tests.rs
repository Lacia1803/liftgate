//! End-to-end integration tests for multi-provider routing, native 0-RTT tool virtualization,
//! cross-protocol translation, Passthrough observe-only mode, and per-provider usage & 3-stage telemetry.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use liftgate_server::{
    acp_client::AcpBackend,
    context_capture::ContextCaptureConfig,
    error::AcpError,
    provider_runtime::ProviderRuntimeRegistry,
    routes::{AppState, build_router},
    session_pool::SessionPool,
    telemetry::{CacheTelemetryConfig, TelemetryConfig, TelemetryHub},
    tool_calls::ToolCallLimits,
    turn_runner::GatewayRuntimeConfig,
};
use liftgate_types::{
    acp::{
        AcpPromptBlock, AvailableModel, ModelsCatalog, ModesCatalog, PromptTurnResult,
        SessionNewResult, SessionUpdatePayload,
    },
    config::{AcpModeId, GatewayLimits, ModelId, SessionId},
    provider::OptimizationMode,
    provider::{
        ApiKeySource, ProviderDriverKind, ProviderId, ProviderProfileConfig, ProviderRegistryConfig,
    },
    telemetry::{AcpProcessTelemetry, ForwardedToolKind},
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tower::ServiceExt;

struct DummyAcpBackend;

impl AcpBackend for DummyAcpBackend {
    fn available_models(&self) -> Vec<AvailableModel> {
        vec![AvailableModel {
            model_id: "gemini-4-carbon-high".to_owned(),
            name: "Gemini 4 Carbon (High)".to_owned(),
        }]
    }

    async fn create_session(&self, _system_append: &str) -> Result<SessionNewResult, AcpError> {
        Ok(SessionNewResult {
            session_id: SessionId::try_new("dummy_sess").unwrap(),
            modes: ModesCatalog::default(),
            models: ModelsCatalog {
                available_models: Vec::new(),
                current_model_id: None,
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
        _updates_tx: mpsc::Sender<SessionUpdatePayload>,
    ) -> Result<PromptTurnResult, AcpError> {
        Err(AcpError::Rpc {
            method: "dummy",
            code: -1,
            message: "dummy ACP backend should not be called on native HTTP provider routes"
                .to_owned(),
        })
    }

    fn abort_session_nonblocking(&self, _session_id: &SessionId) {}

    async fn close_session(&self, _session_id: &SessionId) -> Result<(), AcpError> {
        Ok(())
    }

    fn process_telemetry(&self, default_model: &str, acp_mode: &str) -> AcpProcessTelemetry {
        AcpProcessTelemetry {
            connected: true,
            pid: None,
            binary_path: "dummy".to_owned(),
            session_cwd: ".".to_owned(),
            os: "test".into(),
            arch: "test".into(),
            supervision_strategy: "test".into(),
            protocol_version: 1,
            agent_name: None,
            agent_version: None,
            started_at_unix_ms: 1,
            uptime_secs: 1,
            default_model: default_model.to_owned(),
            acp_mode: acp_mode.to_owned(),
            rpc_requests_sent: 0,
            rpc_responses_received: 0,
            rpc_notifications_received: 0,
            rpc_pending_in_flight: 0,
            active_prompt_streams: 0,
            recent_stderr: Vec::new(),
            agy_proxy: None,
            auto_update_enabled: false,
            latest_known_version: None,
            last_update_check_unix_ms: None,
            last_auto_update_unix_ms: None,
            last_auto_updated_from: None,
            auto_update_note: None,
        }
    }
}

async fn read_raw_http_body(stream: &mut tokio::net::TcpStream) -> Value {
    let mut buf = Vec::with_capacity(8192);
    let mut tmp = [0u8; 4096];
    let mut expected_total: Option<usize> = None;
    loop {
        let n = stream.read(&mut tmp).await.unwrap_or(0);
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if expected_total.is_none()
            && let Some(hdr_end) = buf.windows(4).position(|w| w == b"\r\n\r\n")
        {
            let body_start = hdr_end + 4;
            let hdr = String::from_utf8_lossy(&buf[..hdr_end]);
            let cl = hdr
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    if k.trim().eq_ignore_ascii_case("content-length") {
                        v.trim().parse::<usize>().ok()
                    } else {
                        None
                    }
                })
                .unwrap_or(0);
            expected_total = Some(body_start + cl);
        }
        if let Some(tot) = expected_total
            && buf.len() >= tot
        {
            let hdr_end = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
            return serde_json::from_slice(&buf[hdr_end + 4..tot]).unwrap_or_else(|_| json!({}));
        }
    }
    json!({})
}

fn build_test_router(
    registry: ProviderRuntimeRegistry,
    capture_dir: Option<std::path::PathBuf>,
) -> (axum::Router, Arc<TelemetryHub>) {
    let mut ctx_cfg = ContextCaptureConfig::default();
    if let Some(dir) = capture_dir {
        ctx_cfg.enabled = true;
        ctx_cfg.dir = Some(dir);
    }
    let telemetry = Arc::new(TelemetryHub::with_telemetry_config(TelemetryConfig {
        cache: CacheTelemetryConfig::default(),
        tool_calls: ToolCallLimits::default(),
        context_capture: ctx_cfg,
        pricing_path: None,
        usage_path: None,
    }));
    telemetry.set_provider_registry(Arc::new(registry));
    let limits = GatewayLimits::default();
    let pool = Arc::new(SessionPool::new(limits));
    let state = AppState {
        backend: Arc::new(DummyAcpBackend),
        pool,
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
    (build_router(state), telemetry)
}

#[tokio::test]
async fn native_openai_provider_runs_0rtt_search_continuation_and_unwraps_namespace_hub() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let call_num = Arc::new(AtomicUsize::new(0));
    let call_num_srv = Arc::clone(&call_num);

    tokio::spawn(async move {
        // Round 1: Model sees virtualized tools (no `mcp_lg_` prefix!) and calls `search_client_tools`.
        let (mut s1, _) = listener.accept().await.unwrap();
        let req1 = read_raw_http_body(&mut s1).await;
        call_num_srv.fetch_add(1, Ordering::SeqCst);
        let tool_names: Vec<String> = req1["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str().map(str::to_owned))
            .collect();
        assert!(tool_names.iter().any(|n| n == "search_client_tools"));
        assert!(tool_names.iter().any(|n| n == "ns__slack"));
        assert!(!tool_names.iter().any(|n| n.starts_with("mcp_lg_")));

        let sse1 = concat!(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Searching Slack tools. \"}\n\n",
            "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"call_id\":\"c_search\",\"name\":\"search_client_tools\",\"arguments\":\"{\\\"namespace\\\":\\\"slack\\\",\\\"query\\\":\\\"action_7\\\"}\"}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":500,\"output_tokens\":20,\"input_tokens_details\":{\"cached_tokens\":400}}}}\n\n",
            "data: [DONE]\n\n"
        );
        s1.write_all(
            format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n{sse1}").as_bytes(),
        )
        .await
        .unwrap();
        drop(s1);

        // Round 2 (automatic 0-RTT continuation on the same downstream HTTP request!):
        // Model inspects search result and invokes `ns__slack` -> gateway unwraps to `mcp__slack__action_7`!
        let (mut s2, _) = listener.accept().await.unwrap();
        let req2 = read_raw_http_body(&mut s2).await;
        call_num_srv.fetch_add(1, Ordering::SeqCst);
        let serialized_in = req2["input"].to_string();
        assert!(serialized_in.contains("mcp__slack__action_7"));
        assert!(!serialized_in.contains("mcp_lg_"));

        let sse2 = concat!(
            "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"call_id\":\"c_hub\",\"name\":\"ns__slack\",\"arguments\":\"{\\\"action\\\":\\\"action_7\\\",\\\"args\\\":{\\\"channel\\\":\\\"#eng\\\"}}\"}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":600,\"output_tokens\":25,\"input_tokens_details\":{\"cached_tokens\":500}}}}\n\n",
            "data: [DONE]\n\n"
        );
        s2.write_all(
            format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n{sse2}").as_bytes(),
        )
        .await
        .unwrap();
    });

    let mut reg_cfg = ProviderRegistryConfig::default();
    let mut oai =
        ProviderProfileConfig::builtin(ProviderId::openai(), ProviderDriverKind::OpenAiResponses);
    oai.endpoint = Some(format!("http://{addr}/v1"));
    oai.auth = ApiKeySource::None;
    reg_cfg.upsert(oai);

    let (router, telemetry) =
        build_test_router(ProviderRuntimeRegistry::in_memory(reg_cfg, None), None);

    // Attach 80 tools so native 3-tier virtualization activates automatically!
    let mut tools = vec![json!({
        "type": "function",
        "name": "exec_command",
        "description": "Run shell",
        "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}, "required": ["cmd"]}
    })];
    for i in 0..80 {
        tools.push(json!({
            "type": "function",
            "name": format!("mcp__slack__action_{i}"),
            "description": "Post message to Slack channel",
            "parameters": {"type": "object", "properties": {"channel": {"type": "string"}}, "required": ["channel"]}
        }));
    }

    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/openai/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gpt-5.4",
                        "stream": false,
                        "input": "Notify #eng on Slack",
                        "tools": tools,
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();

    assert_eq!(
        call_num.load(Ordering::SeqCst),
        2,
        "must execute 2 upstream rounds inside 1 client HTTP request"
    );
    let outputs = body["output"].as_array().expect("output array");
    let fn_call = outputs
        .iter()
        .find(|item| item["type"] == "function_call")
        .expect("unwrapped client function_call");
    assert_eq!(fn_call["name"], "mcp__slack__action_7");
    assert_eq!(fn_call["arguments"], "{\"channel\":\"#eng\"}");

    // Verify per-provider usage attribution!
    let usage_rep = telemetry.usage_report(None);
    let oai_usage = usage_rep
        .providers
        .iter()
        .find(|p| p.provider_id == "openai")
        .expect("openai usage recorded");
    assert_eq!(oai_usage.calls, 1);
    assert_eq!(oai_usage.tokens.input, 200);
    assert_eq!(oai_usage.tokens.cached_input, 900);
}

#[tokio::test]
async fn passthrough_mode_preserves_raw_harness_prompt_and_records_three_stage_wire_summary() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let observed_instructions: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let observed_srv = Arc::clone(&observed_instructions);
    let observed_tools: Arc<Mutex<Vec<Vec<Value>>>> = Arc::new(Mutex::new(Vec::new()));
    let observed_tools_srv = Arc::clone(&observed_tools);

    tokio::spawn(async move {
        for _ in 0..2 {
            let (mut s, _) = listener.accept().await.unwrap();
            let req = read_raw_http_body(&mut s).await;
            let instr = req["instructions"].as_str().unwrap_or("").to_owned();
            observed_srv.lock().unwrap().push(instr);
            let tools = req["tools"].as_array().cloned().unwrap_or_default();
            observed_tools_srv.lock().unwrap().push(tools);
            let sse = concat!(
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ack\"}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":200,\"output_tokens\":5}}}\n\n",
                "data: [DONE]\n\n"
            );
            s.write_all(
                format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n{sse}")
                    .as_bytes(),
            )
            .await
            .unwrap();
        }
    });

    let tmp_dir = std::env::temp_dir().join(format!("lg-mp-cap-{}", uuid::Uuid::new_v4()));
    let mut reg_cfg = ProviderRegistryConfig::default();
    let mut oai =
        ProviderProfileConfig::builtin(ProviderId::openai(), ProviderDriverKind::OpenAiResponses);
    oai.endpoint = Some(format!("http://{addr}/v1"));
    oai.auth = ApiKeySource::None;
    reg_cfg.upsert(oai);

    let (router, telemetry) = build_test_router(
        ProviderRuntimeRegistry::in_memory(reg_cfg, None),
        Some(tmp_dir.clone()),
    );

    let raw_codex_builtin = format!(
        "You are Codex, based on GPT-5.\n{}",
        "Built-in verbose Codex operating manual line.\n".repeat(80)
    )
    .trim()
    .to_owned();
    let codex_tools = json!([
        {
            "type": "function",
            "name": "exec_command",
            "description": "Runs a command in a PTY",
            "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}, "required": ["cmd"]}
        },
        {
            "type": "custom",
            "name": "apply_patch",
            "description": "Patch files"
        }
    ]);

    // 1. Optimized mode (`/p/openai/v1/responses`) distills built-in prompt.
    let r1 = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/openai/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gpt-5.4",
                        "stream": false,
                        "instructions": raw_codex_builtin,
                        "input": "hello",
                        "tools": codex_tools,
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);

    // 2. Passthrough mode (`/p/openai@passthrough/v1/responses`) preserves raw built-in prompt verbatim!
    let r2 = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/openai@passthrough/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gpt-5.4",
                        "stream": false,
                        "instructions": raw_codex_builtin,
                        "input": "hello",
                        "tools": codex_tools,
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);

    let captured_instrs = observed_instructions.lock().unwrap().clone();
    assert_eq!(captured_instrs.len(), 2);
    assert!(
        !captured_instrs[0].contains(&raw_codex_builtin),
        "optimized mode should distill verbose built-in Codex prompt"
    );
    assert!(
        captured_instrs[1].contains(&raw_codex_builtin),
        "passthrough mode must preserve raw built-in Codex prompt verbatim"
    );

    // Wait briefly for background context capture writer to flush.
    for _ in 0..20 {
        if telemetry.context_captures().records.len() >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let caps = telemetry.context_captures();
    assert_eq!(caps.records.len(), 2);
    assert!(caps.records.iter().all(|r| r.provider_id == "openai"));
    let detail = telemetry
        .context_capture_detail(&caps.records[0].task_id)
        .expect("capture io")
        .expect("capture detail present");
    let wire = detail
        .payload
        .upstream_wire
        .expect("3-stage upstream_wire summary");
    assert_eq!(wire.provider_id, "openai");
    assert!(wire.isomorphic_wire);
    assert!(!wire.spill_enabled);

    // The captured request structure must match what the upstream actually received.
    let sent_tools = observed_tools.lock().unwrap().clone();
    for record in &caps.records {
        let passthrough = record.optimization_mode == Some(OptimizationMode::Passthrough);
        let turn = usize::from(passthrough);
        let payload = telemetry
            .context_capture_detail(&record.task_id)
            .expect("capture io")
            .expect("capture detail present")
            .payload;
        let upstream_named: Vec<&Value> = sent_tools[turn]
            .iter()
            .filter(|t| t.get("name").is_some())
            .collect();
        assert_eq!(
            payload.forwarded_tools.len(),
            upstream_named.len(),
            "captured tools {:?} vs upstream {upstream_named:?}",
            payload.forwarded_tools
        );
        for tool in &payload.forwarded_tools {
            let upstream = upstream_named
                .iter()
                .find(|t| t["name"] == tool.name.as_str())
                .unwrap_or_else(|| panic!("{} was captured but never sent", tool.name));
            assert_eq!(
                tool.kind == ForwardedToolKind::Custom,
                upstream["type"] == "custom",
                "{} kind",
                tool.name
            );
        }
        let exec = payload
            .forwarded_tools
            .iter()
            .find(|t| t.name == "exec_command")
            .expect("exec_command forwarded");
        assert_eq!(exec.serves, vec!["exec_command".to_owned()]);
        assert!(exec.input_schema.contains("\"cmd\""));
        for block in &payload.injected_system {
            assert!(
                captured_instrs[turn].contains(&block.text),
                "injected block missing from upstream instructions: {}",
                block.text
            );
        }
        if passthrough {
            assert!(payload.injected_system.is_empty());
        }
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn cross_protocol_codex_to_anthropic_aligns_cache_breakpoints_and_never_retries_429() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream_hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&upstream_hits);

    tokio::spawn(async move {
        // 1st request: Codex `/v1/responses` -> translated to Anthropic `/v1/messages` with `cache_control`!
        let (mut s1, _) = listener.accept().await.unwrap();
        let req1 = read_raw_http_body(&mut s1).await;
        hits_srv.fetch_add(1, Ordering::SeqCst);
        let sys_arr = req1["system"].as_array().expect("anthropic system array");
        assert!(
            sys_arr.iter().any(|b| b.get("cache_control").is_some()),
            "Anthropic system block must carry ephemeral cache_control breakpoint"
        );
        let sse = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":100,\"cache_read_input_tokens\":300,\"cache_creation_input_tokens\":50}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Cross-protocol OK\"}}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":12}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
        );
        s1.write_all(
            format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n{sse}").as_bytes(),
        )
        .await
        .unwrap();
        drop(s1);

        // 2nd request: upstream returns 429 -> gateway must abort immediately with 429 (single upstream hit, zero failover)!
        let (mut s2, _) = listener.accept().await.unwrap();
        let _ = read_raw_http_body(&mut s2).await;
        hits_srv.fetch_add(1, Ordering::SeqCst);
        let err_json =
            "{\"error\":{\"type\":\"rate_limit_error\",\"message\":\"quota exhausted\"}}";
        s2.write_all(
            format!(
                "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{err_json}",
                err_json.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    });

    let reg_cfg = ProviderRegistryConfig::default();
    let mut anth = ProviderProfileConfig::builtin(
        ProviderId::anthropic(),
        ProviderDriverKind::AnthropicMessages,
    );
    anth.endpoint = Some(format!("http://{addr}/v1"));
    anth.auth = ApiKeySource::Stored;
    let registry = ProviderRuntimeRegistry::in_memory(reg_cfg, None);
    registry
        .upsert_provider(anth, Some("sk-ant-test".to_owned()))
        .expect("upsert stored anthropic profile");

    let (router, _) = build_test_router(registry, None);

    let ok_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/anthropic/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "claude-sonnet-4-6",
                        "stream": false,
                        "instructions": "Follow repository guidelines.",
                        "input": "Hi Claude from Codex!",
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), StatusCode::OK);
    let ok_bytes = to_bytes(ok_resp.into_body(), 64 * 1024).await.unwrap();
    let ok_json: Value = serde_json::from_slice(&ok_bytes).unwrap();
    assert!(ok_json.to_string().contains("Cross-protocol OK"));

    let rl_resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/anthropic/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "claude-sonnet-4-6",
                        "stream": false,
                        "input": "Trigger 429",
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rl_resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        upstream_hits.load(Ordering::SeqCst),
        2,
        "429 must never retry or fail over"
    );
}

#[tokio::test]
async fn openai_previous_response_id_restores_history_and_custom_tool_call_output() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_srv = Arc::clone(&captured_bodies);

    tokio::spawn(async move {
        let (mut s1, _) = listener.accept().await.unwrap();
        let req1 = read_raw_http_body(&mut s1).await;
        captured_srv.lock().unwrap().push(req1);
        let sse1 = concat!(
            "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"custom_tool_call\",\"call_id\":\"call_exec_9\",\"name\":\"exec\",\"input\":\"text(21*2)\"}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":300,\"output_tokens\":15,\"input_tokens_details\":{\"cached_tokens\":200}}}}\n\n",
            "data: [DONE]\n\n"
        );
        s1.write_all(
            format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n{sse1}").as_bytes(),
        )
        .await
        .unwrap();
        drop(s1);

        let (mut s2, _) = listener.accept().await.unwrap();
        let req2 = read_raw_http_body(&mut s2).await;
        captured_srv.lock().unwrap().push(req2);
        let sse2 = concat!(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Result is 42.\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":350,\"output_tokens\":8,\"input_tokens_details\":{\"cached_tokens\":300}}}}\n\n",
            "data: [DONE]\n\n"
        );
        s2.write_all(
            format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n{sse2}").as_bytes(),
        )
        .await
        .unwrap();
        drop(s2);
    });

    let mut reg_cfg = ProviderRegistryConfig::default();
    let mut oai =
        ProviderProfileConfig::builtin(ProviderId::openai(), ProviderDriverKind::OpenAiResponses);
    oai.endpoint = Some(format!("http://{addr}/v1"));
    oai.auth = ApiKeySource::None;
    reg_cfg.upsert(oai);

    let (router, _) = build_test_router(ProviderRuntimeRegistry::in_memory(reg_cfg, None), None);

    let resp1 = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/openai/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gpt-5.4",
                        "stream": false,
                        "instructions": "Keep exact math.",
                        "input": "Compute 21 * 2 via exec.",
                        "tools": [{
                            "type": "custom",
                            "name": "exec",
                            "description": "Execute JS"
                        }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp1.status(), StatusCode::OK);
    let body1: Value =
        serde_json::from_slice(&to_bytes(resp1.into_body(), 64 * 1024).await.unwrap()).unwrap();
    let resp1_id = body1["id"].as_str().expect("response id").to_owned();

    let resp2 = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/openai/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gpt-5.4",
                        "stream": false,
                        "previous_response_id": resp1_id,
                        "input": [{
                            "type": "custom_tool_call_output",
                            "call_id": "call_exec_9",
                            "output": "42"
                        }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    let body2: Value =
        serde_json::from_slice(&to_bytes(resp2.into_body(), 64 * 1024).await.unwrap()).unwrap();
    assert!(body2.to_string().contains("Result is 42."));

    let seen = captured_bodies.lock().unwrap();
    assert_eq!(seen.len(), 2);
    let req2_json = &seen[1];
    assert!(
        req2_json["instructions"]
            .as_str()
            .unwrap_or("")
            .contains("Keep exact math.")
    );
    let items = req2_json["input"].as_array().expect("input array");
    assert!(
        items
            .iter()
            .any(|i| i.to_string().contains("Compute 21 * 2 via exec."))
    );
    assert!(
        items
            .iter()
            .any(|i| i["type"] == "custom_tool_call" && i["call_id"] == "call_exec_9")
    );
    assert!(
        items
            .iter()
            .any(|i| i["type"] == "custom_tool_call_output" && i["call_id"] == "call_exec_9")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn codex_app_server_provider_executes_client_tools_and_restores_continuation() {
    use std::os::unix::fs::PermissionsExt;

    let tmp_dir = std::env::temp_dir().join(format!("lg-codex-app-srv-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let script_path = tmp_dir.join("mock_codex_app_server.py");
    let log_path = tmp_dir.join("prompts.log");
    let script = format!(
        r#"#!/usr/bin/env python3
import json, sys
log_file = {log_lit}
for raw in sys.stdin:
    msg = json.loads(raw)
    method = msg.get("method", "")
    mid = msg.get("id")
    if method == "initialize":
        sys.stdout.write(json.dumps({{"jsonrpc":"2.0","id":mid,"result":{{"userAgent":"mock"}}}}) + "\n")
        sys.stdout.flush()
    elif method == "thread/start":
        dyn_tools = [t["name"] for t in (msg["params"].get("dynamicTools") or [])]
        with open(log_file, "a") as f:
            f.write("TOOLS:" + ",".join(dyn_tools) + "\n")
        sys.stdout.write(json.dumps({{"jsonrpc":"2.0","id":mid,"result":{{"thread":{{"id":"thr_mock"}}}}}}) + "\n")
        sys.stdout.flush()
    elif method == "turn/start":
        prompt_txt = msg["params"]["input"][0]["text"]
        with open(log_file, "a") as f:
            f.write("PROMPT:" + json.dumps(prompt_txt) + "\n")
        sys.stdout.write(json.dumps({{"jsonrpc":"2.0","id":mid,"result":{{"turn":{{"id":"t_mock"}}}}}}) + "\n")
        sys.stdout.flush()
        if "<tool_result" not in prompt_txt:
            call = {{"jsonrpc":"2.0","id":77,"method":"item/tool/call","params":{{"callId":"call_read_1","threadId":"thr_mock","turnId":"t_mock","tool":"read_file","arguments":{{"path":"README.md"}}}}}}
            sys.stdout.write(json.dumps(call) + "\n")
            sys.stdout.flush()
            break
        else:
            delta = {{"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{{"delta":"Read README successfully."}}}}
            done = {{"jsonrpc":"2.0","method":"turn/completed","params":{{"turn":{{"status":"completed"}}}}}}
            sys.stdout.write(json.dumps(delta) + "\n" + json.dumps(done) + "\n")
            sys.stdout.flush()
            break
"#,
        log_lit = serde_json::to_string(&log_path.to_string_lossy().into_owned()).unwrap()
    );
    std::fs::write(&script_path, script).unwrap();
    std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut reg_cfg = ProviderRegistryConfig::default();
    let mut codex_prov = ProviderProfileConfig::builtin(
        ProviderId::try_new("codex-app-server").unwrap(),
        ProviderDriverKind::CodexAppServer,
    );
    codex_prov.command = Some(script_path);
    codex_prov.command_args = Vec::new();
    reg_cfg.upsert(codex_prov);

    let (router, _) = build_test_router(ProviderRuntimeRegistry::in_memory(reg_cfg, None), None);

    let r1 = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/codex-app-server/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gpt-5.4",
                        "stream": false,
                        "input": "Inspect README.md",
                        "tools": [{
                            "type": "function",
                            "name": "read_file",
                            "description": "Read file",
                            "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}
                        }]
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
    let r1_id = b1["id"].as_str().unwrap().to_owned();
    let out1 = b1["output"].as_array().unwrap();
    assert!(out1.iter().any(|i| i["type"] == "function_call"
        && i["name"] == "read_file"
        && i["call_id"] == "call_read_1"));

    let r2 = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/codex-app-server/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gpt-5.4",
                        "stream": false,
                        "previous_response_id": r1_id,
                        "input": [{
                            "type": "function_call_output",
                            "call_id": "call_read_1",
                            "output": "# Liftgate"
                        }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    let b2: Value =
        serde_json::from_slice(&to_bytes(r2.into_body(), 64 * 1024).await.unwrap()).unwrap();
    assert!(b2.to_string().contains("Read README successfully."));

    let logged = std::fs::read_to_string(&log_path).unwrap_or_default();
    assert!(
        logged.contains("read_file"),
        "dynamicTools must include read_file: {logged}"
    );
    assert!(
        logged.contains("<tool_call id=\\\"call_read_1\\\" name=\\\"read_file\\\">")
            && logged.contains("<tool_result call_id=\\\"call_read_1\\\""),
        "Turn 2 prompt must carry restored tool_call and tool_result history: {logged}"
    );
}

#[tokio::test]
async fn agy_passthrough_mode_disables_tool_virtualization_spill_and_billing_noise_stripping() {
    use liftgate_server::mcp_bridge::LoopbackMcpServer;
    use liftgate_types::acp::{AcpChunkContent, AcpUsage, McpServerConfig};

    struct RecordingAcpBackend {
        prompts: Mutex<Vec<String>>,
        mcp_urls: Mutex<Vec<String>>,
    }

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

#[tokio::test]
async fn gemini_anthropic_ingress_preserves_thought_signature_across_toolu_id_rewrite() {
    let gem_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gem_addr = gem_listener.local_addr().unwrap();
    let seen_reqs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen_reqs);
    let step_idx = Arc::new(AtomicUsize::new(0));
    let step_clone = Arc::clone(&step_idx);

    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = gem_listener.accept().await else {
                break;
            };
            let seen = Arc::clone(&seen_clone);
            let n = step_clone.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let req_json = read_raw_http_body(&mut sock).await;
                seen.lock().unwrap().push(req_json);
                let sse = if n == 0 {
                    concat!(
                        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[",
                        "{\"functionCall\":{\"id\":\"3650728205117214884\",\"name\":\"get_version\",\"args\":{}},\"thoughtSignature\":\"sig_gem3_numeric_id\"}",
                        "]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":20,\"candidatesTokenCount\":8,\"totalTokenCount\":28}}\n\n"
                    )
                } else {
                    concat!(
                        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[",
                        "{\"text\":\"Version verified!\"}",
                        "]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":40,\"candidatesTokenCount\":5,\"totalTokenCount\":45}}\n\n"
                    )
                };
                let hdr = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(sse.as_bytes()).await;
            });
        }
    });

    let mut cfg = ProviderRegistryConfig::default();
    let mut gem = ProviderProfileConfig::builtin(
        ProviderId::try_new("gemini").unwrap(),
        ProviderDriverKind::GoogleGemini,
    );
    gem.endpoint = Some(format!("http://{gem_addr}"));
    gem.auth = ApiKeySource::None;
    gem.force_direct_proxy = true;
    cfg.upsert(gem);
    let registry = ProviderRuntimeRegistry::in_memory(cfg, None);
    let (router, _) = build_test_router(registry, None);

    let r1 = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/gemini/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-3-flash-preview",
                        "max_tokens": 1024,
                        "stream": false,
                        "messages": [{"role": "user", "content": "Check version"}],
                        "tools": [{
                            "name": "get_version",
                            "description": "Get version",
                            "input_schema": {"type": "object", "properties": {}}
                        }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    let b1: Value =
        serde_json::from_slice(&to_bytes(r1.into_body(), 1024 * 1024).await.unwrap()).unwrap();
    let tool_id = b1["content"][0]["id"].as_str().expect("toolu id");
    assert_eq!(tool_id, "toolu_3650728205117214884");

    let r2 = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/gemini/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-3-flash-preview",
                        "max_tokens": 1024,
                        "stream": false,
                        "messages": [
                            {"role": "user", "content": "Check version"},
                            {"role": "assistant", "content": [{
                                "type": "tool_use",
                                "id": tool_id,
                                "name": "get_version",
                                "input": {}
                            }]},
                            {"role": "user", "content": [{
                                "type": "tool_result",
                                "tool_use_id": tool_id,
                                "content": "0.2.24"
                            }]}
                        ],
                        "tools": [{
                            "name": "get_version",
                            "description": "Get version",
                            "input_schema": {"type": "object", "properties": {}}
                        }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    let reqs = seen_reqs.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    let turn2_body = reqs[1]["contents"].to_string();
    assert!(
        turn2_body.contains("\"thoughtSignature\":\"sig_gem3_numeric_id\""),
        "Turn 2 Gemini request must restore thoughtSignature after toolu_ rewrite: {turn2_body}"
    );
}

#[tokio::test]
async fn anthropic_hosted_fetch_preserves_policy_and_provider_results() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = "https://example.invalid/manual";
    let policy = json!({
        "type":"web_fetch_20260318", "name":"web_fetch", "allowed_domains":["example.invalid"],
        "max_uses":1, "max_content_tokens":500, "citations":{"enabled":true}
    });
    let document = json!({"type":"web_fetch_result","url":url,"retrieved_at":"2026-01-01T00:00:00Z",
        "content":{"type":"document","source":{"type":"text","media_type":"text/plain","data":"Provider document"}}});
    let failure = json!({"type":"web_fetch_tool_result_error","error_code":"max_uses_exceeded"});
    let wire_policy = policy.clone();
    let results = [document.clone(), failure.clone()];
    let provider = tokio::spawn(async move {
        for result in results {
            let (mut peer, _) = listener.accept().await.unwrap();
            let req = read_raw_http_body(&mut peer).await;
            let mut tools = req["tools"].as_array().unwrap().clone();
            assert_eq!(tools.len(), 1);
            tools[0].as_object_mut().unwrap().remove("cache_control");
            assert_eq!(tools[0], wire_policy);
            assert_eq!(
                req["tool_choice"],
                json!({"type":"tool","name":"web_fetch"})
            );
            let events = [
                json!({"type":"message_start","message":{"usage":{"input_tokens":1}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use","id":"srvtoolu_test","name":"web_fetch","input":{}}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":json!({"url":url}).to_string()}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"content_block_start","index":1,"content_block":{"type":"web_fetch_tool_result","tool_use_id":"srvtoolu_test","content":result}}),
                json!({"type":"content_block_stop","index":1}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
                json!({"type":"message_stop"}),
            ];
            peer.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
            for event in events {
                peer.write_all(format!("data: {event}\n\n").as_bytes())
                    .await
                    .unwrap();
            }
        }
    });
    let registry = ProviderRuntimeRegistry::in_memory(ProviderRegistryConfig::default(), None);
    let mut profile = ProviderProfileConfig::builtin(
        ProviderId::anthropic(),
        ProviderDriverKind::AnthropicMessages,
    );
    profile.endpoint = Some(format!("http://{addr}/v1"));
    registry
        .upsert_provider(profile, Some("test-key".to_owned()))
        .unwrap();
    let (router, _) = build_test_router(registry, None);
    for expected in [document, failure] {
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/p/anthropic/v1/messages")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "model":"claude-sonnet-4-6","max_tokens":256,"tools":[policy],
                            "tool_choice":{"type":"tool","name":"web_fetch"},
                            "messages":[{"role":"user","content":url}]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&to_bytes(resp.into_body(), 64 * 1024).await.unwrap()).unwrap();
        let blocks = body["content"].as_array().unwrap();
        let call = blocks
            .iter()
            .find(|b| b["type"] == "server_tool_use")
            .unwrap();
        let result = blocks
            .iter()
            .find(|b| b["type"] == "web_fetch_tool_result")
            .unwrap();
        assert_eq!(call["input"]["url"], url);
        assert_eq!(result["tool_use_id"], call["id"]);
        assert_eq!(result["content"], expected);
        assert_eq!(body["usage"]["server_tool_use"]["web_fetch_requests"], 1);
    }
    provider.await.unwrap();
}

#[tokio::test]
async fn gemini_web_search_with_function_tools_defaults_to_native_google_search() {
    gemini_web_search_with_function_tools(false).await;
}

#[tokio::test]
async fn legacy_gateway_search_opt_in_does_not_replace_provider_search() {
    gemini_web_search_with_function_tools(true).await;
}

async fn gemini_web_search_with_function_tools(gateway_opt_in: bool) {
    let gem_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gem_addr = gem_listener.local_addr().unwrap();
    let seen_reqs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen_reqs);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = gem_listener.accept().await else {
                break;
            };
            let seen = Arc::clone(&seen_clone);
            tokio::spawn(async move {
                let req_json = read_raw_http_body(&mut sock).await;
                let has_functions = req_json["tools"].as_array().is_some_and(|tools| {
                    tools
                        .iter()
                        .any(|tool| tool.get("functionDeclarations").is_some())
                });
                seen.lock().unwrap().push(req_json);
                let mut parts = Vec::new();
                if has_functions {
                    parts.push(json!({"toolCall":{"toolType":"GOOGLE_SEARCH_WEB","args":{"queries":["latest release"]},"id":"s1"}}));
                }
                parts.push(json!({"text":"ok"}));
                let frame = json!({"candidates":[{"content":{"role":"model","parts":parts},
                    "groundingMetadata":{"webSearchQueries":["latest release"]},"finishReason":"STOP"}],
                    "usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":1,"totalTokenCount":11}});
                let sse = format!("data: {frame}\n\n");
                let hdr = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(sse.as_bytes()).await;
            });
        }
    });

    let mut cfg = ProviderRegistryConfig::default();
    let mut gem =
        ProviderProfileConfig::builtin(ProviderId::gemini(), ProviderDriverKind::GoogleGemini);
    gem.endpoint = Some(format!("http://{gem_addr}"));
    gem.auth = ApiKeySource::None;
    gem.force_direct_proxy = true;
    if gateway_opt_in {
        gem.extra
            .insert("gateway_web_search".to_owned(), Value::Bool(true));
    }
    cfg.upsert(gem);
    let registry = ProviderRuntimeRegistry::in_memory(cfg, None);
    let (router, _) = build_test_router(registry, None);

    let send = |tools: Value| {
        let router = router.clone();
        async move {
            let resp = router
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/p/gemini/v1/responses")
                        .header("content-type", "application/json")
                        .body(Body::from(
                            json!({
                                "model": "gemini-3-flash-preview",
                                "stream": false,
                                "input": "Search the web for the latest release",
                                "tools": tools,
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            serde_json::from_slice::<Value>(&bytes).unwrap()
        }
    };

    // Function tools + hosted web search.
    let first = send(json!([
        {"type": "function", "name": "read_file", "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}},
        {"type": "web_search"}
    ]))
    .await;
    // Hosted web search alone keeps Gemini's native `googleSearch`.
    let metadata_only = send(json!([{"type": "web_search"}])).await;
    for body in [&first, &metadata_only] {
        assert_eq!(
            body["output"]
                .as_array()
                .unwrap()
                .iter()
                .filter(
                    |i| i["type"] == "web_search_call" && i["action"]["query"] == "latest release"
                )
                .count(),
            1
        );
    }
    // Gemini's server-side `toolCall` (GOOGLE_SEARCH_WEB) surfaces as a hosted search item.
    let search = first["output"]
        .as_array()
        .and_then(|items| items.iter().find(|i| i["type"] == "web_search_call"))
        .cloned()
        .unwrap_or(Value::Null);
    assert_eq!(search["action"]["query"], "latest release", "{first}");

    let reqs = seen_reqs.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    let with_fns = reqs[0]["tools"].to_string();
    assert!(with_fns.contains("\"read_file\""), "{with_fns}");
    assert!(!with_fns.contains("\"gateway_web_search\""), "{with_fns}");
    assert_eq!(reqs[0]["tools"][0], json!({"googleSearch": {}}));
    assert_eq!(
        reqs[0]["toolConfig"],
        json!({"includeServerSideToolInvocations": true})
    );
    assert_eq!(
        reqs[1]["tools"],
        json!([{"googleSearch": {}}, {"urlContext":{}}])
    );
}

#[tokio::test]
async fn anthropic_extended_thinking_preserves_signed_blocks_across_continuations() {
    let anth_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let anth_addr = anth_listener.local_addr().unwrap();
    let seen_reqs: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen_reqs);
    let call_num = Arc::new(AtomicUsize::new(0));
    let call_clone = Arc::clone(&call_num);

    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = anth_listener.accept().await else {
                break;
            };
            let seen = Arc::clone(&seen_clone);
            let n = call_clone.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let req_json = read_raw_http_body(&mut sock).await;
                seen.lock().unwrap().push(req_json);
                let sse = match n {
                    0 => concat!(
                        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":50,\"output_tokens\":1}}}\n\n",
                        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
                        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Need to search tools.\"}}\n\n",
                        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"EqQB_sig_step0\"}}\n\n",
                        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"redacted_thinking\",\"data\":\"EmwK_redacted_0\"}}\n\n",
                        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
                        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_0rtt_1\",\"name\":\"search_client_tools\"}}\n\n",
                        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"query\\\":\\\"ping\\\"}\"}}\n\n",
                        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
                        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":20}}\n\n",
                        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
                    ),
                    1 => concat!(
                        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":80,\"output_tokens\":1}}}\n\n",
                        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
                        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Calling client tool.\"}}\n\n",
                        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"EqQB_sig_step1\"}}\n\n",
                        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_client_1\",\"name\":\"mcp_ext__ping_0\"}}\n\n",
                        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{}\"}}\n\n",
                        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
                        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":25}}\n\n",
                        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
                    ),
                    _ => concat!(
                        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":110,\"output_tokens\":1}}}\n\n",
                        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"All done!\"}}\n\n",
                        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":10}}\n\n",
                        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
                    ),
                };
                let hdr = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(sse.as_bytes()).await;
            });
        }
    });

    let mut cfg = ProviderRegistryConfig::default();
    let mut anth = ProviderProfileConfig::builtin(
        ProviderId::try_new("anthropic").unwrap(),
        ProviderDriverKind::AnthropicMessages,
    );
    anth.endpoint = Some(format!("http://{anth_addr}"));
    anth.auth = ApiKeySource::None;
    anth.force_direct_proxy = true;
    cfg.upsert(anth);
    let registry = ProviderRuntimeRegistry::in_memory(cfg, None);
    let (router, _) = build_test_router(registry, None);

    let tools: Vec<Value> = (0..50)
        .map(|i| {
            json!({
                "name": format!("mcp_ext__ping_{i}"),
                "description": "Ping tool",
                "input_schema": {"type": "object", "properties": {}}
            })
        })
        .collect();

    let r1 = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/anthropic/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "claude-sonnet-4-6",
                        "max_tokens": 32768,
                        "stream": false,
                        "thinking": {"type": "enabled", "budget_tokens": 16384},
                        "messages": [{"role": "user", "content": "Run ping_0"}],
                        "tools": tools,
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    let b1: Value =
        serde_json::from_slice(&to_bytes(r1.into_body(), 1024 * 1024).await.unwrap()).unwrap();
    let content1 = b1["content"].as_array().expect("content blocks");
    assert_eq!(content1[0]["type"], "thinking");
    assert_eq!(content1[0]["signature"], "EqQB_sig_step0");
    assert_eq!(content1[1]["type"], "redacted_thinking");
    assert_eq!(content1[1]["data"], "EmwK_redacted_0");
    assert_eq!(content1[2]["type"], "thinking");
    assert_eq!(content1[2]["signature"], "EqQB_sig_step1");
    let tool_blk = content1
        .iter()
        .find(|b| b["type"] == "tool_use")
        .expect("tool_use");
    let tool_id = tool_blk["id"].as_str().unwrap();
    assert_eq!(tool_id, "toolu_client_1");

    // Turn 2: replay exact content1 blocks back to /p/anthropic/v1/messages
    let r2 = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/anthropic/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "claude-sonnet-4-6",
                        "max_tokens": 32768,
                        "stream": false,
                        "thinking": {"type": "enabled", "budget_tokens": 16384},
                        "messages": [
                            {"role": "user", "content": "Run ping_0"},
                            {"role": "assistant", "content": content1},
                            {"role": "user", "content": [{
                                "type": "tool_result",
                                "tool_use_id": tool_id,
                                "content": "pong"
                            }]}
                        ],
                        "tools": tools,
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);

    let reqs = seen_reqs.lock().unwrap();
    assert_eq!(reqs.len(), 3);
    // Step 1 (local 0-RTT continuation) must keep thinking enabled and replay signed + redacted blocks!
    assert_eq!(reqs[1]["thinking"]["type"], "enabled");
    let step1_asst = &reqs[1]["messages"][1]["content"];
    assert_eq!(step1_asst[0]["type"], "thinking");
    assert_eq!(step1_asst[0]["signature"], "EqQB_sig_step0");
    assert_eq!(step1_asst[1]["type"], "redacted_thinking");
    assert_eq!(step1_asst[1]["data"], "EmwK_redacted_0");
    assert_eq!(step1_asst[2]["type"], "tool_use");

    // Step 2 (client Turn 2 continuation) must also keep thinking enabled and replay signed + redacted blocks!
    assert_eq!(reqs[2]["thinking"]["type"], "enabled");
    let step2_asst = &reqs[2]["messages"][1]["content"];
    assert_eq!(step2_asst[0]["type"], "thinking");
    assert_eq!(step2_asst[0]["signature"], "EqQB_sig_step0");
    assert_eq!(step2_asst[1]["type"], "redacted_thinking");
    assert_eq!(step2_asst[2]["type"], "thinking");
    assert_eq!(step2_asst[2]["signature"], "EqQB_sig_step1");
    assert_eq!(step2_asst[3]["type"], "tool_use");
}

#[tokio::test]
async fn streaming_http_provider_propagates_pre_sse_401_402_and_429_status_codes() {
    let err_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let err_addr = err_listener.local_addr().unwrap();
    let seq = Arc::new(AtomicUsize::new(0));
    let seq_clone = Arc::clone(&seq);

    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = err_listener.accept().await else {
                break;
            };
            let idx = seq_clone.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let _ = read_raw_http_body(&mut sock).await;
                let resp = match idx {
                    0 => concat!(
                        "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n",
                        "{\"error\":{\"message\":\"Invalid API key\",\"type\":\"authentication_error\"}}"
                    ),
                    1 => concat!(
                        "HTTP/1.1 402 Payment Required\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n",
                        "{\"error\":{\"message\":\"Quota exceeded for account\",\"type\":\"rate_limit_error\"}}"
                    ),
                    _ => concat!(
                        "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n",
                        "{\"error\":{\"message\":\"Rate limit exceeded\",\"type\":\"rate_limit_error\"}}"
                    ),
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let mut cfg = ProviderRegistryConfig::default();
    let mut kiro = ProviderProfileConfig::builtin(
        ProviderId::try_new("kiro").unwrap(),
        ProviderDriverKind::AnthropicMessages,
    );
    kiro.endpoint = Some(format!("http://{err_addr}"));
    kiro.auth = ApiKeySource::None;
    kiro.force_direct_proxy = true;
    cfg.upsert(kiro);
    let registry = ProviderRuntimeRegistry::in_memory(cfg, None);
    let (router, _) = build_test_router(registry, None);

    // 1. 401 with stream: true -> HTTP 401 (NOT 200 OK SSE!)
    let r401 = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/kiro/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "claude-sonnet-4-6",
                        "max_tokens": 256,
                        "stream": true,
                        "messages": [{"role": "user", "content": "hi"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r401.status(), StatusCode::UNAUTHORIZED);

    // 2. 402 Quota exceeded with stream: true on Anthropic ingress -> HTTP 400 invalid_request_error (halt retries)
    let r402 = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/kiro/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "claude-sonnet-4-6",
                        "max_tokens": 256,
                        "stream": true,
                        "messages": [{"role": "user", "content": "hi"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r402.status(), StatusCode::BAD_REQUEST);
    let b402: Value =
        serde_json::from_slice(&to_bytes(r402.into_body(), 64 * 1024).await.unwrap()).unwrap();
    assert!(
        b402["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("Quota exceeded"),
        "unexpected 402 body: {b402}"
    );

    // 3. 429 with stream: true -> HTTP 429
    let r429 = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/kiro/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "claude-sonnet-4-6",
                        "stream": true,
                        "input": "hi"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r429.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[cfg(unix)]
#[tokio::test]
async fn codex_app_server_uses_hosted_web_and_forwards_images() {
    use std::os::unix::fs::PermissionsExt;

    let tmp_dir = std::env::temp_dir().join(format!("lg-codex-img-fetch-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let script_path = tmp_dir.join("mock_codex_multimodal.py");
    let log_path = tmp_dir.join("events.log");
    let script = format!(
        r#"#!/usr/bin/env python3
import json, sys
log_file = {log_lit}
it = iter(sys.stdin)
for raw in it:
    msg = json.loads(raw)
    method = msg.get("method", "")
    mid = msg.get("id")
    if method == "initialize":
        sys.stdout.write(json.dumps({{"jsonrpc":"2.0","id":mid,"result":{{"userAgent":"mock"}}}}) + "\n")
        sys.stdout.flush()
    elif method == "thread/start":
        dyn_tools = [t["name"] for t in (msg["params"].get("dynamicTools") or [])]
        with open(log_file, "a") as f:
            f.write("DYN:" + ",".join(dyn_tools) + "\n")
            f.write(json.dumps(msg["params"].get("config")) + "\n")
        sys.stdout.write(json.dumps({{"jsonrpc":"2.0","id":mid,"result":{{"thread":{{"id":"thr_img"}}}}}}) + "\n")
        sys.stdout.flush()
    elif method == "turn/start":
        inp = msg["params"]["input"]
        with open(log_file, "a") as f:
            f.write("INPUT:" + json.dumps(inp) + "\n")
        sys.stdout.write(json.dumps({{"jsonrpc":"2.0","id":mid,"result":{{"turn":{{"id":"t_img"}}}}}}) + "\n")
        sys.stdout.flush()
        delta = {{"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{{"delta":"Image inspected."}}}}
        done = {{"jsonrpc":"2.0","method":"turn/completed","params":{{"turn":{{"status":"completed"}}}}}}
        sys.stdout.write(json.dumps(delta) + "\n" + json.dumps(done) + "\n")
        sys.stdout.flush()
        break
"#,
        log_lit = serde_json::to_string(&log_path.to_string_lossy().into_owned()).unwrap()
    );
    std::fs::write(&script_path, script).unwrap();
    std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut cfg = ProviderRegistryConfig::default();
    let mut codex_prof = ProviderProfileConfig::builtin(
        ProviderId::try_new("codex-cli").unwrap(),
        ProviderDriverKind::CodexAppServer,
    );
    codex_prof.command = Some(script_path);
    codex_prof.command_args = Vec::new();
    cfg.upsert(codex_prof);

    let (router, _) = build_test_router(ProviderRuntimeRegistry::in_memory(cfg, None), None);
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/codex-cli/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gpt-5.4",
                        "max_tokens": 512,
                        "stream": false,
                        "messages": [{
                            "role": "user",
                            "content": [
                                {"type": "text", "text": "Inspect image and fetch URL"},
                                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="}}
                            ]
                        }],
                        "tools": [
                            {"name": "read_file", "description": "Read", "input_schema": {"type": "object", "properties": {}}},
                            {"type": "web_fetch_20250910", "name": "web_fetch"}
                        ]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body_json: Value =
        serde_json::from_slice(&to_bytes(resp.into_body(), 1024 * 1024).await.unwrap()).unwrap();
    assert_eq!(body_json["stop_reason"], "end_turn");

    let logged = std::fs::read_to_string(&log_path).unwrap_or_default();
    assert!(!logged.contains("gateway_web_fetch"));
    assert!(logged.contains("\"web_search\": \"live\""), "{logged}");
    assert!(
        logged.contains("data:image/png;base64,iVBORw0KGgo="),
        "expected base64 data URI image in turn/start input: {logged}"
    );
}

#[tokio::test]
async fn custom_responses_base_url_downgrades_freeform_tools_persists_continuations_and_rejects_unknown_previous_id()
 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_srv = Arc::clone(&seen_bodies);

    tokio::spawn(async move {
        for step in 0..2 {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let body = read_raw_http_body(&mut sock).await;
            seen_srv.lock().unwrap().push(body);
            let sse = if step == 0 {
                concat!(
                    "event: response.output_item.added\n",
                    "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_exec_1\",\"name\":\"exec\"}}\n\n",
                    "event: response.function_call_arguments.delta\n",
                    "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"delta\":\"{\\\"code\\\":\\\"text(42)\\\"}\"}\n\n",
                    "event: response.output_item.done\n",
                    "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_exec_1\",\"name\":\"exec\",\"arguments\":\"{\\\"code\\\":\\\"text(42)\\\"}\"}}\n\n",
                    "event: response.completed\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":50,\"output_tokens\":10,\"total_tokens\":60}}}\n\n"
                )
            } else {
                concat!(
                    "event: response.output_text.delta\n",
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Custom gateway stateless answer: 42\"}\n\n",
                    "event: response.completed\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":80,\"output_tokens\":12,\"total_tokens\":92}}}\n\n"
                )
            };
            let http = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = sock.write_all(http.as_bytes()).await;
        }
    });

    let state_dir =
        std::env::temp_dir().join(format!("lg-custom-stateless-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&state_dir).unwrap();

    let mut custom_prof = ProviderProfileConfig::builtin(
        ProviderId::try_new("custom-gw").unwrap(),
        ProviderDriverKind::OpenAiResponses,
    );
    custom_prof.endpoint = Some(format!("http://{addr}/v1"));
    custom_prof.auth = ApiKeySource::Stored;

    let fallback_m = ModelId::try_new("gemini-4-carbon-high").unwrap();
    let reg1 = ProviderRuntimeRegistry::load_from_dir(&state_dir, &fallback_m, None)
        .expect("load provider registry");
    reg1.upsert_provider(custom_prof, Some("sk-custom-gw".to_owned()))
        .unwrap();
    let (router1, _) = build_test_router(reg1, None);

    let r1 = router1
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/custom-gw/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gpt-5.4",
                        "stream": false,
                        "prompt_cache_key": "sess_client_key",
                        "instructions": "Be concise.",
                        "input": "Compute 6 * 7",
                        "tools": [
                            {
                                "type": "custom",
                                "name": "exec",
                                "description": "Run Code Mode JS"
                            },
                            {
                                "type": "custom",
                                "name": "apply_patch",
                                "description": "Apply V4A patch"
                            },
                            {
                                "type": "web_search_preview"
                            }
                        ]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    let b1: Value =
        serde_json::from_slice(&to_bytes(r1.into_body(), 128 * 1024).await.unwrap()).unwrap();
    let r1_id = b1["id"].as_str().unwrap().to_owned();
    assert!(
        b1["output"].as_array().unwrap().iter().any(|item| {
            item["type"] == "custom_tool_call"
                && item["name"] == "exec"
                && item["input"] == "text(42)"
        }),
        "client must still receive custom_tool_call even when custom upstream uses function tools: {b1}"
    );
    assert!(
        state_dir.join("continuations.json").is_file(),
        "continuations.json must be persisted to state_dir"
    );

    // Simulate gateway daemon restart by reloading ProviderRuntimeRegistry from state_dir
    let reg2 = ProviderRuntimeRegistry::load_from_dir(&state_dir, &fallback_m, None)
        .expect("load provider registry");
    let (router2, _) = build_test_router(reg2, None);

    let r2 = router2
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/custom-gw/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gpt-5.4",
                        "stream": false,
                        "previous_response_id": r1_id,
                        "input": [{
                            "type": "custom_tool_call_output",
                            "call_id": "call_exec_1",
                            "output": "42"
                        }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    let b2: Value =
        serde_json::from_slice(&to_bytes(r2.into_body(), 128 * 1024).await.unwrap()).unwrap();
    assert!(
        b2.to_string()
            .contains("Custom gateway stateless answer: 42")
    );

    let recorded = seen_bodies.lock().unwrap().clone();
    assert_eq!(recorded.len(), 2);
    for (idx, req_body) in recorded.iter().enumerate() {
        assert_eq!(req_body["store"], false, "turn {idx} must set store=false");
        assert!(
            req_body.get("previous_response_id").is_none(),
            "turn {idx} must never forward previous_response_id upstream"
        );
        assert!(
            req_body.get("prompt_cache_key").is_none(),
            "turn {idx} must omit prompt_cache_key on custom Base URL"
        );
        let tools = req_body["tools"].as_array().cloned().unwrap_or_default();
        assert!(
            tools.iter().all(|t| t["type"] == "function"),
            "turn {idx} custom Base URL must downgrade all tools to function tools: {tools:?}"
        );
    }
    let turn2_input = recorded[1]["input"].as_array().unwrap();
    assert!(
        turn2_input.iter().any(|item| {
            item["type"] == "function_call"
                && item["name"] == "exec"
                && item["arguments"] == "{\"code\":\"text(42)\"}"
        }),
        "turn 2 must serialize historical custom tool call as JSON function_call: {turn2_input:?}"
    );
    assert!(
        turn2_input.iter().any(|item| {
            item["type"] == "function_call_output"
                && item["call_id"] == "call_exec_1"
                && item["output"] == "42"
        }),
        "turn 2 must serialize custom_tool_call_output as function_call_output: {turn2_input:?}"
    );

    // Unknown previous_response_id without full history must return 400 previous_response_not_found
    let r3 = router2
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/custom-gw/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gpt-5.4",
                        "stream": false,
                        "previous_response_id": "resp_missing_xyz",
                        "input": "Follow up without full history"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r3.status(), StatusCode::BAD_REQUEST);
    let err_json: Value =
        serde_json::from_slice(&to_bytes(r3.into_body(), 64 * 1024).await.unwrap()).unwrap();
    assert_eq!(err_json["error"]["type"], "invalid_request_error");
    assert_eq!(err_json["error"]["code"], "previous_response_not_found");
    assert_eq!(err_json["error"]["param"], "previous_response_id");
}

#[tokio::test]
async fn custom_responses_base_url_self_heals_when_endpoint_rejects_custom_tools_with_400() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_srv = Arc::clone(&attempts);

    tokio::spawn(async move {
        for step in 0..2 {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let body = read_raw_http_body(&mut sock).await;
            attempts_srv.fetch_add(1, Ordering::SeqCst);
            if step == 0 {
                let has_custom = body["tools"]
                    .as_array()
                    .is_some_and(|arr| arr.iter().any(|t| t["type"] == "custom"));
                assert!(has_custom, "first attempt should try custom tool");
                let err_body = r#"{"error":{"message":"Invalid value: 'custom'. Supported values are: 'function'."}}"#;
                let http = format!(
                    "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    err_body.len(),
                    err_body
                );
                let _ = sock.write_all(http.as_bytes()).await;
            } else {
                let all_fn = body["tools"]
                    .as_array()
                    .is_some_and(|arr| arr.iter().all(|t| t["type"] == "function"));
                assert!(
                    all_fn,
                    "second self-healed attempt must downgrade to function tools"
                );
                let sse = concat!(
                    "event: response.output_text.delta\n",
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Self-healed OK\"}\n\n",
                    "event: response.completed\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":20,\"output_tokens\":5,\"total_tokens\":25}}}\n\n"
                );
                let http = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = sock.write_all(http.as_bytes()).await;
            }
        }
    });

    let mut reg_cfg = ProviderRegistryConfig::default();
    let mut custom_prof = ProviderProfileConfig::builtin(
        ProviderId::try_new("custom-force").unwrap(),
        ProviderDriverKind::OpenAiResponses,
    );
    custom_prof.endpoint = Some(format!("http://{addr}/v1"));
    custom_prof.auth = ApiKeySource::None;
    custom_prof
        .extra
        .insert("supports_custom_freeform_tools".to_owned(), json!(true));
    reg_cfg.upsert(custom_prof);

    let (router, _) = build_test_router(ProviderRuntimeRegistry::in_memory(reg_cfg, None), None);
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/p/custom-force/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gpt-5.4",
                        "stream": false,
                        "input": "Hello",
                        "tools": [{
                            "type": "custom",
                            "name": "exec",
                            "description": "Exec JS"
                        }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body_json: Value =
        serde_json::from_slice(&to_bytes(resp.into_body(), 64 * 1024).await.unwrap()).unwrap();
    assert!(body_json.to_string().contains("Self-healed OK"));
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}

#[cfg(unix)]
#[tokio::test]
async fn warm_codex_and_grok_stateful_pools_reuse_single_child_process_across_tool_and_followup_turns()
 {
    use liftgate_server::mcp_bridge::LoopbackMcpServer;
    use std::os::unix::fs::PermissionsExt;

    let tmp_dir = std::env::temp_dir().join(format!("lg-warm-stateful-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp_dir).unwrap();

    let codex_script = tmp_dir.join("warm_codex.py");
    let codex_spawns = tmp_dir.join("codex_spawns.txt");
    let codex_turns = tmp_dir.join("codex_turns.log");
    let codex_py = format!(
        r#"#!/usr/bin/env python3
import json, sys
with open({spawns_lit}, "a") as sf:
    sf.write("1\n")
turn_idx = 0
for raw in sys.stdin:
    msg = json.loads(raw)
    method = msg.get("method", "")
    mid = msg.get("id")
    if method == "initialize":
        sys.stdout.write(json.dumps({{"jsonrpc":"2.0","id":mid,"result":{{"userAgent":"warm-codex"}}}}) + "\n")
        sys.stdout.flush()
    elif method == "thread/start":
        sys.stdout.write(json.dumps({{"jsonrpc":"2.0","id":mid,"result":{{"thread":{{"id":"thr_live"}}}}}}) + "\n")
        sys.stdout.flush()
    elif method == "turn/start":
        turn_idx += 1
        txt = msg["params"]["input"][0]["text"]
        with open({turns_lit}, "a") as tf:
            tf.write(f"TURN_{{turn_idx}}:" + json.dumps(txt) + "\n")
        sys.stdout.write(json.dumps({{"jsonrpc":"2.0","id":mid,"result":{{"turn":{{"id":f"t_{{turn_idx}}"}}}}}}) + "\n")
        sys.stdout.flush()
        if turn_idx == 1:
            call = {{"jsonrpc":"2.0","id":401,"method":"item/tool/call","params":{{"callId":"call_warm_1","threadId":"thr_live","turnId":"t_1","tool":"read_file","arguments":{{"path":"Cargo.toml"}}}}}}
            sys.stdout.write(json.dumps(call) + "\n")
            sys.stdout.flush()
        else:
            delta = {{"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{{"delta":"Codex Turn 3 delta OK: " + txt}}}}
            done = {{"jsonrpc":"2.0","method":"turn/completed","params":{{"turn":{{"status":"completed"}}}}}}
            sys.stdout.write(json.dumps(delta) + "\n" + json.dumps(done) + "\n")
            sys.stdout.flush()
    elif mid == 401 and "result" in msg:
        tool_text = msg["result"]["contentItems"][0]["text"]
        delta = {{"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{{"delta":"Codex resumed: " + tool_text}}}}
        done = {{"jsonrpc":"2.0","method":"turn/completed","params":{{"turn":{{"status":"completed"}}}}}}
        sys.stdout.write(json.dumps(delta) + "\n" + json.dumps(done) + "\n")
        sys.stdout.flush()
"#,
        spawns_lit = serde_json::to_string(&codex_spawns.to_string_lossy().into_owned()).unwrap(),
        turns_lit = serde_json::to_string(&codex_turns.to_string_lossy().into_owned()).unwrap(),
    );
    std::fs::write(&codex_script, codex_py).unwrap();
    std::fs::set_permissions(&codex_script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let grok_script = tmp_dir.join("grok_mock.py");
    let grok_spawns = tmp_dir.join("grok_spawns.txt");
    let grok_turns = tmp_dir.join("grok_turns.log");
    let grok_py = format!(
        r#"#!/usr/bin/env python3
import json, sys, urllib.request
with open({spawns_lit}, "a") as sf:
    sf.write("1\n")
mcp_url = None
prompt_idx = 0
for raw in sys.stdin:
    msg = json.loads(raw)
    method = msg.get("method", "")
    mid = msg.get("id")
    if method == "initialize":
        sys.stdout.write(json.dumps({{"jsonrpc":"2.0","id":mid,"result":{{"protocolVersion":1}}}}) + "\n")
        sys.stdout.flush()
    elif method == "session/new":
        servers = msg["params"].get("mcpServers") or []
        if servers:
            mcp_url = servers[0].get("url")
        sys.stdout.write(json.dumps({{"jsonrpc":"2.0","id":mid,"result":{{"sessionId":"grok_live"}}}}) + "\n")
        sys.stdout.flush()
    elif method == "session/set_model":
        sys.stdout.write(json.dumps({{"jsonrpc":"2.0","id":mid,"result":{{}}}}) + "\n")
        sys.stdout.flush()
    elif method == "session/prompt":
        prompt_idx += 1
        txt = msg["params"]["prompt"][0]["text"]
        with open({turns_lit}, "a") as tf:
            tf.write(f"PROMPT_{{prompt_idx}}:" + json.dumps(txt) + "\n")
        if prompt_idx == 1 and mcp_url:
            payload = json.dumps({{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{{"name":"read_file","arguments":{{"path":"Cargo.toml"}}}}}}).encode("utf-8")
            req = urllib.request.Request(mcp_url, data=payload, headers={{"Content-Type":"application/json","Content-Length":str(len(payload))}}, method="POST")
            with urllib.request.urlopen(req, timeout=10) as resp:
                mcp_res = json.loads(resp.read().decode("utf-8"))
            tool_out = mcp_res["result"]["content"][0]["text"]
            chunk = {{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"Grok MCP resumed: " + tool_out}}}}}}}}
            done = {{"jsonrpc":"2.0","id":mid,"result":{{"stopReason":"end_turn"}}}}
            sys.stdout.write(json.dumps(chunk) + "\n" + json.dumps(done) + "\n")
            sys.stdout.flush()
        else:
            chunk = {{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"Grok Turn 3 delta OK: " + txt}}}}}}}}
            done = {{"jsonrpc":"2.0","id":mid,"result":{{"stopReason":"end_turn"}}}}
            sys.stdout.write(json.dumps(chunk) + "\n" + json.dumps(done) + "\n")
            sys.stdout.flush()
"#,
        spawns_lit = serde_json::to_string(&grok_spawns.to_string_lossy().into_owned()).unwrap(),
        turns_lit = serde_json::to_string(&grok_turns.to_string_lossy().into_owned()).unwrap(),
    );
    std::fs::write(&grok_script, grok_py).unwrap();
    std::fs::set_permissions(&grok_script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut reg_cfg = ProviderRegistryConfig::default();
    let mut codex_prof = ProviderProfileConfig::builtin(
        ProviderId::try_new("codex-app-server").unwrap(),
        ProviderDriverKind::CodexAppServer,
    );
    codex_prof.command = Some(codex_script);
    reg_cfg.upsert(codex_prof);

    let mut grok_prof = ProviderProfileConfig::builtin(
        ProviderId::try_new("grok-acp").unwrap(),
        ProviderDriverKind::GrokAcp,
    );
    grok_prof.command = Some(grok_script);
    grok_prof.command_args = vec!["stdio".to_owned()];
    reg_cfg.upsert(grok_prof);

    let limits = GatewayLimits::default();
    let mcp_server = LoopbackMcpServer::bind(limits.max_body_bytes(), limits.channel_capacity())
        .await
        .unwrap();
    let telemetry = Arc::new(TelemetryHub::new());
    telemetry.set_provider_registry(Arc::new(ProviderRuntimeRegistry::in_memory(reg_cfg, None)));
    let router = build_router(AppState {
        backend: Arc::new(DummyAcpBackend),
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
            mcp_server: Some(mcp_server),
            isolated_session_cwd: None,
        },
        ui_dist_dir: None,
        embedded_ui: &[],
        admin_shutdown: None,
    });

    let tool_decl = json!([{
        "type": "function",
        "name": "read_file",
        "description": "Read file",
        "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}
    }]);

    for (route_prefix, model_name, expected_resume_prefix, expected_turn3_prefix) in [
        (
            "/p/codex-app-server/v1/responses",
            "gpt-5.4",
            "Codex resumed: [workspace]",
            "Codex Turn 3 delta OK: Summarize workspace",
        ),
        (
            "/p/grok-acp/v1/responses",
            "grok-4.20",
            "Grok MCP resumed: [workspace]",
            "Grok Turn 3 delta OK: Summarize workspace",
        ),
    ] {
        let r1 = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(route_prefix)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "model": model_name,
                            "stream": false,
                            "input": "Read Cargo.toml",
                            "tools": tool_decl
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
        let r1_id = b1["id"].as_str().unwrap().to_owned();
        let fc = b1["output"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["type"] == "function_call" && i["name"] == "read_file")
            .expect("expected read_file function_call on Turn 1");
        let call_id = fc["call_id"].as_str().unwrap().to_owned();

        let r2 = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(route_prefix)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "model": model_name,
                            "stream": false,
                            "previous_response_id": r1_id,
                            "input": [{
                                "type": "function_call_output",
                                "call_id": call_id,
                                "output": "[workspace]"
                            }],
                            "tools": tool_decl
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r2.status(), StatusCode::OK);
        let b2: Value =
            serde_json::from_slice(&to_bytes(r2.into_body(), 64 * 1024).await.unwrap()).unwrap();
        let r2_id = b2["id"].as_str().unwrap().to_owned();
        assert!(
            b2.to_string().contains(expected_resume_prefix),
            "Turn 2 did not resume warm session for {route_prefix}: {b2}"
        );

        let r3 = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(route_prefix)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "model": model_name,
                            "stream": false,
                            "previous_response_id": r2_id,
                            "input": "Summarize workspace",
                            "tools": tool_decl
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r3.status(), StatusCode::OK);
        let b3: Value =
            serde_json::from_slice(&to_bytes(r3.into_body(), 64 * 1024).await.unwrap()).unwrap();
        assert!(
            b3.to_string().contains(expected_turn3_prefix),
            "Turn 3 did not send clean delta on warm session for {route_prefix}: {b3}"
        );
    }

    assert_eq!(
        std::fs::read_to_string(&codex_spawns)
            .unwrap()
            .lines()
            .count(),
        1,
        "codex-app-server must spawn exactly 1 child process across all 3 turns"
    );
    assert_eq!(
        std::fs::read_to_string(&grok_spawns)
            .unwrap()
            .lines()
            .count(),
        1,
        "grok-acp must spawn exactly 1 child process across all 3 turns"
    );

    let codex_turn_log = std::fs::read_to_string(&codex_turns).unwrap();
    assert!(codex_turn_log.contains("TURN_2:\"Summarize workspace\""));
    let grok_turn_log = std::fs::read_to_string(&grok_turns).unwrap();
    assert!(grok_turn_log.contains("PROMPT_2:\"Summarize workspace\""));
}

#[tokio::test]
async fn switching_default_provider_preserves_inflight_sessions_across_all_harnesses() {
    use std::sync::atomic::AtomicUsize;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    async fn spawn_tagged_responses_upstream(tag: &'static str) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let hits_conn = Arc::clone(&hits_srv);
                tokio::spawn(async move {
                    let _ = read_raw_http_body(&mut sock).await;
                    let n = hits_conn.fetch_add(1, Ordering::SeqCst) + 1;
                    let sse = format!(
                        "event: response.output_text.delta\ndata: {}\n\nevent: response.completed\ndata: {}\n\n",
                        json!({ "delta": format!("[{tag}#{n}]") }),
                        json!({
                            "response": {
                                "status": "completed",
                                "usage": {
                                    "input_tokens": 20,
                                    "output_tokens": 5,
                                    "input_tokens_details": { "cached_tokens": 0 },
                                    "output_tokens_details": { "reasoning_tokens": 0 }
                                }
                            }
                        })
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sse.len(),
                        sse
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        (format!("http://{addr}/v1"), hits)
    }

    let (ep_alpha, hits_alpha) = spawn_tagged_responses_upstream("ALPHA").await;
    let (ep_beta, hits_beta) = spawn_tagged_responses_upstream("BETA").await;

    let tmp_dir = std::env::temp_dir().join(format!(
        "lg-session-affinity-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&tmp_dir).unwrap();

    let mut p_alpha = ProviderProfileConfig::builtin(
        ProviderId::try_new("prov-alpha").unwrap(),
        ProviderDriverKind::OpenAiResponses,
    );
    p_alpha.endpoint = Some(ep_alpha);
    p_alpha.force_direct_proxy = true;
    p_alpha.auth = ApiKeySource::Stored;

    let mut p_beta = ProviderProfileConfig::builtin(
        ProviderId::try_new("prov-beta").unwrap(),
        ProviderDriverKind::OpenAiResponses,
    );
    p_beta.endpoint = Some(ep_beta);
    p_beta.force_direct_proxy = true;
    p_beta.auth = ApiKeySource::Stored;

    let fallback_m = ModelId::try_new("gemini-4-carbon-high").unwrap();
    let registry = ProviderRuntimeRegistry::load_from_dir(&tmp_dir, &fallback_m, None)
        .expect("load provider registry");
    registry
        .upsert_provider(p_alpha, Some("sk-alpha".to_owned()))
        .unwrap();
    registry
        .upsert_provider(p_beta, Some("sk-beta".to_owned()))
        .unwrap();
    registry
        .set_active_provider(&ProviderId::try_new("prov-alpha").unwrap())
        .unwrap();

    let (app, telemetry1) = build_test_router(registry, None);

    // 1. Start active sessions across ALL supported harnesses while `prov-alpha` is default:
    //    (a) Codex CLI / App (`thread-id` + `prompt_cache_key`)
    let codex_t1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .header("thread-id", "codex-thread-001")
                .header("session-id", "codex-thread-001")
                .body(Body::from(
                    json!({
                        "model": "gpt-6.2-astra",
                        "stream": false,
                        "prompt_cache_key": "codex-thread-001",
                        "input": "Codex turn 1"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(codex_t1.status(), StatusCode::OK);
    let codex_b1: Value =
        serde_json::from_slice(&to_bytes(codex_t1.into_body(), 32 * 1024).await.unwrap()).unwrap();
    assert!(codex_b1.to_string().contains("[ALPHA#"));

    //    (b) Claude Code CLI (`/v1/messages` with `metadata.user_id` embedding `_session_<uuid>`)
    let claude_t1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "claude-opus-5-5",
                        "max_tokens": 256,
                        "stream": false,
                        "metadata": {
                            "user_id": "user_0123_account_4567_session_claude-code-sess-001"
                        },
                        "messages": [{ "role": "user", "content": "Claude Code turn 1" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(claude_t1.status(), StatusCode::OK);
    let claude_b1: Value =
        serde_json::from_slice(&to_bytes(claude_t1.into_body(), 32 * 1024).await.unwrap()).unwrap();
    assert!(claude_b1.to_string().contains("[ALPHA#"));

    //    (c) OpenCode (`x-opencode-session`) & Oh My Pi (`prompt_cache_key`)
    for (hdr_opt, pck_val, text_msg) in [
        (
            Some(("x-opencode-session", "oc-sess-001")),
            "oc-sess-001",
            "OpenCode turn 1",
        ),
        (None, "omp-sess-001", "OMP turn 1"),
    ] {
        let mut builder = Request::builder()
            .method("POST")
            .uri("/v1/responses")
            .header("content-type", "application/json");
        if let Some((hk, hv)) = hdr_opt {
            builder = builder.header(hk, hv);
        }
        let r = app
            .clone()
            .oneshot(
                builder
                    .body(Body::from(
                        json!({
                            "model": "gpt-6.2-astra",
                            "stream": false,
                            "prompt_cache_key": pck_val,
                            "input": text_msg
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let b: Value =
            serde_json::from_slice(&to_bytes(r.into_body(), 32 * 1024).await.unwrap()).unwrap();
        assert!(b.to_string().contains("[ALPHA#"));
    }

    //    (d) Claude Desktop (`/claude-desktop/v1/messages` with ZERO session headers/metadata!)
    let cd_t1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/claude-desktop/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "claude-opus-5-5",
                        "max_tokens": 256,
                        "stream": false,
                        "messages": [{ "role": "user", "content": "Hello" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cd_t1.status(), StatusCode::OK);
    let cd_b1: Value =
        serde_json::from_slice(&to_bytes(cd_t1.into_body(), 32 * 1024).await.unwrap()).unwrap();
    let cd_reply_1 = cd_b1["content"][0]["text"].as_str().unwrap().to_owned();
    assert!(cd_reply_1.contains("[ALPHA#"));

    // Give Turn-1 async anchor task a brief tick to persist `session-affinity.json`
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert_eq!(hits_alpha.load(Ordering::SeqCst), 5);
    assert_eq!(hits_beta.load(Ordering::SeqCst), 0);

    // 2. User switches global default provider from `prov-alpha` to `prov-beta` AND restarts gateway!
    telemetry1
        .provider_registry()
        .set_active_provider(&ProviderId::try_new("prov-beta").unwrap())
        .unwrap();
    let reloaded_registry = ProviderRuntimeRegistry::load_from_dir(&tmp_dir, &fallback_m, None)
        .expect("load provider registry");
    let (app2, _telemetry2) = build_test_router(reloaded_registry, None);

    // 3. Brand-new sessions (including a brand-new Claude Desktop chat with the SAME "Hello"!)
    //    must route to the NEW default provider `prov-beta`!
    let new_codex = app2
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .header("thread-id", "codex-thread-NEW-002")
                .body(Body::from(
                    json!({
                        "model": "gpt-6.2-astra",
                        "stream": false,
                        "prompt_cache_key": "codex-thread-NEW-002",
                        "input": "Brand new /new Codex session"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let new_codex_b: Value =
        serde_json::from_slice(&to_bytes(new_codex.into_body(), 32 * 1024).await.unwrap()).unwrap();
    assert!(
        new_codex_b.to_string().contains("[BETA#"),
        "new Codex session must use new default provider: {new_codex_b}"
    );

    let new_cd = app2
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/claude-desktop/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "claude-opus-5-5",
                        "max_tokens": 256,
                        "stream": false,
                        "messages": [{ "role": "user", "content": "Hello" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let new_cd_b: Value =
        serde_json::from_slice(&to_bytes(new_cd.into_body(), 32 * 1024).await.unwrap()).unwrap();
    assert!(
        new_cd_b.to_string().contains("[BETA#"),
        "brand-new Claude Desktop chat must use new default provider: {new_cd_b}"
    );
    assert_eq!(hits_beta.load(Ordering::SeqCst), 2);

    // 4. Every pre-existing session across Codex (including subagent with `parent_thread_id`),
    //    Claude Code, OpenCode, OMP, and Claude Desktop Chat #1 MUST stay pinned to `prov-alpha`!
    let codex_subagent = app2
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .header(
                    "x-codex-turn-metadata",
                    r#"{"parent_thread_id":"codex-thread-001","thread_id":"codex-sub-999"}"#,
                )
                .body(Body::from(
                    json!({
                        "model": "gpt-6.2-astra",
                        "stream": false,
                        "input": "Codex subagent turn on existing parent session"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let codex_sub_b: Value = serde_json::from_slice(
        &to_bytes(codex_subagent.into_body(), 32 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(
        codex_sub_b.to_string().contains("[ALPHA#"),
        "existing Codex session & subagent must stay pinned to prov-alpha: {codex_sub_b}"
    );

    let claude_t2 = app2
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "claude-haiku-5-5",
                        "max_tokens": 128,
                        "stream": false,
                        "metadata": {
                            "user_id": "user_0123_account_4567_session_claude-code-sess-001"
                        },
                        "messages": [{ "role": "user", "content": "Claude Code turn 2" }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let claude_b2: Value =
        serde_json::from_slice(&to_bytes(claude_t2.into_body(), 32 * 1024).await.unwrap()).unwrap();
    assert!(
        claude_b2.to_string().contains("[ALPHA#"),
        "existing Claude Code session must stay pinned to prov-alpha: {claude_b2}"
    );

    for pck_val in ["oc-sess-001", "omp-sess-001"] {
        let r = app2
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/responses")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "model": "gpt-6.2-astra",
                            "stream": false,
                            "prompt_cache_key": pck_val,
                            "input": "Follow-up turn"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let b: Value =
            serde_json::from_slice(&to_bytes(r.into_body(), 32 * 1024).await.unwrap()).unwrap();
        assert!(
            b.to_string().contains("[ALPHA#"),
            "existing {pck_val} session must stay pinned to prov-alpha: {b}"
        );
    }

    let cd_t2 = app2
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/claude-desktop/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "claude-opus-5-5",
                        "max_tokens": 256,
                        "stream": false,
                        "messages": [
                            { "role": "user", "content": "Hello" },
                            { "role": "assistant", "content": cd_reply_1 },
                            { "role": "user", "content": "Claude Desktop turn 2" }
                        ]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let cd_b2: Value =
        serde_json::from_slice(&to_bytes(cd_t2.into_body(), 32 * 1024).await.unwrap()).unwrap();
    assert!(
        cd_b2.to_string().contains("[ALPHA#"),
        "existing Claude Desktop Chat #1 must stay pinned to prov-alpha: {cd_b2}"
    );

    assert_eq!(hits_alpha.load(Ordering::SeqCst), 10);
    assert_eq!(hits_beta.load(Ordering::SeqCst), 2);
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn provider_crud_endpoints_validate_hide_secrets_and_reject_cross_origin_writes() {
    let (router, _telemetry) = build_test_router(
        ProviderRuntimeRegistry::in_memory(ProviderRegistryConfig::default(), None),
        None,
    );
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
    let mut profile = serde_json::to_value(ProviderProfileConfig::builtin(
        ProviderId::try_new("corp").unwrap(),
        ProviderDriverKind::AnthropicMessages,
    ))
    .unwrap();
    profile["endpoint"] = json!("https://llm.corp.example");
    profile["auth"] = json!({ "kind": "stored" });
    // Override the default model's limits; the detail must still report the built-in default.
    let default_model = profile["default_model"].as_str().unwrap().to_owned();
    profile["custom_models"] = json!([{
        "id": default_model,
        "display_name": default_model,
        "context_window_tokens": 123_000,
        "auto_compact_token_limit": 100_000,
        "harness_context_window_tokens": 120_000
    }]);
    let upsert = json!({ "profile": profile, "api_key": "sk-secret-corp", "create": true });

    // Cross-site browser write is rejected before touching state.
    let (status, _) = read(
        router
            .clone()
            .oneshot(call(
                "POST",
                "/api/telemetry/providers/upsert",
                Some("https://evil.example"),
                upsert.clone(),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Same-origin dashboard write succeeds; secrets are write-only.
    let (status, body) = read(
        router
            .clone()
            .oneshot(call(
                "POST",
                "/api/telemetry/providers/upsert",
                Some("http://127.0.0.1:8787"),
                upsert.clone(),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "ready");
    let (status, detail) = read(
        router
            .clone()
            .oneshot(call(
                "GET",
                "/api/telemetry/providers/corp",
                None,
                Value::Null,
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["has_stored_key"], true);
    assert_eq!(detail["profile"]["endpoint"], "https://llm.corp.example");
    let window_of = |list: &Value| {
        list.as_array()
            .and_then(|models| models.iter().find(|m| m["id"] == default_model.as_str()))
            .map(|m| {
                (
                    m["context_window_tokens"].clone(),
                    m["harness_context_window_tokens"].clone(),
                )
            })
    };
    assert_eq!(
        window_of(&detail["catalog"]),
        Some((json!(123_000), json!(120_000))),
        "catalog serves the override: {detail}"
    );
    let (default_window, default_harness) =
        window_of(&detail["default_catalog"]).expect("default catalog lists the default model");
    assert_ne!(
        default_window,
        json!(123_000),
        "default catalog ignores custom_models"
    );
    assert_eq!(default_harness, Value::Null);
    assert!(!detail.to_string().contains("sk-secret-corp"));

    // `create` refuses to overwrite; enable/disable and remove round-trip.
    let (status, _) = read(
        router
            .clone()
            .oneshot(call(
                "POST",
                "/api/telemetry/providers/upsert",
                None,
                upsert,
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = read(
        router
            .clone()
            .oneshot(call(
                "POST",
                "/api/telemetry/providers/enabled",
                None,
                json!({"provider_id": "corp", "enabled": false}),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = read(
        router
            .clone()
            .oneshot(call(
                "POST",
                "/api/telemetry/providers/enabled",
                None,
                json!({"provider_id": "agy", "enabled": false}),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "active provider cannot be disabled"
    );
    let (status, removed) = read(
        router
            .clone()
            .oneshot(call(
                "POST",
                "/api/telemetry/providers/remove",
                None,
                json!({"provider_id": "corp"}),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(removed["removed"], true);
    let (status, _) = read(
        router
            .clone()
            .oneshot(call(
                "GET",
                "/api/telemetry/providers/corp",
                None,
                Value::Null,
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, templates) = read(
        router
            .oneshot(call(
                "GET",
                "/api/telemetry/provider-templates",
                None,
                Value::Null,
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(templates["templates"].as_array().map(Vec::len), Some(6));
}

#[tokio::test]
async fn model_listings_report_public_windows_and_500k_harness_windows_with_overrides() {
    let get_json = |router: axum::Router, uri: &'static str| async move {
        let resp = router
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{uri}");
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice::<Value>(&body).unwrap()
    };

    let mut cfg = ProviderRegistryConfig::default();
    let mut gem =
        ProviderProfileConfig::builtin(ProviderId::gemini(), ProviderDriverKind::GoogleGemini);
    gem.auth = ApiKeySource::None;
    // User override from the dashboard: argon keeps its public window but uses a 700K harness window.
    let mut argon = gem
        .effective_models()
        .into_iter()
        .find(|m| m.id == "gemini-4-argon")
        .expect("curated gemini-4-argon");
    argon.harness_context_window_tokens = Some(700_000);
    gem.custom_models.push(argon);
    cfg.upsert(gem);
    let registry = ProviderRuntimeRegistry::in_memory(cfg, None);
    let (router, _) = build_test_router(registry, None);

    let models = get_json(router.clone(), "/p/gemini/v1/models").await;
    let card = |id: &str| {
        models["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == id)
            .unwrap_or_else(|| panic!("{id} in /v1/models"))
            .clone()
    };
    let carbon = card("gemini-4-carbon");
    assert_eq!(carbon["context_window"], 1_048_576);
    assert_eq!(carbon["max_input_tokens"], 1_048_576);
    assert_eq!(carbon["auto_compact_token_limit"], 890_000);
    assert_eq!(carbon["harness_context_window"], 500_000);
    assert_eq!(carbon["harness_auto_compact_token_limit"], 425_000);
    assert_eq!(carbon["owned_by"], "google_gemini");
    assert!(
        !carbon["description"]
            .as_str()
            .unwrap()
            .contains("Antigravity"),
        "{carbon}"
    );
    let argon = card("gemini-4-argon");
    assert_eq!(argon["context_window"], 1_048_576);
    assert_eq!(argon["harness_context_window"], 700_000);
    assert_eq!(argon["harness_auto_compact_token_limit"], 595_000);

    let codex = get_json(router, "/p/gemini/v1/codex-models").await;
    let entry = |slug: &str| {
        codex["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["slug"] == slug)
            .unwrap_or_else(|| panic!("{slug} in /v1/codex-models"))
            .clone()
    };
    let carbon = entry("gemini-4-carbon");
    assert_eq!(carbon["context_window"], 500_000);
    assert_eq!(carbon["max_context_window"], 1_048_576);
    assert_eq!(carbon["auto_compact_token_limit"], 425_000);
    assert_eq!(entry("gemini-4-argon")["context_window"], 700_000);
}

/// Plain `AcpBackend` that reports a scripted stand-in as the gateway's resolved `agy` binary.
#[cfg(unix)]
struct FakeAgyBackend(std::path::PathBuf);

#[cfg(unix)]
impl AcpBackend for FakeAgyBackend {
    fn available_models(&self) -> Vec<AvailableModel> {
        Vec::new()
    }

    fn agy_launch(&self) -> Option<liftgate_server::acp_client::AgyLaunch> {
        Some(liftgate_server::acp_client::AgyLaunch {
            binary: self.0.clone(),
            proxy: None,
        })
    }

    async fn create_session(&self, system_append: &str) -> Result<SessionNewResult, AcpError> {
        DummyAcpBackend.create_session(system_append).await
    }

    async fn set_session_model(&self, s: &SessionId, m: &ModelId) -> Result<(), AcpError> {
        DummyAcpBackend.set_session_model(s, m).await
    }

    async fn set_session_mode(&self, s: &SessionId, m: &AcpModeId) -> Result<(), AcpError> {
        DummyAcpBackend.set_session_mode(s, m).await
    }

    async fn start_prompt(
        &self,
        s: &SessionId,
        prompt: &[AcpPromptBlock],
        tx: mpsc::Sender<SessionUpdatePayload>,
    ) -> Result<PromptTurnResult, AcpError> {
        DummyAcpBackend.start_prompt(s, prompt, tx).await
    }

    fn abort_session_nonblocking(&self, s: &SessionId) {
        DummyAcpBackend.abort_session_nonblocking(s);
    }

    async fn close_session(&self, s: &SessionId) -> Result<(), AcpError> {
        DummyAcpBackend.close_session(s).await
    }
}

/// `GET /api/telemetry/quota` reads every enabled stateful provider through its CLI (scripted
/// `/bin/sh` stand-ins here), keeps `providers.json` order, reports per-provider failures in
/// the body, skips HTTP providers, filters by `?provider=` and serves repeats from the cache.
#[cfg(unix)]
#[tokio::test]
async fn quota_endpoint_reads_each_stateful_provider_through_its_cli() {
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};

    /// A private directory (unpredictable name, created exclusively, owner-only), removed on drop.
    struct PrivateDir(std::path::PathBuf);
    impl Drop for PrivateDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let path = std::env::temp_dir().join(format!("liftgate-quota-e2e-{}", uuid::Uuid::new_v4()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&path)
        .unwrap();
    // Guarded only once created here, so a failed creation removes nothing.
    let private = PrivateDir(path);
    let dir = private.0.clone();
    // Exits non-zero unless invoked exactly as `agy -p /usage --output-format json`.
    let fake_agy = dir.join("fake-agy");
    std::fs::write(
        &fake_agy,
        r#"#!/bin/sh
[ "$*" = "-p /usage --output-format json" ] || { echo "unexpected args: $*" >&2; exit 2; }
echo '{"status":"SUCCESS","command":{"data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-5h","window":"5h","remaining_fraction":0.5}]}]}}}'
"#,
    )
    .unwrap();
    std::fs::set_permissions(&fake_agy, std::fs::Permissions::from_mode(0o755)).unwrap();

    let codex_script = r#"read -r a; echo '{"id":1,"result":{}}'; read -r b; read -r c; echo '{"id":2,"result":{"account":null,"requiresOpenaiAuth":true}}'; sleep 5"#;
    let grok_script = r#"read -r a; echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'; read -r b; echo '{"jsonrpc":"2.0","id":2,"result":{"config":{"creditUsagePercent":25,"currentPeriod":{"type":"USAGE_PERIOD_TYPE_WEEKLY"}},"subscription_tier":"SuperGrok"}}'; sleep 5"#;
    let mut reg_cfg = ProviderRegistryConfig::default();
    for (id, driver, script) in [
        (
            "codex-app-server",
            ProviderDriverKind::CodexAppServer,
            codex_script,
        ),
        ("grok-acp", ProviderDriverKind::GrokAcp, grok_script),
    ] {
        let mut profile = ProviderProfileConfig::builtin(ProviderId::try_new(id).unwrap(), driver);
        profile.command = Some(std::path::PathBuf::from("/bin/sh"));
        profile.command_args = vec!["-c".to_owned(), script.to_owned()];
        reg_cfg.upsert(profile);
    }

    let telemetry = Arc::new(TelemetryHub::new());
    telemetry.set_provider_registry(Arc::new(ProviderRuntimeRegistry::in_memory(reg_cfg, None)));
    let limits = GatewayLimits::default();
    let state = AppState {
        backend: Arc::new(FakeAgyBackend(fake_agy)),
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
            isolated_session_cwd: Some(dir.clone()),
        },
        ui_dist_dir: None,
        embedded_ui: &[],
        admin_shutdown: None,
    };
    let router = build_router(state.clone());
    let get = |uri: &'static str| {
        let router = router.clone();
        async move {
            let resp = router
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("host", "127.0.0.1:8787")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = resp.status();
            if uri.starts_with("/api/telemetry/quota") {
                // Account data and refusals alike: never reused by an HTTP cache.
                assert_eq!(
                    resp.headers()["cache-control"],
                    "no-store",
                    "{uri} {status}"
                );
            }
            let body = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
            (status, serde_json::from_slice::<Value>(&body).unwrap())
        }
    };

    let (status, report) = get("/api/telemetry/quota").await;
    assert_eq!(status, StatusCode::OK, "{report}");
    let providers = report["providers"].as_array().unwrap();
    let ids: Vec<&str> = providers
        .iter()
        .map(|p| p["provider_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        ["agy", "codex-app-server", "grok-acp"],
        "HTTP providers are skipped"
    );

    let agy = &providers[0];
    // Each answer names the profile revision it was read with, as the provider summaries do.
    let (_, summaries) = get("/api/telemetry/providers").await;
    for quota in providers {
        let summary = summaries["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == quota["provider_id"])
            .unwrap();
        assert_eq!(quota["launch_revision"].as_str().map(str::len), Some(16));
        assert_eq!(
            quota["launch_revision"], summary["launch_revision"],
            "{quota}"
        );
    }
    assert_eq!(
        agy["snapshot"]["groups"][0]["meters"][0]["window_mins"], 300,
        "{agy}"
    );
    assert_eq!(agy["snapshot"]["groups"][0]["meters"][0]["remaining"], 0.5);

    let codex = &providers[1];
    assert!(codex.get("snapshot").is_none());
    assert_eq!(codex["error"]["kind"], "signed_out");

    let grok = &providers[2];
    // The login gate reads the gateway's own environment: with `XAI_API_KEY` exported, `grok`
    // would sign in with that key, so the CLI-login profile answers `unsupported` unstarted.
    if std::env::var("XAI_API_KEY").is_ok_and(|key| !key.trim().is_empty()) {
        assert_eq!(grok["error"]["kind"], "unsupported", "{grok}");
    } else {
        assert_eq!(grok["snapshot"]["plan"], "SuperGrok");
        assert_eq!(
            grok["snapshot"]["groups"][0]["meters"][0]["remaining"],
            0.75
        );
        assert_eq!(
            grok["snapshot"]["groups"][0]["meters"][0]["window_mins"],
            10080
        );
    }
    assert_eq!(grok["cached"], false);

    let (_, again) = get("/api/telemetry/quota?provider=grok-acp").await;
    let only = again["providers"].as_array().unwrap();
    assert_eq!(only.len(), 1);
    assert_eq!(only[0]["cached"], true);

    // A forced refresh right after a read is throttled to the cached answer.
    let (_, forced) = get("/api/telemetry/quota?provider=grok-acp&refresh=1").await;
    assert_eq!(forced["providers"][0]["cached"], true);

    for uri in [
        "/api/telemetry/quota?provider=bad%20id",
        // An empty filter is no filter for "every provider".
        "/api/telemetry/quota?provider=",
        "/api/telemetry/quota?provider",
    ] {
        assert_eq!(get(uri).await.0, StatusCode::BAD_REQUEST, "{uri}");
    }

    // Responses the handler never sees (a wrong method, a CORS preflight) are uncacheable too.
    for (method, status) in [
        ("POST", StatusCode::METHOD_NOT_ALLOWED),
        ("OPTIONS", StatusCode::NO_CONTENT),
    ] {
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri("/api/telemetry/quota")
                    .header("host", "127.0.0.1:8787")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), status, "{method}");
        assert_eq!(resp.headers()["cache-control"], "no-store", "{method}");
    }

    // A keyed gateway refuses a request without its key, also uncacheably.
    let keyed = build_router(AppState {
        config: GatewayRuntimeConfig {
            api_key: Some(Arc::from("quota-test-key")),
            ..state.config.clone()
        },
        ..state.clone()
    });
    let refused = keyed
        .oneshot(
            Request::builder()
                .uri("/api/telemetry/quota")
                .header("host", "127.0.0.1:8787")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(refused.headers()["cache-control"], "no-store");

    // Browser requests must come from the dashboard, for plain reads and refreshes alike.
    let browser = |uri: &'static str, headers: &'static [(&'static str, &'static str)]| {
        let router = router.clone();
        async move {
            let mut req = Request::builder().uri(uri);
            for (name, value) in headers {
                req = req.header(*name, *value);
            }
            let resp = router
                .oneshot(req.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(
                resp.headers()["cache-control"],
                "no-store",
                "{uri} {headers:?}"
            );
            resp.status()
        }
    };
    const LOOPBACK: (&str, &str) = ("host", "127.0.0.1:8787");
    for uri in [
        "/api/telemetry/quota",
        "/api/telemetry/quota?provider=grok-acp&refresh=1",
    ] {
        for headers in [
            &[LOOPBACK, ("origin", "https://evil.example")][..],
            // No-CORS subresources and navigations carry no `Origin`.
            &[LOOPBACK, ("sec-fetch-site", "cross-site")][..],
            // DNS rebinding: a same-origin request to a keyless gateway under a foreign name.
            &[
                ("host", "rebind.example:8787"),
                ("sec-fetch-site", "same-origin"),
            ][..],
            // The same over plain HTTP, where browsers send no fetch metadata at all.
            &[("host", "rebind.example:8787")][..],
            // A cross-site `<img src>` to a LAN address over plain HTTP: no browser signal.
            &[("host", "192.168.1.5:8787")][..],
            &[("host", "192.168.1.5:8787"), ("x-liftgate-client", "")][..],
            // A page on another port of the same LAN address is same-site, not same-origin.
            &[
                ("host", "192.168.1.5:8787"),
                ("sec-fetch-site", "same-site"),
            ][..],
            // Same authority, another scheme: not the plain-HTTP gateway's own origin.
            &[
                ("host", "192.168.1.5:8787"),
                ("origin", "https://192.168.1.5:8787"),
            ][..],
            // Without a port, `http://ip` (80) and `https://ip` (443) share an authority.
            &[("host", "192.168.1.5"), ("origin", "http://192.168.1.5")][..],
        ] {
            assert_eq!(
                browser(uri, headers).await,
                StatusCode::FORBIDDEN,
                "{uri} {headers:?}"
            );
        }
    }
    for headers in [
        // The dashboard served by the gateway itself.
        &[LOOPBACK, ("sec-fetch-site", "same-origin")][..],
        // The dashboard on its own `--ui-listen` port or the Vite dev server.
        &[LOOPBACK, ("origin", "http://127.0.0.1:5173")][..],
        &[LOOPBACK, ("origin", "http://127.0.0.1:8787")][..],
        // `curl` and `lg` on the gateway host.
        &[LOOPBACK][..],
        // The dashboard (or a direct client) on a LAN address names itself.
        &[
            ("host", "192.168.1.5:8787"),
            ("x-liftgate-client", "dashboard"),
        ][..],
        // The dashboard served by the gateway on its LAN address, over HTTPS.
        &[
            ("host", "192.168.1.5:8787"),
            ("sec-fetch-site", "same-origin"),
        ][..],
        // A CORS request from the gateway's own plain-HTTP LAN origin.
        &[
            ("host", "192.168.1.5:8787"),
            ("origin", "http://192.168.1.5:8787"),
        ][..],
    ] {
        assert_eq!(
            browser("/api/telemetry/quota?provider=grok-acp", headers).await,
            StatusCode::OK,
            "{headers:?}"
        );
    }
}
