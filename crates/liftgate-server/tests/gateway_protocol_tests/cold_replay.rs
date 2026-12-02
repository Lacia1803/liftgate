use super::*;

#[tokio::test(start_paused = true)]
async fn codex_cold_replay_after_tainted_session_preserves_late_user_task_and_resumes_pool() {
    let backend = Arc::new(MockAcpBackend::new(vec![
        // Turn 1: Tainted by internal ACP malformed-call retry after emitting `exec_command`
        MockScript::ChunksThenHang {
            chunks_template: vec![
                "<agy_tool_call_{NONCE}>{\"name\":\"exec_command\",\"arguments\":{\"cmd\":\"Get-Content src/parser.rs\"}}</agy_tool_call_{NONCE}>\n".to_owned(),
                "⚠ Your previous response contained an improperly formatted function call: Malformed function call: Function call is empty.\nRetries remaining: 3\n".to_owned(),
            ],
        },
        // Turn 2: Cold replay on `sess_2` (with >1.6 MB history!) -> emits another `exec_command` cleanly
        MockScript::Immediate {
            thoughts: Vec::new(),
            chunks_template: vec![
                "<agy_tool_call_{NONCE}>{\"name\":\"exec_command\",\"arguments\":{\"cmd\":\"cargo test -p liftgate-types\"}}</agy_tool_call_{NONCE}>".to_owned(),
            ],
        },
        // Turn 3: Must reuse warm `sess_2` via prefix-hash match (delta only!)
        MockScript::Immediate {
            thoughts: Vec::new(),
            chunks_template: vec!["两个 bad case 已全部修复并通过测试。".to_owned()],
        },
    ]));

    let app = test_app(Arc::clone(&backend), 120);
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

    // Build a realistic >1.6 MB multi-task Codex `input` history
    let mut input_items = vec![
        json!({
            "type": "message",
            "role": "developer",
            "content": "Follow repository Rust engineering rules strictly."
        }),
        json!({
            "type": "message",
            "role": "user",
            "content": "Task 1: build the `liftgate` CLI binary."
        }),
    ];
    for i in 0..100 {
        input_items.push(json!({
            "type": "function_call",
            "call_id": format!("call_arch_{i}"),
            "name": "exec_command",
            "arguments": format!("{{\"cmd\":\"Get-Content mod_{i}.rs\"}}")
        }));
        input_items.push(json!({
            "type": "function_call_output",
            "call_id": format!("call_arch_{i}"),
            "output": format!("// mod_{i}.rs\n{}", "a".repeat(16_500))
        }));
    }
    input_items.push(json!({
        "type": "message",
        "role": "assistant",
        "content": [{ "type": "output_text", "text": "Task 1 (`liftgate` CLI) is finished." }]
    }));
    let late_user_prompt =
        "Task 2: 目前使用 codex 遇到了两个 bad case（工具调用未解析 + 突然失忆），请一并修复！";
    input_items.push(json!({
        "type": "message",
        "role": "user",
        "content": late_user_prompt
    }));

    // Turn 1 (`sess_1`, tainted by malformed retry banner)
    let resp1 = app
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
                        "tools": tools,
                        "input": input_items,
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp1.status(), StatusCode::OK);
    let body1: Value =
        serde_json::from_slice(&resp1.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let call1 = &body1["output"][0];
    assert_eq!(call1["type"], "function_call");
    let call1_id = call1["call_id"].as_str().unwrap().to_owned();

    // Append Turn 1 tool call + output -> Turn 2 triggers cold replay on `sess_2`
    input_items.push(json!({
        "type": "function_call",
        "call_id": call1_id,
        "name": "exec_command",
        "arguments": call1["arguments"]
    }));
    input_items.push(json!({
        "type": "function_call_output",
        "call_id": call1["call_id"],
        "output": "fn parse_tool_call_body(raw_body: &str) -> Option<ParsedToolCall> { ... }"
    }));

    let resp2 = app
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
                        "tools": tools,
                        "input": input_items,
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    let body2: Value =
        serde_json::from_slice(&resp2.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let call2 = &body2["output"][0];
    assert_eq!(call2["type"], "function_call");

    // Append Turn 2 tool call + output -> Turn 3 must reuse warm `sess_2`!
    input_items.push(json!({
        "type": "function_call",
        "call_id": call2["call_id"],
        "name": "exec_command",
        "arguments": call2["arguments"]
    }));
    input_items.push(json!({
        "type": "function_call_output",
        "call_id": call2["call_id"],
        "output": "test result: ok. 42 passed; 0 failed"
    }));

    let resp3 = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gpt-5.4",
                        "stream": false,
                        "tools": tools,
                        "input": input_items,
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp3.status(), StatusCode::OK);

    let prompts = backend.recorded_prompts.lock().unwrap();
    assert_eq!(prompts.len(), 3);
    assert_eq!(prompts[0].session_id, "sess_1");
    assert_eq!(prompts[1].session_id, "sess_2");
    // Turn 3 reused `sess_2` seamlessly!
    assert_eq!(prompts[2].session_id, "sess_2");

    // Verify Turn 2's cold replay stayed strictly below the upstream tail-truncation limit AND
    // preserved both the late user task and current caller input at the tail!
    assert!(
        prompts[1].text_joined.len() <= liftgate_types::session_key::MAX_ACP_PROMPT_TEXT_BYTES,
        "cold replay len={} exceeded limit",
        prompts[1].text_joined.len()
    );
    assert!(
        prompts[1]
            .text_joined
            .contains("Task 1 (`liftgate` CLI) is finished.")
    );
    assert!(prompts[1].text_joined.contains(late_user_prompt));
    assert!(prompts[1].text_joined.contains("### Current Caller Input"));
    assert!(prompts[1].text_joined.contains("fn parse_tool_call_body"));
    // And Turn 3 sent only the compact delta on warm `sess_2`!
    assert!(prompts[2].text_joined.len() < 512);
    assert!(
        prompts[2]
            .text_joined
            .contains("test result: ok. 42 passed")
    );
}

#[tokio::test]
async fn anthropic_streaming_coerces_raw_string_input_for_function_tool_to_valid_json_object() {
    let backend = Arc::new(MockAcpBackend::new(vec![MockScript::Immediate {
        thoughts: Vec::new(),
        chunks_template: vec![
            "<agy_tool_call_{NONCE}>{\"name\":\"Bash\",\"input\":\"cargo test --workspace\"}</agy_tool_call_{NONCE}>"
                .to_owned(),
        ],
    }]));

    let app = test_app(Arc::clone(&backend), 30);
    let req = json!({
        "model": "claude-opus-4-6",
        "stream": true,
        "tools": [
            {
                "name": "Bash",
                "description": "Run shell command",
                "input_schema": {
                    "type": "object",
                    "properties": { "command": { "type": "string" } },
                    "required": ["command"]
                }
            }
        ],
        "messages": [{ "role": "user", "content": "Run workspace tests" }]
    });

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("content-type", "application/json")
                .body(Body::from(req.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let raw_sse = String::from_utf8(
        resp.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(raw_sse.contains("\"type\":\"input_json_delta\""));
    assert!(raw_sse.contains("{\\\"command\\\":\\\"cargo test --workspace\\\"}"));
}

#[tokio::test]
async fn large_cold_transcript_compacts_into_bounded_single_turn_without_model_thrashing() {
    let backend = Arc::new(MockAcpBackend::new(vec![MockScript::Immediate {
        thoughts: vec!["Synthesizing across bounded single-turn history".to_owned()],
        chunks_template: vec!["Verified bounded single-turn cold transcript.".to_owned()],
    }]));

    let app = test_app(Arc::clone(&backend), 120);
    let req = json!({
        "model": "gemini-4-carbon-high",
        "stream": false,
        "input": [
            {
                "role": "user",
                "content": format!("EARLY_NEEDLE_01\n{}", "x".repeat(120_000))
            },
            {
                "role": "assistant",
                "content": [{ "type": "output_text", "text": format!("MID_NEEDLE_02\n{}", "y".repeat(130_000)) }]
            },
            {
                "role": "user",
                "content": format!("LATE_NEEDLE_03\n{}", "z".repeat(120_000))
            },
            {
                "role": "assistant",
                "content": [{ "type": "output_text", "text": "Ready for final check." }]
            },
            {
                "role": "user",
                "content": "Verify every needle from the conversation."
            }
        ]
    });

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(req.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(
        body["output"][1]["content"][0]["text"],
        "Verified bounded single-turn cold transcript."
    );
    assert_eq!(body["usage"]["input_tokens"], 228);

    // Session runs directly on `gemini-4-carbon-high` with zero hidden Flash replay turns!
    let models = backend.recorded_models.lock().unwrap().clone();
    assert_eq!(models, vec!["gemini-4-carbon-high".to_owned()]);

    let prompts = backend.recorded_prompts.lock().unwrap();
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].session_id, "sess_1");
    assert!(
        prompts[0].text_joined.len() <= liftgate_types::session_key::MAX_ACP_PROMPT_TEXT_BYTES,
        "prompt len {} exceeded MAX_ACP_PROMPT_TEXT_BYTES",
        prompts[0].text_joined.len()
    );
    assert!(prompts[0].text_joined.contains("Ready for final check."));
    assert!(
        prompts[0]
            .text_joined
            .contains("Verify every needle from the conversation.")
    );
}

#[tokio::test]
async fn usage_update_compaction_drop_delivers_current_turn_then_retires_session_for_clean_rehydration()
 {
    let backend = Arc::new(MockAcpBackend::new(vec![
        // Turn 1: `agy acp` executes at 340k tokens, streams the full answer, then post-compacts to 20.5k!
        MockScript::ImmediateWithUsage {
            usage_updates: vec![(340_000, 1_048_576), (20_500, 1_048_576)],
            chunks_template: vec!["Full uncompacted answer on Turn 1.".to_owned()],
        },
        // Turn 2: `sess_1` was retired, so Turn 2 rehydrates cleanly on `sess_2`!
        MockScript::Immediate {
            thoughts: vec![],
            chunks_template: vec!["Clean answer on fresh sess_2.".to_owned()],
        },
    ]));

    let app = test_app(Arc::clone(&backend), 60);
    let r1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon-high",
                        "stream": false,
                        "input": [{ "role": "user", "content": "Analyze full architecture." }]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    let b1: Value =
        serde_json::from_slice(&r1.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(
        b1["output"][0]["content"][0]["text"],
        "Full uncompacted answer on Turn 1."
    );

    // Verify compacted `sess_1` was retired instead of poisoning SessionPool!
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
    let snap: Value =
        serde_json::from_slice(&snap_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(snap["session_pool"]["idle_cached_sessions"], 0);

    // Turn 2 creates fresh `sess_2` with full history!
    let r2 = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon-high",
                        "stream": false,
                        "input": [
                            { "role": "user", "content": "Analyze full architecture." },
                            { "role": "assistant", "content": [{ "type": "output_text", "text": "Full uncompacted answer on Turn 1." }] },
                            { "role": "user", "content": "Follow up without losing Turn 1 context." }
                        ]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    let prompts = backend.recorded_prompts.lock().unwrap();
    assert_eq!(prompts.len(), 2);
    assert_eq!(prompts[0].session_id, "sess_1");
    assert_eq!(prompts[1].session_id, "sess_2");
    assert!(
        prompts[1]
            .text_joined
            .contains("Analyze full architecture.")
    );
}

#[tokio::test]
async fn local_compaction_reuses_warm_coding_session_then_keeps_post_compaction_cache_warm() {
    let backend = Arc::new(MockAcpBackend::new(vec![
        // 1. Pre-compaction coding turn (`sess_1`)
        MockScript::Immediate {
            thoughts: vec![],
            chunks_template: vec!["Implemented parser module.".to_owned()],
        },
        // 2. `/compact` summarization turn -> MUST reuse warm `sess_1` via `compaction_lookup`
        //    and then close `sess_1`!
        MockScript::Immediate {
            thoughts: vec![],
            chunks_template: vec!["Summary: parser module implemented and verified.".to_owned()],
        },
        // 3. First post-compaction turn (`sess_2`)
        MockScript::Immediate {
            thoughts: vec![],
            chunks_template: vec!["Ready to continue from summary.".to_owned()],
        },
        // 4. Second post-compaction turn (mutated timestamp + token budget + added tool + effort switch)
        //    -> MUST reuse warm `sess_2`!
        MockScript::Immediate {
            thoughts: vec![],
            chunks_template: vec!["Warm post-compaction continuation succeeded.".to_owned()],
        },
    ]));

    let app = test_app(Arc::clone(&backend), 60);
    let bash_tool = json!({
        "type": "function",
        "name": "exec_command",
        "description": "Run command",
        "parameters": { "type": "object", "properties": { "cmd": { "type": "string" } } }
    });
    let edit_tool = json!({
        "type": "function",
        "name": "edit_file",
        "description": "Edit file",
        "parameters": { "type": "object", "properties": { "path": { "type": "string" } } }
    });

    // Turn 1: Coding turn on `gemini-4-carbon-high`
    let r1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon-high",
                        "stream": false,
                        "tools": [bash_tool.clone()],
                        "input": [
                            { "role": "developer", "content": "You are a coding agent running in the Codex CLI. Follow strict Rust rules." },
                            { "role": "user", "content": "Implement the parser module." }
                        ]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);

    // Turn 2: Codex local `/compact` request (swaps `instructions` to summarization prompt,
    // drops `<developer_instructions>`, clears `tools = []`, appends `CONTEXT CHECKPOINT COMPACTION`)
    let r_compact = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon-high",
                        "stream": false,
                        "instructions": "You are performing a CONTEXT CHECKPOINT COMPACTION. Summarize key state.",
                        "tools": [],
                        "input": [
                            { "role": "user", "content": "Implement the parser module." },
                            { "role": "assistant", "content": [{ "type": "output_text", "text": "Implemented parser module." }] },
                            { "role": "user", "content": "Create a handoff summary for another LLM that will resume the task." }
                        ]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_compact.status(), StatusCode::OK);

    // Turn 3: Post-compaction turn with summary + `<current_time_reminder>` + `<context_window>`
    let r3 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon-high",
                        "stream": false,
                        "tools": [bash_tool.clone()],
                        "input": [
                            { "role": "developer", "content": "You are a coding agent running in the Codex CLI. Follow strict Rust rules." },
                            { "role": "user", "content": "Another language model started to solve this problem:\nSummary: parser module implemented and verified." },
                            { "role": "user", "content": "<current_time_reminder>2026-11-15T12:00:00+08:00</current_time_reminder>\n<context_window>used=14200 limit=1048576</context_window>\nContinue with server integration." }
                        ]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r3.status(), StatusCode::OK);

    // Turn 4: Mutated `<context_window>`, removed old `<current_time_reminder>`, added `edit_file` tool,
    // and switched model to `gemini-4-carbon-xhigh` -> MUST still hit warm `sess_2`!
    let r4 = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "model": "gemini-4-carbon-xhigh",
                        "stream": false,
                        "tools": [bash_tool, edit_tool],
                        "input": [
                            { "role": "developer", "content": "You are a coding agent running in the Codex CLI. Follow strict Rust rules." },
                            { "role": "user", "content": "Another language model started to solve this problem:\nSummary: parser module implemented and verified." },
                            { "role": "user", "content": "<context_window>used=18900 limit=1048576</context_window>\nContinue with server integration." },
                            { "role": "assistant", "content": [{ "type": "output_text", "text": "Ready to continue from summary." }] },
                            { "role": "user", "content": "<current_time_reminder>2026-11-15T12:05:00+08:00</current_time_reminder>\nNow edit turn_runner.rs." }
                        ]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r4.status(), StatusCode::OK);

    let prompts = backend.recorded_prompts.lock().unwrap();
    assert_eq!(prompts.len(), 4);
    assert_eq!(prompts[0].session_id, "sess_1");
    assert_eq!(
        prompts[1].session_id, "sess_1",
        "`/compact` summarization turn must reuse warm coding session `sess_1`"
    );
    assert!(prompts[1].text_joined.contains("<client_tools_update>"));
    assert!(
        prompts[1]
            .text_joined
            .contains("CONTEXT CHECKPOINT COMPACTION")
    );
    assert!(
        !prompts[1]
            .text_joined
            .contains("Implement the parser module.")
    );

    assert_eq!(prompts[2].session_id, "sess_2");
    assert!(
        prompts[2]
            .text_joined
            .contains("<current_time_reminder>2026-11-15T12:00:00+08:00</current_time_reminder>")
    );
    assert!(
        prompts[2]
            .text_joined
            .contains("<context_window>used=14200 limit=1048576</context_window>")
    );

    assert_eq!(
        prompts[3].session_id, "sess_2",
        "post-compaction Turn 4 must reuse warm `sess_2` despite tool/reminder/effort updates"
    );
    assert!(prompts[3].text_joined.contains("<client_tools_update>"));
    assert!(prompts[3].text_joined.contains("name: edit_file"));
    assert!(
        prompts[3]
            .text_joined
            .contains("<current_time_reminder>2026-11-15T12:05:00+08:00</current_time_reminder>")
    );
}

#[tokio::test(start_paused = true)]
async fn silent_first_token_stall_replays_warm_session_at_60s_and_fails_cold_session_at_90s() {
    let unused_cancel = Arc::new(tokio::sync::Notify::new());
    let backend = Arc::new(MockAcpBackend::new(vec![
        // Turn 1 (`sess_1`): warms session in pool
        MockScript::Immediate {
            thoughts: Vec::new(),
            chunks_template: vec!["倒排索引和 projection 会按代价估算选择。".to_owned()],
        },
        // Turn 2 (`sess_1`): emits pre-LLM metadata (`UsageUpdate` + `Unknown`) then wedges silently
        MockScript::SoftCancellableHang {
            cancel_rx: unused_cancel,
            cancelled_usage: AcpUsage::default(),
            initial_updates: vec![
                SessionUpdatePayload::UsageUpdate {
                    used: 18_400,
                    size: 1_048_576,
                },
                SessionUpdatePayload::Unknown,
            ],
        },
        // Turn 2 cold replay (`sess_2`): succeeds immediately with full history
        MockScript::Immediate {
            thoughts: Vec::new(),
            chunks_template: vec!["是的，CBO 会把两者放在同一个等价类里比较代价。".to_owned()],
        },
        // Turn 3 (`sess_2`): reuses the newly created `sess_2` warmly
        MockScript::Immediate {
            thoughts: Vec::new(),
            chunks_template: vec!["后续过滤条件也会一并纳入估算。".to_owned()],
        },
        // Part 2 (`sess_3`, cold conversation): hangs silently before first token
        MockScript::HangForever,
    ]));

    // Configure the full 30-minute (1800s) production turn ceiling.
    let app = test_app(Arc::clone(&backend), 1_800);

    let mut input = vec![json!({
        "type": "message",
        "role": "user",
        "content": "解释一下查询优化器如何选择索引路径。"
    })];

    // Turn 1 warms `sess_1`.
    let r1 = post_turn(
        &app,
        "/v1/responses",
        json!({
            "model": "gemini-4-carbon-high",
            "stream": false,
            "input": input,
        }),
    )
    .await;
    assert_eq!(r1.status(), StatusCode::OK);
    let b1: Value =
        serde_json::from_slice(&r1.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let a1 = b1["output"][0]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_owned();

    input.push(json!({
        "type": "message",
        "role": "assistant",
        "content": [{ "type": "output_text", "text": a1 }]
    }));
    let follow_up_q = "所以优化器是会把走倒排和走 projection 的方式放在一起比较是吧？";
    input.push(json!({
        "type": "message",
        "role": "user",
        "content": follow_up_q
    }));

    // Turn 2 wedges on warm `sess_1`, cuts off at 60s (despite 1800s turn ceiling and pre-LLM
    // `UsageUpdate`/`Unknown` frames), and replays full history onto fresh `sess_2`.
    let t_warm = tokio::time::Instant::now();
    let r2 = post_turn(
        &app,
        "/v1/responses",
        json!({
            "model": "gemini-4-carbon-high",
            "stream": true,
            "input": input,
        }),
    )
    .await;
    assert_eq!(r2.status(), StatusCode::OK);
    let sse_bytes = r2.into_body().collect().await.unwrap().to_bytes();
    let warm_elapsed = t_warm.elapsed();
    assert_eq!(
        warm_elapsed,
        Duration::from_secs(60),
        "warm pre-first-token stall must recover at 60s instead of waiting 1800s"
    );
    let sse_text = String::from_utf8_lossy(&sse_bytes);
    assert!(sse_text.contains("CBO 会把两者放在同一个等价类里比较代价"));
    assert!(sse_text.contains("event: response.completed"));
    assert_eq!(backend.aborted_count.load(Ordering::SeqCst), 1);

    // Turn 3 reuses `sess_2` warmly with compact delta.
    input.push(json!({
        "type": "message",
        "role": "assistant",
        "content": [{ "type": "output_text", "text": "是的，CBO 会把两者放在同一个等价类里比较代价。" }]
    }));
    input.push(json!({
        "type": "message",
        "role": "user",
        "content": "那过滤条件的选择率怎么算？"
    }));
    let r3 = post_turn(
        &app,
        "/v1/responses",
        json!({
            "model": "gemini-4-carbon-high",
            "stream": false,
            "input": input,
        }),
    )
    .await;
    assert_eq!(r3.status(), StatusCode::OK);

    {
        let prompts = backend.recorded_prompts.lock().unwrap();
        assert_eq!(prompts.len(), 4);
        assert_eq!(prompts[0].session_id, "sess_1");
        assert_eq!(prompts[1].session_id, "sess_1");
        assert_eq!(prompts[2].session_id, "sess_2");
        assert!(prompts[2].text_joined.contains("### Current Caller Input"));
        assert!(
            prompts[2]
                .text_joined
                .contains("解释一下查询优化器如何选择索引路径")
        );
        assert!(prompts[2].text_joined.contains(follow_up_q));
        assert_eq!(prompts[3].session_id, "sess_2");
        assert!(!prompts[3].text_joined.contains("### Current Caller Input"));
    }

    // Part 2: Cold session hanging silently before first token fails fast at 90s (not 1800s).
    let t_cold = tokio::time::Instant::now();
    let r_cold = post_turn(
        &app,
        "/v1/responses",
        json!({
            "model": "gemini-4-carbon-high",
            "stream": false,
            "input": [{
                "type": "message",
                "role": "user",
                "content": "Brand new cold request that wedges upstream."
            }],
        }),
    )
    .await;
    assert_eq!(r_cold.status(), StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(
        t_cold.elapsed(),
        Duration::from_secs(90),
        "cold pre-first-token stall must fail at 90s instead of hanging until 1800s"
    );
    let cold_err: Value =
        serde_json::from_slice(&r_cold.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert!(
        cold_err["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("90s"),
        "expected 90s timeout message, got: {cold_err}"
    );
}

#[tokio::test(start_paused = true)]
async fn first_activity_deadline_preserves_ready_output_errors_and_session_cleanup() {
    const CAPACITY_ERROR: &str =
        "⚠ API error (attempt 1/8): RESOURCE_EXHAUSTED (code 429): No capacity available";
    for mcp in [false, true] {
        for (script, status, expected_aborts) in [
            (
                MockScript::QueuedAtDeadline("ready answer".into()),
                StatusCode::OK,
                0,
            ),
            (
                MockScript::QueuedAtDeadline(CAPACITY_ERROR.into()),
                StatusCode::TOO_MANY_REQUESTS,
                1,
            ),
            (MockScript::HangForever, StatusCode::BAD_GATEWAY, 2),
            (MockScript::HangForever, StatusCode::GATEWAY_TIMEOUT, 2),
        ] {
            let mut backend = MockAcpBackend::new(vec![
                MockScript::Immediate {
                    thoughts: vec![],
                    chunks_template: vec!["warm".into()],
                },
                script,
                MockScript::HangForever,
            ]);
            if status == StatusCode::BAD_GATEWAY {
                backend.fail_model_on_session = Some("sess_2");
            }
            let backend = Arc::new(backend);
            let app = if mcp {
                build_router(test_state_with_mcp(Arc::clone(&backend), 100, None).await)
            } else {
                test_app(Arc::clone(&backend), 100)
            };
            let (warm_status, first) =
                post_json(&app, "/v1/responses", json!({"input":"first"})).await;
            assert_eq!(warm_status, StatusCode::OK, "{first}");
            let started = tokio::time::Instant::now();
            let (actual, reply) = post_json(
                &app,
                "/v1/responses",
                json!({
                    "previous_response_id": first["id"], "input":"next"
                }),
            )
            .await;
            assert_eq!(actual, status, "mcp={mcp}: {reply}");
            if status == StatusCode::OK {
                assert_eq!(reply["output"][0]["content"][0]["text"], "ready answer");
            }
            let prompt_count = backend.recorded_prompts.lock().unwrap().len();
            if status == StatusCode::GATEWAY_TIMEOUT {
                assert_eq!(started.elapsed(), Duration::from_secs(100));
                assert_eq!(prompt_count, 3, "one retry within the original deadline");
            } else {
                assert_eq!(prompt_count, 2);
            }
            assert_eq!(
                backend.aborted_count.load(Ordering::SeqCst),
                expected_aborts
            );
        }
    }
}
