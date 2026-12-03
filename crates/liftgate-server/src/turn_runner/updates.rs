use super::*;

/// Reconciles `PromptTurnResult.usage` (which `agy acp` sums across all internal `search_web` /
/// retry sub-calls inside a single `session/prompt` RPC) with true single-window context occupancy
/// so Codex and Claude Code neither miss compaction on warm deltas nor prematurely auto-compact
/// when `cached_read_tokens` is multiplied across 5–7 internal sub-steps.
pub(super) fn reconcile_turn_context_usage(
    mut usage: AcpUsage,
    state: &TurnStreamState,
    initial_context_used: u64,
    outbound_prompt_bytes: usize,
) -> AcpUsage {
    if state.turn_peak_context_used > 0 {
        let authoritative_total = if state.tainted_session {
            state.peak_context_used
        } else {
            state.turn_peak_context_used
        };
        usage.output_tokens = usage.output_tokens.min(authoritative_total);
        usage.thought_tokens = usage.thought_tokens.min(usage.output_tokens);
        let target_input = authoritative_total.saturating_sub(usage.output_tokens);
        let reported_input = usage
            .input_tokens
            .saturating_add(usage.cached_read_tokens)
            .saturating_add(usage.cached_write_tokens);
        if reported_input < target_input {
            usage.input_tokens = usage
                .input_tokens
                .saturating_add(target_input - reported_input);
        } else if reported_input > target_input {
            let rep_u128 = u128::from(reported_input);
            let tgt_u128 = u128::from(target_input);
            let new_cached_read =
                u64::try_from((u128::from(usage.cached_read_tokens) * tgt_u128) / rep_u128)
                    .unwrap_or(0);
            let new_cached_write =
                u64::try_from((u128::from(usage.cached_write_tokens) * tgt_u128) / rep_u128)
                    .unwrap_or(0)
                    .min(target_input.saturating_sub(new_cached_read));
            usage.cached_read_tokens = new_cached_read;
            usage.cached_write_tokens = new_cached_write;
            usage.input_tokens = target_input
                .saturating_sub(new_cached_read)
                .saturating_sub(new_cached_write);
        }
        usage.total_tokens = target_input.saturating_add(usage.output_tokens);
        return usage;
    }

    let single_call_ceiling = initial_context_used
        .saturating_add(((outbound_prompt_bytes / 3) as u64).max(24_576))
        .saturating_add(24_576);
    let mut reported_input = usage
        .input_tokens
        .saturating_add(usage.cached_read_tokens)
        .saturating_add(usage.cached_write_tokens);
    if usage.cached_read_tokens > single_call_ceiling
        && reported_input > single_call_ceiling.saturating_mul(2)
        && let Some(denom) = std::num::NonZeroU64::new(single_call_ceiling)
    {
        let est_subcalls = (reported_input / denom).max(2);
        if let Some(subcalls) = std::num::NonZeroU64::new(est_subcalls) {
            usage.cached_read_tokens /= subcalls;
            usage.cached_write_tokens /= subcalls;
            usage.input_tokens /= subcalls;
            reported_input = usage
                .input_tokens
                .saturating_add(usage.cached_read_tokens)
                .saturating_add(usage.cached_write_tokens);
        }
    }

    let required_input = state.peak_context_used.saturating_sub(usage.output_tokens);
    usage.input_tokens = usage
        .input_tokens
        .saturating_add(required_input.saturating_sub(reported_input));
    usage.total_tokens = usage
        .input_tokens
        .saturating_add(usage.cached_read_tokens)
        .saturating_add(usage.cached_write_tokens)
        .saturating_add(usage.output_tokens);
    usage
}

pub(super) fn accumulate_usage(acc: &mut AcpUsage, step: AcpUsage) {
    acc.input_tokens = acc.input_tokens.saturating_add(step.input_tokens);
    acc.output_tokens = acc.output_tokens.saturating_add(step.output_tokens);
    acc.cached_read_tokens = acc
        .cached_read_tokens
        .saturating_add(step.cached_read_tokens);
    acc.cached_write_tokens = acc
        .cached_write_tokens
        .saturating_add(step.cached_write_tokens);
    acc.thought_tokens = acc.thought_tokens.saturating_add(step.thought_tokens);
    acc.total_tokens = acc.total_tokens.saturating_add(step.total_tokens);
}

pub(super) const WARM_ACP_FIRST_ACTIVITY_BASE_SECS: u64 = 60;
pub(super) const WARM_ACP_FIRST_ACTIVITY_MAX_SECS: u64 = 90;
pub(super) const COLD_ACP_FIRST_ACTIVITY_BASE_SECS: u64 = 90;
pub(super) const COLD_ACP_FIRST_ACTIVITY_MAX_SECS: u64 = 150;
const FIRST_ACTIVITY_BYTES_PER_EXTRA_SEC: usize = 16 * 1024;

const _: () = assert!(
    WARM_ACP_FIRST_ACTIVITY_MAX_SECS >= WARM_ACP_FIRST_ACTIVITY_BASE_SECS,
    "warm first-activity ceiling must be at least the warm base timeout"
);
const _: () = assert!(
    COLD_ACP_FIRST_ACTIVITY_BASE_SECS >= WARM_ACP_FIRST_ACTIVITY_BASE_SECS
        && COLD_ACP_FIRST_ACTIVITY_MAX_SECS >= COLD_ACP_FIRST_ACTIVITY_BASE_SECS,
    "cold full-replay first-activity budget must be at least the warm budget"
);

pub(super) fn estimate_acp_blocks_bytes(blocks: &[AcpPromptBlock]) -> usize {
    blocks
        .iter()
        .map(|b| match b {
            AcpPromptBlock::Text { text } => text.len(),
            AcpPromptBlock::Image { .. } => 8_192,
        })
        .sum()
}

/// Maximum silent wait before an ACP step emits any meaningful generation, tool, or error frame.
///
/// `agy acp 1.5.20+` blocks silently inside internal HTTP retries or wedged proxy streams without
/// emitting per-attempt `session/update` banners, while downstream SSE `: keep-alive` frames keep
/// Codex App's stream timer perpetually satisfied. Bounding pre-first-activity silence lets warm
/// sessions retire a wedged worker and replay onto a fresh one (and cold sessions fail fast
/// instead of stalling until the 30-minute whole-turn ceiling).
pub(super) fn acp_first_activity_budget(
    reused_existing_worker: bool,
    outbound_prompt_bytes: usize,
) -> Duration {
    let extra_secs = u64::try_from(outbound_prompt_bytes / FIRST_ACTIVITY_BYTES_PER_EXTRA_SEC)
        .unwrap_or(u64::MAX);
    let secs = if reused_existing_worker {
        WARM_ACP_FIRST_ACTIVITY_BASE_SECS
            .saturating_add(extra_secs)
            .min(WARM_ACP_FIRST_ACTIVITY_MAX_SECS)
    } else {
        COLD_ACP_FIRST_ACTIVITY_BASE_SECS
            .saturating_add(extra_secs)
            .min(COLD_ACP_FIRST_ACTIVITY_MAX_SECS)
    };
    Duration::from_secs(secs)
}

/// Returns `true` when `upd` represents real model generation, current-step tool invocation, or
/// error progress.
///
/// Excludes pre-LLM metadata (`UsageUpdate`, `Unknown`) as well as trailing `ToolCallUpdate`
/// completions emitted immediately after a resumed MCP `tools/call` HTTP reply returns to `agy acp`
/// before the next `streamGenerateContent` request has started.
pub(super) fn is_meaningful_acp_step_activity(
    upd: &SessionUpdatePayload,
    state: &TurnStreamState,
) -> bool {
    match upd {
        SessionUpdatePayload::AgentThoughtChunk { content }
        | SessionUpdatePayload::AgentMessageChunk { content } => !content.text.is_empty(),
        SessionUpdatePayload::ToolCall { .. } | SessionUpdatePayload::Error { .. } => true,
        SessionUpdatePayload::ToolCallUpdate {
            tool_call_id,
            name,
            kind,
            title,
            ..
        } => {
            state.active_searches.contains_key(tool_call_id)
                || state.seen_search_ids.contains(tool_call_id)
                || state.active_fetches.contains_key(tool_call_id)
                || state.seen_fetch_ids.contains(tool_call_id)
                || is_acp_web_search(kind, name, title)
                || is_acp_web_fetch(kind, name)
        }
        SessionUpdatePayload::UsageUpdate { .. } | SessionUpdatePayload::Unknown => false,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "helper borrows existing buffers from `run_turn_pipeline` to avoid reallocations"
)]
pub(super) async fn forward_acp_update(
    upd: SessionUpdatePayload,
    req: &NormalizedTurnRequest,
    task_guard: &ActiveTaskGuard,
    banner_filter: &mut AcpBannerFilter,
    filter_out: &mut String,
    parser: Option<&mut IncrementalToolParser>,
    state: &mut TurnStreamState,
    events_tx: &mpsc::Sender<TurnEvent>,
    cancel: &CancellationToken,
) -> bool {
    if state.halted_post_tool_runaway {
        return true;
    }
    match upd {
        SessionUpdatePayload::AgentThoughtChunk { content } => {
            if !content.text.is_empty() {
                if let Some(open_name) = state.take_open_streamed_tool_name() {
                    tracing::warn!(
                        tool = %open_name,
                        "aborting active streamed XML tool call interrupted by ACP reasoning sub-step before closing tag"
                    );
                    state.truncated_tool_abort = Some(open_name);
                    return true;
                }
                if state.emitted_client_tool {
                    tracing::info!(
                        "short-circuiting post-tool internal ACP reasoning sub-step because XML tool call was already captured"
                    );
                    state.halted_post_tool_runaway = true;
                    return true;
                }
                let thought_chars = content.text.chars().count();
                state.step_thought_chars = state.step_thought_chars.saturating_add(thought_chars);
                task_guard.record_thought(&content.text);
                if !emit_commentary_boundary_if_needed(state, events_tx, cancel).await {
                    return false;
                }
                if req.include_thinking && !req.omit_thinking_text {
                    return send_cancel_safe(
                        events_tx,
                        TurnEvent::ThoughtDelta(content.text),
                        cancel,
                    )
                    .await;
                }
            }
            true
        }
        SessionUpdatePayload::ToolCall {
            tool_call_id,
            name,
            status,
            kind,
            title,
            args,
            raw_input,
        } => {
            if let Some(open_name) = state.take_open_streamed_tool_name() {
                tracing::warn!(
                    tool = %open_name,
                    acp_tool = %name,
                    acp_kind = %kind,
                    "aborting active streamed XML tool call interrupted by native ACP tool call before closing tag"
                );
                state.truncated_tool_abort = Some(open_name);
                return true;
            }
            if let Some(mcp_bare) = name.strip_prefix(ACP_MCP_TOOL_PREFIX) {
                if matches!(
                    mcp_bare,
                    READ_CONTEXT_SPILL_MCP_NAME | SEARCH_CLIENT_TOOLS_MCP_NAME
                ) {
                    task_guard.mark_thinking_ttft();
                } else {
                    task_guard.mark_calling_client_tool();
                }
                return emit_commentary_boundary_if_needed(state, events_tx, cancel).await;
            }
            if state.emitted_client_tool {
                tracing::info!(
                    acp_tool = %name,
                    acp_kind = %kind,
                    "short-circuiting post-tool native ACP tool call because XML tool call was already captured"
                );
                state.tainted_session = true;
                state.halted_post_tool_runaway = true;
                return true;
            }
            if !emit_commentary_boundary_if_needed(state, events_tx, cancel).await {
                return false;
            }
            if is_acp_web_search(&kind, &name, &title) {
                if state.seen_search_ids.insert(tool_call_id.clone()) {
                    task_guard.record_web_search();
                }
                let query = extract_acp_search_query(raw_input.as_deref(), args.as_deref(), &title);
                let phase = classify_acp_tool_status(&status);
                let normalized_status = match phase {
                    AcpToolStatusKind::Completed => "completed".to_owned(),
                    AcpToolStatusKind::Failed => "failed".to_owned(),
                    AcpToolStatusKind::InProgress => {
                        if !tool_call_id.is_empty() {
                            state
                                .active_searches
                                .insert(tool_call_id.clone(), query.clone());
                        }
                        status
                    }
                };
                return send_cancel_safe(
                    events_tx,
                    TurnEvent::WebSearch {
                        call_id: tool_call_id,
                        status: normalized_status,
                        query,
                    },
                    cancel,
                )
                .await;
            }
            if is_acp_web_fetch(&kind, &name) {
                if state.seen_fetch_ids.insert(tool_call_id.clone()) {
                    task_guard.record_web_fetch();
                }
                let (extracted_url, pattern) =
                    extract_acp_fetch_target(raw_input.as_deref(), args.as_deref(), &title);
                let url = extracted_url.unwrap_or_default();
                let phase = classify_acp_tool_status(&status);
                if phase == AcpToolStatusKind::InProgress {
                    if !tool_call_id.is_empty() {
                        state
                            .active_fetches
                            .insert(tool_call_id.clone(), (url.clone(), pattern.clone()));
                    }
                    return send_cancel_safe(
                        events_tx,
                        TurnEvent::WebFetchStart {
                            call_id: tool_call_id,
                            url,
                            pattern,
                        },
                        cancel,
                    )
                    .await;
                }
                if !send_cancel_safe(
                    events_tx,
                    TurnEvent::WebFetchStart {
                        call_id: tool_call_id.clone(),
                        url: url.clone(),
                        pattern: pattern.clone(),
                    },
                    cancel,
                )
                .await
                {
                    return false;
                }
                let outcome = match phase {
                    AcpToolStatusKind::Completed | AcpToolStatusKind::InProgress => {
                        WebFetchOutcome::Success {
                            url,
                            title: (!title.trim().is_empty()).then(|| title.trim().to_owned()),
                            media_type: "text/html".to_owned(),
                            content: String::new(),
                        }
                    }
                    AcpToolStatusKind::Failed => WebFetchOutcome::Error {
                        url,
                        error_code: "url_not_accessible",
                        message: if title.trim().is_empty() {
                            format!("native ACP web fetch ended with status `{status}`")
                        } else {
                            title.trim().to_owned()
                        },
                    },
                };
                return send_cancel_safe(
                    events_tx,
                    TurnEvent::WebFetchComplete {
                        call_id: tool_call_id,
                        pattern,
                        outcome,
                    },
                    cancel,
                )
                .await;
            }
            true
        }
        SessionUpdatePayload::ToolCallUpdate {
            tool_call_id,
            name,
            status,
            kind,
            title,
            args,
            raw_input,
        } => {
            if name.starts_with(ACP_MCP_TOOL_PREFIX) {
                return emit_commentary_boundary_if_needed(state, events_tx, cancel).await;
            }
            let new_query = extract_acp_search_query(raw_input.as_deref(), args.as_deref(), &title);
            let is_known_search = state.active_searches.contains_key(&tool_call_id)
                || state.seen_search_ids.contains(&tool_call_id)
                || is_acp_web_search(&kind, &name, &title);
            if is_known_search {
                if !emit_commentary_boundary_if_needed(state, events_tx, cancel).await {
                    return false;
                }
                if !tool_call_id.is_empty() && state.seen_search_ids.insert(tool_call_id.clone()) {
                    task_guard.record_web_search();
                }
                let phase = classify_acp_tool_status(&status);
                let (normalized_status, merged_query) = match phase {
                    AcpToolStatusKind::Completed => {
                        let prev = state.active_searches.remove(&tool_call_id).flatten();
                        ("completed".to_owned(), new_query.or(prev))
                    }
                    AcpToolStatusKind::Failed => {
                        let prev = state.active_searches.remove(&tool_call_id).flatten();
                        ("failed".to_owned(), new_query.or(prev))
                    }
                    AcpToolStatusKind::InProgress => {
                        let entry = state
                            .active_searches
                            .entry(tool_call_id.clone())
                            .or_default();
                        if new_query.is_some() {
                            entry.clone_from(&new_query);
                        }
                        (status, entry.clone())
                    }
                };
                return send_cancel_safe(
                    events_tx,
                    TurnEvent::WebSearch {
                        call_id: tool_call_id,
                        status: normalized_status,
                        query: merged_query,
                    },
                    cancel,
                )
                .await;
            }
            let is_known_fetch = state.active_fetches.contains_key(&tool_call_id)
                || state.seen_fetch_ids.contains(&tool_call_id)
                || is_acp_web_fetch(&kind, &name);
            if is_known_fetch {
                if !emit_commentary_boundary_if_needed(state, events_tx, cancel).await {
                    return false;
                }
                if !tool_call_id.is_empty() && state.seen_fetch_ids.insert(tool_call_id.clone()) {
                    task_guard.record_web_fetch();
                }
                let (new_url, new_pat) =
                    extract_acp_fetch_target(raw_input.as_deref(), args.as_deref(), &title);
                let phase = classify_acp_tool_status(&status);
                if phase != AcpToolStatusKind::InProgress {
                    let had_started = state.active_fetches.remove(&tool_call_id);
                    let (prev_url, prev_pat) = had_started.clone().unwrap_or_default();
                    let resolved_url = new_url.unwrap_or(prev_url);
                    let resolved_pat = new_pat.or(prev_pat);
                    if had_started.is_none()
                        && !send_cancel_safe(
                            events_tx,
                            TurnEvent::WebFetchStart {
                                call_id: tool_call_id.clone(),
                                url: resolved_url.clone(),
                                pattern: resolved_pat.clone(),
                            },
                            cancel,
                        )
                        .await
                    {
                        return false;
                    }
                    let outcome = match phase {
                        AcpToolStatusKind::Completed | AcpToolStatusKind::InProgress => {
                            WebFetchOutcome::Success {
                                url: resolved_url,
                                title: (!title.trim().is_empty()).then(|| title.trim().to_owned()),
                                media_type: "text/html".to_owned(),
                                content: String::new(),
                            }
                        }
                        AcpToolStatusKind::Failed => WebFetchOutcome::Error {
                            url: resolved_url,
                            error_code: "url_not_accessible",
                            message: if title.trim().is_empty() {
                                format!("native ACP web fetch ended with status `{status}`")
                            } else {
                                title.trim().to_owned()
                            },
                        },
                    };
                    return send_cancel_safe(
                        events_tx,
                        TurnEvent::WebFetchComplete {
                            call_id: tool_call_id,
                            pattern: resolved_pat,
                            outcome,
                        },
                        cancel,
                    )
                    .await;
                }
                let entry = state.active_fetches.entry(tool_call_id).or_default();
                if let Some(u) = new_url {
                    entry.0 = u;
                }
                if new_pat.is_some() {
                    entry.1 = new_pat;
                }
                return true;
            }
            true
        }
        SessionUpdatePayload::AgentMessageChunk { content } => {
            state.step_text_chars = state
                .step_text_chars
                .saturating_add(content.text.chars().count());
            filter_out.clear();
            banner_filter.feed(&content.text, filter_out);
            if filter_out.is_empty() {
                return true;
            }
            state.parsed_buf.clear();
            if let Some(xml_parser) = parser {
                xml_parser.feed(filter_out, &mut state.parsed_buf);
            } else {
                state
                    .parsed_buf
                    .push(ParsedStreamItem::TextDelta(std::mem::take(filter_out)));
            }
            emit_parsed_items(req, task_guard, state, events_tx, cancel).await
        }
        SessionUpdatePayload::Error { message, error } => {
            let detail = format_update_error_detail(&message, error.as_deref());
            if !detail.is_empty() {
                let sig = classify_upstream_error_text(&detail)
                    .unwrap_or(UpstreamBannerSignal::FatalAgentError);
                banner_filter.record_external_signal(sig, detail);
            }
            true
        }
        SessionUpdatePayload::UsageUpdate { used, size } => {
            state.observe_usage_update(used, size);
            true
        }
        SessionUpdatePayload::Unknown => true,
    }
}

pub(super) fn format_update_error_detail(message: &str, error: Option<&RawValue>) -> String {
    let trimmed_msg = message.trim();
    let raw_err = error
        .map(|r| r.get().trim())
        .filter(|s| !s.is_empty() && *s != "null" && *s != "{}");
    match (trimmed_msg.is_empty(), raw_err) {
        (false, Some(raw)) if !trimmed_msg.contains(raw) => format!("{trimmed_msg} — {raw}"),
        (false, _) => trimmed_msg.to_owned(),
        (true, Some(raw)) => raw.to_owned(),
        (true, None) => String::new(),
    }
}

pub(super) fn upgrade_gateway_error(err: GatewayError, model: &ModelId) -> GatewayError {
    match err {
        GatewayError::Acp { source } => GatewayError::Acp {
            source: upgrade_acp_error(source, model),
        },
        GatewayError::SharedAcp { source } => {
            if let AcpError::Rpc { message, .. } = source.as_ref()
                && let Some(sig) = classify_upstream_error_text(message)
            {
                let upgraded = signal_to_acp_error(sig, model, message.clone());
                return GatewayError::SharedAcp {
                    source: Arc::new(upgraded),
                };
            }
            GatewayError::SharedAcp { source }
        }
        GatewayError::Unauthorized
        | GatewayError::PayloadTooLarge { .. }
        | GatewayError::NotFound { .. }
        | GatewayError::ProviderDisabled { .. }
        | GatewayError::InvalidBody { .. }
        | GatewayError::Protocol { .. }
        | GatewayError::UpstreamProviderHttp { .. }
        | GatewayError::PreviousResponseNotFound { .. }
        | GatewayError::ProviderState { .. } => err,
    }
}

pub(super) fn upgrade_acp_error(err: AcpError, model: &ModelId) -> AcpError {
    match err {
        AcpError::Rpc {
            method,
            code,
            message,
        } => {
            if let Some(sig) = classify_upstream_error_text(&message) {
                signal_to_acp_error(sig, model, message)
            } else {
                AcpError::Rpc {
                    method,
                    code,
                    message,
                }
            }
        }
        AcpError::SpawnProcess { .. }
        | AcpError::ProcessGroup { .. }
        | AcpError::MissingStdioPipe { .. }
        | AcpError::TransportClosed
        | AcpError::LineCodec { .. }
        | AcpError::EncodeJson { .. }
        | AcpError::DecodeJson { .. }
        | AcpError::TurnTimeout { .. }
        | AcpError::UpstreamRateLimited { .. }
        | AcpError::UpstreamQuotaExhausted { .. }
        | AcpError::UpstreamAgentTerminated { .. }
        | AcpError::CorruptedToolCallStream { .. }
        | AcpError::UnclosedToolCallStream { .. }
        | AcpError::LocalContinuationLimit { .. }
        | AcpError::EmptyUpstreamResponse { .. }
        | AcpError::Cancelled
        | AcpError::ContextLengthExceeded { .. } => err,
    }
}

pub(super) fn signal_to_acp_error(
    sig: UpstreamBannerSignal,
    model: &ModelId,
    detail: String,
) -> AcpError {
    match sig {
        UpstreamBannerSignal::QuotaExhausted => AcpError::UpstreamQuotaExhausted {
            model: model.as_str().to_owned(),
            detail,
        },
        UpstreamBannerSignal::ContextLengthExceeded => AcpError::ContextLengthExceeded {
            model: model.as_str().to_owned(),
            detail,
        },
        UpstreamBannerSignal::RateLimited => AcpError::UpstreamRateLimited {
            model: model.as_str().to_owned(),
            detail,
        },
        UpstreamBannerSignal::FatalAgentError => AcpError::UpstreamAgentTerminated { detail },
    }
}

pub(super) fn build_zero_output_error(
    model: &ModelId,
    stop_reason: &str,
    turn_error: Option<&str>,
    suppressed_banners: &[String],
    recent_stderr: &[String],
) -> AcpError {
    let mut first_hint: Option<String> = None;
    let candidates = turn_error
        .into_iter()
        .chain(suppressed_banners.iter().map(String::as_str))
        .chain(recent_stderr.iter().rev().map(String::as_str));

    for raw in candidates {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if first_hint.is_none() {
            first_hint = Some(trimmed.to_owned());
        }
        if let Some(sig) = classify_upstream_error_text(trimmed) {
            return signal_to_acp_error(sig, model, trimmed.to_owned());
        }
    }

    AcpError::EmptyUpstreamResponse {
        model: model.as_str().to_owned(),
        stop_reason: if stop_reason.trim().is_empty() {
            "end_turn".to_owned()
        } else {
            stop_reason.to_owned()
        },
        detail: first_hint,
    }
}
