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
