use super::*;

pub(super) async fn execute_stateless_http_turn(
    telemetry: &Arc<TelemetryHub>,
    cfg: &GatewayRuntimeConfig,
    resolved: ResolvedRequestProvider,
    protocol: TaskProtocol,
    mut req: NormalizedTurnRequest,
    response_id: String,
    conversation_keys: &[String],
) -> Result<ActiveTurnStream, GatewayError> {
    prepare_driver_request(telemetry, &resolved, protocol, &mut req, &response_id)?;
    let Some(endpoint) = resolved.profile.effective_endpoint().map(str::to_owned) else {
        let err = GatewayError::NotFound {
            resource: format!("endpoint:{}", resolved.profile.id),
        };
        return Err(reject_before_task(
            telemetry,
            &resolved,
            protocol,
            &req,
            &response_id,
            err,
        ));
    };

    // Fail fast before opening SSE if official HTTPS provider lacks an API key.
    let is_official_https = endpoint.starts_with("https://api.openai.com")
        || endpoint.starts_with("https://api.anthropic.com")
        || endpoint.starts_with("https://generativelanguage.googleapis.com");
    if is_official_https && resolved.api_key.is_none() {
        let hint = resolved.profile.auth.summary_label();
        let err = GatewayError::UpstreamProviderHttp {
            status: StatusCode::UNAUTHORIZED,
            openai_type: "authentication_error",
            openai_code: "missing_api_key",
            anthropic_type: "authentication_error",
            message: format!(
                "missing API key for provider `{}` ({hint}); set environment variable or run `lg provider add {}`",
                resolved.profile.id, resolved.profile.id
            ),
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
    task_guard.set_provider_and_optimization(&provider_id_str, resolved.route, opt_mode);
    // Stateless APIs keep no session, but the harness conversation continues across turns:
    // label it stably so telemetry shows one warm session instead of a new one per request.
    let (session_label, session_turn_index, conversation_continued) =
        if req.auxiliary_task.is_some() {
            (format!("native:{provider_id_str}:aux"), 1, false)
        } else {
            let turn = telemetry
                .provider_registry()
                .record_conversation_turn(conversation_keys);
            (
                format!("native:{provider_id_str}:{}", turn.conversation_id),
                turn.turn_index,
                turn.continued,
            )
        };
    task_guard.bind_session(
        &session_label,
        conversation_continued,
        resolved_model.as_str(),
    );

    let detected_harness = req
        .detected_harness
        .or_else(|| detect_harness_by_tools(&req.client_tools));
    let raw_system_bytes = measure_system_slot_bytes(&req.messages);
    let raw_tool_count = req.client_tools.len();
    let raw_tool_bytes = estimate_raw_tool_bytes(&req.client_tools);

    let proto_hint = match protocol {
        TaskProtocol::OpenaiResponses => ProtocolHint::OpenAiResponses,
        TaskProtocol::AnthropicMessages => ProtocolHint::AnthropicMessages,
    };

    let spill_limit = resolved
        .capabilities
        .effective_spill_limit(&resolved.optimization)
        .filter(|_| {
            !req.client_tools.is_empty()
                && req.auxiliary_task.is_none()
                && !req.force_native_web_fetch
                && !req.force_native_web_search
        });
    let mut noop_spill = NoopSpillSink;
    let native_catalog: Option<McpSessionCatalog> = if (resolved.optimization.tool_virtualization
        || resolved.optimization.code_mode_enhancements
        || spill_limit.is_some())
        && !req.client_tools.is_empty()
    {
        Some(partition_tools_with_config(
            proto_hint,
            &req.client_tools,
            VirtualizerPlanConfig {
                session: McpSessionOptions {
                    enable_context_spill_reader: spill_limit.is_some(),
                },
                target_mode: VirtualizationTargetMode::NativeApiTools,
                budget_override: Some(VirtualizerBudget::NATIVE_PLATFORM_API),
                disable_virtualization: !resolved.optimization.tool_virtualization,
                disable_code_mode_enhancements: !resolved.optimization.code_mode_enhancements,
            },
            &mut noop_spill,
        ))
    } else {
        None
    };

    let harness_id = native_catalog
        .as_ref()
        .map(|c| c.profile_id)
        .or_else(|| detected_harness.map(|h| h.id()))
        .unwrap_or("generic");
    let orch_mode = native_catalog
        .as_ref()
        .and_then(|c| c.orchestrator_contract().map(|o| o.mode_id()));
    task_guard.set_tool_context(harness_id, orch_mode, session_turn_index);

    let custom_tool_names: std::collections::HashSet<String> = req
        .client_tools
        .iter()
        .filter(|t| matches!(t.kind, CanonicalToolKind::Custom { .. }))
        .map(|t| t.name.clone())
        .collect();

    let wire_tools: Vec<NativeWireTool> = if let Some(ref cat) = native_catalog {
        cat.wire_tools
            .iter()
            .map(|wt| {
                let orig_spec = cat
                    .lookup(&wt.name)
                    .and_then(|b| req.client_tools.iter().find(|s| s.name == b.client_name));
                let is_custom_freeform = resolved.capabilities.supports_custom_freeform_tools
                    && orig_spec
                        .is_some_and(|s| matches!(s.kind, CanonicalToolKind::Custom { .. }));
                let custom_format = orig_spec.and_then(|s| match &s.kind {
                    CanonicalToolKind::Custom {
                        format_json: Some(fmt),
                    } => serde_json::from_str::<Value>(fmt).ok(),
                    _ => None,
                });
                NativeWireTool {
                    name: wt.name.clone(),
                    description: wt.description.clone(),
                    input_schema: wt.input_schema.clone(),
                    is_custom_freeform,
                    custom_format,
                }
            })
            .collect()
    } else {
        req.client_tools
            .iter()
            .map(|spec| match &spec.kind {
                CanonicalToolKind::Function { parameters_json } => NativeWireTool {
                    name: spec.name.clone(),
                    description: spec.description.clone(),
                    input_schema: normalize_mcp_object_schema(parameters_json),
                    is_custom_freeform: false,
                    custom_format: None,
                },
                CanonicalToolKind::Custom { format_json } => {
                    let is_freeform = resolved.capabilities.supports_custom_freeform_tools;
                    let fmt = format_json
                        .as_deref()
                        .and_then(|f| serde_json::from_str::<Value>(f).ok());
                    NativeWireTool {
                        name: spec.name.clone(),
                        description: spec.description.clone(),
                        input_schema: json!({
                            "type": "object",
                            "properties": {
                                "input": { "type": "string", "description": "Raw tool input text." }
                            },
                            "required": ["input"]
                        }),
                        is_custom_freeform: is_freeform,
                        custom_format: fmt,
                    }
                }
            })
            .collect()
    };

    let hosted_web = resolved.capabilities.supports_native_web_search
        && (!matches!(resolved.profile.driver, ProviderDriverKind::GoogleGemini)
            || wire_tools.is_empty()
            || liftgate_provider_http::codecs::gemini_supports_tool_combination(
                resolved_model.as_str(),
            ));
    let forced_web_tool = if req.force_native_web_fetch {
        Some("web_fetch")
    } else if req.force_native_web_search {
        Some("web_search")
    } else {
        None
    };
    let forwarded_tool_count = wire_tools.len();
    let forwarded_tool_bytes: usize = wire_tools.iter().fold(0usize, |acc, t| {
        acc.saturating_add(t.name.len())
            .saturating_add(t.description.as_deref().map_or(0, str::len))
            .saturating_add(t.input_schema.to_string().len())
    });

    let rendered_cow = retain_outbound_media(
        req.render_messages_for_outbound(0, None),
        &resolved.optimization,
    );
    let forwarded_system_bytes = measure_system_slot_bytes(&rendered_cow);
    let (mut sys_blocks, mut working_messages) = split_system_and_conversation_messages(
        &rendered_cow,
        resolved.optimization.strip_billing_noise,
    );
    let tool_outputs = spill_limit
        .map(|limit| compact_native_tool_results(&mut working_messages, limit))
        .unwrap_or_default();
    let harness_sys_block_count = sys_blocks.len();

    let bridge_rules = if resolved.optimization.code_mode_enhancements
        || native_catalog
            .as_ref()
            .is_some_and(|c| c.has_virtualized_dispatch)
    {
        native_catalog.as_ref().and_then(|cat| {
            build_native_api_bridge_rules(
                &resolved.capabilities,
                cat.orchestrator_contract(),
                &cat.virtualized_hubs,
                cat.has_virtualized_dispatch,
            )
        })
    } else {
        None
    };
    if let Some(ref rules) = bridge_rules {
        sys_blocks.push(rules.clone());
    }
    if !matches!(resolved.optimization.mode(), OptimizationMode::Passthrough)
        && (req.gateway_web_search_injected || req.gateway_web_fetch_injected)
        && hosted_web
    {
        sys_blocks.push(HOSTED_WEB_NOTE.to_owned());
    }
    if task_guard.captures_context() {
        let forwarded = native_catalog.as_ref().map_or_else(
            || plain_forwarded_tools(&wire_tools),
            |cat| {
                let mut tools = forwarded_tools_from_description(&cat.routing_table.describe(cat));
                apply_native_wire_kinds(&mut tools, &wire_tools);
                tools
            },
        );
        task_guard.record_forwarded_context(
            forwarded,
            sys_blocks
                .get(harness_sys_block_count..)
                .unwrap_or_default(),
        );
    }

    let cap = cfg.limits.channel_capacity().get();
    let (events_tx, events_rx) = mpsc::channel::<TurnEvent>(cap);
    let turn_cancel = CancellationToken::new();
    let cancel_child = turn_cancel.clone();
    let cancel_guard = turn_cancel.drop_guard();
    let timeout_secs = cfg.limits.turn_timeout_secs().get();
    let resolved_model_for_worker = resolved_model.clone();
    let response_id_for_store = response_id.clone();
    let telemetry_for_worker = Arc::clone(telemetry);
    let (step0_ready_tx, step0_ready_rx) =
        tokio::sync::oneshot::channel::<Result<(), GatewayError>>();

    let prompt_cache_key = req
        .prompt_cache_key
        .take()
        .unwrap_or_else(|| format!("lg:{harness_id}"));

    let worker = tokio::spawn(async move {
        let mut step0_ready_tx = Some(step0_ready_tx);
        let turn_deadline = Instant::now() + Duration::from_secs(timeout_secs);
        let mut total_usage = AcpUsage::default();
        let mut continuations: usize = 0;
        let mut last_breakpoints: usize = 0;
        let mut final_stop_reason = "end_turn".to_owned();
        let mut accumulated_messages = req.messages.clone();
        let mut final_assistant_parts: Vec<CanonicalPart> = Vec::new();
        let signature_scope = resolved.signature_scope(&resolved_model_for_worker);
        let mut thought_signatures = if resolved.profile.driver == ProviderDriverKind::GoogleGemini
        {
            telemetry_for_worker
                .provider_registry()
                .collect_thought_signatures(signature_scope, &working_messages)
        } else {
            HashMap::new()
        };
        let mut hosted_web_seq: u64 = 0;
        let resp_stem = response_id_stem(&response_id_for_store).to_owned();

        let mut gemini_grounding_rewriter =
            (matches!(resolved.profile.driver, ProviderDriverKind::GoogleGemini)
                && req.enable_native_web_search
                && hosted_web
                && !matches!(resolved.optimization.mode(), OptimizationMode::Passthrough))
            .then(|| {
                telemetry_for_worker
                    .provider_registry()
                    .grounding_redirects()
                    .rewriter(
                        resolved.effective_proxy.clone(),
                        resolved.profile.force_direct_proxy,
                        tokio::time::Instant::from_std(turn_deadline),
                    )
            });

        loop {
            if cancel_child.is_cancelled() {
                return;
            }
            let remaining_timeout = turn_deadline.saturating_duration_since(Instant::now());
            if remaining_timeout.is_zero() {
                let acp_err = AcpError::TurnTimeout {
                    seconds: timeout_secs,
                };
                task_guard.fail_with_context(
                    acp_err.to_string(),
                    Some(TurnCompletionDiagnostics::for_failure(
                        &req,
                        bridge_rules.as_deref(),
                    )),
                );
                if let Some(tx) = step0_ready_tx.take() {
                    let _ = tx.send(Err(GatewayError::Acp { source: acp_err }));
                } else {
                    let _ = events_tx.send(TurnEvent::Failed(Arc::new(acp_err))).await;
                }
                return;
            }
            if matches!(
                resolved.profile.driver,
                ProviderDriverKind::AnthropicMessages
            ) {
                telemetry_for_worker
                    .provider_registry()
                    .restore_anthropic_thinking(signature_scope, &mut working_messages);
            }
            let driver_input = NativeDriverInput {
                provider_id: provider_id_str.clone(),
                driver: resolved.profile.driver,
                endpoint: endpoint.clone(),
                api_key: resolved.api_key.clone(),
                proxy: resolved.effective_proxy.clone(),
                force_direct_proxy: resolved.profile.force_direct_proxy,
                model: resolved_model_for_worker.as_str().to_owned(),
                effort: resolved_effort,
                thinking_disabled: req.thinking_disabled,
                max_output_tokens: None,
                system_blocks: sys_blocks.clone(),
                messages: working_messages.clone(),
                tools: wire_tools.clone(),
                enable_native_web_search: req.enable_native_web_search && hosted_web,
                enable_native_web_fetch: req.enable_native_web_fetch && hosted_web,
                hosted_web_policy: req.hosted_web_policy.clone(),
                forced_web_tool,
                thought_signatures: std::mem::take(&mut thought_signatures),
                prompt_cache_key: Some(prompt_cache_key.clone()),
                align_cache_breakpoints: matches!(
                    resolved.capabilities.cache_semantics,
                    PromptCacheSemantics::ExplicitBreakpoints
                ),
                connect_timeout: Duration::from_secs(25).min(remaining_timeout),
                total_timeout: remaining_timeout,
            };

            let opened = tokio::select! {
                biased;
                () = cancel_child.cancelled() => return,
                res = open_driver_sse_step(&DefaultHttpTransport, &driver_input) => match res {
                    Ok(opened) => {
                        if let Some(tx) = step0_ready_tx.take() {
                            let _ = tx.send(Ok(()));
                        }
                        opened
                    }
                    Err(err) => {
                        if let Some(tx) = step0_ready_tx.take() {
                            let gw_err = map_platform_error_to_gateway(
                                err,
                                resolved_model_for_worker.as_str(),
                            );
                            task_guard.fail_with_context(
                                gw_err.client_message(),
                                Some(TurnCompletionDiagnostics::for_failure(
                                    &req,
                                    bridge_rules.as_deref(),
                                )),
                            );
                            let _ = tx.send(Err(gw_err));
                            return;
                        }
                        let acp_err =
                            map_platform_error_to_acp(err, resolved_model_for_worker.as_str());
                        task_guard.fail_with_context(
                            acp_err.to_string(),
                            Some(TurnCompletionDiagnostics::for_failure(
                                &req,
                                bridge_rules.as_deref(),
                            )),
                        );
                        let _ = events_tx.send(TurnEvent::Failed(Arc::new(acp_err))).await;
                        return;
                    }
                }
            };

            thought_signatures = driver_input.thought_signatures;
            let (step_tx, mut step_rx) =
                mpsc::channel::<Result<NativeStreamEvent, PlatformApiError>>(128);
            let step_fut = async {
                let step_tx = step_tx;
                pump_opened_driver_sse_step(opened, &step_tx).await
            };
            tokio::pin!(step_fut);

            let mut step_done = false;
            let mut step_reasoning = String::new();
            let mut step_signed_thinking_parts: Vec<CanonicalPart> = Vec::new();
            let mut step_text = String::new();
            let mut emitted_raw_calls: Vec<(String, String, String, bool)> = Vec::new();
            let mut stream_err: Option<PlatformApiError> = None;
            loop {
                tokio::select! {
                    biased;
                    () = cancel_child.cancelled() => return,
                    maybe_ev = step_rx.recv() => {
                        let ev = match maybe_ev {
                            Some(Ok(ev)) => ev,
                            Some(Err(err)) => {
                                stream_err = Some(err);
                                break;
                            }
                            None => break,
                        };
                        if let Some(rw) = &mut gemini_grounding_rewriter
                            && !matches!(ev, NativeStreamEvent::TextDelta(_) | NativeStreamEvent::Usage(_) | NativeStreamEvent::ThinkingSignatureDelta(_))
                        {
                            let tail = rw.finish(&cancel_child).await;
                            emit_http_text_delta(tail, &mut step_text, &task_guard, &events_tx).await;
                        }
                        match ev {
                            NativeStreamEvent::ReasoningDelta(d) => {
                                step_reasoning.push_str(&d);
                                task_guard.record_thought(&d);
                                let _ = events_tx.send(TurnEvent::ThoughtDelta(d)).await;
                            }
                            NativeStreamEvent::ThinkingSignatureDelta(sig) => {
                                let _ = sig;
                            }
                            NativeStreamEvent::SignedThinkingBlock {
                                thinking,
                                signature,
                            } => {
                                let _ = events_tx
                                    .send(TurnEvent::ThoughtSignature(signature.clone()))
                                    .await;
                                step_signed_thinking_parts.push(CanonicalPart::SignedThinking {
                                    thinking,
                                    signature,
                                });
                            }
                            NativeStreamEvent::RedactedThinkingBlock { data } => {
                                step_signed_thinking_parts.push(
                                    CanonicalPart::RedactedThinking { data: data.clone() },
                                );
                                let _ =
                                    events_tx.send(TurnEvent::RedactedThinking(data)).await;
                            }
                            NativeStreamEvent::TextDelta(d) => {
                                let d = if let Some(rw) = &mut gemini_grounding_rewriter {
                                    rw.push_owned_chunk(d, &cancel_child).await
                                } else {
                                    d
                                };
                                emit_http_text_delta(d, &mut step_text, &task_guard, &events_tx).await;
                            }
                            NativeStreamEvent::HostedFetchResult { url, content } => {
                                let fetch = HostedWebActivity::Fetch { id: String::new(), url, pattern: None };
                                record_hosted_web_activity(
                                    &task_guard, &events_tx, &resp_stem, &mut hosted_web_seq, fetch, Some(content),
                                ).await;
                            }
                            NativeStreamEvent::HostedWeb(action) => {
                                record_hosted_web_activity(
                                    &task_guard, &events_tx, &resp_stem, &mut hosted_web_seq, action, None,
                                ).await;
                            }
                            NativeStreamEvent::WebSearch { query } => {
                                record_hosted_web_activity(
                                    &task_guard,
                                    &events_tx,
                                    &resp_stem,
                                    &mut hosted_web_seq,
                                    HostedWebActivity::Search {
                                        id: String::new(),
                                        query: (!query.is_empty()).then_some(query),
                                    },
                                    None,
                                )
                                .await;
                            }
                            NativeStreamEvent::ToolCall {
                                id,
                                name,
                                arguments_json,
                                is_custom,
                                thought_signature,
                            } => {
                                if let Some(sig) = thought_signature
                                    && !sig.is_empty()
                                {
                                    thought_signatures.insert(id.clone(), sig.clone());
                                    telemetry_for_worker
                                        .provider_registry()
                                        .save_thought_signature(signature_scope, &id, sig);
                                }
                                emitted_raw_calls.push((id, name, arguments_json, is_custom));
                            }
                            NativeStreamEvent::Usage(u) => {
                                total_usage = total_usage.saturating_add(u);
                            }
                            NativeStreamEvent::AnswerComplete => {
                                let _ = events_tx.send(TurnEvent::AnswerComplete).await;
                            }
                            NativeStreamEvent::Completed { stop_reason } => {
                                final_stop_reason = stop_reason;
                            }
                        }
                    }
                    res = &mut step_fut, if !step_done => {
                        step_done = true;
                        match res {
                            Ok(metrics) => {
                                last_breakpoints = metrics.cache_breakpoints_aligned;
                            }
                            Err(err) => {
                                stream_err = Some(err);
                                break;
                            }
                        }
                    }
                }
            }

            if let Some(err) = stream_err {
                let acp_err = map_platform_error_to_acp(err, resolved_model_for_worker.as_str());
                task_guard.fail_with_context(
                    acp_err.to_string(),
                    Some(TurnCompletionDiagnostics::for_failure(
                        &req,
                        bridge_rules.as_deref(),
                    )),
                );
                let _ = events_tx.send(TurnEvent::Failed(Arc::new(acp_err))).await;
                return;
            }

            if emitted_raw_calls.is_empty() {
                if !step_signed_thinking_parts.is_empty() {
                    final_assistant_parts.extend(step_signed_thinking_parts);
                } else if !step_reasoning.is_empty() {
                    final_assistant_parts.push(CanonicalPart::Reasoning(step_reasoning));
                }
                if !step_text.is_empty() {
                    final_assistant_parts.push(CanonicalPart::Text(step_text));
                }
                break;
            }

            if !step_signed_thinking_parts.is_empty()
                && let Some((first_call_id, ..)) = emitted_raw_calls.first()
            {
                telemetry_for_worker
                    .provider_registry()
                    .save_anthropic_thinking(
                        signature_scope,
                        first_call_id.clone(),
                        step_signed_thinking_parts.clone(),
                    );
            }

            let mut local_continuation_parts: Vec<CanonicalPart> = Vec::new();
            let mut local_result_parts: Vec<CanonicalPart> = Vec::new();
            let mut client_forwarded_parts: Vec<CanonicalPart> = Vec::new();
            let mut forwarded_any_to_client = false;

            if !step_signed_thinking_parts.is_empty() {
                local_continuation_parts.extend(step_signed_thinking_parts.clone());
                client_forwarded_parts.extend(step_signed_thinking_parts);
            } else if !step_reasoning.is_empty() {
                local_continuation_parts.push(CanonicalPart::Reasoning(step_reasoning.clone()));
                client_forwarded_parts.push(CanonicalPart::Reasoning(step_reasoning));
            }
            if !step_text.is_empty() {
                client_forwarded_parts.push(CanonicalPart::Text(step_text.clone()));
                local_continuation_parts.push(CanonicalPart::Text(step_text));
            }

            for (call_id, wire_name, raw_args, raw_is_custom) in emitted_raw_calls {
                let started_ms = unix_timestamp_ms();
                if let Some(ref cat) = native_catalog {
                    let parsed_args = if raw_is_custom {
                        json!({ "code": raw_args, "patch": raw_args, "input": raw_args })
                    } else {
                        serde_json::from_str::<Value>(&raw_args).unwrap_or_else(|_| json!({}))
                    };
                    let decision =
                        cat.routing_table
                            .resolve_call(&wire_name, &parsed_args, &req.client_tools);
                    let (text, is_error, kind) = match decision {
                        VirtualizedCallDecision::LocalReply {
                            text,
                            is_error,
                            kind,
                        } => (text, is_error, kind),
                        VirtualizedCallDecision::ReadContextSpill {
                            path,
                            start_line,
                            byte_offset,
                            max_lines,
                            query,
                        } => {
                            let result = tool_outputs
                                .get(&path)
                                .ok_or_else(|| "Unknown tool output in this request.".to_owned())
                                .and_then(|output| {
                                    crate::spill_store::SpillStore::read_slice_from(
                                        output.as_bytes(),
                                        &path,
                                        start_line,
                                        byte_offset,
                                        max_lines,
                                        query.as_deref(),
                                    )
                                    .map_err(|e| e.to_string())
                                });
                            match result {
                                Ok(slice) => (slice, false, LocalReplyKind::SpillRead),
                                Err(message) => (message, true, LocalReplyKind::SpillRead),
                            }
                        }
                        VirtualizedCallDecision::ForwardToClient {
                            client_name,
                            arguments,
                            is_custom,
                            patch_repaired,
                        } => {
                            let route = if wire_name.starts_with("ns__") {
                                ToolCallRoute::NamespaceHub
                            } else if wire_name == "call_client_tool" {
                                ToolCallRoute::GenericDispatcher
                            } else {
                                ToolCallRoute::ClientRoundtrip
                            };
                            let is_orch = req
                                .client_tools
                                .iter()
                                .find(|t| t.name == client_name)
                                .is_some_and(is_code_mode_orchestrator_tool);
                            task_guard.record_client_tool(&client_name);
                            task_guard.begin_tool_call(ToolCallStart {
                                call_id: call_id.clone(),
                                route,
                                wire_tool_name: wire_name,
                                client_tool_name: Some(client_name.clone()),
                                is_orchestrator: is_orch,
                                code_language: is_orch
                                    .then(|| {
                                        crate::tool_calls::script_language(is_custom, &arguments)
                                    })
                                    .flatten(),
                                wire_arguments: raw_args,
                                client_arguments: Some(arguments.clone()),
                                v4a_auto_repaired: patch_repaired,
                            });
                            forwarded_any_to_client = true;
                            final_stop_reason = "tool_use".to_owned();
                            client_forwarded_parts.push(CanonicalPart::ToolCall {
                                call_id: call_id.clone(),
                                name: client_name.clone(),
                                arguments: arguments.clone(),
                                is_custom,
                            });
                            let _ = events_tx
                                .send(TurnEvent::ClientToolCall {
                                    call_id,
                                    name: client_name,
                                    arguments,
                                    is_custom,
                                })
                                .await;
                            continue;
                        }
                    };
                    match kind {
                        LocalReplyKind::Search => task_guard.record_zero_rtt_search(),
                        LocalReplyKind::PreflightError | LocalReplyKind::DisabledTool => {
                            task_guard.record_zero_rtt_preflight_heal()
                        }
                        LocalReplyKind::SpillRead => {}
                    }
                    let (route, status, error_kind) =
                        crate::tool_calls::local_reply_classification(kind, is_error);
                    task_guard.record_local_tool_call(
                        ToolCallStart {
                            call_id: call_id.clone(),
                            route,
                            wire_tool_name: wire_name.clone(),
                            client_tool_name: None,
                            is_orchestrator: false,
                            code_language: None,
                            wire_arguments: raw_args.clone(),
                            client_arguments: None,
                            v4a_auto_repaired: false,
                        },
                        ToolCallOutcome::local(text.clone(), status, error_kind),
                        started_ms,
                    );
                    local_continuation_parts.push(CanonicalPart::ToolCall {
                        call_id: call_id.clone(),
                        name: wire_name,
                        arguments: raw_args,
                        is_custom: raw_is_custom,
                    });
                    local_result_parts.push(CanonicalPart::ToolResult {
                        call_id,
                        output: text,
                        is_error,
                    });
                } else {
                    let is_custom = raw_is_custom || custom_tool_names.contains(&wire_name);
                    let unwrapped_args = if is_custom && !raw_is_custom {
                        serde_json::from_str::<Value>(&raw_args)
                            .ok()
                            .and_then(|v| {
                                v.get("input")
                                    .or_else(|| v.get("code"))
                                    .or_else(|| v.get("patch"))
                                    .and_then(Value::as_str)
                                    .map(str::to_owned)
                            })
                            .unwrap_or_else(|| raw_args.clone())
                    } else {
                        raw_args.clone()
                    };
                    let is_orch = req
                        .client_tools
                        .iter()
                        .find(|t| t.name == wire_name)
                        .is_some_and(is_code_mode_orchestrator_tool);
                    task_guard.record_client_tool(&wire_name);
                    task_guard.begin_tool_call(ToolCallStart {
                        call_id: call_id.clone(),
                        route: ToolCallRoute::ClientRoundtrip,
                        wire_tool_name: wire_name.clone(),
                        client_tool_name: Some(wire_name.clone()),
                        is_orchestrator: is_orch,
                        code_language: is_orch.then(|| "js".to_owned()),
                        wire_arguments: raw_args,
                        client_arguments: None,
                        v4a_auto_repaired: false,
                    });
                    forwarded_any_to_client = true;
                    final_stop_reason = "tool_use".to_owned();
                    client_forwarded_parts.push(CanonicalPart::ToolCall {
                        call_id: call_id.clone(),
                        name: wire_name.clone(),
                        arguments: unwrapped_args.clone(),
                        is_custom,
                    });
                    let _ = events_tx
                        .send(TurnEvent::ClientToolCall {
                            call_id,
                            name: wire_name,
                            arguments: unwrapped_args,
                            is_custom,
                        })
                        .await;
                }
            }

            if forwarded_any_to_client || local_result_parts.is_empty() {
                final_assistant_parts = client_forwarded_parts;
                break;
            }

            if continuations == MAX_LOCAL_CONTINUATION_STEPS {
                let err = AcpError::LocalContinuationLimit {
                    limit: MAX_LOCAL_CONTINUATION_STEPS,
                };
                task_guard.fail_with_context(
                    err.to_string(),
                    Some(TurnCompletionDiagnostics::for_failure(
                        &req,
                        bridge_rules.as_deref(),
                    )),
                );
                let _ = events_tx.send(TurnEvent::Failed(Arc::new(err))).await;
                return;
            }
            continuations += 1;
            accumulated_messages.push(CanonicalMessage {
                role: CanonicalRole::Assistant,
                parts: local_continuation_parts.clone(),
            });
            accumulated_messages.push(CanonicalMessage {
                role: CanonicalRole::User,
                parts: local_result_parts.clone(),
            });
            working_messages.push(CanonicalMessage {
                role: CanonicalRole::Assistant,
                parts: local_continuation_parts,
            });
            working_messages.push(CanonicalMessage {
                role: CanonicalRole::User,
                parts: local_result_parts,
            });
        }

        if req.auxiliary_task.is_none() && req.retain_response_history {
            if !final_assistant_parts.is_empty() {
                accumulated_messages.push(CanonicalMessage {
                    role: CanonicalRole::Assistant,
                    parts: final_assistant_parts,
                });
            }
            telemetry_for_worker.provider_registry().save_continuation(
                response_id_for_store,
                StoredResponseContinuation {
                    messages: accumulated_messages,
                    developer_slots: req.developer_slots.clone(),
                    client_tools: req.client_tools.clone(),
                    detected_harness,
                },
            );
        }

        let upstream_wire = UpstreamWireSummary {
            provider_id: provider_id_str,
            driver: resolved.profile.driver,
            wire_protocol: resolved.capabilities.wire_protocol,
            optimization_mode: opt_mode,
            isomorphic_wire: resolved.capabilities.is_isomorphic_ingress(protocol),
            raw_system_bytes,
            forwarded_system_bytes,
            raw_tool_count,
            raw_tool_bytes,
            forwarded_tool_count,
            forwarded_tool_bytes,
            spill_enabled: spill_limit.is_some(),
            cache_breakpoints_aligned: last_breakpoints,
            zero_rtt_continuations: continuations,
        };
        task_guard.set_upstream_wire_summary(upstream_wire);

        let web_cfg = WebToolBridgeConfig {
            enable_native_web_search: req.enable_native_web_search,
            force_native_web_search: req.force_native_web_search,
            enable_native_web_fetch: req.enable_native_web_fetch,
            force_native_web_fetch: req.force_native_web_fetch,
        };
        let base_hash = format_conversation_hash_hex(&hash_conversation_state(
            None,
            &req.client_tools,
            web_cfg,
            &resolved_model_for_worker,
            &req.messages,
        ));
        let distill_harness = req.distillation_harness();
        let diag = TurnCompletionDiagnostics {
            routing_strategy: if conversation_continued {
                LowCacheRoutingStrategy::PrefixHash
            } else {
                LowCacheRoutingStrategy::ColdNewSession
            },
            delta_start_index: 0,
            session_turn_index,
            session_idle_ms: None,
            previous_session_context_tokens: 0,
            model_switched: false,
            previous_model: None,
            previous_response_id: req.previous_response_id.as_deref(),
            prefix_hash_hex: None,
            base_state_hash_hex: &base_hash,
            reasoning_effort: resolved_effort,
            web_cfg,
            acp_system_append: bridge_rules.as_deref(),
            tools_delta_xml: None,
            outbound_acp_blocks: &[],
            messages: &req.messages,
            client_tools: &req.client_tools,
            distill_harness,
            developer_slots: &req.developer_slots,
        };
        task_guard.complete_with_diagnostics(final_stop_reason.clone(), total_usage, Some(diag));
        let _ = events_tx
            .send(TurnEvent::Completed {
                usage: total_usage,
                stop_reason: final_stop_reason,
            })
            .await;
    });

    match step0_ready_rx.await {
        Ok(Ok(())) => Ok(ActiveTurnStream::from_parts(
            resolved_model,
            response_id,
            events_rx,
            cancel_guard,
            worker,
        )),
        Ok(Err(gw_err)) => Err(gw_err),
        Err(_) => Err(GatewayError::UpstreamProviderHttp {
            status: StatusCode::BAD_GATEWAY,
            openai_type: "api_error",
            openai_code: "upstream_cancelled",
            anthropic_type: "api_error",
            message: "upstream HTTP turn terminated before response headers".to_owned(),
        }),
    }
}

async fn emit_http_text_delta(
    text: String,
    step_text: &mut String,
    task_guard: &crate::telemetry::ActiveTaskGuard,
    events_tx: &mpsc::Sender<TurnEvent>,
) {
    if !text.is_empty() {
        step_text.push_str(&text);
        task_guard.record_text(&text);
        let _ = events_tx.send(TurnEvent::TextDelta(text)).await;
    }
}
