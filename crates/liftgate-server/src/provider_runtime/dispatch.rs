use liftgate_types::route::{FallbackCondition, RouteFallbackEvent};

use super::*;

/// The environment a stateful provider child (`codex app-server`, `grok`) gets on top of the
/// gateway's: the profile's API key under the driver's variables (when it has one), Codex's
/// upstream base URL, and the effective proxy. Quota probes use the same builder without a key,
/// so they run the CLI exactly as a turn does.
pub(crate) fn stateful_child_env(
    profile: &ProviderProfileConfig,
    api_key: Option<&str>,
    proxy: Option<&ProxyUrl>,
    data_dir: Option<&Path>,
) -> Vec<(String, String)> {
    let mut env = Vec::new();
    if let Some(key) = api_key {
        for env_name in profile.driver.child_api_key_envs() {
            env.push(((*env_name).to_owned(), key.to_owned()));
        }
    }
    if matches!(profile.driver, ProviderDriverKind::CodexAppServer) {
        let upstream_base = profile
            .endpoint
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("https://api.openai.com/v1");
        env.push(("OPENAI_BASE_URL".to_owned(), upstream_base.to_owned()));
    }
    if let Some(dir) = data_dir {
        match profile.driver {
            ProviderDriverKind::CodexAppServer => {
                env.push(("CODEX_HOME".to_owned(), dir.display().to_string()));
            }
            ProviderDriverKind::GrokAcp => {
                env.push(("XDG_CONFIG_HOME".to_owned(), dir.display().to_string()));
            }
            ProviderDriverKind::AgyAcp
            | ProviderDriverKind::OpenAiResponses
            | ProviderDriverKind::AnthropicMessages
            | ProviderDriverKind::GoogleGemini => {}
        }
    }
    if let Some(p) = proxy {
        env.push(("HTTPS_PROXY".to_owned(), p.as_str().to_owned()));
        env.push(("HTTP_PROXY".to_owned(), p.as_str().to_owned()));
    }
    env
}

/// Upstream definition text of one HTTP wire tool: its grammar when sent as a freeform custom tool.
fn native_wire_definition(tool: &NativeWireTool) -> (ForwardedToolKind, String) {
    if tool.is_custom_freeform {
        let grammar = tool
            .custom_format
            .as_ref()
            .map(Value::to_string)
            .unwrap_or_default();
        (ForwardedToolKind::Custom, grammar)
    } else {
        (ForwardedToolKind::Function, tool.input_schema.to_string())
    }
}

/// Mirrors upstream tool definitions 1:1 for full-context capture when no `lg` catalog was planned.
pub(super) fn plain_forwarded_tools(wire_tools: &[NativeWireTool]) -> Vec<CapturedForwardedTool> {
    wire_tools
        .iter()
        .map(|t| {
            let (kind, input_schema) = native_wire_definition(t);
            CapturedForwardedTool {
                bytes: t
                    .name
                    .len()
                    .saturating_add(t.description.as_deref().map_or(0, str::len))
                    .saturating_add(input_schema.len()),
                name: t.name.clone(),
                role: CatalogWireRole::Direct,
                kind,
                description: t.description.clone(),
                input_schema,
                serves: vec![t.name.clone()],
            }
        })
        .collect()
}

/// Rewrites captured catalog definitions that the HTTP codec sends as freeform custom tools.
pub(super) fn apply_native_wire_kinds(
    tools: &mut [CapturedForwardedTool],
    wire_tools: &[NativeWireTool],
) {
    let custom: HashMap<_, _> = wire_tools
        .iter()
        .filter(|w| w.is_custom_freeform)
        .map(|w| (w.name.as_str(), w))
        .collect();
    for tool in tools {
        if let Some(wire) = custom.get(tool.name.as_str()) {
            let old_schema_bytes = tool.input_schema.len();
            (tool.kind, tool.input_schema) = native_wire_definition(wire);
            tool.bytes = tool
                .bytes
                .saturating_sub(old_schema_bytes)
                .saturating_add(tool.input_schema.len());
        }
    }
}

pub(super) fn discovered_to_entries(
    driver: ProviderDriverKind,
    models: Vec<DiscoveredHttpModel>,
) -> Vec<ProviderModelEntry> {
    models
        .into_iter()
        .map(|m| {
            let (window, compact) = match m.context_window_tokens {
                Some(window) => (window, window.saturating_mul(85) / 100),
                None => context_limits_for_driver(&m.id, driver),
            };
            ProviderModelEntry {
                display_name: m.display_name.unwrap_or_else(|| m.id.clone()),
                id: m.id,
                context_window_tokens: window,
                auto_compact_token_limit: compact,
                max_output_tokens: m.max_output_tokens.unwrap_or(32_768),
                supports_reasoning: true,
                supports_vision: true,
                harness_context_window_tokens: None,
                harness_auto_compact_token_limit: None,
            }
        })
        .collect()
}

/// Extracts `<provider_spec>` from `/p/<provider_spec>/...` paths.
#[must_use]
pub fn extract_url_provider_spec(uri_path: &str) -> Option<&str> {
    let rest = uri_path.strip_prefix("/p/")?;
    let (spec, _) = rest.split_once('/')?;
    let trimmed = spec.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// Unified multi-provider turn dispatcher supporting both Camp A stateful sessions and Camp B stateless HTTP APIs.
#[expect(
    clippy::too_many_arguments,
    reason = "turn entrypoint threads backend, pool, telemetry, runtime config, resolved provider, protocol, and normalized request"
)]
pub async fn execute_provider_aware_turn<B: AcpBackend>(
    backend: Arc<B>,
    pool: Arc<SessionPool>,
    telemetry: &Arc<TelemetryHub>,
    cfg: &GatewayRuntimeConfig,
    resolved: ResolvedRequestProvider,
    protocol: TaskProtocol,
    req: NormalizedTurnRequest,
    response_id: String,
) -> Result<ActiveTurnStream, GatewayError> {
    execute_provider_aware_turn_with_affinity(
        backend,
        None,
        pool,
        telemetry,
        cfg,
        resolved,
        protocol,
        req,
        response_id,
        &HeaderMap::new(),
        &[],
        None,
        false,
    )
    .await
}

const MAX_ROUTE_FAILOVER_ATTEMPTS: usize = 8;

/// Classifies an [`AcpError`] into a route [`FallbackCondition`] when eligible for pre-first-byte
/// failover. Exhaustive over all variants so new errors require an explicit decision.
#[must_use]
pub(crate) fn classify_acp_fallback_condition(err: &AcpError) -> Option<FallbackCondition> {
    match err {
        AcpError::UpstreamQuotaExhausted { .. } => Some(FallbackCondition::QuotaExhausted),
        AcpError::UpstreamRateLimited { .. } => Some(FallbackCondition::RateLimited),
        AcpError::ContextLengthExceeded { .. }
        | AcpError::SpawnProcess { .. }
        | AcpError::ProcessGroup { .. }
        | AcpError::MissingStdioPipe { .. }
        | AcpError::TransportClosed
        | AcpError::LineCodec { .. }
        | AcpError::EncodeJson { .. }
        | AcpError::DecodeJson { .. }
        | AcpError::Rpc { .. }
        | AcpError::TurnTimeout { .. }
        | AcpError::UpstreamAgentTerminated { .. }
        | AcpError::CorruptedToolCallStream { .. }
        | AcpError::UnclosedToolCallStream { .. }
        | AcpError::EmptyUpstreamResponse { .. }
        | AcpError::LocalContinuationLimit { .. }
        | AcpError::Cancelled => None,
    }
}

/// Classifies a [`GatewayError`] into a route [`FallbackCondition`] when eligible for
/// pre-first-byte failover. Exhaustive over all variants so new errors require an explicit
/// decision.
#[must_use]
pub(crate) fn classify_fallback_condition(err: &GatewayError) -> Option<FallbackCondition> {
    match err {
        GatewayError::Acp { source } => classify_acp_fallback_condition(source),
        GatewayError::SharedAcp { source } => classify_acp_fallback_condition(source),
        GatewayError::UpstreamProviderHttp {
            status,
            openai_code,
            ..
        } => {
            if *status == StatusCode::PAYMENT_REQUIRED || *openai_code == "insufficient_quota" {
                Some(FallbackCondition::QuotaExhausted)
            } else if *status == StatusCode::TOO_MANY_REQUESTS {
                Some(FallbackCondition::RateLimited)
            } else {
                None
            }
        }
        GatewayError::Unauthorized
        | GatewayError::PayloadTooLarge { .. }
        | GatewayError::NotFound { .. }
        | GatewayError::ProviderDisabled { .. }
        | GatewayError::PreviousResponseNotFound { .. }
        | GatewayError::InvalidBody { .. }
        | GatewayError::Protocol { .. }
        | GatewayError::ProviderState { .. } => None,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "single-attempt driver dispatch threads backend, pools, telemetry, runtime config, resolved provider, protocol, request, and session keys"
)]
async fn dispatch_single_turn_attempt<B: AcpBackend>(
    backend: Arc<B>,
    agy_backends: Option<Arc<crate::agy_instances::AgyBackendPool<B>>>,
    pool: Arc<SessionPool>,
    telemetry: &Arc<TelemetryHub>,
    cfg: &GatewayRuntimeConfig,
    resolved: ResolvedRequestProvider,
    protocol: TaskProtocol,
    req: NormalizedTurnRequest,
    response_id: String,
    client_keys: &[String],
) -> Result<ActiveTurnStream, GatewayError> {
    match resolved.profile.driver {
        ProviderDriverKind::AgyAcp => {
            let attempt_backend = if let Some(pool_ref) = agy_backends.as_ref() {
                let data_dir = telemetry
                    .provider_registry()
                    .resolved_data_dir(&resolved.profile);
                pool_ref
                    .resolve(
                        &resolved.profile,
                        data_dir.as_deref(),
                        resolved.effective_proxy.as_ref(),
                    )
                    .await
                    .map_err(AcpError::from)?
            } else {
                backend
            };
            execute_normalized_turn_with_provider(
                attempt_backend,
                agy_backends,
                pool,
                telemetry,
                cfg,
                resolved.profile.id.as_str().to_owned(),
                resolved.route,
                resolved.optimization,
                protocol,
                req,
                response_id,
            )
            .await
        }
        ProviderDriverKind::OpenAiResponses
        | ProviderDriverKind::AnthropicMessages
        | ProviderDriverKind::GoogleGemini => {
            let mut conversation_keys = client_keys.to_vec();
            if !response_id.trim().is_empty() {
                let own = format!("resp:{}", response_id.trim());
                if !conversation_keys.contains(&own) {
                    conversation_keys.push(own);
                }
            }
            if let Some(anchor) = first_message_anchor(req.detected_harness, &req.messages) {
                conversation_keys.push(anchor);
            }
            execute_stateless_http_turn(
                telemetry,
                cfg,
                resolved,
                protocol,
                req,
                response_id,
                &conversation_keys,
            )
            .await
        }
        ProviderDriverKind::CodexAppServer | ProviderDriverKind::GrokAcp => {
            execute_stateful_dialect_turn(telemetry, cfg, resolved, protocol, req, response_id)
        }
    }
}

struct Turn1AnchorState {
    harness: Option<liftgate_types::harness_prompt::DetectedHarness>,
    first_user: CanonicalMessage,
    pinned_resolved: ResolvedRequestProvider,
    overwrite_affinity: bool,
    acc_text: String,
    acc_thought: String,
    acc_calls: Vec<CanonicalPart>,
}

impl Turn1AnchorState {
    fn observe(&mut self, ev: &TurnEvent, telemetry: &TelemetryHub) {
        match ev {
            TurnEvent::TextDelta(d) => self.acc_text.push_str(d),
            TurnEvent::ThoughtDelta(d) => self.acc_thought.push_str(d),
            TurnEvent::ClientToolCall {
                call_id,
                name,
                arguments,
                is_custom,
            } => {
                self.acc_calls.push(CanonicalPart::ToolCall {
                    call_id: call_id.clone(),
                    name: name.clone(),
                    arguments: arguments.clone(),
                    is_custom: *is_custom,
                });
            }
            TurnEvent::Completed { .. } => {
                let mut parts = Vec::new();
                if !self.acc_thought.is_empty() {
                    parts.push(CanonicalPart::Reasoning(std::mem::take(
                        &mut self.acc_thought,
                    )));
                }
                if !self.acc_text.is_empty() {
                    parts.push(CanonicalPart::Text(std::mem::take(&mut self.acc_text)));
                }
                parts.extend(std::mem::take(&mut self.acc_calls));
                if !parts.is_empty()
                    && let Some(anchor) = compute_conversation_anchor_from_pair(
                        self.harness,
                        &self.first_user,
                        &CanonicalMessage {
                            role: CanonicalRole::Assistant,
                            parts,
                        },
                    )
                {
                    telemetry.provider_registry().record_session_affinity(
                        &[anchor],
                        &self.pinned_resolved,
                        self.overwrite_affinity,
                    );
                }
            }
            TurnEvent::ThoughtSignature(_)
            | TurnEvent::RedactedThinking(_)
            | TurnEvent::WebSearch { .. }
            | TurnEvent::WebFetchStart { .. }
            | TurnEvent::WebFetchComplete { .. }
            | TurnEvent::CommentaryBoundary
            | TurnEvent::AnswerComplete
            | TurnEvent::ClientToolCallStart { .. }
            | TurnEvent::ClientToolCallDelta { .. }
            | TurnEvent::Failed(_) => {}
        }
    }
}

fn wrap_turn_stream_with_prefix_and_anchor(
    turn_stream: &mut ActiveTurnStream,
    first_event: Option<TurnEvent>,
    turn1_anchor: Option<Turn1AnchorState>,
    channel_capacity: usize,
    telemetry: &Arc<TelemetryHub>,
) {
    if first_event.is_none() && turn1_anchor.is_none() {
        return;
    }
    let mut inner_rx = std::mem::replace(&mut turn_stream.rx, {
        let (_tx, rx) = mpsc::channel(1);
        rx
    });
    let (proxy_tx, proxy_rx) = mpsc::channel(channel_capacity);
    turn_stream.rx = proxy_rx;
    let telemetry_ref = Arc::clone(telemetry);
    tokio::spawn(async move {
        let mut anchor = turn1_anchor;
        if let Some(ev) = first_event {
            if let Some(state) = anchor.as_mut() {
                state.observe(&ev, &telemetry_ref);
            }
            if proxy_tx.send(ev).await.is_err() {
                return;
            }
        }
        while let Some(ev) = inner_rx.recv().await {
            if let Some(state) = anchor.as_mut() {
                state.observe(&ev, &telemetry_ref);
            }
            if proxy_tx.send(ev).await.is_err() {
                break;
            }
        }
    });
}

#[expect(
    clippy::too_many_arguments,
    reason = "top-level turn entrypoint binds per-session provider affinity before dispatching to the selected driver"
)]
pub async fn execute_provider_aware_turn_with_affinity<B: AcpBackend>(
    backend: Arc<B>,
    agy_backends: Option<Arc<crate::agy_instances::AgyBackendPool<B>>>,
    pool: Arc<SessionPool>,
    telemetry: &Arc<TelemetryHub>,
    cfg: &GatewayRuntimeConfig,
    resolved: ResolvedRequestProvider,
    protocol: TaskProtocol,
    req: NormalizedTurnRequest,
    response_id: String,
    req_headers: &HeaderMap,
    body_session_keys: &[String],
    conv_anchor: Option<&str>,
    is_explicit_override: bool,
) -> Result<ActiveTurnStream, GatewayError> {
    let mut client_keys = collect_all_session_lookup_keys(
        req_headers,
        body_session_keys,
        req.previous_response_id.as_deref(),
        conv_anchor,
    );
    let has_explicit_client_id = !client_keys.is_empty();
    if matches!(protocol, TaskProtocol::OpenaiResponses) && !response_id.trim().is_empty() {
        client_keys.push(format!("resp:{}", response_id.trim()));
    }

    // For stateless multi-turn harnesses that send neither session headers nor metadata IDs
    // (e.g. Claude Desktop), capture `(User_1, Assistant_1)` at the end of Turn 1 so Turn 2+
    // stays deterministically pinned to this session's provider.
    let turn1_anchor_info =
        if !has_explicit_client_id && conv_anchor.is_none() && req.auxiliary_task.is_none() {
            first_conversational_user_message(&req.messages)
                .cloned()
                .map(|u0| (req.detected_harness, u0))
        } else {
            None
        };

    let channel_capacity = cfg.limits.channel_capacity().get();

    // Direct non-route requests keep the zero-overhead fast path without peeking the first event.
    if resolved.route_id.is_none() {
        let mut attempt_req = req;
        if !resolved.optimization.prompt_distillation {
            attempt_req.allow_prompt_distillation = false;
        }
        if let Some(pinned_model) = &resolved.pinned_model {
            attempt_req.requested_model = Some(pinned_model.as_str().to_owned());
        }
        if let Err(err) = apply_hosted_web_policy(&mut attempt_req, &resolved) {
            return Err(reject_before_task(
                telemetry,
                &resolved,
                protocol,
                &attempt_req,
                &response_id,
                err.into(),
            ));
        }
        if !client_keys.is_empty() {
            telemetry.provider_registry().record_session_affinity(
                &client_keys,
                &resolved,
                is_explicit_override,
            );
        }
        let turn1_anchor = turn1_anchor_info.map(|(harness, first_user)| Turn1AnchorState {
            harness,
            first_user,
            pinned_resolved: resolved.clone(),
            overwrite_affinity: is_explicit_override,
            acc_text: String::new(),
            acc_thought: String::new(),
            acc_calls: Vec::new(),
        });
        let mut turn_stream = dispatch_single_turn_attempt(
            backend,
            agy_backends,
            pool,
            telemetry,
            cfg,
            resolved,
            protocol,
            attempt_req,
            response_id,
            &client_keys,
        )
        .await?;
        wrap_turn_stream_with_prefix_and_anchor(
            &mut turn_stream,
            None,
            turn1_anchor,
            channel_capacity,
            telemetry,
        );
        return Ok(turn_stream);
    }

    // Orchestrated `route:<id>` path: pre-first-byte failover with passive cooldowns and affinity
    // re-pinning. Once a non-failure event is observed from a member, we commit to that stream.
    let base_req = req;
    let mut current_resolved = resolved;
    let mut tried_providers: Vec<ProviderId> = Vec::new();

    loop {
        let mut attempt_req = base_req.clone();
        if !current_resolved.optimization.prompt_distillation {
            attempt_req.allow_prompt_distillation = false;
        }
        if let Some(pinned_model) = &current_resolved.pinned_model {
            attempt_req.requested_model = Some(pinned_model.as_str().to_owned());
        }
        if let Err(err) = apply_hosted_web_policy(&mut attempt_req, &current_resolved) {
            return Err(reject_before_task(
                telemetry,
                &current_resolved,
                protocol,
                &attempt_req,
                &response_id,
                err.into(),
            ));
        }

        let dispatch_res = dispatch_single_turn_attempt(
            Arc::clone(&backend),
            agy_backends.clone(),
            Arc::clone(&pool),
            telemetry,
            cfg,
            current_resolved.clone(),
            protocol,
            attempt_req,
            response_id.clone(),
            &client_keys,
        )
        .await;

        let err = match dispatch_res {
            Ok(mut turn_stream) => {
                let first_event = turn_stream.rx.recv().await;
                if let Some(TurnEvent::Failed(acp_err)) = first_event {
                    GatewayError::SharedAcp { source: acp_err }
                } else {
                    let overwrite = is_explicit_override || !tried_providers.is_empty();
                    if !client_keys.is_empty() {
                        telemetry.provider_registry().record_session_affinity(
                            &client_keys,
                            &current_resolved,
                            overwrite,
                        );
                    }
                    let turn1_anchor =
                        turn1_anchor_info.map(|(harness, first_user)| Turn1AnchorState {
                            harness,
                            first_user,
                            pinned_resolved: current_resolved.clone(),
                            overwrite_affinity: overwrite,
                            acc_text: String::new(),
                            acc_thought: String::new(),
                            acc_calls: Vec::new(),
                        });
                    wrap_turn_stream_with_prefix_and_anchor(
                        &mut turn_stream,
                        first_event,
                        turn1_anchor,
                        channel_capacity,
                        telemetry,
                    );
                    return Ok(turn_stream);
                }
            }
            Err(err) => err,
        };

        if let Some(route_id) = current_resolved.route_id.clone()
            && tried_providers.len().saturating_add(1) < MAX_ROUTE_FAILOVER_ATTEMPTS
            && let Some(reason) = classify_fallback_condition(&err)
            && let Ok(mut next_resolved) = telemetry.provider_registry().resolve_route_fallback(
                &route_id,
                &current_resolved.profile.id,
                current_resolved.pinned_model.as_ref(),
                reason,
                &tried_providers,
                None,
            )
        {
            next_resolved.route = current_resolved.route;
            telemetry
                .provider_registry()
                .record_route_fallback_event(RouteFallbackEvent {
                    timestamp_secs: unix_timestamp_ms() / 1000,
                    session_key: client_keys.first().cloned().unwrap_or_default(),
                    route_id: route_id.clone(),
                    from_provider: current_resolved.profile.id.clone(),
                    from_model: current_resolved.pinned_model.clone(),
                    to_provider: next_resolved.profile.id.clone(),
                    to_model: next_resolved.pinned_model.clone(),
                    reason,
                });
            telemetry.notify_change();
            tracing::warn!(
                route = %route_id,
                from = %current_resolved.profile.id,
                to = %next_resolved.profile.id,
                reason = %reason,
                "route member failed pre-first-byte; failing over"
            );
            tried_providers.push(current_resolved.profile.id);
            current_resolved = next_resolved;
            continue;
        }

        return Err(err);
    }
}

/// Extracts ordered session/thread keys from HTTP request headers across Codex CLI/App,
/// Claude Code, OpenCode, Oh My Pi (`omp`), and custom API clients.
#[must_use]
pub fn extract_header_session_keys(headers: &HeaderMap) -> Vec<String> {
    let mut out = Vec::new();
    for (hdr, prefix) in [
        ("x-liftgate-session-id", "sess:id:"),
        ("x-liftgate-session", "sess:id:"),
        ("x-codex-parent-thread-id", "sess:thread:"),
    ] {
        if let Some(val) = headers.get(hdr).and_then(|v| v.to_str().ok()) {
            push_affinity_key(&mut out, prefix, val);
        }
    }
    if let Some(raw_meta) = headers
        .get("x-codex-turn-metadata")
        .and_then(|v| v.to_str().ok())
        && raw_meta.len() <= 16_384
        && let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw_meta)
    {
        for (field, prefix) in [
            ("parent_thread_id", "sess:thread:"),
            ("thread_id", "sess:thread:"),
            ("session_id", "sess:id:"),
        ] {
            if let Some(s) = map.get(field).and_then(Value::as_str) {
                push_affinity_key(&mut out, prefix, s);
            }
        }
    }
    for (hdr, prefix) in [
        ("thread-id", "sess:thread:"),
        ("thread_id", "sess:thread:"),
        ("session-id", "sess:id:"),
        ("session_id", "sess:id:"),
        ("x-opencode-session", "sess:id:"),
        ("x-opencode-session-id", "sess:id:"),
        ("x-omp-session", "sess:id:"),
        ("x-omp-session-id", "sess:id:"),
        ("x-pi-session-id", "sess:id:"),
        ("x-dsh-session-id", "sess:id:"),
        ("x-session-affinity", "sess:id:"),
        ("x-claude-session-id", "sess:id:"),
        ("x-session-id", "sess:id:"),
        ("conversation-id", "sess:id:"),
        ("conversation_id", "sess:id:"),
        ("x-conversation-id", "sess:id:"),
    ] {
        if let Some(val) = headers.get(hdr).and_then(|v| v.to_str().ok()) {
            push_affinity_key(&mut out, prefix, val);
        }
    }
    out
}

/// Computes a deterministic `(User_1, Assistant_1)` conversation anchor key when `messages`
/// contains at least one prior assistant turn, binding headerless multi-turn clients (such as
/// Claude Desktop) to their initial provider without colliding across distinct new chats.
#[must_use]
pub fn compute_conversation_anchor_key(
    harness: Option<liftgate_types::harness_prompt::DetectedHarness>,
    messages: &[CanonicalMessage],
) -> Option<String> {
    let (u0_idx, first_user) = messages
        .iter()
        .enumerate()
        .find(|(_, m)| is_conversational_anchor_user_message(m))?;
    let first_assistant = messages
        .get(u0_idx + 1..)?
        .iter()
        .find(|m| m.role == CanonicalRole::Assistant && !m.parts.is_empty())?;
    compute_conversation_anchor_from_pair(harness, first_user, first_assistant)
}

fn compute_conversation_anchor_from_pair(
    harness: Option<liftgate_types::harness_prompt::DetectedHarness>,
    first_user: &CanonicalMessage,
    first_assistant: &CanonicalMessage,
) -> Option<String> {
    let harness_tag = match harness {
        Some(liftgate_types::harness_prompt::DetectedHarness::Codex) => "anchor-codex",
        Some(liftgate_types::harness_prompt::DetectedHarness::ClaudeCode) => "anchor-claude",
        Some(liftgate_types::harness_prompt::DetectedHarness::OpenCode) => "anchor-opencode",
        Some(liftgate_types::harness_prompt::DetectedHarness::Omp) => "anchor-omp",
        Some(liftgate_types::harness_prompt::DetectedHarness::Pi) => "anchor-pi",
        Some(liftgate_types::harness_prompt::DetectedHarness::Dsh) => "anchor-dsh",
        Some(liftgate_types::harness_prompt::DetectedHarness::Generic) | None => "anchor-generic",
    };
    let tag_model = ModelId::try_new(harness_tag).ok()?;
    let pair = [first_user.clone(), first_assistant.clone()];
    let digest = liftgate_types::session_key::hash_dialogue_state(&tag_model, &pair);
    Some(format!(
        "conv:{}",
        liftgate_types::session_key::format_conversation_hash_hex(&digest)
    ))
}

/// Stable conversation key from the harness and its first conversational user message, for
/// clients that send neither session ids nor `previous_response_id`.
fn first_message_anchor(
    harness: Option<liftgate_types::harness_prompt::DetectedHarness>,
    messages: &[CanonicalMessage],
) -> Option<String> {
    let first_user = first_conversational_user_message(messages)?;
    let tag = ModelId::try_new(match harness {
        Some(h) => h.id(),
        None => "generic",
    })
    .ok()?;
    let digest =
        liftgate_types::session_key::hash_dialogue_state(&tag, std::slice::from_ref(first_user));
    Some(format!("first:{}", format_conversation_hash_hex(&digest)))
}

pub(super) const HOSTED_WEB_NOTE: &str = "<web_tools>Use the provider’s built-in web tools for current information. Invoke them directly, not through the workspace orchestrator.</web_tools>";

pub(super) fn response_id_stem(response_id: &str) -> &str {
    response_id
        .strip_prefix("resp_")
        .or_else(|| response_id.strip_prefix("msg_"))
        .unwrap_or(response_id)
}

fn first_conversational_user_message(messages: &[CanonicalMessage]) -> Option<&CanonicalMessage> {
    messages
        .iter()
        .find(|m| is_conversational_anchor_user_message(m))
}

fn is_conversational_anchor_user_message(msg: &CanonicalMessage) -> bool {
    if msg.role != CanonicalRole::User {
        return false;
    }
    msg.parts.iter().any(|p| match p {
        CanonicalPart::Text(t) => {
            let trimmed = t.trim();
            !trimmed.is_empty() && extract_pure_developer_block(trimmed).is_none()
        }
        CanonicalPart::ImageBase64 { .. } => true,
        CanonicalPart::Reasoning(_)
        | CanonicalPart::SignedThinking { .. }
        | CanonicalPart::RedactedThinking { .. }
        | CanonicalPart::ToolCall { .. }
        | CanonicalPart::ToolResult { .. } => false,
    })
}

pub(super) fn collect_all_session_lookup_keys(
    headers: &HeaderMap,
    body_session_keys: &[String],
    previous_response_id: Option<&str>,
    conv_anchor: Option<&str>,
) -> Vec<String> {
    let mut out = extract_header_session_keys(headers);
    for k in body_session_keys {
        if !out.contains(k) {
            out.push(k.clone());
        }
    }
    if let Some(prev) = previous_response_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        push_affinity_key(&mut out, "resp:", prev);
    }
    if let Some(anchor) = conv_anchor.map(str::trim).filter(|s| !s.is_empty()) {
        let owned = anchor.to_owned();
        if !out.contains(&owned) {
            out.push(owned);
        }
    }
    out
}

pub(super) fn stateful_command(
    resolved: &ResolvedRequestProvider,
    dialect: StatefulDialect,
    effective_native_web_search: bool,
) -> (PathBuf, Vec<String>) {
    let program = resolved
        .profile
        .command
        .clone()
        .or_else(|| {
            resolved
                .profile
                .driver
                .default_binary_name()
                .and_then(which_in_path)
        })
        .unwrap_or_else(|| {
            PathBuf::from(
                resolved
                    .profile
                    .driver
                    .default_binary_name()
                    .unwrap_or("codex"),
            )
        });
    let mut args = if resolved.profile.command_args.is_empty() {
        dialect.default_args_for_program(&program, effective_native_web_search)
    } else {
        resolved.profile.command_args.clone()
    };
    if resolved.profile.command_args.is_empty()
        && matches!(dialect, StatefulDialect::CodexAppServer)
        && resolved
            .api_key
            .as_deref()
            .is_some_and(|k| !k.trim().is_empty())
    {
        // Store explicit provider API keys strictly in child memory (`AuthCredentialsStoreMode::Ephemeral`),
        // never mutating the caller's `~/.codex/auth.json` or OS keyring.
        args.push("-c".to_owned());
        args.push("cli_auth_credentials_store=\"ephemeral\"".to_owned());
    }

    (program, args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use liftgate_types::provider::{ProviderDriverKind, ProviderId, ProviderProfileConfig};
    use std::path::Path;

    #[test]
    fn stateful_child_env_sets_codex_home_only_for_isolated_instances() {
        let builtin = ProviderProfileConfig::builtin(
            ProviderId::try_new("codex-app-server").unwrap(),
            ProviderDriverKind::CodexAppServer,
        );
        let env_builtin = stateful_child_env(&builtin, None, None, None);
        assert!(
            !env_builtin.iter().any(|(k, _)| k == "CODEX_HOME"),
            "built-in codex-app-server without data_dir must not override CODEX_HOME"
        );

        let isolated = ProviderProfileConfig::builtin(
            ProviderId::try_new("codex-app-server-2").unwrap(),
            ProviderDriverKind::CodexAppServer,
        );
        let custom_dir = Path::new("/tmp/codex-work");
        let env_isolated = stateful_child_env(&isolated, None, None, Some(custom_dir));
        assert!(
            env_isolated
                .iter()
                .any(|(k, v)| k == "CODEX_HOME" && v == &custom_dir.display().to_string()),
            "isolated codex instance must set CODEX_HOME"
        );
    }
}
