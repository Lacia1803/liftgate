use super::*;

pub(super) fn execute_stateful_dialect_turn(
    telemetry: &Arc<TelemetryHub>,
    cfg: &GatewayRuntimeConfig,
    resolved: ResolvedRequestProvider,
    protocol: TaskProtocol,
    mut req: NormalizedTurnRequest,
    response_id: String,
) -> Result<ActiveTurnStream, GatewayError> {
    prepare_driver_request(telemetry, &resolved, protocol, &mut req, &response_id)?;

    let dialect = match resolved.profile.driver {
        ProviderDriverKind::CodexAppServer => StatefulDialect::CodexAppServer,
        ProviderDriverKind::GrokAcp => StatefulDialect::GrokAcp,
        _ => {
            let err = GatewayError::NotFound {
                resource: resolved.profile.id.as_str().to_owned(),
            };
            return Err(reject_before_task(
                telemetry,
                &resolved,
                protocol,
                &req,
                &response_id,
                err,
            ));
        }
    };

    // Claude Code's WebSearch / WebFetch are deferred tools a running Codex thread cannot load;
    // give `codex app-server` its own live web search (which also opens pages) instead.
    let (caller_search, caller_fetch) =
        liftgate_types::canonical::declared_web_tools(&req.client_tools);
    let is_passthrough = matches!(resolved.optimization.mode(), OptimizationMode::Passthrough);
    let codex_hosted_web = !is_passthrough
        && matches!(dialect, StatefulDialect::CodexAppServer)
        && (caller_search || caller_fetch);
    let effective_native_web_search =
        (req.enable_native_web_search || req.enable_native_web_fetch || codex_hosted_web)
            && resolved.capabilities.supports_native_web_search;
    let (program, args) = stateful_command(&resolved, dialect, effective_native_web_search);
    let live_catalog = telemetry
        .provider_registry()
        .catalog_for(&resolved.profile.id);
    let (resolved_model, resolved_effort) =
        resolve_non_agy_model_and_effort(&resolved.profile, live_catalog, &req);
    let requested_label = req
        .requested_model
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| resolved_model.as_str().to_owned());
    let opt_mode = resolved.optimization.mode();
    let provider_id_str = resolved.profile.id.as_str().to_owned();

    let task_guard = telemetry.begin_task(
        response_id.clone(),
        protocol,
        req.stream,
        requested_label,
        req.auxiliary_task,
        &req.messages,
    );
    task_guard.set_provider_and_optimization(&provider_id_str, opt_mode);
    let sess_label = format!("stateful:{}:{}", provider_id_str, resolved_model.as_str());
    task_guard.bind_session(&sess_label, false, resolved_model.as_str());

    let raw_system_bytes = measure_system_slot_bytes(&req.messages);
    let raw_tool_count = req.client_tools.len();
    let raw_tool_bytes = estimate_raw_tool_bytes(&req.client_tools);
    let detected_harness = req
        .detected_harness
        .or_else(|| detect_harness_by_tools(&req.client_tools));

    let rendered = req.render_messages_for_outbound(0, None);
    let forwarded_system_bytes = measure_system_slot_bytes(&rendered);
    let (mut sys_blocks, conv_msgs) = split_system_and_conversation_messages(
        &rendered,
        resolved.optimization.strip_billing_noise,
    );
    let harness_sys_block_count = sys_blocks.len();

    let (full_prompt_text, full_turn_images) =
        format_stateful_prompt_slice(&retain_outbound_media(
            std::borrow::Cow::Borrowed(&conv_msgs),
            &resolved.optimization,
        ));

    let data_dir = telemetry
        .provider_registry()
        .resolved_data_dir(&resolved.profile);
    if let Some(ref dir) = data_dir
        && let Err(err) = crate::agy_instances::ensure_instance_dir(dir)
    {
        tracing::warn!(
            provider_id = %provider_id_str,
            path = %dir.display(),
            %err,
            "failed to create isolated provider data_dir"
        );
    }

    let env = stateful_child_env(
        &resolved.profile,
        resolved.api_key.as_deref(),
        resolved.effective_proxy.as_ref(),
        data_dir.as_deref(),
    );

    let spawn_cfg = StdioSpawnConfig {
        program,
        args,
        cwd: cfg
            .isolated_session_cwd
            .clone()
            .unwrap_or_else(std::env::temp_dir),
        env,
        max_line_bytes: cfg.limits.max_line_bytes().get(),
    };

    let proto_hint = match protocol {
        TaskProtocol::OpenaiResponses => ProtocolHint::OpenAiResponses,
        TaskProtocol::AnthropicMessages => ProtocolHint::AnthropicMessages,
    };
    let mcp_enabled = cfg.mcp_tool_bridge.load(Ordering::Relaxed);
    let use_loopback_mcp = matches!(dialect, StatefulDialect::GrokAcp)
        && !req.client_tools.is_empty()
        && mcp_enabled
        && cfg.mcp_server.is_some();

    let mut noop_spill = NoopSpillSink;
    let mut fresh_mcp_catalog: Option<McpSessionCatalog> = None;
    let mut dynamic_catalog: Option<McpSessionCatalog> = None;
    let mut dynamic_tools = Vec::new();
    let mut bridge_rules_for_mcp: Option<String> = None;

    if use_loopback_mcp {
        let catalog = partition_tools_with_config(
            proto_hint,
            &req.client_tools,
            VirtualizerPlanConfig {
                session: McpSessionOptions {
                    enable_context_spill_reader: false,
                },
                target_mode: VirtualizationTargetMode::AcpLoopbackMcp,
                budget_override: None,
                disable_virtualization: !resolved.optimization.tool_virtualization,
                disable_code_mode_enhancements: !resolved.optimization.code_mode_enhancements,
            },
            &mut noop_spill,
        );
        if !matches!(resolved.optimization.mode(), OptimizationMode::Passthrough) {
            let rules = build_grok_acp_bridge_rules(
                "lg",
                catalog.orchestrator_contract(),
                &catalog.virtualized_hubs,
                catalog.has_virtualized_dispatch,
            );
            if !rules.trim().is_empty() {
                bridge_rules_for_mcp = Some(rules.clone());
                sys_blocks.push(rules);
            }
        }
        fresh_mcp_catalog = Some(catalog);
    } else if !req.client_tools.is_empty() {
        if resolved.optimization.tool_virtualization || resolved.optimization.code_mode_enhancements
        {
            let cat = partition_tools_with_config(
                proto_hint,
                &req.client_tools,
                VirtualizerPlanConfig {
                    session: McpSessionOptions {
                        enable_context_spill_reader: false,
                    },
                    target_mode: VirtualizationTargetMode::NativeApiTools,
                    budget_override: Some(VirtualizerBudget::NATIVE_PLATFORM_API),
                    disable_virtualization: !resolved.optimization.tool_virtualization,
                    disable_code_mode_enhancements: !resolved.optimization.code_mode_enhancements,
                },
                &mut noop_spill,
            );
            if !matches!(resolved.optimization.mode(), OptimizationMode::Passthrough) {
                match dialect {
                    StatefulDialect::CodexAppServer => {
                        let rules = build_codex_app_server_bridge_rules(
                            &resolved.capabilities,
                            cat.orchestrator_contract(),
                            &cat.virtualized_hubs,
                            cat.has_virtualized_dispatch,
                        );
                        if !rules.trim().is_empty() {
                            sys_blocks.push(rules);
                        }
                    }
                    StatefulDialect::GrokAcp => {
                        if let Some(rules) = build_native_api_bridge_rules(
                            &resolved.capabilities,
                            cat.orchestrator_contract(),
                            &cat.virtualized_hubs,
                            cat.has_virtualized_dispatch,
                        ) {
                            sys_blocks.push(rules);
                        }
                    }
                }
            }
            dynamic_tools = cat
                .wire_tools
                .iter()
                .map(|wt| {
                    let orig_spec = cat
                        .lookup(&wt.name)
                        .and_then(|b| req.client_tools.iter().find(|s| s.name == b.client_name));
                    StatefulClientToolSpec {
                        name: wt.name.clone(),
                        description: wt.description.clone().unwrap_or_default(),
                        input_schema: wt.input_schema.clone(),
                        is_custom_freeform: orig_spec
                            .is_some_and(|s| matches!(s.kind, CanonicalToolKind::Custom { .. })),
                    }
                })
                .collect();
            dynamic_catalog = Some(cat);
        } else {
            dynamic_tools = req
                .client_tools
                .iter()
                .map(|t| match &t.kind {
                    CanonicalToolKind::Function { parameters_json } => StatefulClientToolSpec {
                        name: t.name.clone(),
                        description: t.description.clone().unwrap_or_default(),
                        input_schema: normalize_mcp_object_schema(parameters_json),
                        is_custom_freeform: false,
                    },
                    CanonicalToolKind::Custom { .. } => StatefulClientToolSpec {
                        name: t.name.clone(),
                        description: t.description.clone().unwrap_or_default(),
                        input_schema: json!({
                            "type": "object",
                            "properties": {
                                "input": { "type": "string", "description": "Raw tool input text." }
                            },
                            "required": ["input"]
                        }),
                        is_custom_freeform: true,
                    },
                })
                .collect();
        }
    }

    if codex_hosted_web && effective_native_web_search {
        // Only callers with deferred tools (Claude Code's `ToolSearch`) need the warning; for
        // OpenCode `webfetch` is an ordinary tool and stays usable.
        let defers_tools = req
            .client_tools
            .iter()
            .any(|t| t.name.eq_ignore_ascii_case("ToolSearch"));
        sys_blocks.push(if defers_tools {
            "<web_tools>\n- For web lookups use your built-in web search (it can also open a page by URL). The caller's deferred WebSearch / WebFetch tools cannot be loaded in this session, so do not call ToolSearch for them.\n</web_tools>"
                .to_owned()
        } else {
            "<web_tools>\n- For web search use your built-in web search (it can also open a page by URL); do not answer web questions from memory.\n</web_tools>"
                .to_owned()
        });
    } else if !is_passthrough
        && matches!(dialect, StatefulDialect::GrokAcp)
        && effective_native_web_search
    {
        // Our system prompt replaces Grok's default one (and bridge rules forbid Grok host
        // tools), so explicitly authorize Grok's built-in WebSearch / WebFetch tools here.
        sys_blocks.push(
            "<web_tools>\n- Use the built-in `WebSearch` tool for anything that needs current web results and `WebFetch` to read a specific URL (top-level built-in tools, not inside `eval` or Code Mode scripts); do not answer such requests from memory.\n</web_tools>"
                .to_owned(),
        );
    } else if !is_passthrough && req.gateway_web_search_injected && effective_native_web_search {
        sys_blocks.push(HOSTED_WEB_NOTE.to_owned());
    }
    // `codex app-server` rejects `mcp__*` names and silently shadows caller tools that share a
    // built-in's name (`apply_patch`, `update_plan`, …): expose those under reversible aliases.
    let codex_aliases = if matches!(dialect, StatefulDialect::CodexAppServer) {
        alias_reserved_codex_tool_names(&mut dynamic_tools)
    } else {
        Vec::new()
    };
    if let Some(note) = codex_tool_alias_note(&codex_aliases) {
        sys_blocks.push(note);
    }
    let alias_to_client: Arc<HashMap<String, String>> =
        Arc::new(codex_aliases.iter().cloned().collect());

    let forwarded_tool_count = if let Some(ref c) = fresh_mcp_catalog {
        c.wire_tools.len()
    } else {
        dynamic_tools.len()
    };
    let forwarded_tool_bytes = if let Some(ref c) = fresh_mcp_catalog {
        c.wire_tool_bytes
    } else {
        dynamic_tools.iter().fold(0usize, |acc, t| {
            acc.saturating_add(t.name.len())
                .saturating_add(t.description.len())
                .saturating_add(t.input_schema.to_string().len())
        })
    };
    let harness_id = fresh_mcp_catalog
        .as_ref()
        .map(|c| c.profile_id)
        .or_else(|| dynamic_catalog.as_ref().map(|c| c.profile_id))
        .or_else(|| detected_harness.map(|h| h.id()))
        .unwrap_or("generic");
    let orch_mode = fresh_mcp_catalog
        .as_ref()
        .and_then(|c| c.orchestrator_contract().map(|o| o.mode_id()))
        .or_else(|| {
            dynamic_catalog
                .as_ref()
                .and_then(|c| c.orchestrator_contract().map(|o| o.mode_id()))
        });

    if task_guard.captures_context() {
        let catalog = fresh_mcp_catalog.as_ref().or(dynamic_catalog.as_ref());
        let mut forwarded = catalog.map_or_else(Vec::new, |cat| {
            forwarded_tools_from_description(&cat.routing_table.describe(cat))
        });
        if fresh_mcp_catalog.is_none() {
            // `dynamic_tools` carries the final (possibly `lg_*`-aliased) names sent upstream.
            forwarded = dynamic_tools
                .iter()
                .map(|t| {
                    let original = alias_to_client
                        .get(&t.name)
                        .map_or(t.name.as_str(), String::as_str);
                    let described = forwarded.iter().find(|f| f.name == original);
                    CapturedForwardedTool {
                        name: t.name.clone(),
                        role: described.map_or(CatalogWireRole::Direct, |f| f.role),
                        kind: ForwardedToolKind::Function,
                        description: (!t.description.is_empty()).then(|| t.description.clone()),
                        input_schema: t.input_schema.to_string(),
                        bytes: t
                            .name
                            .len()
                            .saturating_add(t.description.len())
                            .saturating_add(t.input_schema.to_string().len()),
                        serves: described
                            .map_or_else(|| vec![original.to_owned()], |f| f.serves.clone()),
                    }
                })
                .collect();
        }
        task_guard.record_forwarded_context(
            forwarded,
            sys_blocks
                .get(harness_sys_block_count..)
                .unwrap_or_default(),
        );
    }

    let joined_system_instructions = (!sys_blocks.is_empty()).then(|| sys_blocks.join("\n\n"));
    let system_fp = hash_system_instructions(
        joined_system_instructions.as_deref(),
        effective_native_web_search,
    );
    let tools_fp = hash_tool_specs(&dynamic_tools, forwarded_tool_count);
    let checkout = if req.auxiliary_task.is_some() {
        StatefulCheckout::ColdNew
    } else {
        telemetry.provider_registry().stateful_pool().checkout(
            &provider_id_str,
            dialect,
            req.previous_response_id.as_deref(),
            &conv_msgs,
            system_fp,
            tools_fp,
        )
    };
    let (initial_label, initial_reused, initial_turn_idx) = match &checkout {
        StatefulCheckout::ResumedSuspended { session, .. }
        | StatefulCheckout::WarmIdle { session, .. } => (
            session.session_label.clone(),
            true,
            session.turn_count.saturating_add(1),
        ),
        StatefulCheckout::ColdNew => (sess_label.clone(), false, 1u64),
    };
    task_guard.bind_session(&initial_label, initial_reused, resolved_model.as_str());
    task_guard.set_tool_context(harness_id, orch_mode, initial_turn_idx);

    let mcp_server_for_worker = cfg.mcp_server.clone();
    let enable_native_web_search = effective_native_web_search;
    let client_emits_web_search = req.enable_native_web_search && !req.gateway_web_search_injected;
    let client_emits_web_fetch = req.enable_native_web_fetch && !req.gateway_web_fetch_injected;
    let is_grok_native = is_grok_cli_program(&spawn_cfg.program);

    let cap = cfg.limits.channel_capacity().get();
    let (events_tx, events_rx) = mpsc::channel::<TurnEvent>(cap);
    let turn_cancel = CancellationToken::new();
    let cancel_child = turn_cancel.clone();
    let cancel_guard = turn_cancel.drop_guard();
    let resolved_model_worker = resolved_model.clone();
    let response_id_for_store = response_id.clone();
    let telemetry_for_worker = Arc::clone(telemetry);
    let timeout_secs = cfg.limits.turn_timeout_secs().get();
    let custom_tool_names: std::collections::HashSet<String> = req
        .client_tools
        .iter()
        .filter(|t| matches!(t.kind, CanonicalToolKind::Custom { .. }))
        .map(|t| t.name.clone())
        .collect();

    let worker = tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
        let (st_tx, mut st_rx) =
            mpsc::channel::<Result<StatefulStreamEvent, StatefulRpcError>>(128);
        let (mcp_suspend_tx, mcp_suspend_rx) = watch::channel(false);
        let (mcp_gen_tx, mut mcp_gen_rx) = watch::channel(0u64);
        let shared_mcp_handle: Arc<Mutex<Option<Arc<McpSessionHandle>>>> =
            Arc::new(Mutex::new(None));
        let shared_mcp_for_run = Arc::clone(&shared_mcp_handle);
        let any_client_event_emitted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let any_emitted_for_run = Arc::clone(&any_client_event_emitted);

        let dyn_cat_for_peer = dynamic_catalog.clone();
        let tools_for_peer = req.client_tools.clone();
        let dyn_searches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let dyn_heals = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let dyn_searches_c = Arc::clone(&dyn_searches);
        let dyn_heals_c = Arc::clone(&dyn_heals);
        let conv_msgs_for_run = conv_msgs.clone();
        let provider_id_for_run = provider_id_str.clone();
        let model_str_for_run = resolved_model_worker.as_str().to_owned();
        let effort_for_run = resolved_effort;
        let mut custom_names_for_run = custom_tool_names.clone();
        for (alias, original) in &codex_aliases {
            if custom_tool_names.contains(original) {
                custom_names_for_run.insert(alias.clone());
            }
        }
        let aliases_for_peer = Arc::clone(&alias_to_client);

        let run_fut = async {
            let st_tx = st_tx;
            let mut on_tool_call = |wire_name: String, args_val: Value| {
                let wire_name = aliases_for_peer
                    .get(&wire_name)
                    .cloned()
                    .unwrap_or(wire_name);
                let dyn_cat = dyn_cat_for_peer.clone();
                let tools = tools_for_peer.clone();
                let searches = Arc::clone(&dyn_searches_c);
                let heals = Arc::clone(&dyn_heals_c);
                async move {
                    if let Some(ref cat) = dyn_cat {
                        match cat
                            .routing_table
                            .resolve_call(&wire_name, &args_val, &tools)
                        {
                            VirtualizedCallDecision::LocalReply {
                                text,
                                is_error,
                                kind,
                            } => {
                                match kind {
                                    LocalReplyKind::Search => {
                                        searches.fetch_add(1, Ordering::Relaxed);
                                    }
                                    LocalReplyKind::PreflightError
                                    | LocalReplyKind::DisabledTool => {
                                        heals.fetch_add(1, Ordering::Relaxed);
                                    }
                                    LocalReplyKind::SpillRead => {}
                                }
                                return DynamicToolDisposition::LocalReply { text, is_error };
                            }
                            VirtualizedCallDecision::ReadContextSpill { path, .. } => {
                                return DynamicToolDisposition::LocalReply {
                                    text: format!("Spill file `{path}` unavailable."),
                                    is_error: true,
                                };
                            }
                            VirtualizedCallDecision::ForwardToClient { .. } => {}
                        }
                    }
                    DynamicToolDisposition::SuspendToClient
                }
            };

            tokio::time::timeout_at(
                deadline,
                drive_stateful_session_step(
                    checkout,
                    &spawn_cfg,
                    dialect,
                    &provider_id_for_run,
                    &model_str_for_run,
                    effort_for_run,
                    joined_system_instructions.as_deref(),
                    system_fp,
                    tools_fp,
                    &dynamic_tools,
                    &custom_names_for_run,
                    &conv_msgs_for_run,
                    &full_prompt_text,
                    &full_turn_images,
                    enable_native_web_search,
                    is_grok_native,
                    &tools_for_peer,
                    mcp_server_for_worker.as_ref(),
                    fresh_mcp_catalog,
                    bridge_rules_for_mcp.as_deref(),
                    &shared_mcp_for_run,
                    &mcp_gen_tx,
                    mcp_suspend_rx,
                    &any_emitted_for_run,
                    &st_tx,
                    &mut on_tool_call,
                ),
            )
            .await
            .map_err(|_| StatefulRpcError::Timeout {
                elapsed_ms: timeout_secs.saturating_mul(1_000),
            })?
        };
        tokio::pin!(run_fut);

        let mut run_done = false;
        let mut run_outcome: Option<StatefulStepCompletion> = None;
        let mut usage = AcpUsage::default();
        let mut saw_call_usage = false;
        let mut seen_hosted_web: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let mut stop_reason = "end_turn".to_owned();
        let mut rpc_err: Option<StatefulRpcError> = None;
        let mut assistant_reasoning = String::new();
        let mut assistant_text = String::new();
        let mut assistant_tool_calls: Vec<CanonicalPart> = Vec::new();
        let mut parked_mcp_calls: Vec<ParkedMcpCall> = Vec::new();
        let mut mcp_coalesce_deadline: Option<tokio::time::Instant> = None;
        let mut mcp_call_seq = 0u64;
        let mut hosted_web_seq = 0u64;
        let mut zero_rtt_count = 0usize;
        let resp_stem = response_id_stem(&response_id_for_store).to_owned();

        loop {
            let cur_mcp_handle = match shared_mcp_handle.lock() {
                Ok(g) => g.clone(),
                Err(p) => p.into_inner().clone(),
            };
            let has_mcp = cur_mcp_handle.is_some();
            let mcp_recv_fut = async {
                match cur_mcp_handle.as_ref() {
                    Some(handle) => {
                        let mut rx_guard = handle.call_rx().lock().await;
                        rx_guard.recv().await
                    }
                    None => std::future::pending().await,
                }
            };
            let coalesce_sleep_fut = async {
                match mcp_coalesce_deadline {
                    Some(dl) => tokio::time::sleep_until(dl).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                () = cancel_child.cancelled() => return,
                () = coalesce_sleep_fut, if mcp_coalesce_deadline.is_some() => {
                    mcp_coalesce_deadline = None;
                    let _ = mcp_suspend_tx.send(true);
                }
                Ok(()) = mcp_gen_rx.changed(), if !has_mcp && !run_done => {}
                Some(incoming) = mcp_recv_fut, if has_mcp => {
                    let Some(ref handle) = cur_mcp_handle else { continue };
                    match handle.resolve_incoming_call(incoming, &req.client_tools) {
                        ResolvedMcpIncoming::ImmediateLocalReply { reply_tx, reply, kind } => {
                            zero_rtt_count = zero_rtt_count.saturating_add(1);
                            match kind {
                                LocalReplyKind::Search => task_guard.record_zero_rtt_search(),
                                LocalReplyKind::PreflightError | LocalReplyKind::DisabledTool => {
                                    task_guard.record_zero_rtt_preflight_heal();
                                }
                                LocalReplyKind::SpillRead => {}
                            }
                            let _ = reply_tx.send(reply);
                        }
                        ResolvedMcpIncoming::ReadContextSpill { path, reply_tx, .. } => {
                            let _ = reply_tx.send(McpToolCallReply {
                                content: vec![McpContentItem::Text {
                                    text: format!("Spill file `{path}` unavailable."),
                                }],
                                is_error: true,
                            });
                        }
                        ResolvedMcpIncoming::ForwardToClient {
                            client_name,
                            arguments,
                            is_custom,
                            patch_repaired,
                            reply_tx,
                        } => {
                            any_client_event_emitted.store(true, Ordering::Release);
                            mcp_call_seq = mcp_call_seq.saturating_add(1);
                            let call_id = format!("call_{resp_stem}_{mcp_call_seq}");
                            task_guard.record_client_tool(&client_name);
                            task_guard.begin_tool_call(ToolCallStart {
                                call_id: call_id.clone(),
                                route: ToolCallRoute::ClientRoundtrip,
                                wire_tool_name: client_name.clone(),
                                client_tool_name: Some(client_name.clone()),
                                is_orchestrator: false,
                                code_language: None,
                                wire_arguments: arguments.clone(),
                                client_arguments: Some(arguments.clone()),
                                v4a_auto_repaired: patch_repaired,
                            });
                            assistant_tool_calls.push(CanonicalPart::ToolCall {
                                call_id: call_id.clone(),
                                name: client_name.clone(),
                                arguments: arguments.clone(),
                                is_custom,
                            });
                            parked_mcp_calls.push(ParkedMcpCall {
                                call_id: call_id.clone(),
                                tool_name: client_name.clone(),
                                reply_tx,
                            });
                            stop_reason = "tool_use".to_owned();
                            let _ = events_tx
                                .send(TurnEvent::ClientToolCall {
                                    call_id,
                                    name: client_name,
                                    arguments,
                                    is_custom,
                                })
                                .await;
                            if mcp_coalesce_deadline.is_none() {
                                mcp_coalesce_deadline = Some(
                                    tokio::time::Instant::now() + Duration::from_millis(15),
                                );
                            }
                        }
                    }
                }
                maybe_ev = st_rx.recv() => {
                    match maybe_ev {
                        Some(Ok(ev)) => match ev {
                            StatefulStreamEvent::ReasoningDelta(d) => {
                                any_client_event_emitted.store(true, Ordering::Release);
                                assistant_reasoning.push_str(&d);
                                task_guard.record_thought(&d);
                                let _ = events_tx.send(TurnEvent::ThoughtDelta(d)).await;
                            }
                            StatefulStreamEvent::TextDelta(d) => {
                                any_client_event_emitted.store(true, Ordering::Release);
                                assistant_text.push_str(&d);
                                task_guard.record_text(&d);
                                let _ = events_tx.send(TurnEvent::TextDelta(d)).await;
                            }
                            StatefulStreamEvent::ToolCall {
                                id,
                                name: wire_name,
                                arguments_json: raw_args,
                                is_custom: raw_is_custom,
                            } => {
                                any_client_event_emitted.store(true, Ordering::Release);
                                let wire_name = alias_to_client
                                    .get(&wire_name)
                                    .cloned()
                                    .unwrap_or(wire_name);
                                let (client_name, client_args, is_custom, patch_repaired) =
                                    if let Some(ref cat) = dynamic_catalog {
                                        let parsed = if raw_is_custom {
                                            json!({ "code": raw_args, "patch": raw_args, "input": raw_args })
                                        } else {
                                            serde_json::from_str::<Value>(&raw_args)
                                                .unwrap_or_else(|_| json!({}))
                                        };
                                        match cat.routing_table.resolve_call(
                                            &wire_name,
                                            &parsed,
                                            &req.client_tools,
                                        ) {
                                            VirtualizedCallDecision::ForwardToClient {
                                                client_name,
                                                arguments,
                                                is_custom,
                                                patch_repaired,
                                            } => (client_name, arguments, is_custom, patch_repaired),
                                            _ => (
                                                wire_name.clone(),
                                                raw_args.clone(),
                                                raw_is_custom
                                                    || custom_tool_names.contains(&wire_name),
                                                false,
                                            ),
                                        }
                                    } else {
                                        (
                                            wire_name.clone(),
                                            raw_args.clone(),
                                            raw_is_custom || custom_tool_names.contains(&wire_name),
                                            false,
                                        )
                                    };
                                task_guard.record_client_tool(&client_name);
                                task_guard.begin_tool_call(ToolCallStart {
                                    call_id: id.clone(),
                                    route: ToolCallRoute::ClientRoundtrip,
                                    wire_tool_name: wire_name,
                                    client_tool_name: Some(client_name.clone()),
                                    is_orchestrator: false,
                                    code_language: None,
                                    wire_arguments: raw_args,
                                    client_arguments: Some(client_args.clone()),
                                    v4a_auto_repaired: patch_repaired,
                                });
                                assistant_tool_calls.push(CanonicalPart::ToolCall {
                                    call_id: id.clone(),
                                    name: client_name.clone(),
                                    arguments: client_args.clone(),
                                    is_custom,
                                });
                                stop_reason = "tool_use".to_owned();
                                let _ = events_tx
                                    .send(TurnEvent::ClientToolCall {
                                        call_id: id,
                                        name: client_name,
                                        arguments: client_args,
                                        is_custom,
                                    })
                                    .await;
                            }
                            StatefulStreamEvent::HostedWeb(activity) => {
                                let should_record = activity.id().is_empty()
                                    || seen_hosted_web.insert(activity.id().to_owned());
                                if should_record {
                                    let emits_to_client = match &activity {
                                        HostedWebActivity::Search { .. } => client_emits_web_search,
                                        HostedWebActivity::Fetch { .. } => {
                                            client_emits_web_fetch
                                                || (matches!(
                                                    protocol,
                                                    TaskProtocol::OpenaiResponses
                                                ) && client_emits_web_search)
                                        }
                                    };
                                    if emits_to_client {
                                        any_client_event_emitted.store(true, Ordering::Release);
                                    }
                                    record_hosted_web_activity(
                                        &task_guard,
                                        &events_tx,
                                        &resp_stem,
                                        &mut hosted_web_seq,
                                        activity,
                                        None,
                                    )
                                    .await;
                                }
                            }
                            StatefulStreamEvent::Usage(u) => {
                                // Per model call: a turn may span several calls (gateway-local
                                // 0-RTT tool replies, Grok tool loops), so sum them.
                                usage = usage.saturating_add(u);
                                saw_call_usage = true;
                            }
                            StatefulStreamEvent::PromptUsageTotals(u) => {
                                // Whole-prompt totals only stand in when no per-call usage
                                // arrived; otherwise earlier turns already accounted for it.
                                if !saw_call_usage {
                                    usage = u;
                                }
                            }
                            StatefulStreamEvent::Completed { stop_reason: sr } => {
                                stop_reason = sr;
                            }
                        },
                        Some(Err(e)) => {
                            rpc_err = Some(e);
                            break;
                        }
                        None => {
                            if !run_done {
                                match (&mut run_fut).await {
                                    Ok(fin) => run_outcome = Some(fin),
                                    Err(e) => rpc_err = Some(e),
                                }
                            }
                            break;
                        }
                    }
                }
                res = &mut run_fut, if !run_done => {
                    run_done = true;
                    match res {
                        Ok(fin) => run_outcome = Some(fin),
                        Err(e) => {
                            rpc_err = Some(e);
                            break;
                        }
                    }
                }
            }
        }

        if let Some(err) = rpc_err {
            for _ in 0..dyn_searches.load(Ordering::Relaxed) {
                task_guard.record_zero_rtt_search();
            }
            for _ in 0..dyn_heals.load(Ordering::Relaxed) {
                task_guard.record_zero_rtt_preflight_heal();
            }
            let acp_err = match err {
                StatefulRpcError::RateLimited { message, .. } => AcpError::UpstreamRateLimited {
                    model: resolved_model_worker.as_str().to_owned(),
                    detail: message,
                },
                StatefulRpcError::Timeout { elapsed_ms } => AcpError::TurnTimeout {
                    seconds: (elapsed_ms / 1_000).max(1),
                },
                other => AcpError::Rpc {
                    method: "stateful_stdio",
                    code: -32000,
                    message: other.to_string(),
                },
            };
            task_guard.fail_with_context(
                acp_err.to_string(),
                Some(TurnCompletionDiagnostics::for_failure(&req, None)),
            );
            let _ = events_tx.send(TurnEvent::Failed(Arc::new(acp_err))).await;
            return;
        }

        let mut final_parts = Vec::new();
        if !assistant_reasoning.is_empty() {
            final_parts.push(CanonicalPart::Reasoning(assistant_reasoning));
        }
        if !assistant_text.is_empty() {
            final_parts.push(CanonicalPart::Text(assistant_text));
        }
        final_parts.extend(assistant_tool_calls);

        let mut committed_conv = conv_msgs.clone();
        if !final_parts.is_empty() {
            committed_conv.push(CanonicalMessage {
                role: CanonicalRole::Assistant,
                parts: final_parts.clone(),
            });
        }

        if req.auxiliary_task.is_none() && req.retain_response_history {
            let mut accumulated = req.messages.clone();
            if !final_parts.is_empty() {
                accumulated.push(CanonicalMessage {
                    role: CanonicalRole::Assistant,
                    parts: final_parts,
                });
            }
            telemetry_for_worker.provider_registry().save_continuation(
                response_id_for_store.clone(),
                StoredResponseContinuation {
                    messages: accumulated,
                    developer_slots: req.developer_slots.clone(),
                    client_tools: req.client_tools.clone(),
                    detected_harness,
                },
            );
        }

        let mut final_routing_strategy = LowCacheRoutingStrategy::ColdNewSession;
        let mut final_delta_start = 0usize;
        let mut final_turn_index = 1u64;
        let mut final_idle_ms: Option<u64> = None;

        if let Some(mut fin) = run_outcome {
            final_delta_start = fin.delta_start;
            final_idle_ms = fin.idle_ms;
            if fin.reused {
                final_routing_strategy = LowCacheRoutingStrategy::PrefixHash;
            }
            fin.session.turn_count = fin.session.turn_count.saturating_add(1);
            final_turn_index = fin.session.turn_count;
            task_guard.bind_session(
                &fin.session.session_label,
                fin.reused,
                resolved_model_worker.as_str(),
            );
            task_guard.set_tool_context(harness_id, orch_mode, final_turn_index);

            let mut pending_ids: Vec<String> = match &fin.outcome {
                DialectTurnOutcome::CompletedIdle => Vec::new(),
                DialectTurnOutcome::SuspendedCodexTools { pending } => {
                    pending.iter().map(|p| p.call_id.clone()).collect()
                }
                DialectTurnOutcome::SuspendedAcpPrompt { pending_rpc, .. } => {
                    pending_rpc.iter().map(|p| p.call_id.clone()).collect()
                }
            };
            for pm in &parked_mcp_calls {
                if !pending_ids.contains(&pm.call_id) {
                    pending_ids.push(pm.call_id.clone());
                }
            }

            let active_mcp = match shared_mcp_handle.lock() {
                Ok(g) => g.clone(),
                Err(p) => p.into_inner().clone(),
            };
            fin.session.attached_state = active_mcp.map(|handle| {
                Box::new(AttachedGrokMcpState {
                    handle,
                    parked_calls: parked_mcp_calls,
                }) as Box<dyn std::any::Any + Send + Sync>
            });
            fin.session.tools_fingerprint = tools_fp;
            fin.session.last_response_id = Some(response_id_for_store);
            fin.session.pending_tool_call_ids = pending_ids;
            fin.session.suspension = fin.outcome;
            fin.session.conversation_len = committed_conv.len();
            fin.session.conversation_hash = hash_conversation_prefix(&committed_conv);

            if req.auxiliary_task.is_none() {
                telemetry_for_worker
                    .provider_registry()
                    .stateful_pool()
                    .checkin(fin.session);
            }
        }

        let ds = dyn_searches.load(Ordering::Relaxed);
        let dh = dyn_heals.load(Ordering::Relaxed);
        for _ in 0..ds {
            task_guard.record_zero_rtt_search();
        }
        for _ in 0..dh {
            task_guard.record_zero_rtt_preflight_heal();
        }
        zero_rtt_count = zero_rtt_count.saturating_add(ds + dh);

        task_guard.set_upstream_wire_summary(UpstreamWireSummary {
            provider_id: provider_id_str,
            driver: resolved.profile.driver,
            wire_protocol: resolved.capabilities.wire_protocol,
            optimization_mode: opt_mode,
            isomorphic_wire: false,
            raw_system_bytes,
            forwarded_system_bytes,
            raw_tool_count,
            raw_tool_bytes,
            forwarded_tool_count,
            forwarded_tool_bytes,
            spill_enabled: false,
            cache_breakpoints_aligned: 0,
            zero_rtt_continuations: zero_rtt_count,
        });

        let web_cfg = WebToolBridgeConfig::default();
        let base_hash = format_conversation_hash_hex(&hash_conversation_state(
            None,
            &req.client_tools,
            web_cfg,
            &resolved_model_worker,
            &req.messages,
        ));
        let diag = TurnCompletionDiagnostics {
            routing_strategy: final_routing_strategy,
            delta_start_index: final_delta_start,
            session_turn_index: final_turn_index,
            session_idle_ms: final_idle_ms,
            previous_session_context_tokens: 0,
            model_switched: false,
            previous_model: None,
            previous_response_id: req.previous_response_id.as_deref(),
            prefix_hash_hex: None,
            base_state_hash_hex: &base_hash,
            reasoning_effort: resolved_effort,
            web_cfg,
            acp_system_append: None,
            tools_delta_xml: None,
            outbound_acp_blocks: &[],
            messages: &req.messages,
            client_tools: &req.client_tools,
            distill_harness: req.distillation_harness(),
            developer_slots: &req.developer_slots,
        };
        task_guard.complete_with_diagnostics(stop_reason.clone(), usage, Some(diag));
        let _ = events_tx
            .send(TurnEvent::Completed { usage, stop_reason })
            .await;
    });

    Ok(ActiveTurnStream::from_parts(
        resolved_model,
        response_id,
        events_rx,
        cancel_guard,
        worker,
    ))
}
