use super::*;
use liftgate_types::openai::normalize_responses_request;

#[test]
fn non_agy_model_resolution_strips_effort_and_window_tags() {
    let gemini = ProviderProfileConfig::builtin(
        ProviderId::try_new("gemini").expect("valid id"),
        ProviderDriverKind::GoogleGemini,
    );
    let raw_req = serde_json::from_value(json!({
        "model": "gemini-4-carbon-low[1m]",
        "input": "hello"
    }))
    .expect("valid request");
    let mut req = normalize_responses_request(&raw_req).expect("normalized");

    let (model, effort) = resolve_non_agy_model_and_effort(&gemini, None, &req);
    assert_eq!(model.as_str(), "gemini-4-carbon");
    assert_eq!(effort, Some(ReasoningEffort::Low));

    // Explicit request effort takes precedence over model suffix effort.
    req.requested_model = Some("gemini-4-carbon-low".to_owned());
    req.reasoning_effort = Some(ReasoningEffort::High);
    let (model_hi, effort_hi) = resolve_non_agy_model_and_effort(&gemini, None, &req);
    assert_eq!(model_hi.as_str(), "gemini-4-carbon");
    assert_eq!(effort_hi, Some(ReasoningEffort::High));

    // Foreign vendor slug falls back to the provider default while keeping suffix effort.
    req.requested_model = Some("claude-opus-5-5-medium".to_owned());
    req.reasoning_effort = None;
    let (fallback_model, fallback_eff) = resolve_non_agy_model_and_effort(&gemini, None, &req);
    assert_eq!(fallback_model, gemini.default_model);
    assert_eq!(fallback_eff, Some(ReasoningEffort::Medium));

    // Reversible Claude Desktop route IDs (`lg cd`) decode back to their target Gemini model.
    let desktop_id = liftgate_types::model::encode_claude_desktop_route_id("gemini-4-carbon-high");
    req.requested_model = Some(desktop_id);
    req.reasoning_effort = None;
    let (cd_model, cd_eff) = resolve_non_agy_model_and_effort(&gemini, None, &req);
    assert_eq!(cd_model.as_str(), "gemini-4-carbon");
    assert_eq!(cd_eff, Some(ReasoningEffort::High));
}

#[test]
fn native_tool_output_replay_keeps_a_stable_prefix_and_serves_the_omitted_middle() {
    let output = format!(
        "{}\nneedle in the middle\n{}",
        "head line\n".repeat(2000),
        "tail line\n".repeat(2000)
    );
    let old = CanonicalMessage {
        role: CanonicalRole::User,
        parts: vec![CanonicalPart::ToolResult {
            call_id: "c1".into(),
            output: output.clone(),
            is_error: false,
        }],
    };
    let limit = std::num::NonZeroUsize::new(16 * 1024).unwrap();
    let mut first = vec![old.clone()];
    let mut next = vec![
        old,
        CanonicalMessage {
            role: CanonicalRole::User,
            parts: vec![CanonicalPart::Text("continue".into())],
        },
    ];
    let spills = compact_native_tool_results(&mut first, limit);
    assert_eq!(compact_native_tool_results(&mut next, limit), spills);
    assert_eq!(first[0], next[0]);
    let CanonicalPart::ToolResult {
        output: excerpt, ..
    } = &first[0].parts[0]
    else {
        panic!("expected a tool result")
    };
    let (path, source) = spills.iter().next().unwrap();
    assert!(excerpt.len() <= limit.get() && excerpt.contains(path) && !excerpt.contains("needle"));
    let slice = crate::spill_store::SpillStore::read_slice_from(
        source.as_bytes(),
        path,
        1,
        0,
        10,
        Some("needle"),
    )
    .unwrap();
    assert!(slice.contains("needle in the middle"));
    assert_eq!(*source, output);
}

#[test]
fn classify_fallback_condition_maps_quota_and_rate_limit_and_rejects_others() {
    use liftgate_types::route::FallbackCondition;

    assert_eq!(
        classify_acp_fallback_condition(&AcpError::UpstreamQuotaExhausted {
            model: "gemini-4-carbon-high".to_owned(),
            detail: "quota exhausted".to_owned(),
        }),
        Some(FallbackCondition::QuotaExhausted)
    );
    assert_eq!(
        classify_acp_fallback_condition(&AcpError::UpstreamRateLimited {
            model: "gemini-4-carbon-high".to_owned(),
            detail: "429".to_owned(),
        }),
        Some(FallbackCondition::RateLimited)
    );
    assert_eq!(
        classify_acp_fallback_condition(&AcpError::ContextLengthExceeded {
            model: "gemini-4-carbon-high".to_owned(),
            detail: "too long".to_owned(),
        }),
        None
    );
    assert_eq!(classify_acp_fallback_condition(&AcpError::Cancelled), None);
    assert_eq!(
        classify_acp_fallback_condition(&AcpError::TransportClosed),
        None
    );

    // GatewayError::Acp & SharedAcp delegate to classify_acp_fallback_condition.
    assert_eq!(
        classify_fallback_condition(&GatewayError::Acp {
            source: AcpError::UpstreamQuotaExhausted {
                model: "m".to_owned(),
                detail: "d".to_owned(),
            },
        }),
        Some(FallbackCondition::QuotaExhausted)
    );
    assert_eq!(
        classify_fallback_condition(&GatewayError::SharedAcp {
            source: Arc::new(AcpError::UpstreamRateLimited {
                model: "m".to_owned(),
                detail: "d".to_owned(),
            }),
        }),
        Some(FallbackCondition::RateLimited)
    );

    // HTTP 402 and HTTP 429 with insufficient_quota map to QuotaExhausted.
    assert_eq!(
        classify_fallback_condition(&GatewayError::UpstreamProviderHttp {
            status: StatusCode::PAYMENT_REQUIRED,
            openai_type: "insufficient_quota",
            openai_code: "payment_required",
            anthropic_type: "billing_error",
            message: "billing".to_owned(),
        }),
        Some(FallbackCondition::QuotaExhausted)
    );
    assert_eq!(
        classify_fallback_condition(&GatewayError::UpstreamProviderHttp {
            status: StatusCode::TOO_MANY_REQUESTS,
            openai_type: "insufficient_quota",
            openai_code: "insufficient_quota",
            anthropic_type: "rate_limit_error",
            message: "quota".to_owned(),
        }),
        Some(FallbackCondition::QuotaExhausted)
    );

    // Plain HTTP 429 maps to RateLimited.
    assert_eq!(
        classify_fallback_condition(&GatewayError::UpstreamProviderHttp {
            status: StatusCode::TOO_MANY_REQUESTS,
            openai_type: "rate_limit_error",
            openai_code: "rate_limit_exceeded",
            anthropic_type: "rate_limit_error",
            message: "slow down".to_owned(),
        }),
        Some(FallbackCondition::RateLimited)
    );

    // Non-fallback HTTP and local gateway errors return None.
    for status in [
        StatusCode::BAD_REQUEST,
        StatusCode::UNAUTHORIZED,
        StatusCode::FORBIDDEN,
        StatusCode::INTERNAL_SERVER_ERROR,
        StatusCode::BAD_GATEWAY,
        StatusCode::SERVICE_UNAVAILABLE,
    ] {
        assert_eq!(
            classify_fallback_condition(&GatewayError::UpstreamProviderHttp {
                status,
                openai_type: "api_error",
                openai_code: "upstream_error",
                anthropic_type: "api_error",
                message: "err".to_owned(),
            }),
            None,
            "unexpected fallback classification for HTTP {status}"
        );
    }
    assert_eq!(
        classify_fallback_condition(&GatewayError::Unauthorized),
        None
    );
    assert_eq!(
        classify_fallback_condition(&GatewayError::NotFound {
            resource: "route:missing".to_owned(),
        }),
        None
    );
}
