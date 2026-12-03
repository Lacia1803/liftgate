use super::*;

pub(super) fn delta_messages_to_vision_blocks(delta: &[CanonicalMessage]) -> Vec<AcpPromptBlock> {
    let mut blocks = Vec::new();
    for msg in delta {
        for part in &msg.parts {
            match part {
                CanonicalPart::Text(t) if !t.trim().is_empty() => {
                    blocks.push(AcpPromptBlock::Text { text: t.clone() });
                }
                CanonicalPart::ToolResult { output, .. } if !output.trim().is_empty() => {
                    blocks.push(AcpPromptBlock::Text {
                        text: output.clone(),
                    });
                }
                CanonicalPart::ImageBase64 { media_type, data } => {
                    blocks.push(AcpPromptBlock::Image {
                        data: data.clone(),
                        mime_type: media_type.clone(),
                    });
                }
                _ => {}
            }
        }
    }
    blocks
}

pub(super) fn replace_delta_images_with_vision_text(
    delta: &mut Vec<CanonicalMessage>,
    replacement_blocks: &[AcpPromptBlock],
) {
    for msg in &mut *delta {
        msg.parts
            .retain(|part| !matches!(part, CanonicalPart::ImageBase64 { .. }));
    }
    let mut report_only = String::new();
    for block in replacement_blocks {
        if let AcpPromptBlock::Text { text } = block
            && let Some(pos) = text.find("<ephemeral_vision_inspection")
            && let Some(tail) = text.get(pos..)
        {
            if !report_only.is_empty() {
                report_only.push('\n');
            }
            report_only.push_str(tail.trim());
        }
    }
    if !report_only.is_empty() {
        delta.push(CanonicalMessage {
            role: CanonicalRole::User,
            parts: vec![CanonicalPart::Text(report_only)],
        });
    }
}

fn is_developer_instructions_block(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed.starts_with("<developer_instructions>")
        && trimmed.ends_with("</developer_instructions>")
}

#[cfg(test)]
pub(super) fn sanitize_mcp_tool_result_text(
    raw_output: &str,
    client_tool_name: &str,
    spill_store: &mut Option<SpillStore>,
) -> (String, bool) {
    sanitize_mcp_tool_result_text_with_policy(
        raw_output,
        client_tool_name,
        spill_store,
        &OptimizationPolicy::optimized(),
        None,
    )
}

pub(super) fn sanitize_mcp_tool_result_text_with_policy(
    raw_output: &str,
    client_tool_name: &str,
    spill_store: &mut Option<SpillStore>,
    optimization: &OptimizationPolicy,
    patch_arguments: Option<&str>,
) -> (String, bool) {
    let agy_caps = liftgate_types::provider::ProviderCapabilities::for_driver(
        liftgate_types::provider::ProviderDriverKind::AgyAcp,
    );
    let allow_spill = agy_caps.effective_spill_limit(optimization).is_some();
    if !optimization.strip_billing_noise && !allow_spill && !optimization.code_mode_enhancements {
        return (raw_output.to_owned(), false);
    }
    let term_clean: std::borrow::Cow<'_, str> = if optimization.strip_billing_noise {
        let billing_clean = strip_billing_noise(raw_output);
        std::borrow::Cow::Owned(scrub_terminal_control_noise(&billing_clean).into_owned())
    } else {
        std::borrow::Cow::Borrowed(raw_output)
    };
    let is_patch_tool = client_tool_name.eq_ignore_ascii_case("apply_patch")
        || client_tool_name.eq_ignore_ascii_case("patch");
    if is_patch_tool {
        if optimization.code_mode_enhancements
            && let Some(diag) =
                crate::tool_calls::diagnose_apply_patch_failure(&term_clean, patch_arguments)
        {
            return (diag, false);
        }
        if !crate::tool_calls::reports_apply_patch_failure(&term_clean) {
            return (term_clean.into_owned(), false);
        }
    }
    let mut spilled = false;
    let mut sanitized = if allow_spill
        && spill_store.is_some()
        && term_clean.len() > MAX_INLINE_MCP_TOOL_RESULT_WITH_SPILL_BYTES
    {
        spilled = true;
        let label = format!("tool_result:{client_tool_name}");
        truncate_head_tail_lines_with_spill(
            &term_clean,
            MAX_INLINE_MCP_TOOL_RESULT_WITH_SPILL_BYTES,
            &label,
            spill_store,
        )
    } else if allow_spill && term_clean.len() > MAX_SINGLE_MCP_TOOL_RESULT_BYTES {
        spilled = true;
        let label = format!("tool_result:{client_tool_name}");
        truncate_head_tail_lines_with_spill(
            &term_clean,
            MAX_SINGLE_MCP_TOOL_RESULT_BYTES,
            &label,
            spill_store,
        )
    } else {
        term_clean.into_owned()
    };
    if !optimization.code_mode_enhancements {
        return (sanitized, spilled);
    }
    if client_tool_name == "apply_patch"
        && sanitized
            .trim_start()
            .starts_with("apply_patch verification failed:")
    {
        sanitized.push_str(
            "\n[Hint: `apply_patch` is atomic across files (no files in this call were modified). Re-read the mismatched file's exact target line range verbatim first (or call `mcp_lg_read_context_spill` if prior file output was truncated), then re-apply the patch with 1-3 exact unchanged context lines.]",
        );
    } else if matches!(client_tool_name, "exec" | "execute")
        && crate::tool_calls::reports_script_failure(&sanitized)
    {
        if sanitized.contains("SyntaxError:") && sanitized.contains("JSON.parse") {
            sanitized.push_str(
                "\n[Hint: `tools.exec_command(...).output` merges `stdout` + `stderr` (e.g. CLI `hint:` / `warning:` lines) and prepends truncation headers past `max_output_tokens`; redirect `2>/dev/null` and emit a single JSON document (or parse NDJSON line-by-line) before calling `JSON.parse`.]",
            );
        } else if sanitized.contains("apply_patch verification failed:") {
            sanitized.push_str(
                "\n[Hint: re-read the failed file's exact target line range verbatim first, then invoke top-level `mcp_lg_apply_patch` directly for 1-4 files (which runs 0-RTT V4A preflight without JS string escaping) or wrap 5+ file patches in `await Promise.allSettled(...)` so one hunk mismatch does not abort the script.]",
            );
        } else if sanitized.contains("SyntaxError:") {
            sanitized.push_str(
                "\n[Hint: JavaScript syntax error in Code Mode script — check for unescaped backticks (`` ` ``) or `${...}` interpolations inside template literals; use JSON-quoted strings or invoke top-level `mcp_lg_apply_patch` directly instead of embedding raw patch/markdown text in JS backticks.]",
            );
        } else if sanitized.contains("unknown field `toolSummary`") {
            sanitized.push_str(
                "\n[Hint: `toolSummary` is usually a top-level MCP wire parameter; nested `tools.*(...)` methods inside Code Mode `exec` take only the target tool's declared schema fields.]",
            );
        } else if sanitized.contains("ReferenceError:") {
            if references_host_js_global(&sanitized) {
                sanitized.push_str(
                    "\n[Hint: Code Mode `exec` runs in a bare V8 isolate without Node/DOM globals (`Buffer`, `require`, `fs`, `process`, `console`); use `text(...)` for output, `btoa(...)`/`atob(...)` or `Uint8Array` for base64/binary data, and `tools.exec_command(...)` for shell/Python/file operations.]",
                );
            } else {
                sanitized.push_str(
                    "\n[Hint: Unbound identifier in Code Mode `exec` — if a shell/awk/Python `${var}` expansion was placed inside a JS backtick template literal, escape it as `\\${var}` or pass a JSON-quoted command string.]",
                );
            }
        }
    }
    if crate::tool_calls::reports_command_launch_or_rejection(&sanitized)
        == Some(ToolCallErrorKind::SandboxRejected)
    {
        sanitized.push_str("\n[Hint: The caller denied this command. Check its permission policy before retrying.]");
    }
    (sanitized, spilled)
}

fn references_host_js_global(text: &str) -> bool {
    const HOST_GLOBALS: &[&str] = &[
        "Buffer is not defined",
        "require is not defined",
        "process is not defined",
        "console is not defined",
        "__dirname is not defined",
        "__filename is not defined",
        "fs is not defined",
        "path is not defined",
        "os is not defined",
        "fetch is not defined",
        "window is not defined",
        "document is not defined",
    ];
    HOST_GLOBALS.iter().any(|needle| text.contains(needle))
}

pub(super) struct BuiltMcpToolReplies {
    pub(super) replies: Vec<(String, McpToolCallReply)>,
    pub(super) diag_blocks: Arc<[AcpPromptBlock]>,
    pub(super) total_results: usize,
    pub(super) spilled_results: usize,
}

pub(super) fn build_mcp_tool_replies_with_policy(
    pending_calls: &[PendingMcpCallInfo],
    delta_messages: &[CanonicalMessage],
    tools_delta_xml: Option<&str>,
    spill_store: &mut Option<SpillStore>,
    optimization: &OptimizationPolicy,
    task_guard: &ActiveTaskGuard,
) -> BuiltMcpToolReplies {
    let telemetry = task_guard.hub();
    let mut result_images: HashMap<String, Vec<crate::tool_calls::ToolOutputImage>> =
        trailing_tool_results(delta_messages)
            .into_iter()
            .filter(|r| !r.images.is_empty())
            .map(|r| (strip_call_prefix(r.call_id).to_owned(), r.images))
            .collect();
    let pending_set: HashSet<&str> = pending_calls
        .iter()
        .map(|p| p.nonce_suffix.as_str())
        .collect();

    let mut matched_results: HashMap<String, (String, bool)> =
        HashMap::with_capacity(pending_calls.len());
    let mut extra_xml_results: Vec<(String, String, bool)> = Vec::new();
    let mut followup_texts: Vec<String> = Vec::new();
    let mut followup_images: Vec<(String, String)> = Vec::new();

    for msg in delta_messages {
        for part in &msg.parts {
            match part {
                CanonicalPart::ToolResult {
                    call_id,
                    output,
                    is_error,
                } => {
                    let norm = strip_call_prefix(call_id);
                    if pending_set.contains(norm) {
                        let slot = matched_results
                            .entry(norm.to_owned())
                            .or_insert_with(|| (String::new(), false));
                        if !slot.0.is_empty() && !output.is_empty() {
                            slot.0.push('\n');
                        }
                        slot.0.push_str(output);
                        slot.1 |= *is_error;
                    } else {
                        extra_xml_results.push((call_id.clone(), output.clone(), *is_error));
                    }
                }
                CanonicalPart::Text(text) => {
                    if is_developer_instructions_block(text) {
                        continue;
                    }
                    let cleaned: std::borrow::Cow<'_, str> = if optimization.strip_billing_noise {
                        std::borrow::Cow::Owned(strip_billing_noise(text))
                    } else {
                        std::borrow::Cow::Borrowed(text)
                    };
                    let trimmed = cleaned.trim();
                    if !trimmed.is_empty() {
                        followup_texts.push(trimmed.to_owned());
                    }
                }
                CanonicalPart::ImageBase64 { media_type, data } => {
                    followup_images.push((media_type.clone(), data.clone()));
                }
                CanonicalPart::Reasoning(_)
                | CanonicalPart::SignedThinking { .. }
                | CanonicalPart::RedactedThinking { .. }
                | CanonicalPart::ToolCall { .. } => {}
            }
        }
    }

    let total_pending = pending_calls.len();
    let mut replies = Vec::with_capacity(total_pending);
    let mut diag_summary = String::new();
    let mut total_results = 0usize;
    let mut spilled_results = 0usize;

    for (idx, pending) in pending_calls.iter().enumerate() {
        let (raw_out, is_error) = matched_results
            .remove(&pending.nonce_suffix)
            .unwrap_or_else(|| (String::new(), false));
        let is_patch_tool = pending.client_name.eq_ignore_ascii_case("apply_patch")
            || pending.client_name.eq_ignore_ascii_case("patch");
        let patch_args = if is_patch_tool {
            telemetry
                .tool_call_detail(&pending.call_id)
                .and_then(|d| d.client_arguments)
        } else {
            None
        };
        let effective_is_error = is_error
            || (is_patch_tool && crate::tool_calls::reports_apply_patch_failure(&raw_out))
            || crate::tool_calls::reports_command_launch_or_rejection(&raw_out).is_some()
            || (matches!(pending.client_name.as_str(), "exec" | "execute")
                && crate::tool_calls::reports_script_failure(&raw_out));
        let (sanitized, did_spill) = sanitize_mcp_tool_result_text_with_policy(
            &raw_out,
            &pending.client_name,
            spill_store,
            optimization,
            patch_args.as_deref(),
        );
        if sanitized != raw_out {
            task_guard.record_tool_result_rewrite(
                &pending.call_id,
                &pending.nonce_suffix,
                &pending.client_name,
                &raw_out,
                &sanitized,
                did_spill,
            );
        }
        telemetry.finish_client_tool_call(
            &pending.call_id,
            &raw_out,
            Some(&sanitized),
            effective_is_error,
            did_spill,
            result_images
                .remove(&pending.nonce_suffix)
                .unwrap_or_default(),
        );
        total_results = total_results.saturating_add(1);
        if did_spill {
            spilled_results = spilled_results.saturating_add(1);
        }
        if !diag_summary.is_empty() {
            diag_summary.push('\n');
        }
        diag_summary.push_str(&format!(
            "[mcp_tool_result name=\"{}\" id=\"{}\" is_error={}]\n{}",
            pending.client_name, pending.call_id, effective_is_error, sanitized
        ));

        let mut content = vec![McpContentItem::Text { text: sanitized }];

        if idx + 1 == total_pending {
            for (xml_id, xml_out, xml_err) in &extra_xml_results {
                let (clean_xml, xml_spilled) = sanitize_mcp_tool_result_text_with_policy(
                    xml_out,
                    "xml_tool",
                    spill_store,
                    optimization,
                    None,
                );
                total_results = total_results.saturating_add(1);
                if xml_spilled {
                    spilled_results = spilled_results.saturating_add(1);
                }
                content.push(McpContentItem::Text {
                    text: format!(
                        "<client_tool_result tool_call_id=\"{xml_id}\" is_error=\"{xml_err}\">\n{clean_xml}\n</client_tool_result>"
                    ),
                });
            }
            if let Some(td_xml) = tools_delta_xml
                && !td_xml.trim().is_empty()
            {
                content.push(McpContentItem::Text {
                    text: td_xml.to_owned(),
                });
            }
            if !followup_texts.is_empty() {
                let joined = followup_texts.join("\n\n");
                content.push(McpContentItem::Text {
                    text: format!("<user_followup_message>\n{joined}\n</user_followup_message>"),
                });
            }
            for (mime_type, data) in &followup_images {
                content.push(McpContentItem::Image {
                    data: data.clone(),
                    mime_type: mime_type.clone(),
                });
            }
        }

        replies.push((
            pending.nonce_suffix.clone(),
            McpToolCallReply {
                content,
                is_error: effective_is_error,
            },
        ));
    }

    let diag_blocks: Arc<[AcpPromptBlock]> =
        Arc::from(vec![AcpPromptBlock::Text { text: diag_summary }]);
    BuiltMcpToolReplies {
        replies,
        diag_blocks,
        total_results,
        spilled_results,
    }
}

const fn estimate_tokens_from_chars(chars: usize) -> u64 {
    (chars.saturating_add(3) / 4) as u64
}

pub(super) fn estimate_step_mcp_usage(
    u_k: u64,
    is_cold_first_step: bool,
    prev_prompt_tokens: u64,
    step_thought_chars: usize,
    step_text_chars: usize,
    step_tool_arg_chars: usize,
) -> AcpUsage {
    let total_out_chars = step_thought_chars
        .saturating_add(step_text_chars)
        .saturating_add(step_tool_arg_chars);
    let est_out = estimate_tokens_from_chars(total_out_chars).max(1).min(u_k);
    let est_thought = estimate_tokens_from_chars(step_thought_chars).min(est_out);
    let p_k = u_k.saturating_sub(est_out);
    let cached_read = if is_cold_first_step {
        0
    } else if prev_prompt_tokens >= 4_096 {
        prev_prompt_tokens.saturating_sub(2_300).min(p_k)
    } else {
        0
    };
    let input = p_k.saturating_sub(cached_read);
    AcpUsage {
        input_tokens: input,
        output_tokens: est_out,
        cached_read_tokens: cached_read,
        cached_write_tokens: 0,
        thought_tokens: est_thought,
        total_tokens: u_k,
    }
}

pub(super) fn compute_final_mcp_step_usage(
    authoritative_sum: AcpUsage,
    accounted_prior: AcpUsage,
    u_m: u64,
    fallback_context_used: u64,
) -> AcpUsage {
    let rem = authoritative_sum.saturating_sub(accounted_prior);
    let auth_prompt = authoritative_sum.total_prompt_tokens();
    let prior_prompt = accounted_prior.total_prompt_tokens();
    let prior_overestimated_cache = prior_prompt > 0
        && auth_prompt > 0
        && u128::from(accounted_prior.cached_read_tokens) * u128::from(auth_prompt)
            > u128::from(authoritative_sum.cached_read_tokens) * u128::from(prior_prompt);
    let (prompt, output_tokens, total_tokens) = if u_m > 0 {
        let output = rem.output_tokens.min(u_m);
        (u_m - output, output, u_m)
    } else {
        // Subtract totals before apportioning the prompt. Clamping each estimated
        // category separately inflates usage when an earlier step overstated cache reads.
        let prompt = auth_prompt.saturating_sub(prior_prompt);
        (
            prompt,
            rem.output_tokens,
            prompt
                .saturating_add(rem.output_tokens)
                .max(fallback_context_used),
        )
    };
    let mut cached_read_tokens = rem.cached_read_tokens.min(prompt);
    if prior_overestimated_cache {
        let proportional = u128::from(prompt) * u128::from(authoritative_sum.cached_read_tokens)
            / u128::from(auth_prompt);
        cached_read_tokens = cached_read_tokens.max(u64::try_from(proportional).unwrap_or(prompt));
    }
    let uncached = prompt - cached_read_tokens;
    let cached_write_tokens = rem.cached_write_tokens.min(uncached);
    AcpUsage {
        input_tokens: uncached - cached_write_tokens,
        cached_read_tokens,
        cached_write_tokens,
        output_tokens,
        thought_tokens: rem.thought_tokens.min(output_tokens),
        total_tokens,
    }
}

/// Harness profile and orchestration mode that a turn's tool calls are attributed to.
pub(super) fn tool_attribution(
    mcp_handle: Option<&Arc<McpSessionHandle>>,
    protocol: TaskProtocol,
    client_tools: &[liftgate_types::canonical::CanonicalToolSpec],
) -> (&'static str, Option<&'static str>) {
    if let Some(handle) = mcp_handle {
        let catalog = handle.catalog();
        return (
            catalog.profile_id,
            catalog.orchestrator_contract().map(|c| c.mode_id()),
        );
    }
    if client_tools.is_empty() {
        return (GENERIC_HARNESS_PROFILE, None);
    }
    let hint = match protocol {
        TaskProtocol::OpenaiResponses => ProtocolHint::OpenAiResponses,
        TaskProtocol::AnthropicMessages => ProtocolHint::AnthropicMessages,
    };
    (detect_harness(hint, client_tools).id(), None)
}

/// Route of a call forwarded to the client, judged by the wire tool the model invoked.
fn client_tool_route(wire_mcp_name: &str) -> ToolCallRoute {
    if wire_mcp_name.starts_with(NAMESPACE_HUB_MCP_PREFIX) {
        ToolCallRoute::NamespaceHub
    } else if wire_mcp_name == CALL_CLIENT_TOOL_MCP_NAME {
        ToolCallRoute::GenericDispatcher
    } else {
        ToolCallRoute::ClientRoundtrip
    }
}

/// Start of a call answered inside the gateway.
pub(super) fn local_tool_start(
    route: ToolCallRoute,
    wire_mcp_name: &str,
    wire_arguments: String,
) -> ToolCallStart {
    ToolCallStart {
        call_id: format!("lg_{}", generate_short_nonce()),
        route,
        wire_tool_name: format!("{ACP_MCP_TOOL_PREFIX}{wire_mcp_name}"),
        client_tool_name: None,
        is_orchestrator: false,
        code_language: None,
        wire_arguments,
        client_arguments: None,
        v4a_auto_repaired: false,
    }
}

fn mcp_reply_text(reply: &McpToolCallReply) -> String {
    let mut text = String::new();
    for item in &reply.content {
        if let McpContentItem::Text { text: chunk } = item {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(chunk);
        }
    }
    text
}

/// Records a 0-RTT search, spill read, preflight rejection, or disabled-tool reply.
pub(super) fn record_local_mcp_reply(
    task_guard: &ActiveTaskGuard,
    wire_mcp_name: &str,
    wire_arguments: String,
    reply: &McpToolCallReply,
    kind: LocalReplyKind,
    started_ms: u64,
) {
    let (route, status, error_kind) =
        crate::tool_calls::local_reply_classification(kind, reply.is_error);
    task_guard.record_local_tool_call(
        local_tool_start(route, wire_mcp_name, wire_arguments),
        ToolCallOutcome::local(mcp_reply_text(reply), status, error_kind),
        started_ms,
    );
}

pub(super) const MAX_CONSECUTIVE_DISABLED_MCP_REJECTIONS: u8 = 3;

pub(super) const MAX_CONSECUTIVE_PREFLIGHT_MCP_REJECTIONS: u8 = 4;

pub(super) struct ForwardedMcpCall {
    pub(super) client_name: String,
    pub(super) arguments: String,
    pub(super) is_custom: bool,
    pub(super) reply_tx: oneshot::Sender<McpToolCallReply>,
    /// MCP-local tool name the model invoked (`exec`, `ns__github`, `call_client_tool`, ...).
    pub(super) wire_mcp_name: String,
    /// Arguments exactly as the model sent them to the wire tool.
    pub(super) wire_arguments: String,
    /// The virtualizer's V4A auto-repair rewrote the patch (judged on the unwrapped call, so hub
    /// and dispatcher envelopes never look like repairs).
    pub(super) patch_repaired: bool,
}

pub(super) fn record_forwarded_mcp_call(
    forwarded: ForwardedMcpCall,
    task_guard: &ActiveTaskGuard,
    state: &mut TurnStreamState,
    is_first_in_prompt_turn: bool,
    active_tools: &[liftgate_types::canonical::CanonicalToolSpec],
) -> (
    PendingMcpCallInfo,
    oneshot::Sender<McpToolCallReply>,
    TurnEvent,
    usize,
) {
    let ForwardedMcpCall {
        client_name,
        arguments,
        is_custom,
        reply_tx,
        wire_mcp_name,
        wire_arguments,
        patch_repaired,
    } = forwarded;
    let arg_chars = arguments.chars().count();
    let nonce_suffix = generate_short_nonce();
    let call_id = format!("call_{nonce_suffix}");

    let is_orchestrator = active_tools
        .iter()
        .find(|t| t.name == client_name)
        .is_some_and(is_code_mode_orchestrator_tool);
    task_guard.begin_tool_call(ToolCallStart {
        call_id: call_id.clone(),
        route: client_tool_route(&wire_mcp_name),
        wire_tool_name: format!("{ACP_MCP_TOOL_PREFIX}{wire_mcp_name}"),
        client_tool_name: Some(client_name.clone()),
        is_orchestrator,
        code_language: if is_orchestrator {
            script_language(is_custom, &arguments)
        } else {
            None
        },
        v4a_auto_repaired: patch_repaired,
        client_arguments: (wire_arguments != arguments).then(|| arguments.clone()),
        wire_arguments,
    });

    task_guard.record_mcp_forwarded_tool(&client_name, &arguments, is_first_in_prompt_turn);
    task_guard.record_tool_delta(arg_chars);
    state.emitted_client_tool = true;
    state.assistant_parts.push(CanonicalPart::ToolCall {
        call_id: call_id.clone(),
        name: client_name.clone(),
        arguments: arguments.clone(),
        is_custom,
    });

    let info = PendingMcpCallInfo {
        nonce_suffix,
        call_id: call_id.clone(),
        client_name: client_name.clone(),
    };
    let ev = TurnEvent::ClientToolCall {
        call_id,
        name: client_name,
        arguments,
        is_custom,
    };
    (info, reply_tx, ev, arg_chars)
}
