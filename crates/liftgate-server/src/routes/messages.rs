use super::*;

// ============================================================================
// Anthropic `/v1/messages` & `/v1/messages/count_tokens` Handlers
// ============================================================================

#[derive(Clone, Debug)]
pub(super) struct AnthropicRenderOptions {
    pub(super) emit_web_search: bool,
    pub(super) emit_web_fetch: bool,
    pub(super) query_hint: Option<String>,
}

pub(super) async fn handle_anthropic_count_tokens<B: AcpBackend>(
    State(state): State<AppState<B>>,
    http_req: Request,
) -> Response {
    let req_uri_path = http_req.uri().path().to_owned();
    let req: AnthropicMessagesRequest = match read_authenticated_json_body(&state, http_req).await {
        Ok(parsed) => parsed,
        Err(err) => return err.into_anthropic_response(),
    };
    if let Err(err) = parse_claude_desktop_slot_plan_from_path(&req_uri_path) {
        return err.into_anthropic_response();
    }
    let input_tokens = estimate_anthropic_tokens(&req);
    Json(AnthropicCountTokensResponse { input_tokens }).into_response()
}

pub(super) async fn handle_anthropic_messages<B: AcpBackend>(
    State(state): State<AppState<B>>,
    http_req: Request,
) -> Response {
    let req_uri_path = http_req.uri().path().to_owned();
    let req_headers = http_req.headers().clone();
    let raw_body = match read_authenticated_body(&state, http_req).await {
        Ok(body) => body,
        Err(err) => return err.into_anthropic_response(),
    };
    let session_slot_plan = match parse_claude_desktop_slot_plan_from_path(&req_uri_path) {
        Ok(plan) => plan,
        Err(err) => return err.into_anthropic_response(),
    };
    let req: AnthropicMessagesRequest = match serde_json::from_slice(&raw_body) {
        Ok(parsed) => parsed,
        Err(source) => {
            let err = GatewayError::from(RequestBodyError::from(source));
            record_unparsed_turn(
                &state.telemetry,
                TaskProtocol::AnthropicMessages,
                sniff_requested_model(&raw_body),
                None,
                &raw_body,
                &err,
            );
            return err.into_anthropic_response();
        }
    };
    let body_session_keys = extract_anthropic_body_session_keys(&req);
    let (mut resolved_provider, mut is_explicit_override) = match state
        .telemetry
        .provider_registry()
        .resolve_for_turn_request(&req_uri_path, &req_headers, &body_session_keys, None, None)
    {
        Ok(r) => r,
        Err(err) => {
            record_unroutable_turn(
                &state.telemetry,
                TaskProtocol::AnthropicMessages,
                Some(req.model.clone()),
                normalize_anthropic_request(req),
                &raw_body,
                &err,
            );
            return err.into_anthropic_response();
        }
    };

    let requested_model_echo = req.model.clone();

    let mut normalized =
        match normalize_anthropic_request_with_policy(req, &resolved_provider.optimization) {
            Ok(n) => n,
            Err(err) => {
                let err = GatewayError::from(err);
                record_unparsed_turn(
                    &state.telemetry,
                    TaskProtocol::AnthropicMessages,
                    Some(requested_model_echo.clone()),
                    Some(resolved_provider.profile.id.as_str()),
                    &raw_body,
                    &err,
                );
                return err.into_anthropic_response();
            }
        };
    let conv_anchor =
        compute_conversation_anchor_key(normalized.detected_harness, &normalized.messages);
    if !is_explicit_override
        && body_session_keys.is_empty()
        && conv_anchor.is_some()
        && let Ok((anchored, explicit)) = state
            .telemetry
            .provider_registry()
            .resolve_for_turn_request(
                &req_uri_path,
                &req_headers,
                &body_session_keys,
                None,
                conv_anchor.as_deref(),
            )
    {
        // The conversation anchor can select a different policy after normalization.
        if anchored.optimization != resolved_provider.optimization {
            let renormalized = serde_json::from_slice(&raw_body)
                .map_err(ProtocolError::from)
                .and_then(|req| {
                    normalize_anthropic_request_with_policy(req, &anchored.optimization)
                });
            match renormalized {
                Ok(turn) => normalized = turn,
                Err(err) => return GatewayError::from(err).into_anthropic_response(),
            }
        }
        resolved_provider = anchored;
        is_explicit_override = explicit;
    }

    drop(raw_body);
    if is_claude_desktop_request_path(&req_uri_path)
        && normalized.auxiliary_task.is_none()
        && let Some(req_model) = normalized.requested_model.as_deref()
    {
        let (_, available) =
            claude_desktop_available_models(&state, &resolved_provider.profile).await;
        match desktop_model(
            &state,
            &resolved_provider.profile,
            req_model,
            normalized.model_selection_effort(),
            &available,
            session_slot_plan.as_ref(),
        ) {
            Ok(Some(id)) => normalized.requested_model = Some(id),
            Ok(None) => {}
            Err(err) => return err.into_anthropic_response(),
        }
    }
    let is_stream = normalized.stream;
    if matches!(
        resolved_provider.optimization.mode(),
        liftgate_types::provider::OptimizationMode::Passthrough
    ) {
        normalized.clear_injected_web_tools();
    }
    let render_opts = AnthropicRenderOptions {
        emit_web_search: normalized.enable_native_web_search
            && !normalized.gateway_web_search_injected,
        emit_web_fetch: normalized.enable_native_web_fetch
            && !normalized.gateway_web_fetch_injected,
        query_hint: extract_search_query_hint(&normalized.messages),
    };
    let msg_id = format!("msg_{}", generate_short_nonce());
    let agy_backend = if resolved_provider.profile.driver == ProviderDriverKind::AgyAcp {
        match state.resolve_agy_backend(&resolved_provider.profile).await {
            Ok(b) => b,
            Err(err) => return GatewayError::from(err).into_anthropic_response(),
        }
    } else {
        Arc::clone(&state.backend)
    };

    let turn_stream = match execute_provider_aware_turn_with_affinity(
        agy_backend,
        Some(Arc::clone(&state.agy_backends)),
        Arc::clone(&state.pool),
        &state.telemetry,
        &state.config,
        resolved_provider,
        TaskProtocol::AnthropicMessages,
        normalized,
        msg_id.clone(),
        &req_headers,
        &body_session_keys,
        conv_anchor.as_deref(),
        is_explicit_override,
    )
    .await
    {
        Ok(s) => s,
        Err(err) => return err.into_anthropic_response(),
    };

    let model_name = if requested_model_echo.trim().is_empty() {
        turn_stream.resolved_model.as_str().to_owned()
    } else {
        requested_model_echo
    };

    if is_stream {
        stream_anthropic_messages(
            turn_stream,
            msg_id,
            model_name,
            render_opts,
            state.config.limits.channel_capacity().get(),
        )
    } else {
        collect_anthropic_messages(turn_stream, msg_id, model_name, render_opts).await
    }
}

async fn collect_anthropic_messages(
    mut turn: ActiveTurnStream,
    msg_id: String,
    model_name: String,
    opts: AnthropicRenderOptions,
) -> Response {
    let mut thinking_text = String::new();
    let mut content: Vec<AnthropicOutputBlock> = Vec::new();
    let mut current_text = String::new();
    let mut tool_uses: Vec<AnthropicOutputBlock> = Vec::new();
    let mut seen_searches: HashMap<String, Option<String>> = HashMap::new();
    let mut search_order: Vec<String> = Vec::new();
    let mut pending_fetch_srv_ids: Vec<(String, String)> = Vec::new();
    let mut web_search_requests: u64 = 0;
    let mut web_fetch_requests: u64 = 0;
    let mut final_usage = AcpUsage::default();
    let mut thinking_blocks: Vec<AnthropicOutputBlock> = Vec::new();

    while let Some(ev) = turn.rx.recv().await {
        match ev {
            TurnEvent::ThoughtDelta(delta) => thinking_text.push_str(&delta),
            TurnEvent::ThoughtSignature(sig) => {
                if !sig.is_empty() {
                    thinking_blocks.push(AnthropicOutputBlock::Thinking {
                        thinking: std::mem::take(&mut thinking_text),
                        signature: sig,
                    });
                }
            }
            TurnEvent::RedactedThinking(data) => {
                if !thinking_text.is_empty() {
                    thinking_blocks.push(AnthropicOutputBlock::Thinking {
                        thinking: std::mem::take(&mut thinking_text),
                        signature: ANTHROPIC_THOUGHT_SIGNATURE.to_owned(),
                    });
                }
                if !data.is_empty() {
                    thinking_blocks.push(AnthropicOutputBlock::RedactedThinking { data });
                }
            }
            TurnEvent::WebSearch {
                call_id,
                status,
                query,
            } => {
                if opts.emit_web_search {
                    match seen_searches.entry(call_id.clone()) {
                        std::collections::hash_map::Entry::Vacant(v) => {
                            search_order.push(call_id);
                            v.insert(query);
                            web_search_requests = web_search_requests.saturating_add(1);
                        }
                        std::collections::hash_map::Entry::Occupied(mut o) => {
                            if query.is_some() {
                                o.insert(query);
                            }
                        }
                    }
                } else if status == "completed" {
                    web_search_requests = web_search_requests.saturating_add(1);
                }
            }
            TurnEvent::WebFetchStart {
                call_id,
                url,
                pattern: _,
            } => {
                if opts.emit_web_fetch {
                    if !current_text.trim().is_empty() {
                        content.push(AnthropicOutputBlock::Text {
                            text: current_text.trim().to_owned(),
                        });
                        current_text.clear();
                    }
                    let srv_id = ensure_srvtoolu_id(&call_id);
                    web_fetch_requests = web_fetch_requests.saturating_add(1);
                    pending_fetch_srv_ids.push((srv_id.clone(), url.clone()));
                    content.push(AnthropicOutputBlock::ServerToolUse {
                        id: srv_id,
                        name: "web_fetch".to_owned(),
                        input: json!({ "url": url }),
                    });
                }
            }
            TurnEvent::WebFetchComplete {
                call_id,
                pattern: _,
                outcome,
            } => {
                if opts.emit_web_fetch {
                    let srv_id = ensure_srvtoolu_id(&call_id);
                    if let Some(pos) = pending_fetch_srv_ids
                        .iter()
                        .position(|(id, _)| id == &srv_id)
                    {
                        pending_fetch_srv_ids.remove(pos);
                    } else {
                        if !current_text.trim().is_empty() {
                            content.push(AnthropicOutputBlock::Text {
                                text: current_text.trim().to_owned(),
                            });
                            current_text.clear();
                        }
                        let outcome_url = outcome.url().to_owned();
                        web_fetch_requests = web_fetch_requests.saturating_add(1);
                        content.push(AnthropicOutputBlock::ServerToolUse {
                            id: srv_id.clone(),
                            name: "web_fetch".to_owned(),
                            input: json!({ "url": outcome_url }),
                        });
                    }
                    content.push(AnthropicOutputBlock::WebFetchToolResult {
                        tool_use_id: srv_id,
                        content: build_anthropic_web_fetch_result_content(&outcome),
                    });
                } else {
                    web_fetch_requests = web_fetch_requests.saturating_add(1);
                }
            }
            TurnEvent::TextDelta(delta) => current_text.push_str(&delta),
            TurnEvent::CommentaryBoundary
            | TurnEvent::AnswerComplete
            | TurnEvent::ClientToolCallStart { .. }
            | TurnEvent::ClientToolCallDelta { .. } => {}
            TurnEvent::ClientToolCall {
                call_id,
                name,
                arguments,
                ..
            } => {
                let input_val: Value = serde_json::from_str(&arguments)
                    .unwrap_or_else(|_| json!({ "raw": arguments }));
                tool_uses.push(AnthropicOutputBlock::ToolUse {
                    id: ensure_toolu_id(&call_id),
                    name,
                    input: input_val,
                });
            }
            TurnEvent::Completed { usage, .. } => {
                final_usage = usage;
                break;
            }
            TurnEvent::Failed(err) => {
                return GatewayError::SharedAcp { source: err }.into_anthropic_response();
            }
        }
    }

    for (srv_id, url) in pending_fetch_srv_ids {
        let synth_outcome = WebFetchOutcome::Error {
            url,
            error_code: "url_not_accessible",
            message: "web fetch did not complete before turn ended".to_owned(),
        };
        content.push(AnthropicOutputBlock::WebFetchToolResult {
            tool_use_id: srv_id,
            content: build_anthropic_web_fetch_result_content(&synth_outcome),
        });
    }

    let mut ordered_blocks = Vec::new();
    if !thinking_text.is_empty() {
        thinking_blocks.push(AnthropicOutputBlock::Thinking {
            thinking: thinking_text,
            signature: ANTHROPIC_THOUGHT_SIGNATURE.to_owned(),
        });
    }
    ordered_blocks.extend(thinking_blocks);

    if !search_order.is_empty() {
        let search_results = build_anthropic_web_search_results(&current_text);
        for cid in &search_order {
            let srv_id = ensure_srvtoolu_id(cid);
            let q = seen_searches
                .get(cid)
                .and_then(Clone::clone)
                .or_else(|| opts.query_hint.clone())
                .unwrap_or_default();
            ordered_blocks.push(AnthropicOutputBlock::ServerToolUse {
                id: srv_id.clone(),
                name: "web_search".to_owned(),
                input: json!({ "query": q }),
            });
            ordered_blocks.push(AnthropicOutputBlock::WebSearchToolResult {
                tool_use_id: srv_id,
                content: search_results.clone(),
            });
        }
    }

    ordered_blocks.extend(content);

    let has_tools = !tool_uses.is_empty();
    let trimmed = current_text.trim();
    if !trimmed.is_empty() || (!has_tools && ordered_blocks.is_empty()) {
        ordered_blocks.push(AnthropicOutputBlock::Text {
            text: if has_tools {
                trimmed.to_owned()
            } else {
                current_text
            },
        });
    }
    ordered_blocks.extend(tool_uses);

    let stop_reason = if has_tools {
        Cow::Borrowed("tool_use")
    } else {
        Cow::Borrowed("end_turn")
    };

    let mut usage = AnthropicUsage::from(final_usage);
    if web_search_requests > 0 || web_fetch_requests > 0 {
        usage.server_tool_use = Some(AnthropicServerToolUsage {
            web_search_requests,
            web_fetch_requests,
        });
    }

    Json(AnthropicMessagesResponse {
        id: msg_id,
        object_type: Cow::Borrowed("message"),
        role: Cow::Borrowed("assistant"),
        model: model_name,
        content: ordered_blocks,
        stop_reason: Some(stop_reason),
        stop_sequence: None,
        usage,
    })
    .into_response()
}
