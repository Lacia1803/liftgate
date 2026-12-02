use super::*;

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
    let backend = Arc::new(DummyAcpBackend);
    let router = build_router(AppState {
        backend: Arc::clone(&backend),
        agy_backends: Arc::new(liftgate_server::agy_instances::AgyBackendPool::single(
            Arc::clone(&backend),
        )),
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
