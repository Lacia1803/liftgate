use super::*;

#[tokio::test(start_paused = true)]
async fn pre_body_auth_payload_caps_and_aggregate_memory_budgets_hold() {
    use std::convert::Infallible;
    use tokio_stream::wrappers::ReceiverStream;

    let max_body = 32 * 1024;
    let limits = GatewayLimits::try_new(64 * 1024, max_body, 64, 32, 32, 30).unwrap();
    let mut scripts = Vec::new();
    for _ in 0..14 {
        scripts.push(MockScript::Immediate {
            thoughts: vec![],
            chunks_template: vec!["ack".to_owned()],
        });
    }

    let backend = Arc::new(MockAcpBackend::new(scripts));
    let state = AppState {
        backend: Arc::clone(&backend),
        agy_backends: Arc::new(liftgate_server::agy_instances::AgyBackendPool::single(
            Arc::clone(&backend),
        )),
        pool: Arc::new(SessionPool::new(limits)),
        telemetry: Arc::new(TelemetryHub::new()),
        config: GatewayRuntimeConfig {
            title_model_file: None,
            spill_dir: None,
            settings_path: None,
            default_model: ModelId::try_new("gemini-4-carbon-high").unwrap(),
            acp_mode: AcpModeId::try_new("auto").unwrap(),
            api_key: Some(Arc::from("secret-gate-key")),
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
    let app = build_router(state.clone());

    // 1. Unauthenticated requests must be rejected BEFORE polling a single body frame.
    for uri in ["/v1/responses", "/v1/messages", "/v1/messages/count_tokens"] {
        let polled = Arc::new(AtomicBool::new(false));
        let polled_flag = Arc::clone(&polled);
        let (tx, rx) = mpsc::channel::<Result<axum::body::Bytes, Infallible>>(2);
        let producer = tokio::spawn(async move {
            if tx
                .send(Ok(axum::body::Bytes::from(vec![b'x'; max_body + 4096])))
                .await
                .is_ok()
            {
                let _ = tx
                    .send(Ok(axum::body::Bytes::from_static(b"trailing")))
                    .await;
            }
        });
        let stream = tokio_stream::StreamExt::map(ReceiverStream::new(rx), move |item| {
            polled_flag.store(true, Ordering::SeqCst);
            item
        });
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from_stream(stream))
                    .unwrap(),
            )
            .await
            .unwrap();
        producer.abort();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "uri={uri}");
        assert!(
            !polled.load(Ordering::SeqCst),
            "unauthenticated request on {uri} must not read body frames before check_auth"
        );
    }

    // 2. Authenticated oversized Content-Length rejects immediately with 413 without reading body,
    //    and chunked oversized bodies abort mid-stream with 413 (`request_too_large`).
    let polled_cl = Arc::new(AtomicBool::new(false));
    let polled_cl_flag = Arc::clone(&polled_cl);
    let (_cl_tx, cl_rx) = mpsc::channel::<Result<axum::body::Bytes, Infallible>>(1);
    let cl_stream = tokio_stream::StreamExt::map(ReceiverStream::new(cl_rx), move |item| {
        polled_cl_flag.store(true, Ordering::SeqCst);
        item
    });
    let cl_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("authorization", "Bearer secret-gate-key")
                .header("content-type", "application/json")
                .header("content-length", (max_body + 1).to_string())
                .body(Body::from_stream(cl_stream))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cl_resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert!(!polled_cl.load(Ordering::SeqCst));
    let cl_json: Value =
        serde_json::from_slice(&cl_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(cl_json["error"]["code"], "request_too_large");

    let chunked_oversized = json!({
        "model": "claude-opus-4-6",
        "max_tokens": 64,
        "messages": [{ "role": "user", "content": "a".repeat(max_body + 1024) }]
    })
    .to_string();
    let anth_413 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("x-api-key", "secret-gate-key")
                .header("content-type", "application/json")
                .body(Body::from_stream(tokio_stream::iter([
                    Ok::<_, Infallible>(axum::body::Bytes::from(chunked_oversized)),
                ])))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(anth_413.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let anth_413_json: Value =
        serde_json::from_slice(&anth_413.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(anth_413_json["error"]["type"], "request_too_large");

    // 3. Stateless Anthropic & OpenAI(store:false) turns retain zero message history bytes
    //    while preserving exact telemetry `message_count` and warm prefix-hash continuation.
    let anth_payload = json!({
        "model": "claude-opus-4-6",
        "max_tokens": 128,
        "messages": [{ "role": "user", "content": "z".repeat(16 * 1024) }]
    });
    let anth_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("x-api-key", "secret-gate-key")
                .header("content-type", "application/json")
                .body(Body::from(anth_payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(anth_ok.status(), StatusCode::OK);
    let (idle_after_anth, stored_after_anth) = state.pool.retained_memory_bytes();
    assert_eq!(stored_after_anth, 0);
    assert!(
        idle_after_anth < 2048,
        "stateless Anthropic session should retain only compact metadata, got {idle_after_anth} bytes"
    );
    let snap = state.pool.snapshot();
    assert_eq!(snap.sessions.first().map(|s| s.message_count), Some(2));

    let oai_nostore = json!({
        "model": "gpt-5.4",
        "store": false,
        "input": [{ "role": "user", "content": "w".repeat(16 * 1024) }]
    });
    let oai_nostore_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("authorization", "Bearer secret-gate-key")
                .header("content-type", "application/json")
                .body(Body::from(oai_nostore.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(oai_nostore_resp.status(), StatusCode::OK);
    let (_, stored_after_nostore) = state.pool.retained_memory_bytes();
    assert_eq!(stored_after_nostore, 0);

    // 4. Stateful OpenAI(store:true) turns enforce global retained idle & stored response byte caps.
    let aborted_before_evict = backend.aborted_count.load(Ordering::SeqCst);
    let mut last_stateful_resp_id = String::new();
    for idx in 0..10 {
        let stateful_req = json!({
            "model": "gpt-5.4",
            "store": true,
            "instructions": format!("inst-{idx}-{}", "p".repeat(8 * 1024)),
            "input": [{ "role": "user", "content": format!("turn-{idx}-{}", "q".repeat(18 * 1024)) }]
        });
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/responses")
                    .header("authorization", "Bearer secret-gate-key")
                    .header("content-type", "application/json")
                    .body(Body::from(stateful_req.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        if idx == 9 {
            let body_json: Value =
                serde_json::from_slice(&r.into_body().collect().await.unwrap().to_bytes()).unwrap();
            last_stateful_resp_id = body_json["id"].as_str().unwrap().to_owned();
        }
    }
    let (retained_idle, retained_resp) = state.pool.retained_memory_bytes();
    assert!(
        retained_idle <= state.pool.max_idle_retained_bytes(),
        "retained_idle={retained_idle} exceeded cap={}",
        state.pool.max_idle_retained_bytes()
    );
    assert!(
        retained_resp <= state.pool.max_stored_response_bytes(),
        "retained_resp={retained_resp} exceeded cap={}",
        state.pool.max_stored_response_bytes()
    );
    let snap_after = state.pool.snapshot();
    assert!(
        snap_after.idle_cached_sessions < 10,
        "expected byte-budget LRU eviction before 32-session count cap, got {}",
        snap_after.idle_cached_sessions
    );
    assert!(backend.aborted_count.load(Ordering::SeqCst) > aborted_before_evict);

    // 5. Stored responses retain compact serialized `Bytes` (eliminating `Value` heap amplification),
    //    and `IdleCheckoutGuard` restores warm sessions if dropped before lease promotion.
    let scalar_tc_req = json!({
        "model": "gpt-5.4",
        "store": true,
        "tool_choice": vec![0_u8; 4000],
        "input": "scalar-tc-stored"
    });
    let scalar_tc_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("authorization", "Bearer secret-gate-key")
                .header("content-type", "application/json")
                .body(Body::from(scalar_tc_req.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(scalar_tc_resp.status(), StatusCode::OK);
    let scalar_tc_json: Value = serde_json::from_slice(
        &scalar_tc_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .unwrap();
    let scalar_tc_id = scalar_tc_json["id"].as_str().unwrap();
    let fetched_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/responses/{scalar_tc_id}"))
                .header("authorization", "Bearer secret-gate-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(fetched_resp.status(), StatusCode::OK);
    let fetched_json: Value =
        serde_json::from_slice(&fetched_resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(fetched_json["tool_choice"].as_array().unwrap().len(), 4000);

    let aborted_before_checkout = backend.aborted_count.load(Ordering::SeqCst);
    {
        let guard = state
            .pool
            .checkout_by_response_id(
                liftgate_types::provider::ProviderId::AGY,
                &last_stateful_resp_id,
                Arc::clone(&backend),
            )
            .expect("warm stateful session must still be cached");
        drop(guard);
    }
    assert_eq!(
        backend.aborted_count.load(Ordering::SeqCst),
        aborted_before_checkout,
        "dropping IdleCheckoutGuard before RPC must restore warm session without aborting"
    );

    let reused_before = state.pool.snapshot().total_sessions_reused;
    let warm_cont_req = json!({
        "model": "gpt-5.4",
        "store": true,
        "previous_response_id": last_stateful_resp_id,
        "input": [{ "role": "user", "content": "follow up on restored session" }]
    });
    let warm_cont_resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("authorization", "Bearer secret-gate-key")
                .header("content-type", "application/json")
                .body(Body::from(warm_cont_req.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(warm_cont_resp.status(), StatusCode::OK);
    assert_eq!(
        state.pool.snapshot().total_sessions_reused,
        reused_before + 1,
        "warm session restored by IdleCheckoutGuard must be reused cleanly"
    );
}

#[tokio::test]
async fn warm_session_above_300k_offloads_images_when_enabled_using_low_effort_and_preserving_prefix_hash()
 {
    let backend = Arc::new(MockAcpBackend::new(vec![
        // Turn 1 on `sess_1` (`gemini-4-hydrogen-xhigh`): reaches 315,000 tokens (>= 300,000 threshold)
        MockScript::ImmediateWithUsage {
            usage_updates: vec![(315_000, 1_048_576)],
            chunks_template: vec!["Ready to inspect screenshot.".to_owned()],
        },
        // Turn 2 with default `vision_offload == false`: warm `sess_1` receives raw image block directly
        MockScript::ImmediateWithUsage {
            usage_updates: vec![(316_500, 1_048_576)],
            chunks_template: vec!["Inspected screenshot directly on primary session.".to_owned()],
        },
        // Turn 3 (after toggling vision offload ON) ephemeral vision sub-session (`sess_2`): receives raw image on `-low`
        MockScript::Immediate {
            thoughts: vec![],
            chunks_template: vec![
                "Dialog title: 'Payment Failed', error code E-402, red button '#retry-btn'."
                    .to_owned(),
            ],
        },
        // Turn 3 primary warm session (`sess_1`): receives text-only `<ephemeral_vision_inspection>`
        MockScript::ImmediateWithUsage {
            usage_updates: vec![(317_700, 1_048_576)],
            chunks_template: vec!["Fix `#retry-btn` handler for E-402.".to_owned()],
        },
        // Turn 4 continuation on warm `sess_1`: verifies prefix hash remained 100% intact!
        MockScript::ImmediateWithUsage {
            usage_updates: vec![(318_300, 1_048_576)],
            chunks_template: vec!["Applied E-402 fix.".to_owned()],
        },
    ]));
    let state = test_state(Arc::clone(&backend), 30, Some("secret-gate-key"));
    let app = build_router(state.clone());

    // Default snapshot must advertise `vision_offload_enabled == false`.
    let snap_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/telemetry/snapshot")
                .header("authorization", "Bearer secret-gate-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(snap_resp.status(), StatusCode::OK);
    let snap_json: Value =
        serde_json::from_slice(&snap_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(snap_json["vision_offload_enabled"], false);

    let msg_u1 = json!({ "role": "user", "content": "Help debug payment UI." });
    let t1_req = json!({
        "model": "gemini-4-hydrogen-xhigh",
        "max_tokens": 1024,
        "messages": [msg_u1]
    });
    let t1_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("x-api-key", "secret-gate-key")
                .header("content-type", "application/json")
                .body(Body::from(t1_req.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(t1_resp.status(), StatusCode::OK);

    // Turn 2 (vision offload disabled by default): raw image block goes directly to warm `sess_1` even at 315k
    let msg_a1 = json!({
        "role": "assistant",
        "content": [{ "type": "text", "text": "Ready to inspect screenshot." }]
    });
    let msg_u2 = json!({
        "role": "user",
        "content": [
            { "type": "text", "text": "Verify initial modal screenshot:" },
            {
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": "image/png",
                    "data": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg=="
                }
            }
        ]
    });
    let t2_req = json!({
        "model": "gemini-4-hydrogen-xhigh",
        "max_tokens": 1024,
        "messages": [msg_u1, msg_a1, msg_u2]
    });
    let t2_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("x-api-key", "secret-gate-key")
                .header("content-type", "application/json")
                .body(Body::from(t2_req.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(t2_resp.status(), StatusCode::OK);
    {
        let prompts = backend.recorded_prompts.lock().unwrap();
        assert_eq!(
            prompts.len(),
            2,
            "by default vision offload is disabled so no ephemeral sub-session may be spawned"
        );
        assert_eq!(prompts[1].session_id, "sess_1");
        assert_eq!(prompts[1].image_blocks.len(), 1);
    }

    // Bodyless POST toggles vision offload ON (`true`)
    let toggle_on = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/telemetry/vision-offload")
                .header("authorization", "Bearer secret-gate-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(toggle_on.status(), StatusCode::OK);
    let toggle_on_json: Value =
        serde_json::from_slice(&toggle_on.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(toggle_on_json["vision_offload_enabled"], true);

    // Turn 3 (vision offload enabled at >=300k): offloads image to `-low` ephemeral sub-session `sess_2`
    let msg_a2 = json!({
        "role": "assistant",
        "content": [{ "type": "text", "text": "Inspected screenshot directly on primary session." }]
    });
    let msg_u3 = json!({
        "role": "user",
        "content": [
            { "type": "text", "text": "Here is the failing checkout modal screenshot:" },
            {
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": "image/png",
                    "data": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg=="
                }
            }
        ]
    });
    let t3_req = json!({
        "model": "gemini-4-hydrogen-xhigh",
        "max_tokens": 1024,
        "messages": [msg_u1, msg_a1, msg_u2, msg_a2, msg_u3]
    });
    let t3_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("x-api-key", "secret-gate-key")
                .header("content-type", "application/json")
                .body(Body::from(t3_req.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(t3_resp.status(), StatusCode::OK);
    let t3_body: Value =
        serde_json::from_slice(&t3_resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(
        t3_body["content"][0]["text"],
        "Fix `#retry-btn` handler for E-402."
    );

    {
        let prompts = backend.recorded_prompts.lock().unwrap();
        assert_eq!(prompts.len(), 4);
        // Ephemeral vision sub-session (`sess_2`) received the raw PNG image
        assert_eq!(prompts[2].session_id, "sess_2");
        assert_eq!(prompts[2].image_blocks.len(), 1);
        assert_eq!(prompts[2].image_blocks[0].0, "image/png");
        // Warm >=300k session (`sess_1`) received ZERO raw images and got the text report instead
        assert_eq!(prompts[3].session_id, "sess_1");
        assert!(
            prompts[3].image_blocks.is_empty(),
            "warm >=300k session with vision offload enabled must receive zero raw image blocks"
        );
        assert!(
            prompts[3]
                .text_joined
                .contains("<ephemeral_vision_inspection images=\"1\">")
        );
        assert!(prompts[3].text_joined.contains("error code E-402"));

        let models = backend.recorded_models.lock().unwrap();
        assert_eq!(
            models.as_slice(),
            &["gemini-4-hydrogen-xhigh", "gemini-4-hydrogen-low"],
            "ephemeral vision sub-session must downgrade reasoning effort to `-low` within the same model family"
        );
    }

    // Verify telemetry recorded `vision_offloaded_images == 1` and `ttft_ms`
    let (_metrics, _cache, _active, recent) = state.telemetry.snapshot_tasks();
    assert_eq!(recent[0].vision_offloaded_images, 1);
    assert!(recent[0].ttft_ms.is_some());

    // Turn 4: verify prefix hash on `sess_1` still matches seamlessly on subsequent coding turns!
    let msg_a3 = json!({
        "role": "assistant",
        "content": [{ "type": "text", "text": "Fix `#retry-btn` handler for E-402." }]
    });
    let msg_u4 = json!({ "role": "user", "content": "Apply the fix now." });
    let t4_req = json!({
        "model": "gemini-4-hydrogen-xhigh",
        "max_tokens": 1024,
        "messages": [msg_u1, msg_a1, msg_u2, msg_a2, msg_u3, msg_a3, msg_u4]
    });
    let t4_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/messages")
                .header("x-api-key", "secret-gate-key")
                .header("content-type", "application/json")
                .body(Body::from(t4_req.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(t4_resp.status(), StatusCode::OK);
    {
        let prompts = backend.recorded_prompts.lock().unwrap();
        assert_eq!(prompts.len(), 5);
        assert_eq!(
            prompts[4].session_id, "sess_1",
            "subsequent turn after vision offload must still hit warm session prefix hash"
        );
    }

    // Live toggle vision offload OFF via `/api/telemetry/vision-offload?enabled=false`
    let toggle_off = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/telemetry/vision-offload?enabled=false")
                .header("authorization", "Bearer secret-gate-key")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(toggle_off.status(), StatusCode::OK);
    let toggle_off_json: Value =
        serde_json::from_slice(&toggle_off.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(toggle_off_json["vision_offload_enabled"], false);
}

#[tokio::test]
async fn session_pool_classifies_cache_warmth_and_reaps_expired_idle_sessions() {
    use liftgate_server::session_pool::DEFAULT_MAX_IDLE_SESSION_AGE_MS;
    use liftgate_types::telemetry::PromptCacheWarmth;

    let backend = Arc::new(MockAcpBackend::new(vec![MockScript::ImmediateWithUsage {
        usage_updates: vec![(42_500, 500_000)],
        chunks_template: vec!["Warm pool check.".to_owned()],
    }]));
    let state = test_state(Arc::clone(&backend), 30, None);
    let app = build_router(state.clone());

    let req = json!({
        "model": "claude-opus-4-6",
        "max_tokens": 256,
        "messages": [{ "role": "user", "content": "hello" }]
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

    let initial_snap = state.pool.snapshot();
    assert_eq!(initial_snap.sessions.len(), 1);
    let base_active_ms = initial_snap.sessions[0].last_active_unix_ms;
    assert_eq!(initial_snap.sessions[0].last_context_tokens, 42_500);

    // < 60s -> Hot
    let hot_snap = state.pool.snapshot_at(base_active_ms + 15_000);
    assert_eq!(hot_snap.sessions[0].cache_warmth, PromptCacheWarmth::Hot);

    // 60s..300s -> Warm
    let warm_snap = state.pool.snapshot_at(base_active_ms + 120_000);
    assert_eq!(warm_snap.sessions[0].cache_warmth, PromptCacheWarmth::Warm);

    // >= 300s -> Cold
    let cold_snap = state.pool.snapshot_at(base_active_ms + 360_000);
    assert_eq!(cold_snap.sessions[0].cache_warmth, PromptCacheWarmth::Cold);

    // Not yet at 45m expiry -> 0 reaped
    assert_eq!(
        state.pool.reap_expired_idle_sessions(
            base_active_ms + 360_000,
            DEFAULT_MAX_IDLE_SESSION_AGE_MS,
            &*backend,
        ),
        0
    );
    assert_eq!(state.pool.idle_and_active_counts(), (0, 1));

    // Past 45m expiry -> reaped and aborted cleanly
    let aborted_before = backend.aborted_count.load(Ordering::SeqCst);
    assert_eq!(
        state.pool.reap_expired_idle_sessions(
            base_active_ms + DEFAULT_MAX_IDLE_SESSION_AGE_MS + 1,
            DEFAULT_MAX_IDLE_SESSION_AGE_MS,
            &*backend,
        ),
        1
    );
    assert_eq!(state.pool.idle_and_active_counts(), (0, 0));
    assert_eq!(
        backend.aborted_count.load(Ordering::SeqCst),
        aborted_before + 1
    );
}
