use super::*;
use liftgate_tool_failures::{ToolFailureInput, ToolFailureLedger};
use liftgate_types::telemetry::{TaskProtocol, ToolCallErrorKind, ToolCallRoute, ToolCallStatus};

#[test]
fn newer_failure_snapshot_preserves_earlier_rows_and_supersedes_clear()
-> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!("lg-failure-writer-{}", uuid::Uuid::new_v4()));
    let path = root.join(liftgate_tool_failures::TOOL_FAILURES_FILE_NAME);
    let mut ledger = ToolFailureLedger::open(Some(path.clone()), Default::default());
    let mut record = |call_id| {
        ledger
            .record(ToolFailureInput {
                recorded_at_unix_ms: 100,
                call_id,
                task_id: "turn",
                provider_id: "agy",
                model_id: "gemini",
                harness_profile: "codex",
                orchestrator_mode: None,
                route: ToolCallRoute::ClientRoundtrip,
                wire_tool_name: "exec_command",
                client_tool_name: None,
                status: ToolCallStatus::Error,
                error_kind: ToolCallErrorKind::ToolError,
                v4a_auto_repaired: false,
                output_text: "exec_command failed: missing executable",
            })
            .1
            .ok_or("expected disk-backed failure snapshot")
    };
    let earlier = record("call_earlier")?;
    let later = record("call_later")?;
    let writer = Arc::new(SnapshotWriter::new(write_tool_failure_snapshot));
    writer.submit(2, later.clone());
    writer.submit(1, earlier);

    let loaded = ToolFailureLedger::open(Some(path.clone()), Default::default());
    let entries = loaded.entries_newest_first(10);
    assert_eq!(
        entries
            .iter()
            .map(|row| row.call_id.as_str())
            .collect::<Vec<_>>(),
        ["call_later", "call_earlier"]
    );

    writer.submit(
        3,
        ledger
            .clear()
            .ok_or("expected disk-backed clear snapshot")?,
    );
    writer.submit(2, later);
    assert!(ToolFailureLedger::open(Some(path), Default::default()).is_empty());
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn set_tool_context_attributes_harness_to_active_and_recent_task() {
    let hub = Arc::new(TelemetryHub::new());
    let guard = hub.begin_task(
        "task_harness".to_owned(),
        TaskProtocol::OpenaiResponses,
        true,
        "gemini-4-carbon-high".to_owned(),
        None,
        &[],
    );
    let (_, _, active, _) = hub.snapshot_tasks();
    assert_eq!(
        active.first().and_then(|t| t.harness_profile.as_deref()),
        None
    );

    guard.bind_session("sess_harness", false, "gemini-4-carbon-high");
    guard.set_tool_context("codex", Some("codex_exec"), 1);
    let (_, _, active, _) = hub.snapshot_tasks();
    assert_eq!(
        active.first().and_then(|t| t.harness_profile.as_deref()),
        Some("codex")
    );

    guard.complete("end_turn".to_owned(), AcpUsage::default());
    let (_, _, _, recent) = hub.snapshot_tasks();
    assert_eq!(
        recent.first().and_then(|t| t.harness_profile.as_deref()),
        Some("codex")
    );
}

#[test]
fn reconcile_cascade_usage_drift_keeps_cold_step_cached_reads_out_of_warm_totals() {
    let hub = Arc::new(TelemetryHub::new());
    let guard = hub.begin_task(
        "task_cold_cascade".to_owned(),
        TaskProtocol::OpenaiResponses,
        false,
        "gemini-4-carbon-high".to_owned(),
        None,
        &[],
    );
    guard.bind_session("sess_cold_1", false, "gemini-4-carbon-high");
    let step1_est = AcpUsage {
        input_tokens: 1_000,
        cached_read_tokens: 0,
        output_tokens: 50,
        total_tokens: 1_050,
        ..AcpUsage::default()
    };
    guard.complete("tool_use".to_owned(), step1_est);

    let guard2 = hub.begin_task(
        "task_warm_step2".to_owned(),
        TaskProtocol::OpenaiResponses,
        false,
        "gemini-4-carbon-high".to_owned(),
        None,
        &[],
    );
    guard2.bind_session("sess_cold_1", true, "gemini-4-carbon-high");
    let step2_est = AcpUsage {
        input_tokens: 200,
        cached_read_tokens: 1_050,
        output_tokens: 80,
        total_tokens: 1_330,
        ..AcpUsage::default()
    };
    guard2.complete("end_turn".to_owned(), step2_est);

    // Cold step 1 actually got a 400-token implicit upstream cache hit (`1450` vs `1050` cr).
    let accounted = step1_est.saturating_add(step2_est);
    let authoritative = AcpUsage {
        input_tokens: 800,
        cached_read_tokens: 1_450,
        output_tokens: 130,
        total_tokens: 2_380,
        ..AcpUsage::default()
    };
    hub.reconcile_cascade_usage_drift(
        "gemini-4-carbon-high",
        hub.usage_epoch(),
        accounted,
        authoritative,
        false,
    );

    let summary = hub.low_cache_hits().summary;
    assert_eq!(summary.total_prompt_tokens, 2_250);
    assert_eq!(summary.total_cached_read_tokens, 1_450);
    assert_eq!(summary.warm_prompt_tokens, 1_250);
    assert_eq!(summary.warm_cached_read_tokens, 1_050);
}

fn capture_test_diagnostics(messages: &[CanonicalMessage]) -> TurnCompletionDiagnostics<'_> {
    TurnCompletionDiagnostics {
        routing_strategy: LowCacheRoutingStrategy::PrefixHash,
        delta_start_index: 0,
        session_turn_index: 1,
        session_idle_ms: None,
        previous_session_context_tokens: 0,
        model_switched: false,
        previous_model: None,
        previous_response_id: None,
        prefix_hash_hex: None,
        base_state_hash_hex: "00",
        reasoning_effort: None,
        web_cfg: WebToolBridgeConfig::default(),
        acp_system_append: None,
        tools_delta_xml: None,
        outbound_acp_blocks: &[],
        messages,
        client_tools: &[],
        distill_harness: None,
        developer_slots: &[],
    }
}

#[test]
fn failed_turns_are_captured_with_tool_calls_while_full_capture_is_off() {
    use liftgate_types::telemetry::ToolCallRoute;

    let dir = std::env::temp_dir().join(format!("liftgate-ctx-failed-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).expect("create temp dir");
    let hub = Arc::new(TelemetryHub::with_telemetry_config(TelemetryConfig {
        context_capture: ContextCaptureConfig {
            dir: Some(dir.clone()),
            ..ContextCaptureConfig::default()
        },
        ..TelemetryConfig::default()
    }));
    assert!(hub.context_capture_summary().capture_failures);
    let messages = vec![CanonicalMessage {
        role: CanonicalRole::User,
        parts: vec![CanonicalPart::Text("run the tests".to_owned())],
    }];

    let ok = hub.begin_task(
        "task_ok".to_owned(),
        TaskProtocol::OpenaiResponses,
        false,
        "m".to_owned(),
        None,
        &messages,
    );
    ok.complete_with_diagnostics(
        "end_turn".to_owned(),
        AcpUsage::default(),
        Some(capture_test_diagnostics(&messages)),
    );
    assert!(
        hub.context_capture_detail("task_ok")
            .expect("read capture")
            .is_none()
    );

    let failed = hub.begin_task(
        "task_failed".to_owned(),
        TaskProtocol::OpenaiResponses,
        false,
        "m".to_owned(),
        None,
        &messages,
    );
    failed.begin_tool_call(ToolCallStart {
        call_id: "call_exec1".to_owned(),
        route: ToolCallRoute::ClientRoundtrip,
        wire_tool_name: "exec".to_owned(),
        client_tool_name: Some("exec".to_owned()),
        is_orchestrator: true,
        code_language: Some("js".to_owned()),
        wire_arguments: r#"{"code":"text(1)"}"#.to_owned(),
        client_arguments: None,
        v4a_auto_repaired: false,
    });
    failed.fail_with_context(
        "upstream returned 500".to_owned(),
        Some(capture_test_diagnostics(&messages)),
    );

    let detail = hub
        .context_capture_detail("task_failed")
        .expect("read capture")
        .expect("failed turn captured");
    assert_eq!(
        detail.record.error.as_deref(),
        Some("upstream returned 500")
    );
    assert_eq!(
        detail.payload.error.as_deref(),
        Some("upstream returned 500")
    );
    assert_eq!(detail.payload.request.messages.len(), 1);
    let calls: Vec<&str> = detail
        .payload
        .tool_calls
        .iter()
        .map(|c| c.record.wire_tool_name.as_str())
        .collect();
    assert_eq!(calls, ["exec"]);
    assert_eq!(hub.context_captures().records.len(), 1);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn completed_turns_with_tool_errors_are_captured_while_full_capture_is_off() {
    use liftgate_types::telemetry::ToolCallRoute;

    let dir = std::env::temp_dir().join(format!("liftgate-ctx-toolerr-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).expect("create temp dir");
    let hub = Arc::new(TelemetryHub::with_telemetry_config(TelemetryConfig {
        context_capture: ContextCaptureConfig {
            dir: Some(dir.clone()),
            ..ContextCaptureConfig::default()
        },
        ..TelemetryConfig::default()
    }));
    let first = vec![CanonicalMessage {
        role: CanonicalRole::User,
        parts: vec![CanonicalPart::Text("run the tests".to_owned())],
    }];
    let emit = hub.begin_task(
        "task_emit".to_owned(),
        TaskProtocol::OpenaiResponses,
        false,
        "m".to_owned(),
        None,
        &first,
    );
    emit.begin_tool_call(ToolCallStart {
        call_id: "call_exec1".to_owned(),
        route: ToolCallRoute::ClientRoundtrip,
        wire_tool_name: "exec".to_owned(),
        client_tool_name: Some("exec".to_owned()),
        is_orchestrator: true,
        code_language: Some("js".to_owned()),
        wire_arguments: r#"{"code":"text(1)"}"#.to_owned(),
        client_arguments: None,
        v4a_auto_repaired: false,
    });
    emit.complete_with_diagnostics(
        "tool_use".to_owned(),
        AcpUsage::default(),
        Some(capture_test_diagnostics(&first)),
    );
    assert!(
        hub.context_capture_detail("task_emit")
            .expect("read capture")
            .is_none()
    );

    let mut second = first.clone();
    second.push(CanonicalMessage {
        role: CanonicalRole::Assistant,
        parts: vec![CanonicalPart::Text("calling exec".to_owned())],
    });
    second.push(CanonicalMessage {
        role: CanonicalRole::User,
        parts: vec![CanonicalPart::ToolResult {
            call_id: "call_exec1".to_owned(),
            output: "ReferenceError: foo is not defined".to_owned(),
            is_error: true,
        }],
    });
    let answer = hub.begin_task(
        "task_answer".to_owned(),
        TaskProtocol::OpenaiResponses,
        false,
        "m".to_owned(),
        None,
        &second,
    );
    answer.complete_with_diagnostics(
        "end_turn".to_owned(),
        AcpUsage::default(),
        Some(capture_test_diagnostics(&second)),
    );

    let detail = hub
        .context_capture_detail("task_answer")
        .expect("read capture")
        .expect("tool-error turn captured");
    assert!(detail.record.error.is_none());
    assert_eq!(detail.record.tool_error_count, Some(1));
    let calls: Vec<&str> = detail
        .payload
        .tool_calls
        .iter()
        .map(|c| c.record.wire_tool_name.as_str())
        .collect();
    assert_eq!(calls, ["exec"]);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn turns_rejected_before_the_driver_starts_are_captured() {
    let dir = std::env::temp_dir().join(format!("liftgate-ctx-rejected-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).expect("create temp dir");
    let hub = Arc::new(TelemetryHub::with_telemetry_config(TelemetryConfig {
        context_capture: ContextCaptureConfig {
            dir: Some(dir.clone()),
            ..ContextCaptureConfig::default()
        },
        ..TelemetryConfig::default()
    }));
    let wire: liftgate_types::openai::CreateResponseRequest =
        serde_json::from_value(serde_json::json!({
            "model": "m",
            "input": "continue the refactor",
            "previous_response_id": "resp_gone"
        }))
        .expect("valid request");
    let req = liftgate_types::openai::normalize_responses_request(&wire).expect("normalized turn");
    hub.record_rejected_turn(
        "task_rejected".to_owned(),
        TaskProtocol::OpenaiResponses,
        Some("kiro"),
        None,
        Some(OptimizationMode::Optimized),
        &req,
        "previous response `resp_gone` not found".to_owned(),
    );

    let detail = hub
        .context_capture_detail("task_rejected")
        .expect("read capture")
        .expect("rejected turn captured");
    assert_eq!(detail.record.provider_id, "kiro");
    assert_eq!(
        detail.record.error.as_deref(),
        Some("previous response `resp_gone` not found")
    );
    assert_eq!(detail.payload.request.messages.len(), 1);
    let (metrics, _, active, recent) = hub.snapshot_tasks();
    assert_eq!(metrics.failed_requests, 1);
    assert!(active.is_empty());
    assert_eq!(
        recent.first().map(|t| (t.provider_id.as_str(), t.phase)),
        Some(("kiro", TaskPhase::Failed))
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn requests_that_fail_to_parse_are_captured_with_their_raw_body() {
    let dir = std::env::temp_dir().join(format!("liftgate-ctx-unparsed-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).expect("create temp dir");
    let hub = Arc::new(TelemetryHub::with_telemetry_config(TelemetryConfig {
        context_capture: ContextCaptureConfig {
            dir: Some(dir.clone()),
            ..ContextCaptureConfig::default()
        },
        ..TelemetryConfig::default()
    }));
    let body = br#"{"model":"m","input":[{"type":"mystery_item"}]}"#;
    hub.record_unparsed_turn(
        "task_unparsed".to_owned(),
        TaskProtocol::OpenaiResponses,
        Some("m".to_owned()),
        None,
        body,
        "malformed JSON request body: unknown variant `mystery_item`".to_owned(),
    );

    let detail = hub
        .context_capture_detail("task_unparsed")
        .expect("read capture")
        .expect("unparsed turn captured");
    assert_eq!(detail.record.provider_id, "unresolved");
    assert_eq!(
        detail.record.raw_request_bytes,
        u64::try_from(body.len()).ok()
    );
    assert!(
        detail
            .record
            .error
            .as_deref()
            .is_some_and(|e| e.contains("mystery_item"))
    );
    assert_eq!(
        detail.payload.raw_request.as_deref(),
        std::str::from_utf8(body).ok()
    );
    assert!(detail.payload.request.messages.is_empty());
    assert!(!detail.payload.request.payload_truncated);
    let (metrics, _, active, recent) = hub.snapshot_tasks();
    assert_eq!(metrics.failed_requests, 1);
    assert!(active.is_empty());
    assert_eq!(
        recent
            .first()
            .map(|t| (t.provider_id.as_str(), t.requested_model.as_str(), t.phase)),
        Some(("unresolved", "m", TaskPhase::Failed))
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn raw_request_bodies_are_bounded_and_lossy() {
    assert_eq!(bounded_body_text(b"abcdef", 4), ("abcd".to_owned(), true));
    assert_eq!(bounded_body_text(b"ab", 4), ("ab".to_owned(), false));
    assert_eq!(bounded_body_text(b"\xff\xff", 4), ("�".to_owned(), true));
    assert_eq!(bounded_body_text(b"\xff\xff", 6), ("��".to_owned(), false));
    assert_eq!(
        bounded_body_text("a汉".as_bytes(), 2),
        ("a".to_owned(), true)
    );
    assert_eq!(bounded_body_text(b"\xff", 0), (String::new(), true));
    assert_eq!(
        bounded_body_text(b"a\xffb", 8),
        ("a\u{fffd}b".to_owned(), false)
    );
}

#[test]
fn full_context_capture_skips_turns_instead_of_queueing_behind_slow_writes() {
    let dir = std::env::temp_dir().join(format!("liftgate-ctx-backlog-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).expect("create temp dir");
    let hub = Arc::new(TelemetryHub::with_telemetry_config(TelemetryConfig {
        context_capture: ContextCaptureConfig {
            enabled: true,
            dir: Some(dir.clone()),
            max_pending_writes: std::num::NonZeroUsize::MIN,
            ..ContextCaptureConfig::default()
        },
        ..TelemetryConfig::default()
    }));
    let messages = vec![CanonicalMessage {
        role: CanonicalRole::User,
        parts: vec![CanonicalPart::Text("hi".to_owned())],
    }];
    let run_turn = |task_id: &str| {
        let guard = hub.begin_task(
            task_id.to_owned(),
            TaskProtocol::OpenaiResponses,
            false,
            "gemini-4-carbon-high".to_owned(),
            None,
            &messages,
        );
        guard.bind_session("sess_capture", false, "gemini-4-carbon-high");
        guard.complete_with_diagnostics(
            "end_turn".to_owned(),
            AcpUsage::default(),
            Some(capture_test_diagnostics(&messages)),
        );
    };

    // An earlier write still holds the only slot: the turn is counted as skipped, not queued.
    let held = Arc::clone(&hub.context_write_slots)
        .try_acquire_owned()
        .expect("free write slot");
    run_turn("task_backlogged");
    let summary = hub.context_capture_summary();
    assert_eq!(summary.skipped_records, 1);
    assert_eq!(summary.stored_records, 0);

    // With the slot free again the next turn is captured (inline: no runtime in this test)
    // and its slot is returned once the write finishes.
    drop(held);
    run_turn("task_captured");
    let listed = hub.context_captures();
    assert_eq!(listed.summary.skipped_records, 1);
    let ids: Vec<&str> = listed.records.iter().map(|r| r.task_id.as_str()).collect();
    assert_eq!(ids, ["task_captured"]);
    assert_eq!(hub.context_write_slots.available_permits(), 1);
    assert!(
        hub.context_capture_detail("task_captured")
            .expect("read capture")
            .is_some()
    );

    // Clearing resets the skip counter along with the captures.
    let cleared = hub.clear_context_captures();
    assert_eq!((cleared.stored_records, cleared.skipped_records), (0, 0));

    // Output beyond the per-field cap is dropped, and the capture says so.
    let guard = hub.begin_task(
        "task_long_output".to_owned(),
        TaskProtocol::OpenaiResponses,
        false,
        "gemini-4-carbon-high".to_owned(),
        None,
        &messages,
    );
    guard.bind_session("sess_capture", false, "gemini-4-carbon-high");
    guard.record_thought("short reasoning");
    let chunk = "é".repeat(64 * 1024);
    for _ in 0..12 {
        guard.record_text(&chunk);
    }
    guard.complete_with_diagnostics(
        "end_turn".to_owned(),
        AcpUsage::default(),
        Some(capture_test_diagnostics(&messages)),
    );
    let detail = hub
        .context_capture_detail("task_long_output")
        .expect("read capture")
        .expect("captured");
    let output = detail.payload.assistant_output.unwrap_or_default();
    assert!(output.len() <= MAX_CAPTURED_TURN_TEXT_BYTES);
    assert!(output.len() > MAX_CAPTURED_TURN_TEXT_BYTES - 4);
    assert!(detail.payload.assistant_output_truncated);
    assert!(!detail.payload.assistant_reasoning_truncated);
    assert!(detail.payload.request.payload_truncated);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn full_context_capture_lists_gateway_context_rewrites() {
    use liftgate_types::canonical::ProtocolDeveloperSlotKind;

    let dir = std::env::temp_dir().join(format!("liftgate-ctx-rewrites-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).expect("create temp dir");
    let hub = Arc::new(TelemetryHub::with_telemetry_config(TelemetryConfig {
        context_capture: ContextCaptureConfig {
            enabled: true,
            dir: Some(dir.clone()),
            ..ContextCaptureConfig::default()
        },
        ..TelemetryConfig::default()
    }));
    let harness_prompt = format!(
        "<developer_instructions>\nYou are Codex, a coding agent.\n{}\n</developer_instructions>",
        "Follow the harness tutorial. ".repeat(200)
    );
    let messages = vec![
        CanonicalMessage {
            role: CanonicalRole::User,
            parts: vec![CanonicalPart::Text(harness_prompt.clone())],
        },
        CanonicalMessage {
            role: CanonicalRole::User,
            parts: vec![CanonicalPart::ToolResult {
                call_id: "call_abc123".to_owned(),
                output: "\u{1b}[31mred\u{1b}[0m".to_owned(),
                is_error: false,
            }],
        },
    ];
    let slots = [ProtocolDeveloperSlot {
        msg_index: 0,
        part_index: 0,
        kind: ProtocolDeveloperSlotKind::PrimaryBase,
    }];
    let guard = hub.begin_task(
        "task_rewrites".to_owned(),
        TaskProtocol::OpenaiResponses,
        false,
        "gemini-4-carbon-high".to_owned(),
        None,
        &messages,
    );
    guard.bind_session("sess_rewrites", false, "gemini-4-carbon-high");
    guard.record_tool_result_rewrite(
        "call_abc123",
        "abc123",
        "exec",
        "\u{1b}[31mred\u{1b}[0m",
        "red",
        false,
    );
    let mut diag = capture_test_diagnostics(&messages);
    diag.distill_harness = Some(DetectedHarness::Codex);
    diag.developer_slots = &slots;
    guard.complete_with_diagnostics("end_turn".to_owned(), AcpUsage::default(), Some(diag));

    let detail = hub
        .context_capture_detail("task_rewrites")
        .expect("read capture")
        .expect("captured");
    assert_eq!(detail.record.rewrite_count, Some(2));
    let rewrites = &detail.payload.rewrites;
    assert_eq!(rewrites.len(), 2);
    let prompt = rewrites.first().expect("prompt rewrite");
    assert_eq!(prompt.kind, ContextRewriteKind::PromptDistilled);
    assert_eq!(
        (prompt.message_index, prompt.part_index),
        (Some(0), Some(0))
    );
    assert_eq!(prompt.slot.as_deref(), Some("primary_base"));
    assert_eq!(prompt.original, harness_prompt);
    assert_eq!(prompt.original_bytes, harness_prompt.len());
    let distilled = prompt.rewritten.as_deref().expect("distilled text");
    assert_ne!(distilled, harness_prompt);
    assert_eq!(prompt.rewritten_bytes, distilled.len());
    let tool = rewrites.get(1).expect("tool rewrite");
    assert_eq!(tool.kind, ContextRewriteKind::ToolResultSanitized);
    assert_eq!((tool.message_index, tool.part_index), (Some(1), Some(0)));
    assert_eq!(tool.tool_name.as_deref(), Some("exec"));
    assert_eq!(tool.rewritten.as_deref(), Some("red"));
    assert!(!detail.payload.request.payload_truncated);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn context_rewrites_distinguish_spills_and_match_delta_or_unprefixed_ids() {
    let dir = std::env::temp_dir().join(format!("liftgate-ctx-spill-rw-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).expect("create temp dir");
    let hub = Arc::new(TelemetryHub::with_telemetry_config(TelemetryConfig {
        context_capture: ContextCaptureConfig {
            enabled: true,
            dir: Some(dir.clone()),
            ..ContextCaptureConfig::default()
        },
        ..TelemetryConfig::default()
    }));
    // Message 0 has an unrelated `step_1` id that used to collide with `call_1` suffix matching;
    // Message 1 is in delta and carries both `toolu_1` and unprefixed `99`.
    let messages = vec![
        CanonicalMessage {
            role: CanonicalRole::User,
            parts: vec![CanonicalPart::ToolResult {
                call_id: "step_1".to_owned(),
                output: "old".to_owned(),
                is_error: false,
            }],
        },
        CanonicalMessage {
            role: CanonicalRole::User,
            parts: vec![
                CanonicalPart::ToolResult {
                    call_id: "toolu_1".to_owned(),
                    output: "x".repeat(12_000),
                    is_error: false,
                },
                CanonicalPart::ToolResult {
                    call_id: "99".to_owned(),
                    output: "\u{1b}[32mok\u{1b}[0m".to_owned(),
                    is_error: false,
                },
            ],
        },
    ];
    let guard = hub.begin_task(
        "task_spill_rw".to_owned(),
        TaskProtocol::AnthropicMessages,
        false,
        "gemini-4-carbon-high".to_owned(),
        None,
        &messages,
    );
    guard.bind_session("sess_spill_rw", true, "gemini-4-carbon-high");
    guard.record_tool_result_rewrite(
        "call_1",
        "1",
        "Read",
        &"x".repeat(12_000),
        "x...spilled",
        true,
    );
    guard.record_tool_result_rewrite(
        "call_99",
        "99",
        "Bash",
        "\u{1b}[32mok\u{1b}[0m",
        "ok",
        false,
    );
    let mut diag = capture_test_diagnostics(&messages);
    diag.delta_start_index = 1;
    guard.complete_with_diagnostics("end_turn".to_owned(), AcpUsage::default(), Some(diag));

    let detail = hub
        .context_capture_detail("task_spill_rw")
        .expect("read capture")
        .expect("captured");
    assert_eq!(detail.record.rewrite_count, Some(2));
    let rws = &detail.payload.rewrites;
    assert_eq!(rws.len(), 2);
    assert_eq!(rws[0].kind, ContextRewriteKind::ToolResultSpilled);
    assert_eq!(
        (rws[0].message_index, rws[0].part_index),
        (Some(1), Some(0))
    );
    assert_eq!(rws[0].call_id.as_deref(), Some("toolu_1"));
    assert_eq!(rws[1].kind, ContextRewriteKind::ToolResultSanitized);
    assert_eq!(
        (rws[1].message_index, rws[1].part_index),
        (Some(1), Some(1))
    );
    assert_eq!(rws[1].call_id.as_deref(), Some("99"));

    // Legacy capture records without `rewrite_count` decode as `None`.
    let legacy: ContextCaptureRecord =
        serde_json::from_str(r#"{"task_id":"old","recorded_at_unix_ms":1,"resolved_model":"m"}"#)
            .expect("decode legacy record");
    assert_eq!(legacy.rewrite_count, None);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn usage_ledger_prices_completed_turns_and_survives_restart() {
    let dir = std::env::temp_dir().join(format!("liftgate-usage-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).expect("create temp dir");
    let config = || TelemetryConfig {
        cache: CacheTelemetryConfig {
            persist_path: Some(dir.join("cache-telemetry.json")),
            ..CacheTelemetryConfig::default()
        },
        pricing_path: Some(dir.join("model-pricing.json")),
        usage_path: Some(dir.join("usage-ledger.json")),
        ..TelemetryConfig::default()
    };
    let hub = Arc::new(TelemetryHub::with_telemetry_config(config()));
    let guard = hub.begin_task(
        "task_priced".to_owned(),
        TaskProtocol::OpenaiResponses,
        false,
        "gpt-5.4".to_owned(),
        None,
        &[],
    );
    guard.bind_session("sess_priced", false, "gemini-4-hydrogen-high");
    guard.complete(
        "end_turn".to_owned(),
        AcpUsage {
            input_tokens: 1_000_000,
            output_tokens: 100_000,
            cached_read_tokens: 2_000_000,
            cached_write_tokens: 0,
            thought_tokens: 40_000,
            total_tokens: 3_100_000,
        },
    );

    // Hydrogen: $1.50 input + 2 x $0.075 cached + 0.1 x $7.50 output.
    let report = hub.usage_report(None);
    assert_eq!(report.summary.calls, 1);
    assert!((report.summary.cost_usd - 2.40).abs() < 1e-9, "{report:?}");
    let model = report.models.first().expect("model row");
    assert_eq!(model.model_id, "gemini-4-hydrogen-high");
    assert_eq!(model.pricing_key, "gemini-4-hydrogen");
    assert_eq!(model.tokens.thought, 40_000);
    let (_, _, _, recent) = hub.snapshot_tasks();
    let task_cost = recent
        .first()
        .and_then(|t| t.cost_usd)
        .expect("priced task");
    assert!((task_cost - 2.40).abs() < 1e-9);

    // A custom price re-prices recorded usage and listed requests alike.
    let custom = ModelPrice {
        input: 1.0,
        cached_input: 0.0,
        cache_write: 1.0,
        output: 0.0,
    };
    assert_eq!(
        hub.set_custom_price("gemini-4-hydrogen", Some(custom)),
        PriceUpdate::Changed
    );
    assert!((hub.usage_summary().cost_usd - 1.0).abs() < 1e-9);
    let (_, _, _, recent) = hub.snapshot_tasks();
    assert_eq!(recent.first().and_then(|t| t.cost_usd), Some(1.0));
    let pricing = hub.pricing_report(&[]);
    let hydrogen = pricing
        .entries
        .iter()
        .find(|e| e.key == "gemini-4-hydrogen")
        .expect("hydrogen entry");
    assert_eq!(hydrogen.custom_price, Some(custom));
    assert_eq!(hydrogen.model_ids, ["gemini-4-hydrogen-high"]);
    drop(hub);

    // Usage, its history and custom prices survive a restart.
    let hub = TelemetryHub::with_telemetry_config(config());
    let restored = hub.usage_report(None);
    assert_eq!(restored.summary.calls, 1);
    assert!((restored.summary.cost_usd - 1.0).abs() < 1e-9);
    assert!(restored.summary.since_unix_ms > 0);
    let now = unix_timestamp_ms();
    let today = hub.usage_report(Some((now - 86_400_000, now + 1))).summary;
    assert_eq!(today.calls, 1);
    assert!((today.cost_usd - 1.0).abs() < 1e-9);
    let days = hub.usage_series(&[now - 2 * 86_400_000, now - 86_400_000, now + 1]);
    let calls: Vec<u64> = days.intervals.iter().map(|d| d.calls).collect();
    assert_eq!(calls, [0, 1]);
    let reset = hub.reset_usage();
    assert_eq!((reset.calls, reset.tokens.total()), (0, 0));
    drop(hub);
    let hub = TelemetryHub::with_telemetry_config(config());
    assert_eq!(hub.usage_summary().calls, 0, "reset is persisted");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn push_bounded_reports_dropped_text_on_char_boundaries() {
    let mut buf = String::new();
    assert!(!push_bounded(&mut buf, "abc", 5));
    assert!(
        push_bounded(&mut buf, "dé", 5),
        "`é` does not fit in the last byte"
    );
    assert_eq!(buf, "abcd");
    assert!(push_bounded(&mut buf, "x", 4));
    assert!(!push_bounded(&mut buf, "", 4));
    assert_eq!(buf, "abcd");
}

#[test]
fn sync_settings_json_bool_field_updates_matching_pid_daemon_json_only() {
    let dir = std::env::temp_dir().join(format!("liftgate-tel-sync-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).expect("create temp dir");
    let settings_path = dir.join("settings.json");
    let daemon_path = dir.join("daemon.json");

    let matching = serde_json::json!({
        "pid": std::process::id(),
        "mcp_tool_bridge": true,
        "vision_offload": true
    });
    fs::write(
        &daemon_path,
        serde_json::to_vec_pretty(&matching).expect("serialize"),
    )
    .expect("write daemon.json");

    sync_settings_json_bool_field(&settings_path, "mcp_tool_bridge", false);
    let synced_daemon: serde_json::Value =
        serde_json::from_slice(&fs::read(&daemon_path).expect("read")).expect("parse");
    assert_eq!(synced_daemon["mcp_tool_bridge"], false);
    assert_eq!(synced_daemon["vision_offload"], true);

    let foreign = serde_json::json!({
        "pid": std::process::id().wrapping_add(99_999),
        "mcp_tool_bridge": false
    });
    fs::write(
        &daemon_path,
        serde_json::to_vec_pretty(&foreign).expect("serialize"),
    )
    .expect("write foreign daemon.json");

    sync_settings_json_bool_field(&settings_path, "mcp_tool_bridge", true);
    let foreign_after: serde_json::Value =
        serde_json::from_slice(&fs::read(&daemon_path).expect("read")).expect("parse");
    assert_eq!(foreign_after["mcp_tool_bridge"], false);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn user_preview_skips_ephemeral_dsh_reminders_and_sampled_clock() {
    let msgs = vec![
        CanonicalMessage {
            role: CanonicalRole::User,
            parts: vec![CanonicalPart::Text(
                "<developer_instructions>\nContract\n</developer_instructions>".to_owned(),
            )],
        },
        CanonicalMessage {
            role: CanonicalRole::User,
            parts: vec![CanonicalPart::Text("Fix the TTFT bug".to_owned())],
        },
        CanonicalMessage {
            role: CanonicalRole::User,
            parts: vec![CanonicalPart::Text(
                "<system-reminder>\nSession workspace info\n</system-reminder>".to_owned(),
            )],
        },
        CanonicalMessage {
            role: CanonicalRole::User,
            parts: vec![CanonicalPart::Text(
                "Time sampled while preparing turn 1, step 1: 2026-12-02T02:15:16+08:00[Asia/Singapore]\nBrowser time zone for this request: Asia/Singapore.".to_owned(),
            )],
        },
    ];
    assert_eq!(extract_last_user_preview(&msgs), "Fix the TTFT bug");
}
