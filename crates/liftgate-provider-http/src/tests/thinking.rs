use super::*;

#[test]
fn anthropic_signed_and_redacted_thinking_blocks_roundtrip_and_quota_402_classified() {
    let quota_err = crate::PlatformApiError::from_http_status(
        402,
        None,
        r#"{"error":{"message":"Quota exceeded for model","type":"rate_limit_error"}}"#,
    );
    assert!(matches!(
        quota_err,
        crate::PlatformApiError::QuotaExhausted { status: 402, .. }
    ));
    assert!(!quota_err.is_retryable());

    let rl_err = crate::PlatformApiError::from_http_status(
        429,
        Some(1_000),
        r#"{"error":{"message":"Too many requests"}}"#,
    );
    assert!(matches!(
        rl_err,
        crate::PlatformApiError::RateLimited { status: 429, .. }
    ));

    let anth_in = crate::NativeDriverInput {
        provider_id: "anthropic".to_owned(),
        driver: ProviderDriverKind::AnthropicMessages,
        endpoint: "https://api.anthropic.com".to_owned(),
        api_key: Some("sk-ant-test".to_owned()),
        proxy: None,
        force_direct_proxy: true,
        model: "claude-sonnet-4-6".to_owned(),
        effort: Some(liftgate_types::canonical::ReasoningEffort::High),
        thinking_disabled: false,
        max_output_tokens: None,
        system_blocks: vec!["You are helpful.".to_owned()],
        messages: vec![
            CanonicalMessage {
                role: CanonicalRole::User,
                parts: vec![CanonicalPart::Text("Inspect Cargo.toml".to_owned())],
            },
            CanonicalMessage {
                role: CanonicalRole::Assistant,
                parts: vec![
                    CanonicalPart::SignedThinking {
                        thinking: "Let me read Cargo.toml first.".to_owned(),
                        signature: "EqQB_real_signature_abc".to_owned(),
                    },
                    CanonicalPart::RedactedThinking {
                        data: "EmwK_redacted_opaque_xyz".to_owned(),
                    },
                    CanonicalPart::ToolCall {
                        call_id: "toolu_01xyz".to_owned(),
                        name: "read_file".to_owned(),
                        arguments: "{\"path\":\"Cargo.toml\"}".to_owned(),
                        is_custom: false,
                    },
                ],
            },
            CanonicalMessage {
                role: CanonicalRole::User,
                parts: vec![CanonicalPart::ToolResult {
                    call_id: "toolu_01xyz".to_owned(),
                    output: "[workspace]".to_owned(),
                    is_error: false,
                }],
            },
        ],
        tools: Vec::new(),
        enable_native_web_search: false,
        enable_native_web_fetch: false,
        hosted_web_policy: Default::default(),
        forced_web_tool: None,
        thought_signatures: std::collections::HashMap::new(),
        prompt_cache_key: None,
        align_cache_breakpoints: false,
        connect_timeout: Duration::from_secs(5),
        total_timeout: Duration::from_secs(10),
    };
    let (spec, _) = crate::build_driver_http_request(&anth_in).expect("anthropic build");
    let body_json: Value =
        serde_json::from_slice(spec.body.as_deref().expect("body")).expect("json");
    assert_eq!(body_json["thinking"]["type"], "enabled");
    let asst_content = body_json["messages"][1]["content"]
        .as_array()
        .expect("assistant content");
    assert_eq!(asst_content[0]["type"], "thinking");
    assert_eq!(asst_content[0]["signature"], "EqQB_real_signature_abc");
    assert_eq!(asst_content[1]["type"], "redacted_thinking");
    assert_eq!(asst_content[1]["data"], "EmwK_redacted_opaque_xyz");
    assert_eq!(asst_content[2]["type"], "tool_use");
}

#[test]
fn gemini_preserves_custom_tool_schema_keys_and_thinking_config() {
    let mut sigs = std::collections::HashMap::new();
    sigs.insert("call_exec_1".to_owned(), "sig_turn1_xyz".to_owned());

    let gemini_in = NativeDriverInput {
        provider_id: "gemini".to_owned(),
        driver: ProviderDriverKind::GoogleGemini,
        endpoint: "https://generativelanguage.googleapis.com".to_owned(),
        api_key: Some("test-key".to_owned()),
        proxy: None,
        force_direct_proxy: false,
        model: "gemini-4-carbon".to_owned(),
        effort: None,
        thinking_disabled: false,
        max_output_tokens: None,
        system_blocks: vec!["Be concise.".to_owned()],
        messages: vec![
            CanonicalMessage {
                role: CanonicalRole::User,
                parts: vec![CanonicalPart::Text("Inspect repo".to_owned())],
            },
            CanonicalMessage {
                role: CanonicalRole::Assistant,
                parts: vec![CanonicalPart::ToolCall {
                    call_id: "call_exec_1".to_owned(),
                    name: "exec".to_owned(),
                    arguments: "text('ok');".to_owned(),
                    is_custom: true,
                }],
            },
            CanonicalMessage {
                role: CanonicalRole::User,
                parts: vec![CanonicalPart::ToolResult {
                    call_id: "call_exec_1".to_owned(),
                    output: "ok".to_owned(),
                    is_error: false,
                }],
            },
        ],
        tools: vec![
            NativeWireTool {
                name: "exec".to_owned(),
                description: Some("Code Mode".to_owned()),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": { "code": { "type": "string" } },
                    "required": ["code"]
                }),
                is_custom_freeform: false,
                custom_format: None,
            },
            NativeWireTool {
                name: "apply_patch".to_owned(),
                description: Some("Patch".to_owned()),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": { "patch": { "type": "string" } },
                    "required": ["patch"]
                }),
                is_custom_freeform: false,
                custom_format: None,
            },
        ],
        enable_native_web_search: false,
        enable_native_web_fetch: false,
        hosted_web_policy: Default::default(),
        forced_web_tool: None,
        thought_signatures: sigs,
        prompt_cache_key: None,
        align_cache_breakpoints: false,
        connect_timeout: Duration::from_secs(5),
        total_timeout: Duration::from_secs(30),
    };

    let (spec, _) = crate::build_driver_http_request(&gemini_in).expect("gemini request");
    let body: Value = serde_json::from_slice(spec.body.as_deref().expect("body")).expect("json");
    // Turn 2 `exec` custom tool call preserves `{"code": ...}` alongside `thoughtSignature`.
    let model_part = &body["contents"][1]["parts"][0];
    assert_eq!(model_part["functionCall"]["name"], "exec");
    assert_eq!(model_part["functionCall"]["args"]["code"], "text('ok');");
    assert!(model_part["functionCall"]["args"].get("input").is_none());
    assert_eq!(model_part["thoughtSignature"], "sig_turn1_xyz");
    // Even when `effort` is `None`, `includeThoughts: true` is set so SSE does not buffer silently.
    assert_eq!(
        body["generationConfig"]["thinkingConfig"]["includeThoughts"],
        true
    );
    assert!(
        body["generationConfig"]["thinkingConfig"]
            .get("thinkingLevel")
            .is_none()
    );

    // Explicit effort maps to `thinkingLevel` on Gemini 3/4 and caps `XHigh` to `"HIGH"`.
    // Also verify a freeform custom tool with raw JSON-shaped text preserves `{"input": "<json>"}`.
    let mut json_freeform_in = gemini_in.clone();
    json_freeform_in.tools.push(NativeWireTool {
        name: "raw_dsl".to_owned(),
        description: Some("Freeform DSL".to_owned()),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": { "input": { "type": "string" } },
            "required": ["input"]
        }),
        is_custom_freeform: true,
        custom_format: None,
    });
    json_freeform_in.messages[1]
        .parts
        .push(CanonicalPart::ToolCall {
            call_id: "call_raw_2".to_owned(),
            name: "raw_dsl".to_owned(),
            arguments: r#"{"query":"hello"}"#.to_owned(),
            is_custom: true,
        });
    let (jf_spec, _) = crate::build_driver_http_request(&json_freeform_in).expect("jf gemini");
    let jf_body: Value =
        serde_json::from_slice(jf_spec.body.as_deref().expect("body")).expect("json");
    assert_eq!(
        jf_body["contents"][1]["parts"][1]["functionCall"]["args"]["input"],
        r#"{"query":"hello"}"#
    );

    assert!(
        jf_body["contents"][1]["parts"][1]
            .get("thoughtSignature")
            .is_none()
    );
    json_freeform_in.thought_signatures.clear();
    json_freeform_in.messages.push(CanonicalMessage {
        role: CanonicalRole::User,
        parts: vec![CanonicalPart::Text("continue".into())],
    });
    let (restarted, _) = crate::build_driver_http_request(&json_freeform_in).unwrap();
    let replay: Value = serde_json::from_slice(restarted.body.as_deref().unwrap()).unwrap();
    assert_eq!(
        replay["contents"][1]["parts"][0]["thoughtSignature"],
        "context_engineering_is_the_way_to_go"
    );
    assert!(
        replay["contents"][1]["parts"][1]
            .get("thoughtSignature")
            .is_none()
    );
    assert_eq!(replay["contents"][3]["parts"][0]["text"], "continue");

    let mut xhigh_in = gemini_in.clone();
    xhigh_in.effort = Some(liftgate_types::canonical::ReasoningEffort::XHigh);
    let (xhigh_spec, _) = crate::build_driver_http_request(&xhigh_in).expect("xhigh gemini");
    let xhigh_body: Value =
        serde_json::from_slice(xhigh_spec.body.as_deref().expect("body")).expect("json");
    assert_eq!(
        xhigh_body["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "HIGH"
    );

    // Gemini 2.5 uses `thinkingBudget` instead of `thinkingLevel`.
    let mut g25_in = gemini_in;
    g25_in.model = "gemini-2.5-flash".to_owned();
    g25_in.effort = Some(liftgate_types::canonical::ReasoningEffort::Low);
    let (g25_spec, _) = crate::build_driver_http_request(&g25_in).expect("g25 gemini");
    let g25_body: Value =
        serde_json::from_slice(g25_spec.body.as_deref().expect("body")).expect("json");
    assert_eq!(
        g25_body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
        2048
    );
    assert!(
        g25_body["generationConfig"]["thinkingConfig"]
            .get("thinkingLevel")
            .is_none()
    );
    g25_in.thinking_disabled = true;
    let (off, _) = crate::build_driver_http_request(&g25_in).unwrap();
    let body: Value = serde_json::from_slice(off.body.as_deref().unwrap()).unwrap();
    assert_eq!(
        body["generationConfig"]["thinkingConfig"],
        json!({"includeThoughts":false,"thinkingBudget":0})
    );
}
