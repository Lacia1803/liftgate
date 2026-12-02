use super::*;

#[test]
fn media_retention_defaults_keep_the_saved_mode() {
    let legacy_opt: OptimizationPolicy = serde_json::from_str("{}").unwrap();
    assert!(legacy_opt.media_retention);
    assert_eq!(legacy_opt.mode(), OptimizationMode::Optimized);
    let legacy_pass: OptimizationPolicy = serde_json::from_str(
        r#"{"prompt_distillation":false,"tool_virtualization":false,"code_mode_enhancements":false,"strip_billing_noise":false,"spill_truncation":false}"#,
    )
    .unwrap();
    assert!(!legacy_pass.media_retention);
    assert_eq!(legacy_pass.mode(), OptimizationMode::Passthrough);
    let off: OptimizationPolicy = serde_json::from_str(r#"{"media_retention":false}"#).unwrap();
    assert_eq!(off.mode(), OptimizationMode::Custom);
    let round: OptimizationPolicy =
        serde_json::from_value(serde_json::to_value(&off).unwrap()).unwrap();
    assert_eq!(round, off);
}

#[test]
fn codex_exec_bridge_rules_make_code_mode_the_default() {
    let codex = Some(McpOrchestratorContract::CodexExec {
        mcp_name: "exec",
        has_apply_patch: true,
        has_update_plan: true,
    });
    let caps = ProviderCapabilities::for_driver(ProviderDriverKind::AnthropicMessages);
    let native = build_native_api_bridge_rules(&caps, codex, &[], false).unwrap_or_default();
    assert!(native.contains("Codex Code Mode (`exec`) is the default for workspace work"));
    assert!(native.contains("Call top-level `exec_command` only for a single command"));
    assert!(
        !native.contains("Native parallel tool calls are supported"),
        "parallel direct calls compete with Code Mode batching: {native}"
    );

    let app_server = build_codex_app_server_bridge_rules(&caps, codex, &[], false);
    assert!(app_server.contains("is the default for workspace work"));
    assert!(
        !app_server.contains("tool calls in parallel"),
        "parallel direct calls compete with Code Mode batching: {app_server}"
    );

    let grok = build_grok_acp_bridge_rules("lg", codex, &[], false);
    assert!(grok.contains("Codex Code Mode (`lg__exec` via `use_tool`) is the default"));
    assert!(!grok.contains("Native parallel tool calls are supported"));

    // Harnesses without Code Mode keep the native parallel-call hint.
    let claude = build_native_api_bridge_rules(
        &caps,
        Some(McpOrchestratorContract::ClaudeBashFirst {
            bash_mcp_name: "Bash",
            file_tools: crate::session_key::ClaudeFileTools {
                grep: true,
                glob: true,
                multi_edit: false,
            },
        }),
        &[],
        false,
    )
    .unwrap_or_default();
    assert!(claude.contains("Native parallel tool calls are supported"));
    assert!(claude.contains("independent file `Read`/`Grep`/`Glob` calls in parallel"));

    // Claude Code 2.1.3xx declares no `Grep`/`Glob`: the rules must not name them.
    let bash_only = Some(McpOrchestratorContract::ClaudeBashFirst {
        bash_mcp_name: "Bash",
        file_tools: crate::session_key::ClaudeFileTools::default(),
    });
    let native = build_native_api_bridge_rules(&caps, bash_only, &[], false).unwrap_or_default();
    assert!(native.contains("put searches and dependent shell checks in one `Bash` command"));
    assert!(native.contains("independent file `Read` calls in parallel"));
    assert!(
        !native.contains("Grep") && !native.contains("Glob"),
        "{native}"
    );
    let grok = build_grok_acp_bridge_rules("lg", bash_only, &[], false);
    assert!(grok.contains("one `lg__Bash` command"));
    assert!(!grok.contains("Grep") && !grok.contains("Glob"), "{grok}");

    // Claude Code Mode `REPL` batches workspace calls like Codex `exec`.
    let repl = Some(McpOrchestratorContract::ClaudeCodeRepl { mcp_name: "REPL" });
    let native = build_native_api_bridge_rules(&caps, repl, &[], false).unwrap_or_default();
    assert!(native.contains("Claude Code Mode (`REPL`) is the default for workspace work"));
    assert!(!native.contains("Native parallel tool calls are supported"));
    let grok = build_grok_acp_bridge_rules("lg", repl, &[], false);
    assert!(grok.contains("Claude Code Mode (`lg__REPL` via `use_tool`) is the default"));
    assert!(!grok.contains("Native parallel tool calls are supported"));
}

#[test]
fn opencode_and_omp_code_mode_rules_make_the_orchestrator_the_default() {
    let caps = ProviderCapabilities::for_driver(ProviderDriverKind::AnthropicMessages);
    let omp = Some(McpOrchestratorContract::OmpPolyglotEval {
        mcp_name: "eval",
        elided_subordinate_tools: true,
    });
    let opencode_full = Some(McpOrchestratorContract::OpenCodeExecute {
        mcp_name: "execute",
        full_code_mode: true,
    });
    for (contract, needle) in [
        (omp, "OMP Polyglot Code Mode (`eval`) is the default"),
        (
            opencode_full,
            "OpenCode Code Mode (`execute`) is the default",
        ),
    ] {
        let native = build_native_api_bridge_rules(&caps, contract, &[], false).unwrap_or_default();
        assert!(native.contains(needle), "{native}");
        assert!(!native.contains("Native parallel tool calls are supported"));
        let app_server = build_codex_app_server_bridge_rules(&caps, contract, &[], false);
        assert!(
            !app_server.contains("tool calls in parallel"),
            "{app_server}"
        );
        let grok = build_grok_acp_bridge_rules("lg", contract, &[], false);
        assert!(grok.contains("is the default for workspace work"), "{grok}");
        assert!(!grok.contains("Native parallel tool calls are supported"));
    }

    // Catalog-only OpenCode `execute` cannot reach shell/read tools, so direct parallel
    // calls stay the batching strategy.
    let catalog_only = Some(McpOrchestratorContract::OpenCodeExecute {
        mcp_name: "execute",
        full_code_mode: false,
    });
    let native = build_native_api_bridge_rules(&caps, catalog_only, &[], false).unwrap_or_default();
    assert!(native.contains("Native parallel tool calls are supported"));
}

#[test]
fn harness_limits_cap_long_context_models_at_500k() {
    assert_eq!(
        harness_context_limits(1_048_576, 890_000, None, None),
        (500_000, 425_000)
    );
    assert_eq!(
        harness_context_limits(1_000_000, 850_000, None, None),
        (500_000, 425_000)
    );
    // Smaller windows pass through with their public compact limit.
    assert_eq!(
        harness_context_limits(400_000, 272_000, None, None),
        (400_000, 272_000)
    );
    assert_eq!(
        harness_context_limits(200_000, 0, None, None),
        (200_000, 170_000)
    );
}

#[test]
fn harness_limit_overrides_are_clamped() {
    // Window override derives an 85% compact limit and never exceeds the public window.
    assert_eq!(
        harness_context_limits(1_048_576, 890_000, Some(800_000), None),
        (800_000, 680_000)
    );
    assert_eq!(
        harness_context_limits(400_000, 272_000, Some(900_000), None),
        (400_000, 340_000)
    );
    // Compact override is clamped to the window; zero overrides are ignored.
    assert_eq!(
        harness_context_limits(1_048_576, 890_000, None, Some(600_000)),
        (500_000, 500_000)
    );
    assert_eq!(
        harness_context_limits(1_048_576, 890_000, Some(0), Some(0)),
        (500_000, 425_000)
    );
}

#[test]
fn model_context_limits_prefer_catalog_entries() {
    let gemini = ProviderProfileConfig::builtin(
        ProviderId::try_new("gemini").unwrap(),
        ProviderDriverKind::GoogleGemini,
    );
    let mut catalog = gemini.effective_models();
    let id = catalog[0].id.clone();
    let limits = ModelContextLimits::for_model(&id, ProviderDriverKind::GoogleGemini, &catalog);
    assert_eq!(limits.context_window, catalog[0].context_window_tokens);
    assert_eq!(limits.harness_context_window, 500_000);
    catalog[0].harness_context_window_tokens = Some(700_000);
    let limits = ModelContextLimits::for_model(
        &id.to_ascii_uppercase(),
        ProviderDriverKind::GoogleGemini,
        &catalog,
    );
    assert_eq!(
        (
            limits.harness_context_window,
            limits.harness_auto_compact_token_limit
        ),
        (700_000, 595_000)
    );
    // Unknown model: curated driver limits.
    let unknown =
        ModelContextLimits::for_model("gpt-4.1", ProviderDriverKind::OpenAiResponses, &[]);
    assert_eq!(
        (unknown.context_window, unknown.harness_context_window),
        (1_047_576, 500_000)
    );
}

#[test]
fn public_context_windows_follow_provider_docs() {
    let window = |id: &str, driver| context_limits_for_driver(id, driver).0;
    let oai = ProviderDriverKind::OpenAiResponses;
    for id in [
        "gpt-6-luna",
        "gpt-6.2-sol",
        "gpt-5.6-sol",
        "gpt-5.5",
        "gpt-5.4",
        "gpt-5.4-pro",
    ] {
        assert_eq!(window(id, oai), 1_050_000, "{id}");
    }
    for id in [
        "gpt-5.4-mini",
        "gpt-5.4-nano",
        "gpt-5.6-cyber",
        "gpt-5.3-codex",
        "gpt-5",
    ] {
        assert_eq!(window(id, oai), 400_000, "{id}");
    }
    assert_eq!(window("gpt-4.1-mini", oai), 1_047_576);
    assert_eq!(window("gpt-4o", oai), 128_000);
    assert_eq!(window("o3", oai), 200_000);
    assert_eq!(window("o1", oai), 200_000);

    let ant = ProviderDriverKind::AnthropicMessages;
    for id in [
        "claude-opus-4-6",
        "claude-opus-4-7",
        "claude-opus-4-8-thinking",
        "claude-sonnet-4-6",
        "claude-opus-5.5-high",
        "claude-fable-5",
        "claude-mythos-preview",
    ] {
        assert_eq!(window(id, ant), 1_000_000, "{id}");
    }
    for id in [
        "claude-haiku-4-5-20251001",
        "claude-opus-4-5-20251101-thinking",
        "claude-sonnet-4-5-20250929",
        "claude-sonnet-4",
        "claude-3-5-sonnet-20241022",
        "glm-5",
    ] {
        assert_eq!(window(id, ant), 200_000, "{id}");
    }
    assert_eq!(window("gpt-5.6-sol", ant), 1_050_000);

    let grok = ProviderDriverKind::GrokAcp;
    assert_eq!(window("grok-4.20-0309-reasoning", grok), 1_000_000);
    assert_eq!(window("grok-4.5", grok), 500_000);
}

#[test]
fn provider_id_validates_and_normalizes_aliases() {
    assert_eq!(
        ProviderId::try_new("antigravity").unwrap(),
        ProviderId::agy()
    );
    assert_eq!(
        ProviderId::try_new("OpenAI-Platform").unwrap(),
        ProviderId::openai()
    );
    assert_eq!(
        ProviderId::try_new("claude-api").unwrap(),
        ProviderId::anthropic()
    );
    assert_eq!(ProviderId::try_new("google").unwrap(), ProviderId::gemini());
    assert_eq!(
        ProviderId::try_new("my-openrouter_1").unwrap().as_str(),
        "my-openrouter_1"
    );
    assert!(ProviderId::try_new("").is_err());
    assert!(ProviderId::try_new("-bad").is_err());
    assert!(ProviderId::try_new("summarize repo").is_err());
}

#[test]
fn capabilities_differentiate_stateful_agy_from_stateless_native_apis() {
    let agy = ProviderCapabilities::for_driver(ProviderDriverKind::AgyAcp);
    assert_eq!(agy.family, ProviderFamily::StatefulSession);
    assert!(agy.single_turn_input_limit_bytes.is_some());
    assert!(agy.tool_result_spill_limit_bytes.is_some());
    assert_eq!(agy.tool_wire_mode, ToolWireMode::AcpLoopbackMcp);

    let oai = ProviderCapabilities::for_driver(ProviderDriverKind::OpenAiResponses);
    assert_eq!(oai.family, ProviderFamily::StatelessHttp);
    assert!(oai.single_turn_input_limit_bytes.is_none());
    assert!(oai.tool_result_spill_limit_bytes.is_none());
    assert_eq!(oai.tool_wire_mode, ToolWireMode::NativeApiTools);
    assert!(oai.supports_custom_freeform_tools);
    assert!(oai.is_isomorphic_ingress(TaskProtocol::OpenaiResponses));
    assert!(!oai.is_isomorphic_ingress(TaskProtocol::AnthropicMessages));

    let anth = ProviderCapabilities::for_driver(ProviderDriverKind::AnthropicMessages);
    assert_eq!(
        anth.cache_semantics,
        PromptCacheSemantics::ExplicitBreakpoints
    );
    assert!(anth.is_isomorphic_ingress(TaskProtocol::AnthropicMessages));
}

#[test]
fn route_spec_parses_provider_and_optional_optimization_mode() {
    let (id, opt) = parse_route_provider_spec("openai@passthrough").unwrap();
    assert_eq!(id, ProviderId::openai());
    assert_eq!(opt.unwrap().mode(), OptimizationMode::Passthrough);

    let (id2, opt2) = parse_route_provider_spec("anthropic").unwrap();
    assert_eq!(id2, ProviderId::anthropic());
    assert!(opt2.is_none());

    let opt_only = ProviderRouteSpec::parse("@passthrough").unwrap();
    assert_eq!(opt_only.provider, None);
    assert_eq!(
        opt_only.optimization.as_ref().map(OptimizationPolicy::mode),
        Some(OptimizationMode::Passthrough)
    );
    assert_eq!(opt_only.to_route_segment(), "@passthrough");
    assert!(parse_route_provider_spec("@passthrough").is_none());
    assert!(ProviderRouteSpec::parse("@").is_none());
    assert!(ProviderRouteSpec::parse("openai@turbo").is_none());
    assert_eq!(
        ProviderRouteSpec::parse("Claude@raw")
            .unwrap()
            .to_route_segment(),
        "anthropic@passthrough"
    );
}

#[test]
fn driver_and_wire_protocol_serialize_with_canonical_slugs() {
    for driver in ProviderDriverKind::ALL {
        let json = serde_json::to_value(driver).unwrap();
        assert_eq!(json.as_str(), Some(driver.as_str()));
        assert_eq!(
            serde_json::to_value(driver.wire_protocol())
                .unwrap()
                .as_str(),
            Some(driver.wire_protocol().as_str())
        );
    }
    let legacy: ProviderDriverKind =
        serde_json::from_value(serde_json::json!("open_ai_responses")).unwrap();
    assert_eq!(legacy, ProviderDriverKind::OpenAiResponses);
}

#[test]
fn merged_models_keep_only_live_ids_with_curated_metadata() {
    let entry = |id: &str, win: u64| ProviderModelEntry {
        id: id.to_owned(),
        display_name: id.to_owned(),
        context_window_tokens: win,
        auto_compact_token_limit: win,
        max_output_tokens: 32_000,
        supports_reasoning: true,
        supports_vision: true,
        harness_context_window_tokens: None,
        harness_auto_compact_token_limit: None,
    };
    let mut kiro = ProviderProfileConfig::builtin(
        ProviderId::try_new("kiro").unwrap(),
        ProviderDriverKind::AnthropicMessages,
    );
    kiro.default_model = ModelId::try_new("claude-opus-5-5").unwrap();
    let live = vec![
        entry("qwen3-coder-next", 1),
        entry("claude-opus-5-5", 2),
        entry("claude-opus-4-6", 3),
    ];
    let merged = kiro.merged_models(Some(&live));
    let ids: Vec<&str> = merged.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["claude-opus-5-5", "claude-opus-4-6", "qwen3-coder-next"]
    );
    // Curated metadata wins for known ids; unknown ids keep the discovered entry.
    assert_eq!(merged[0].display_name, "Claude Opus 5.5");
    assert_eq!(merged[2].context_window_tokens, 1);
    // Curated ids the endpoint does not serve (e.g. claude-haiku-5-5) are dropped.
    assert!(!ids.contains(&"claude-haiku-5-5"));
    // No discovery: curated catalog.
    assert_eq!(kiro.merged_models(None), kiro.effective_models());
}

#[test]
fn effective_models_places_configured_default_model_first() {
    let anth = ProviderProfileConfig::builtin(
        ProviderId::anthropic(),
        ProviderDriverKind::AnthropicMessages,
    );
    assert_eq!(anth.default_model.as_str(), "claude-opus-5-5");
    assert_eq!(
        anth.fast_model.as_ref().map(ModelId::as_str),
        Some("claude-haiku-5-5")
    );
    let anth_models = anth.effective_models();
    assert_eq!(anth_models[0].id, "claude-opus-5-5");
    assert!(anth_models.iter().any(|m| m.id == "claude-opus-4-6"));

    let mut oai =
        ProviderProfileConfig::builtin(ProviderId::openai(), ProviderDriverKind::OpenAiResponses);
    oai.default_model = ModelId::try_new("gpt-5-mini").unwrap();
    let oai_models = oai.effective_models();
    assert_eq!(oai_models[0].id, "gpt-5-mini");
    assert!(oai_models.iter().any(|m| m.id == "gpt-5.4"));
}

#[test]
fn next_default_instance_id_generates_sequential_slugs_for_all_drivers() {
    for driver in ProviderDriverKind::ALL {
        let base = driver.default_instance_id_prefix();
        assert_eq!(
            driver.next_default_instance_id(std::iter::empty()).as_str(),
            base
        );

        let upper_base = base.to_ascii_uppercase();
        assert_eq!(
            driver
                .next_default_instance_id([upper_base.as_str()])
                .as_str(),
            format!("{base}-2")
        );

        let taken_two = format!("{base}-2");
        let taken_four = format!("{base}-4");
        assert_eq!(
            driver
                .next_default_instance_id([base, taken_two.as_str(), taken_four.as_str()])
                .as_str(),
            format!("{base}-3")
        );
    }
}

#[test]
fn default_instance_display_name_formats_base_numbered_and_custom_ids() {
    let driver = ProviderDriverKind::CodexAppServer;
    let base_id = ProviderId::codex_app_server();
    assert_eq!(
        driver.default_instance_display_name(&base_id),
        driver.display_name()
    );

    let second_id = ProviderId::try_new("codex-app-server-2").unwrap();
    assert_eq!(
        driver.default_instance_display_name(&second_id),
        format!("{} #2", driver.display_name())
    );

    let custom_id = ProviderId::try_new("work-codex").unwrap();
    assert_eq!(
        driver.default_instance_display_name(&custom_id),
        format!("{} (work-codex)", driver.display_name())
    );
}

#[test]
fn backward_compatible_deserialization_without_multi_instance_fields() {
    let legacy_providers_json = r#"{
        "active_provider": "agy",
        "providers": [
            {
                "id": "agy",
                "driver": "agy_acp",
                "default_model": "gemini-4-carbon-high"
            }
        ]
    }"#;
    let cfg: ProviderRegistryConfig = serde_json::from_str(legacy_providers_json).unwrap();
    let agy = cfg.get(&ProviderId::agy()).unwrap();
    assert_eq!(agy.data_dir, None);
    assert!(agy.is_builtin_default());
    assert!(!agy.uses_default_isolated_dir());
    assert_eq!(agy.explicit_data_dir(), None);

    let legacy_summary_json = r#"{
        "id": "agy",
        "display_name": "Google Antigravity (agy acp)",
        "driver": "agy_acp",
        "family": "stateful_session",
        "wire_protocol": "acp_session",
        "tool_wire_mode": "acp_loopback_mcp",
        "enabled": true,
        "active": true,
        "auth_configured": true,
        "auth_source": "cli_login",
        "default_model": "gemini-4-carbon-high",
        "spill_enabled": true
    }"#;
    let summary: crate::telemetry::ProviderTelemetrySummary =
        serde_json::from_str(legacy_summary_json).unwrap();
    assert!(!summary.is_builtin);
    assert!(!summary.isolated_state);
    assert_eq!(summary.data_dir, None);
}
