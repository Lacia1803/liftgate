use super::*;

pub(super) async fn handle_get_provider_response<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    Path((_provider_spec, response_id)): Path<(String, String)>,
) -> Response {
    handle_get_response(State(state), headers, Path(response_id)).await
}

pub(super) async fn handle_get_response<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    Path(response_id): Path<String>,
) -> Response {
    if let Err(err) = check_auth(&headers, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }
    match state.pool.get_response_json(&response_id) {
        Some(raw_json) => ([(header::CONTENT_TYPE, "application/json")], raw_json).into_response(),
        None => GatewayError::NotFound {
            resource: response_id,
        }
        .into_openai_response(),
    }
}

// ============================================================================
// OpenAI `/v1/responses` Handler (Non-Streaming + SSE Streaming)
// ============================================================================

#[derive(Clone, Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "explicit wire-rendering flags for OpenAI Responses output items"
)]
pub(super) struct OpenAiRenderOptions {
    pub(super) emit_web_search_items: bool,
    pub(super) emit_web_fetch_items: bool,
    pub(super) emit_tool_search_items: bool,
    pub(super) include_encrypted_reasoning: bool,
    pub(super) query_hint: Option<String>,
}

/// Id of a turn rejected before it got a response id of its own.
fn rejected_task_id(protocol: TaskProtocol) -> String {
    let prefix = match protocol {
        TaskProtocol::OpenaiResponses => "resp",
        TaskProtocol::AnthropicMessages => "msg",
    };
    format!("{prefix}_{}", generate_short_nonce())
}

/// `model` of a body that does not parse as a full request but is still a JSON object; other
/// fields are skipped without being materialized.
pub(super) fn sniff_requested_model(raw_body: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct ModelOnly {
        #[serde(default)]
        model: Option<String>,
    }
    serde_json::from_slice::<ModelOnly>(raw_body)
        .ok()?
        .model
        .filter(|m| !m.trim().is_empty())
}

/// Keeps an authenticated turn whose body could not be parsed or normalized for failure
/// capture, with the body as received.
pub(super) fn record_unparsed_turn(
    telemetry: &Arc<TelemetryHub>,
    protocol: TaskProtocol,
    requested_model: Option<String>,
    provider_id: Option<&str>,
    raw_body: &[u8],
    err: &GatewayError,
) {
    telemetry.record_unparsed_turn(
        rejected_task_id(protocol),
        protocol,
        requested_model,
        provider_id,
        raw_body,
        liftgate_types::error::format_error_chain(err),
    );
}

/// Keeps a turn whose provider could not be resolved (unknown or disabled provider, invalid
/// route, unreadable provider state) for failure capture. `normalized` uses the default
/// billing-noise policy because no provider policy applies; when normalization fails too, the
/// raw body is kept instead.
pub(super) fn record_unroutable_turn(
    telemetry: &Arc<TelemetryHub>,
    protocol: TaskProtocol,
    requested_model: Option<String>,
    normalized: Result<NormalizedTurnRequest, ProtocolError>,
    raw_body: &[u8],
    err: &GatewayError,
) {
    let provider_id = match err {
        GatewayError::ProviderDisabled { provider_id } => provider_id.as_str(),
        GatewayError::NotFound { resource } => {
            resource.strip_prefix("provider:").unwrap_or(resource)
        }
        _ => "unresolved",
    };
    let Ok(req) = normalized else {
        record_unparsed_turn(
            telemetry,
            protocol,
            requested_model,
            Some(provider_id),
            raw_body,
            err,
        );
        return;
    };
    telemetry.record_rejected_turn(
        rejected_task_id(protocol),
        protocol,
        Some(provider_id),
        None,
        &req,
        liftgate_types::error::format_error_chain(err),
    );
}

pub(super) async fn handle_create_response<B: AcpBackend>(
    State(state): State<AppState<B>>,
    http_req: Request,
) -> Response {
    let req_uri_path = http_req.uri().path().to_owned();
    let req_headers = http_req.headers().clone();
    let raw_body = match read_authenticated_body(&state, http_req).await {
        Ok(body) => body,
        Err(err) => return err.into_openai_response(),
    };
    let req: CreateResponseRequest = match serde_json::from_slice(&raw_body) {
        Ok(parsed) => parsed,
        Err(source) => {
            let err = GatewayError::from(RequestBodyError::from(source));
            record_unparsed_turn(
                &state.telemetry,
                TaskProtocol::OpenaiResponses,
                sniff_requested_model(&raw_body),
                None,
                &raw_body,
                &err,
            );
            return err.into_openai_response();
        }
    };
    let body_session_keys = extract_openai_body_session_keys(&req);
    let (mut resolved_provider, mut is_explicit_override) = match state
        .telemetry
        .provider_registry()
        .resolve_for_turn_request(
            &req_uri_path,
            &req_headers,
            &body_session_keys,
            req.previous_response_id.as_deref(),
            None,
        ) {
        Ok(r) => r,
        Err(err) => {
            record_unroutable_turn(
                &state.telemetry,
                TaskProtocol::OpenaiResponses,
                req.model.clone(),
                normalize_responses_request_with_options(&req, true),
                &raw_body,
                &err,
            );
            return err.into_openai_response();
        }
    };

    let mut normalized = match normalize_responses_request_with_options(
        &req,
        resolved_provider.optimization.strip_billing_noise,
    ) {
        Ok(n) => n,
        Err(err) => {
            let err = GatewayError::from(err);
            record_unparsed_turn(
                &state.telemetry,
                TaskProtocol::OpenaiResponses,
                req.model.clone(),
                Some(resolved_provider.profile.id.as_str()),
                &raw_body,
                &err,
            );
            return err.into_openai_response();
        }
    };
    // Kept only to save requests that fail before normalization; free it before the turn runs.
    drop(raw_body);
    let conv_anchor =
        compute_conversation_anchor_key(normalized.detected_harness, &normalized.messages);
    if !is_explicit_override
        && body_session_keys.is_empty()
        && req.previous_response_id.is_none()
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
        if anchored.optimization.strip_billing_noise
            != resolved_provider.optimization.strip_billing_noise
            && let Ok(renorm) = normalize_responses_request_with_options(
                &req,
                anchored.optimization.strip_billing_noise,
            )
        {
            normalized = renorm;
        }
        resolved_provider = anchored;
        is_explicit_override = explicit;
    }
    let CreateResponseRequest {
        model,
        input,
        instructions,
        previous_response_id,
        tools,
        tool_choice,
        parallel_tool_calls,
        reasoning,
        text,
        include,
        stream: _,
        max_output_tokens,
        temperature,
        top_p,
        store,
        prompt_cache_key: _,
        user: _,
        metadata,
    } = req;
    drop((model, input, reasoning, include));

    let is_stream = normalized.stream;
    normalized.interactive_codex_ui = is_interactive_codex_ui(&req_headers);
    if matches!(
        resolved_provider.optimization.mode(),
        liftgate_types::provider::OptimizationMode::Passthrough
    ) {
        normalized.clear_injected_web_tools();
    }
    let codex_rollover = CodexRollover::plan(
        &req_headers,
        &normalized,
        body_session_keys
            .first()
            .map(String::as_str)
            .or(conv_anchor.as_deref()),
        || {
            ProviderModelMeta::new(&state, &resolved_provider.profile)
                .limits(normalized.requested_model.as_deref().unwrap_or_default())
        },
    );
    let render_opts = OpenAiRenderOptions {
        emit_web_search_items: normalized.enable_native_web_search
            && !normalized.gateway_web_search_injected,
        emit_web_fetch_items: normalized.enable_native_web_fetch
            && !normalized.gateway_web_fetch_injected,
        emit_tool_search_items: tools.iter().any(|t| t.tool_type == "tool_search"),
        include_encrypted_reasoning: normalized.include_encrypted_reasoning,
        query_hint: extract_search_query_hint(&normalized.messages),
    };
    let resp_id = format!("resp_{}", generate_short_nonce());
    let created_at = unix_timestamp_secs();
    let mut base_resp = ResponseObject {
        id: resp_id.clone(),
        object: Cow::Borrowed("response"),
        created_at,
        status: Cow::Borrowed("in_progress"),
        error: None,
        incomplete_details: None,
        instructions,
        max_output_tokens,
        model: normalized.requested_model.clone().unwrap_or_default(),
        output: Vec::new(),
        parallel_tool_calls: parallel_tool_calls.unwrap_or(true),
        previous_response_id,
        store: store.unwrap_or(true),
        temperature: temperature.unwrap_or(1.0),
        text: text.unwrap_or_default(),
        tool_choice: tool_choice.unwrap_or_else(|| json!("auto")),
        tools,
        top_p: top_p.unwrap_or(1.0),
        truncation: Cow::Borrowed("disabled"),
        usage: None,
        metadata: metadata.unwrap_or_default(),
        end_turn: None,
    };

    let channel_cap = state.config.limits.channel_capacity().get();
    let agy_backend = if resolved_provider.profile.driver == ProviderDriverKind::AgyAcp {
        match state.resolve_agy_backend(&resolved_provider.profile).await {
            Ok(b) => b,
            Err(err) => return GatewayError::from(err).into_openai_response(),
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
        TaskProtocol::OpenaiResponses,
        normalized,
        resp_id,
        &req_headers,
        &body_session_keys,
        conv_anchor.as_deref(),
        is_explicit_override,
    )
    .await
    {
        Ok(s) => s,
        Err(err) => {
            if let Some(usage) = codex_rollover
                .as_ref()
                .and_then(|rollover| rollover.claim(&err, state.pool.codex_rollovers()))
            {
                log_codex_rollover(&err, usage);
                return openai_rollover_response(base_resp, usage, is_stream, channel_cap);
            }
            return err.into_openai_response();
        }
    };
    base_resp.model = turn_stream.resolved_model.as_str().to_owned();

    if is_stream {
        stream_openai_responses(
            turn_stream,
            base_resp,
            render_opts,
            Arc::clone(&state.pool),
            channel_cap,
            codex_rollover,
        )
    } else {
        collect_openai_response(
            turn_stream,
            base_resp,
            render_opts,
            &state.pool,
            codex_rollover,
        )
        .await
    }
}

pub(super) fn log_codex_rollover(err: &GatewayError, usage: ResponsesUsage) {
    tracing::warn!(
        error = ?err,
        reported_input_tokens = usage.input_tokens,
        "upstream context overflow answered with an end_turn=false completion so Codex compacts and samples again"
    );
}

/// Completes a Codex turn that overflowed the context window with `end_turn: false` and a
/// usage filling the window, so Codex runs its mid-turn auto-compaction and samples again.
fn openai_rollover_response(
    mut resp: ResponseObject,
    usage: ResponsesUsage,
    is_stream: bool,
    channel_cap: usize,
) -> Response {
    if !is_stream {
        resp.status = Cow::Borrowed("completed");
        resp.usage = Some(usage);
        resp.end_turn = Some(false);
        return Json(resp).into_response();
    }
    let (sse_tx, sse_rx) = mpsc::channel::<Result<Bytes, Infallible>>(channel_cap.max(3));
    tokio::spawn(async move {
        let mut seq: u64 = 0;
        for event in ["response.created", "response.in_progress"] {
            if !send_sse_frame(
                &sse_tx,
                event,
                &json!({
                    "type": event,
                    "sequence_number": next_seq(&mut seq),
                    "response": &resp,
                }),
            )
            .await
            {
                return;
            }
        }
        resp.status = Cow::Borrowed("completed");
        resp.usage = Some(usage);
        resp.end_turn = Some(false);
        let _ = send_sse_frame(
            &sse_tx,
            "response.completed",
            &json!({
                "type": "response.completed",
                "sequence_number": next_seq(&mut seq),
                "response": &resp,
            }),
        )
        .await;
    });
    sse_body_response(sse_rx)
}

async fn collect_openai_response(
    mut turn: ActiveTurnStream,
    mut resp: ResponseObject,
    opts: OpenAiRenderOptions,
    pool: &SessionPool,
    codex_rollover: Option<CodexRollover>,
) -> Response {
    let mut thought_text = String::new();
    let mut msg_text = String::new();
    let mut tool_items: Vec<ResponseOutputItem> = Vec::new();
    let mut search_items: Vec<(String, Option<String>, &'static str)> = Vec::new();
    let mut search_index_by_id: HashMap<String, usize> = HashMap::new();
    let mut fetch_items: Vec<(String, String, Option<String>, &'static str)> = Vec::new();
    let mut fetch_index_by_id: HashMap<String, usize> = HashMap::new();
    let mut final_usage = AcpUsage::default();

    while let Some(ev) = turn.rx.recv().await {
        match ev {
            TurnEvent::ThoughtDelta(delta) => thought_text.push_str(&delta),
            TurnEvent::WebSearch {
                call_id,
                status,
                query,
            } => {
                if opts.emit_web_search_items {
                    let item_status = match status.as_str() {
                        "completed" => "completed",
                        "failed" => "failed",
                        _ => "in_progress",
                    };
                    if !call_id.is_empty()
                        && let Some(&idx) = search_index_by_id.get(&call_id)
                    {
                        if let Some(slot) = search_items.get_mut(idx) {
                            if query.is_some() {
                                slot.1 = query;
                            }
                            slot.2 = item_status;
                        }
                    } else {
                        let idx = search_items.len();
                        if !call_id.is_empty() {
                            search_index_by_id.insert(call_id.clone(), idx);
                        }
                        search_items.push((call_id, query, item_status));
                    }
                }
            }
            TurnEvent::WebFetchStart {
                call_id,
                url,
                pattern,
            } => {
                if opts.emit_web_fetch_items || opts.emit_web_search_items {
                    if !call_id.is_empty()
                        && let Some(&idx) = fetch_index_by_id.get(&call_id)
                    {
                        if let Some(slot) = fetch_items.get_mut(idx) {
                            if !url.is_empty() {
                                slot.1 = url;
                            }
                            if pattern.is_some() {
                                slot.2 = pattern;
                            }
                        }
                    } else {
                        let idx = fetch_items.len();
                        if !call_id.is_empty() {
                            fetch_index_by_id.insert(call_id.clone(), idx);
                        }
                        fetch_items.push((call_id, url, pattern, "in_progress"));
                    }
                }
            }
            TurnEvent::WebFetchComplete {
                call_id,
                pattern,
                outcome,
            } => {
                if opts.emit_web_fetch_items || opts.emit_web_search_items {
                    let (url, item_status) = (
                        outcome.url().to_owned(),
                        if outcome.is_success() {
                            "completed"
                        } else {
                            "failed"
                        },
                    );
                    if !call_id.is_empty()
                        && let Some(&idx) = fetch_index_by_id.get(&call_id)
                    {
                        if let Some(slot) = fetch_items.get_mut(idx) {
                            if !url.is_empty() {
                                slot.1 = url;
                            }
                            if pattern.is_some() {
                                slot.2 = pattern;
                            }
                            slot.3 = item_status;
                        }
                    } else {
                        let idx = fetch_items.len();
                        if !call_id.is_empty() {
                            fetch_index_by_id.insert(call_id.clone(), idx);
                        }
                        fetch_items.push((call_id, url, pattern, item_status));
                    }
                }
            }
            TurnEvent::TextDelta(delta) => msg_text.push_str(&delta),
            TurnEvent::CommentaryBoundary
            | TurnEvent::AnswerComplete
            | TurnEvent::ThoughtSignature(_)
            | TurnEvent::RedactedThinking(_)
            | TurnEvent::ClientToolCallStart { .. }
            | TurnEvent::ClientToolCallDelta { .. } => {}
            TurnEvent::ClientToolCall {
                call_id,
                name,
                arguments,
                is_custom,
            } => {
                tool_items.push(build_openai_client_tool_item(
                    call_id,
                    name,
                    arguments,
                    is_custom,
                    opts.emit_tool_search_items,
                ));
            }
            TurnEvent::Completed { usage, .. } => {
                final_usage = usage;
                break;
            }
            TurnEvent::Failed(err) => {
                let err = GatewayError::SharedAcp { source: err };
                if let Some(usage) = codex_rollover
                    .as_ref()
                    .and_then(|rollover| rollover.claim(&err, pool.codex_rollovers()))
                {
                    log_codex_rollover(&err, usage);
                    return openai_rollover_response(resp, usage, false, 0);
                }
                return err.into_openai_response();
            }
        }
    }

    if !thought_text.trim().is_empty() {
        resp.output.push(ResponseOutputItem::Reasoning {
            id: format!("rs_{}", generate_short_nonce()),
            summary: vec![ReasoningSummaryPart {
                part_type: "summary_text".to_owned(),
                text: thought_text,
            }],
            encrypted_content: opts
                .include_encrypted_reasoning
                .then(|| "agy_reasoning_v1".to_owned()),
        });
    }

    let extracted_links = if !search_items.is_empty() || !fetch_items.is_empty() {
        extract_markdown_links(&msg_text)
    } else {
        Vec::new()
    };
    let ws_sources = build_openai_web_sources(&extracted_links);

    for (ws_id, query, raw_status) in search_items {
        let final_status = if raw_status == "completed" {
            "completed"
        } else {
            "failed"
        };
        resp.output.push(ResponseOutputItem::WebSearchCall {
            id: format!("ws_{}", sanitize_call_suffix(&ws_id)),
            status: final_status.to_owned(),
            action: Some(WebSearchAction {
                action_type: "search".to_owned(),
                query: query.or_else(|| opts.query_hint.clone()),
                url: None,
                pattern: None,
                sources: (!ws_sources.is_empty()).then(|| ws_sources.clone()),
            }),
        });
    }

    for (fetch_id, url, pattern, raw_status) in fetch_items {
        let final_status = if raw_status == "completed" {
            "completed"
        } else {
            "failed"
        };
        resp.output.push(ResponseOutputItem::WebSearchCall {
            id: format!("ws_{}", sanitize_call_suffix(&fetch_id)),
            status: final_status.to_owned(),
            action: Some(build_openai_web_fetch_action(url, pattern)),
        });
    }

    let trimmed_for_check = msg_text.trim();
    if !trimmed_for_check.is_empty() || tool_items.is_empty() {
        let final_text = if tool_items.is_empty() {
            msg_text
        } else {
            trimmed_for_check.to_owned()
        };
        let annotations = if !ws_sources.is_empty() || !extracted_links.is_empty() {
            build_openai_url_annotations(&final_text)
        } else {
            Vec::new()
        };
        let msg_phase = if tool_items.is_empty() {
            "final_answer"
        } else {
            "commentary"
        };
        resp.output.push(ResponseOutputItem::Message {
            id: format!("msg_{}", generate_short_nonce()),
            status: "completed".to_owned(),
            role: "assistant".to_owned(),
            phase: Some(msg_phase.to_owned()),
            content: vec![OutputMessageContentPart {
                part_type: "output_text".to_owned(),
                text: final_text,
                annotations,
            }],
        });
    }

    resp.output.extend(tool_items);
    resp.status = Cow::Borrowed("completed");
    resp.usage = Some(ResponsesUsage::from(final_usage));
    if resp.store {
        pool.store_response(resp.clone());
    }

    Json(resp).into_response()
}
