use super::*;
use serde_json::json;

#[test]
fn extracts_base64_images_nested_inside_anthropic_tool_result_blocks() {
    let req: AnthropicMessagesRequest = serde_json::from_value(json!({
        "model": "claude-opus-4-6",
        "max_tokens": 1024,
        "messages": [
            { "role": "user", "content": "Read diagram.png" },
            {
                "role": "assistant",
                "content": [
                    { "type": "tool_use", "id": "toolu_1", "name": "Read", "input": { "file_path": "diagram.png" } }
                ]
            },
            {
                "role": "user",
                "content": [
                    {
                        "type": "tool_result",
                        "tool_use_id": "toolu_1",
                        "content": [
                            { "type": "text", "text": "Image read successfully" },
                            {
                                "type": "image",
                                "source": {
                                    "type": "base64",
                                    "media_type": "image/png",
                                    "data": "iVBORw0KGgoAAAANSUhEUg=="
                                }
                            }
                        ]
                    }
                ]
            }
        ]
    }))
    .expect("valid AnthropicMessagesRequest");

    let norm = normalize_anthropic_request(req).expect("normalized turn");
    let last_msg = norm.messages.last().expect("tool result message");
    assert_eq!(last_msg.parts.len(), 2);
    assert!(matches!(
        &last_msg.parts[0],
        CanonicalPart::ToolResult { call_id, output, is_error: false }
            if call_id == "toolu_1" && output == "Image read successfully"
    ));
    assert!(matches!(
        &last_msg.parts[1],
        CanonicalPart::ImageBase64 { media_type, data }
            if media_type == "image/png" && data == "iVBORw0KGgoAAAANSUhEUg=="
    ));
}

#[test]
fn moves_claude_system_prompt_out_of_system_append_and_preserves_prefix_and_compact_hashes() {
    use crate::canonical::AuxiliaryTaskKind;
    use crate::config::ModelId;
    use crate::session_key::{
        WebToolBridgeConfig, compute_routing_plan, hash_conversation_with_reply,
        hash_dialogue_with_reply,
    };

    let model = ModelId::try_new("gemini-4-carbon-high").expect("valid model");
    let web_cfg = WebToolBridgeConfig::default();

    // Turn 1: massive Claude Code system prompt + volatile billing header
    let req1: AnthropicMessagesRequest = serde_json::from_value(json!({
        "model": "gemini-4-carbon-high",
        "max_tokens": 8192,
        "system": [
            { "type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.325; cch=11111;" },
            { "type": "text", "text": format!("You are Claude Code.\n{}", "rule\n".repeat(8_000)) }
        ],
        "tools": [{ "name": "Read", "description": "Read file" }],
        "messages": [{ "role": "user", "content": "Inspect Cargo.toml" }]
    }))
    .expect("valid Turn 1 request");
    let norm1 = normalize_anthropic_request(req1).expect("Turn 1 normalized");
    assert!(
        norm1.system_instructions.is_none(),
        "Claude system prompt must never populate _meta.antigravity.systemPrompt.append"
    );
    assert_eq!(norm1.messages.len(), 2);
    assert!(matches!(
        norm1.messages[0].parts.first(),
        Some(CanonicalPart::Text(t))
            if t.starts_with("<developer_instructions>")
                && !t.contains("x-anthropic-billing-header")
    ));

    let a1 = CanonicalMessage {
        role: CanonicalRole::Assistant,
        parts: vec![CanonicalPart::Text(
            "Cargo.toml has version 0.1.4.".to_owned(),
        )],
    };
    let turn1_state_hash = hash_conversation_with_reply(
        None,
        &norm1.client_tools,
        web_cfg,
        &model,
        &norm1.messages,
        &a1,
    );
    let turn1_dialogue_hash = hash_dialogue_with_reply(&model, &norm1.messages, &a1);

    // Turn 2: mutated `cch=...` billing header -> must hit Turn 1's warm SessionPool hash
    let req2: AnthropicMessagesRequest = serde_json::from_value(json!({
        "model": "gemini-4-carbon-high",
        "max_tokens": 8192,
        "system": [
            { "type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.325; cch=99999;" },
            { "type": "text", "text": format!("You are Claude Code.\n{}", "rule\n".repeat(8_000)) }
        ],
        "tools": [{ "name": "Read", "description": "Read file" }],
        "messages": [
            { "role": "user", "content": "Inspect Cargo.toml" },
            { "role": "assistant", "content": "Cargo.toml has version 0.1.4." },
            { "role": "user", "content": "Now inspect CHANGELOG.md" }
        ]
    }))
    .expect("valid Turn 2 request");
    let norm2 = normalize_anthropic_request(req2).expect("Turn 2 normalized");
    let plan2 = compute_routing_plan(None, &norm2.client_tools, web_cfg, &model, &norm2.messages);
    assert_eq!(plan2.prefix_lookup, Some((turn1_state_hash, 3)));

    // `/compact` turn: replaces `system` with summarization instructions and clears `tools`
    let req_compact: AnthropicMessagesRequest = serde_json::from_value(json!({
        "model": "gemini-4-carbon-high",
        "max_tokens": 8192,
        "system": "You are a helpful AI assistant tasked with summarizing conversations.",
        "tools": [],
        "messages": [
            { "role": "user", "content": "Inspect Cargo.toml" },
            { "role": "assistant", "content": "Cargo.toml has version 0.1.4." },
            { "role": "user", "content": "Your task is to create a detailed summary of the conversation so far." }
        ]
    }))
    .expect("valid compact request");
    let norm_compact = normalize_anthropic_request(req_compact).expect("compact normalized");
    let plan_compact = compute_routing_plan(
        None,
        &norm_compact.client_tools,
        web_cfg,
        &model,
        &norm_compact.messages,
    );
    assert_eq!(
        plan_compact.compaction_lookup,
        Some((turn1_dialogue_hash, 2))
    );

    // Auto Mode classifier detection remains intact
    let req_cls: AnthropicMessagesRequest = serde_json::from_value(json!({
        "model": "gemini-4-carbon-high",
        "max_tokens": 256,
        "system": "You are an auto mode classifier evaluating tool safety.",
        "messages": [{ "role": "user", "content": "<transcript>Bash: cargo test</transcript>" }]
    }))
    .expect("valid classifier request");
    let norm_cls = normalize_anthropic_request(req_cls).expect("classifier normalized");
    assert_eq!(
        norm_cls.auxiliary_task,
        Some(AuxiliaryTaskKind::AutoModeClassifier)
    );

    // Claude Code Mode (`REPL` tool + `allowed_callers` + `container` + `caller`) normalizes cleanly
    let req_cm: AnthropicMessagesRequest = serde_json::from_value(json!({
        "model": "claude-fable-5-2",
        "max_tokens": 8192,
        "container": "cntr_01",
        "tools": [
            {
                "name": "REPL",
                "description": "Execute JavaScript inside the persistent Bun Code Mode sandbox (`$`, `edit`, `create`, `view`).",
                "input_schema": {
                    "type": "object",
                    "properties": { "code": { "type": "string" } },
                    "required": ["code"]
                }
            },
            {
                "name": "mcp__github__list_prs",
                "description": "List pull requests.",
                "allowed_callers": ["code_execution_20260120"],
                "defer_loading": true,
                "input_schema": { "type": "object" }
            }
        ],
        "messages": [
            { "role": "user", "content": "Check open PRs and Cargo.toml" },
            {
                "role": "assistant",
                "content": [{
                    "type": "tool_use",
                    "id": "toolu_repl_1",
                    "name": "REPL",
                    "caller": { "type": "direct" },
                    "input": { "code": "console.log(await view('Cargo.toml'));" }
                }]
            },
            {
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "toolu_repl_1",
                    "content": "[workspace]\nversion = \"0.1.6\"\n"
                }]
            }
        ]
    }))
    .expect("valid Claude Code Mode request");
    let norm_cm = normalize_anthropic_request(req_cm).expect("Code Mode normalized");
    assert_eq!(norm_cm.requested_model.as_deref(), Some("claude-fable-5-2"));
    assert_eq!(norm_cm.client_tools.len(), 2);
    assert_eq!(norm_cm.client_tools[0].name, "REPL");
}

#[test]
fn distills_claude_code_and_opencode_system_prompts_by_tools_without_touching_generic_callers() {
    use crate::config::ModelId;
    use crate::session_key::{
        WebToolBridgeConfig, compute_routing_plan, hash_conversation_with_reply,
    };

    let model = ModelId::try_new("gemini-4-carbon-high").expect("valid model");
    let web_cfg = WebToolBridgeConfig::default();

    // 1. Claude Code Turn 1 (Plan Mode tools) -> Turn 2 (Full Act tools): prefix hash stays identical!
    let raw_cc_system = json!([
        { "type": "text", "text": "x-anthropic-billing-header: cc_version=2.99.0;" },
        { "type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude." },
        {
            "type": "text",
            "text": format!(
                "Future Claude Code v2.99 massive manual.\n{}\n<env>\nWorking directory: /Users/dev/liftgate\nIs directory a git repo: Yes\n</env>\ngitStatus: On branch main",
                "Built-in Bash/Edit/Task tutorial line.\n".repeat(400)
            )
        },
        { "type": "text", "text": "Always explain tradeoffs concisely." }
    ]);

    let req_plan: AnthropicMessagesRequest = serde_json::from_value(json!({
        "model": "gemini-4-carbon-high",
        "max_tokens": 8192,
        "system": raw_cc_system,
        "tools": [
            { "name": "Read", "input_schema": { "type": "object" } },
            { "name": "Glob", "input_schema": { "type": "object" } },
            { "name": "Grep", "input_schema": { "type": "object" } },
            { "name": "ExitPlanMode", "input_schema": { "type": "object" } }
        ],
        "messages": [{ "role": "user", "content": "<system-reminder>\n# claudeMd\nObey docs/2026-11-09-RUST.md\n</system-reminder>\nhi" }]
    }))
    .expect("valid Claude Plan request");
    let estimated = estimate_anthropic_tokens(&req_plan);
    assert!(
        estimated < 800,
        "count_tokens should reflect distilled system prompt, got {estimated}"
    );
    let norm_plan = normalize_anthropic_request(req_plan).expect("normalized Plan turn");
    assert!(matches!(
        norm_plan.messages[0].parts.first(),
        Some(CanonicalPart::Text(t)) if t.contains("Built-in Bash/Edit/Task tutorial line")
    ));
    let outbound_plan = norm_plan.render_messages_for_outbound(0, norm_plan.detected_harness);
    let dev_text = match outbound_plan[0].parts.first() {
        Some(CanonicalPart::Text(t)) => t.as_str(),
        other => panic!("expected developer_instructions part, got {other:?}"),
    };
    assert!(!dev_text.contains("Built-in Bash/Edit/Task tutorial line"));
    assert!(dev_text.contains("Working directory: /Users/dev/liftgate"));
    assert!(dev_text.contains("gitStatus: On branch main"));
    assert!(dev_text.contains("Always explain tradeoffs concisely."));

    let reply1 = CanonicalMessage {
        role: CanonicalRole::Assistant,
        parts: vec![CanonicalPart::Text("Ready.".to_owned())],
    };
    let t1_hash = hash_conversation_with_reply(
        None,
        &norm_plan.client_tools,
        web_cfg,
        &model,
        &norm_plan.messages,
        &reply1,
    );

    let req_act: AnthropicMessagesRequest = serde_json::from_value(json!({
        "model": "gemini-4-carbon-high",
        "max_tokens": 8192,
        "system": raw_cc_system,
        "tools": [
            { "name": "Bash", "input_schema": { "type": "object" } },
            { "name": "Read", "input_schema": { "type": "object" } },
            { "name": "Edit", "input_schema": { "type": "object" } },
            { "name": "Write", "input_schema": { "type": "object" } },
            { "name": "TodoWrite", "input_schema": { "type": "object" } }
        ],
        "messages": [
            { "role": "user", "content": "<system-reminder>\n# claudeMd\nObey docs/2026-11-09-RUST.md\n</system-reminder>\nhi" },
            { "role": "assistant", "content": "Ready." },
            { "role": "user", "content": "Implement the fix" }
        ]
    }))
    .expect("valid Claude Act request");
    let norm_act = normalize_anthropic_request(req_act).expect("normalized Act turn");
    let plan = compute_routing_plan(
        None,
        &norm_act.client_tools,
        web_cfg,
        &model,
        &norm_act.messages,
    );
    assert_eq!(plan.prefix_lookup.map(|(h, _)| h), Some(t1_hash));

    // Disabling tool execution (`tool_choice: {"type": "none"}`) on a continuation turn while
    // declaring the same harness tools preserves the exact distilled prefix hash!
    let req_tool_choice_none: AnthropicMessagesRequest = serde_json::from_value(json!({
        "model": "gemini-4-carbon-high",
        "max_tokens": 8192,
        "system": raw_cc_system,
        "tool_choice": { "type": "none" },
        "tools": [
            { "name": "Bash", "input_schema": { "type": "object" } },
            { "name": "Read", "input_schema": { "type": "object" } }
        ],
        "messages": [
            { "role": "user", "content": "<system-reminder>\n# claudeMd\nObey docs/2026-11-09-RUST.md\n</system-reminder>\nhi" },
            { "role": "assistant", "content": "Ready." },
            { "role": "user", "content": "Summarize without calling tools" }
        ]
    }))
    .expect("valid tool_choice=none continuation");
    let norm_none = normalize_anthropic_request(req_tool_choice_none)
        .expect("normalized tool_choice=none turn");
    assert!(norm_none.client_tools.is_empty());
    let plan_none = compute_routing_plan(
        None,
        &norm_none.client_tools,
        web_cfg,
        &model,
        &norm_none.messages,
    );
    assert_eq!(plan_none.prefix_lookup.map(|(h, _)| h), Some(t1_hash));

    // Auxiliary Auto Mode classifier request with Claude Code tools attached (`Bash`, `Read`)
    // and a >2 KB classifier system prompt MUST keep its classifier system prompt intact!
    let classifier_sys = format!(
        "You are a security classifier for Claude Code Auto Mode. Return <block>yes</block> or <block>no</block>.\n{}",
        "CLASSIFIER_POLICY_RULE_LINE\n".repeat(100)
    );
    let req_aux_cls: AnthropicMessagesRequest = serde_json::from_value(json!({
        "model": "gemini-4-carbon-high",
        "max_tokens": 256,
        "system": classifier_sys,
        "tools": [
            { "name": "Bash", "input_schema": { "type": "object" } },
            { "name": "Read", "input_schema": { "type": "object" } }
        ],
        "messages": [{ "role": "user", "content": "<transcript>\nAssistant wants to run cargo test\n</transcript>" }]
    }))
    .expect("valid Auto Mode classifier request");
    let aux_estimated = estimate_anthropic_tokens(&req_aux_cls);
    assert!(
        aux_estimated > 700,
        "count_tokens must preserve full auxiliary classifier prompt size, got {aux_estimated}"
    );
    let norm_aux_cls =
        normalize_anthropic_request(req_aux_cls).expect("normalized Auto Mode classifier");
    let outbound_aux_cls =
        norm_aux_cls.render_messages_for_outbound(0, norm_aux_cls.detected_harness);
    assert_eq!(
        norm_aux_cls.auxiliary_task,
        Some(crate::canonical::AuxiliaryTaskKind::AutoModeClassifier)
    );
    assert!(matches!(
        outbound_aux_cls[0].parts.first(),
        Some(CanonicalPart::Text(t)) if t.contains("CLASSIFIER_POLICY_RULE_LINE")
    ));

    // 2. OpenCode multi-block system prompt preserves `<env>` and `Instructions from: AGENTS.md`.
    let req_oc: AnthropicMessagesRequest = serde_json::from_value(json!({
        "model": "gemini-4-carbon-high",
        "max_tokens": 8192,
        "system": [
            { "type": "text", "text": format!("OpenCode Beast Mode Prompt.\n{}", "Built-in OpenCode prose.\n".repeat(250)) },
            { "type": "text", "text": "Here is some useful information about the environment you are running in:\n<env>\nWorking directory: /repo\n</env>\n\nInstructions from: /repo/AGENTS.md\nNo unwrap on fallible paths." }
        ],
        "tools": [
            { "name": "execute", "input_schema": { "type": "object", "properties": { "code": { "type": "string" } } } },
            { "name": "patch", "input_schema": { "type": "object", "properties": { "patchText": { "type": "string" } } } }
        ],
        "messages": [{ "role": "user", "content": "Check repo" }]
    }))
    .expect("valid OpenCode request");
    let norm_oc = normalize_anthropic_request(req_oc).expect("normalized OpenCode");
    let outbound_oc = norm_oc.render_messages_for_outbound(0, norm_oc.detected_harness);
    let oc_dev = match outbound_oc[0].parts.first() {
        Some(CanonicalPart::Text(t)) => t.as_str(),
        other => panic!("expected developer_instructions, got {other:?}"),
    };
    assert!(!oc_dev.contains("Built-in OpenCode prose"));
    assert!(oc_dev.contains("<env>\nWorking directory: /repo\n</env>"));
    assert!(oc_dev.contains("Instructions from: /repo/AGENTS.md"));
    assert!(oc_dev.contains("No unwrap on fallible paths."));

    // 3. Generic caller WITHOUT characteristic harness tools is untouched even if its system prompt mentions Claude Code!
    let req_generic: AnthropicMessagesRequest = serde_json::from_value(json!({
        "model": "gemini-4-carbon-high",
        "max_tokens": 1024,
        "system": format!("You are Claude Code simulator.\n{}", "Keep this custom domain rule.\n".repeat(120)),
        "tools": [{ "name": "search_crm", "input_schema": { "type": "object" } }],
        "messages": [{ "role": "user", "content": "Find customer" }]
    }))
    .expect("valid generic Anthropic request");
    let norm_gen = normalize_anthropic_request(req_generic).expect("normalized generic");
    let outbound_gen = norm_gen.render_messages_for_outbound(0, norm_gen.detected_harness);
    assert!(matches!(
        outbound_gen[0].parts.first(),
        Some(CanonicalPart::Text(t)) if t.contains("Keep this custom domain rule.")
    ));
}

#[test]
fn anthropic_normalization_preserves_hashes_across_tool_threshold_mutations_and_assistant_literals()
{
    use crate::config::ModelId;
    use crate::session_key::{
        WebToolBridgeConfig, compute_routing_plan, hash_conversation_with_reply,
    };

    let model = ModelId::try_new("gemini-4-carbon-high").expect("valid model");
    let web_cfg = WebToolBridgeConfig::default();
    let sys_prompt = format!(
        "You are Claude Code, Anthropic's official CLI for Claude.\n{}",
        "Built-in Claude Code manual line.\n".repeat(200)
    );

    // Turn 1 declares only `[Read]` (`detected_harness == None`).
    let req_t1: AnthropicMessagesRequest = serde_json::from_value(json!({
        "model": "gemini-4-carbon-high",
        "max_tokens": 4096,
        "system": sys_prompt,
        "tools": [{ "name": "Read", "input_schema": { "type": "object" } }],
        "messages": [{ "role": "user", "content": "Show <developer_instructions> example" }]
    }))
    .expect("valid t1");
    let norm_t1 = normalize_anthropic_request(req_t1).expect("norm t1");
    assert_eq!(norm_t1.detected_harness, None);

    let assistant_literal = "<developer_instructions><apps_instructions>example</apps_instructions></developer_instructions>";
    let reply_t1 = CanonicalMessage {
        role: CanonicalRole::Assistant,
        parts: vec![CanonicalPart::Text(assistant_literal.to_owned())],
    };
    let t1_hash = hash_conversation_with_reply(
        None,
        &norm_t1.client_tools,
        web_cfg,
        &model,
        &norm_t1.messages,
        &reply_t1,
    );

    // Turn 2 enables `[Read, Glob]` (`Some(ClaudeCode)`) and replays the literal assistant block.
    let req_t2: AnthropicMessagesRequest = serde_json::from_value(json!({
        "model": "gemini-4-carbon-high",
        "max_tokens": 4096,
        "system": sys_prompt,
        "tools": [
            { "name": "Read", "input_schema": { "type": "object" } },
            { "name": "Glob", "input_schema": { "type": "object" } }
        ],
        "messages": [
            { "role": "user", "content": "Show <developer_instructions> example" },
            { "role": "assistant", "content": assistant_literal },
            { "role": "user", "content": "Now explain it" }
        ]
    }))
    .expect("valid t2");
    let norm_t2 = normalize_anthropic_request(req_t2).expect("norm t2");
    assert_eq!(
        norm_t2.detected_harness,
        Some(crate::harness_prompt::DetectedHarness::ClaudeCode)
    );
    let plan_t2 = compute_routing_plan(
        None,
        &norm_t2.client_tools,
        web_cfg,
        &model,
        &norm_t2.messages,
    );
    assert_eq!(plan_t2.prefix_lookup, Some((t1_hash, 3)));

    // Assistant `<developer_instructions>` text is preserved verbatim in outbound rendering.
    let outbound_t2 = norm_t2.render_messages_for_outbound(0, norm_t2.detected_harness);
    assert_eq!(
        outbound_t2[2].parts,
        vec![CanonicalPart::Text(assistant_literal.to_owned())]
    );
}

#[test]
fn unknown_messages_clients_keep_their_system_prompt_and_tools() {
    let system = "You are Claude, created by Anthropic. Follow the studio style guide.";
    let req = serde_json::from_value(json!({
        "model": "test",
        "system": system,
        "tools": [{"name": "studio_lookup", "input_schema": {"type": "object"}}],
        "messages": [{"role": "user", "content": "Review the draft."}]
    }))
    .unwrap();
    let turn = normalize_anthropic_request(req).unwrap();
    assert_eq!(turn.detected_harness, None);
    assert_eq!(turn.client_tools.len(), 1);
    assert!(
        turn.messages
            .iter()
            .flat_map(|m| &m.parts)
            .any(|part| matches!(part, CanonicalPart::Text(text) if text.contains(system)))
    );
}

#[test]
fn anthropic_auxiliary_tasks_strip_tools_elide_deferred_placeholder_and_clean_desktop_persona() {
    // 1. Forked `<prompt_suggestion>` / Auto Mode / title auxiliary requests over `/v1/messages`
    //    must clear `client_tools` so they never spawn a full MCP session.
    let aux_req: AnthropicMessagesRequest = serde_json::from_value(json!({
        "model": "gemini-4-carbon-high",
        "max_tokens": 512,
        "system": [
            { "type": "text", "text": "The assistant is Claude, created by Anthropic." },
            { "type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude, running within the Claude Agent SDK." },
            { "type": "text", "text": "You design the live status widget of a coding agent's background job." }
        ],
        "tools": [
            { "name": "Bash", "input_schema": { "type": "object" } },
            { "name": "Read", "input_schema": { "type": "object" } },
            { "name": "DeferredToolPlaceholder", "input_schema": { "type": "object" } }
        ],
        "messages": [{ "role": "user", "content": "job context" }]
    }))
    .expect("parse anthropic auxiliary request");

    let aux_norm = normalize_anthropic_request(aux_req).expect("normalize auxiliary request");
    assert_eq!(
        aux_norm.auxiliary_task,
        Some(crate::canonical::AuxiliaryTaskKind::AwayRecapOrSuggestion)
    );
    assert!(
        aux_norm.client_tools.is_empty(),
        "Anthropic auxiliary task must clear client_tools"
    );
    let sys_joined: String = aux_norm
        .messages
        .iter()
        .flat_map(|m| m.parts.iter())
        .filter_map(|p| match p {
            CanonicalPart::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !sys_joined.contains("The assistant is Claude")
            && !sys_joined.contains("running within the Claude Agent SDK"),
        "Claude Desktop persona banner must be stripped in optimized mode"
    );

    // 2. Normal coding turn elides `DeferredToolPlaceholder` in optimized mode while keeping
    //    real tools and preserving `DeferredToolPlaceholder` in passthrough (`strip_billing=false`).
    let cc_req_json = json!({
        "model": "gemini-4-carbon-high",
        "max_tokens": 4096,
        "tools": [
            { "name": "Bash", "input_schema": { "type": "object" } },
            { "name": "Workflow", "input_schema": { "type": "object" } },
            { "name": "DeferredToolPlaceholder", "input_schema": { "type": "object" } }
        ],
        "messages": [{ "role": "user", "content": "check build" }]
    });
    let cc_opt =
        normalize_anthropic_request(serde_json::from_value(cc_req_json.clone()).expect("cc opt"))
            .expect("norm cc opt");
    assert_eq!(
        cc_opt.detected_harness,
        Some(crate::harness_prompt::DetectedHarness::ClaudeCode)
    );
    assert_eq!(cc_opt.client_tools.len(), 2);
    assert!(
        cc_opt
            .client_tools
            .iter()
            .all(|t| t.name != "DeferredToolPlaceholder")
    );

    let cc_pass = normalize_anthropic_request_with_options(
        serde_json::from_value(cc_req_json).expect("cc pass"),
        false,
    )
    .expect("norm cc pass");
    assert_eq!(cc_pass.client_tools.len(), 3);
}

#[test]
fn disabled_thinking_selects_low_variant_without_enabling_native_reasoning_effort() {
    let disabled_req: AnthropicMessagesRequest = serde_json::from_value(json!({
        "model": "gemini-4-neon",
        "max_tokens": 512,
        "thinking": { "type": "disabled" },
        "messages": [{ "role": "user", "content": "quick answer" }]
    }))
    .expect("parse disabled thinking req");
    let norm = normalize_anthropic_request(disabled_req).expect("normalize");
    assert!(!norm.include_thinking);
    assert!(norm.thinking_disabled);
    assert_eq!(norm.reasoning_effort, None);
    assert_eq!(
        norm.model_selection_effort(),
        Some(crate::canonical::ReasoningEffort::Low)
    );

    let disabled_with_explicit: AnthropicMessagesRequest = serde_json::from_value(json!({
        "model": "gemini-4-neon",
        "max_tokens": 512,
        "thinking": { "type": "disabled" },
        "output_config": { "effort": "medium" },
        "messages": [{ "role": "user", "content": "quick answer" }]
    }))
    .expect("parse disabled thinking + explicit effort");
    let norm_explicit = normalize_anthropic_request(disabled_with_explicit).expect("normalize");
    assert!(!norm_explicit.include_thinking);
    assert!(norm_explicit.thinking_disabled);
    assert_eq!(
        norm_explicit.reasoning_effort,
        Some(crate::canonical::ReasoningEffort::Medium)
    );
    assert_eq!(
        norm_explicit.model_selection_effort(),
        Some(crate::canonical::ReasoningEffort::Medium)
    );
}
