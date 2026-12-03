use super::*;

// ============================================================================
// 1. OpenAI Platform (/v1/responses)
// ============================================================================

pub(super) fn build_openai_responses_request(
    input: &NativeDriverInput,
) -> Result<(HttpRequestSpec, PreparedWireMetrics), PlatformApiError> {
    let base = input.endpoint.trim().trim_end_matches('/');
    let url = if base.ends_with("/responses") {
        base.to_owned()
    } else if base.ends_with("/v1") {
        format!("{base}/responses")
    } else {
        format!("{base}/v1/responses")
    };

    let mut items: Vec<Value> = Vec::with_capacity(input.messages.len() + 4);
    let custom_tool_names: std::collections::HashSet<&str> = input
        .tools
        .iter()
        .filter(|t| t.is_custom_freeform)
        .map(|t| t.name.as_str())
        .collect();
    let mut custom_call_ids: std::collections::HashSet<String> = std::collections::HashSet::new();

    for msg in &input.messages {
        let mut msg_parts: Vec<Value> = Vec::new();
        let role_str = match msg.role {
            CanonicalRole::User => "user",
            CanonicalRole::Assistant => "assistant",
        };
        let text_part_type = match msg.role {
            CanonicalRole::User => "input_text",
            CanonicalRole::Assistant => "output_text",
        };

        let flush_msg_parts = |parts: &mut Vec<Value>, out: &mut Vec<Value>| {
            if !parts.is_empty() {
                out.push(json!({
                    "type": "message",
                    "role": role_str,
                    "content": std::mem::take(parts),
                }));
            }
        };

        for part in &msg.parts {
            match part {
                CanonicalPart::Text(t) => {
                    if !t.is_empty() {
                        msg_parts.push(json!({
                            "type": text_part_type,
                            "text": t,
                        }));
                    }
                }
                CanonicalPart::ImageBase64 { media_type, data } => {
                    msg_parts.push(json!({
                        "type": "input_image",
                        "image_url": format!("data:{media_type};base64,{data}"),
                    }));
                }
                CanonicalPart::Reasoning(_)
                | CanonicalPart::SignedThinking { .. }
                | CanonicalPart::RedactedThinking { .. } => {}
                CanonicalPart::ToolCall {
                    call_id,
                    name,
                    arguments,
                    is_custom,
                } => {
                    flush_msg_parts(&mut msg_parts, &mut items);
                    // Only emit proprietary `custom_tool_call` items when the outbound tool spec
                    // is declared as `type: "custom"` on this endpoint; on custom Base URLs where
                    // freeform tools were downgraded to standard JSON `function` tools, wrap raw
                    // string inputs into a valid JSON object so stateless replay stays valid.
                    let emit_as_custom = custom_tool_names.contains(name.as_str());
                    if emit_as_custom {
                        custom_call_ids.insert(call_id.clone());
                        items.push(json!({
                            "type": "custom_tool_call",
                            "call_id": call_id,
                            "name": name,
                            "input": arguments,
                        }));
                    } else {
                        let fn_args = ensure_json_function_arguments(name, arguments, *is_custom);
                        items.push(json!({
                            "type": "function_call",
                            "call_id": call_id,
                            "name": name,
                            "arguments": fn_args,
                        }));
                    }
                }
                CanonicalPart::ToolResult {
                    call_id,
                    output,
                    is_error: _,
                } => {
                    flush_msg_parts(&mut msg_parts, &mut items);
                    let output_type = if custom_call_ids.contains(call_id.as_str()) {
                        "custom_tool_call_output"
                    } else {
                        "function_call_output"
                    };
                    items.push(json!({
                        "type": output_type,
                        "call_id": call_id,
                        "output": output,
                    }));
                }
            }
        }
        flush_msg_parts(&mut msg_parts, &mut items);
    }

    let mut tools_json: Vec<Value> = Vec::with_capacity(input.tools.len() + 1);
    for t in &input.tools {
        if t.is_custom_freeform {
            let mut obj = json!({
                "type": "custom",
                "name": t.name,
            });
            if let Some(ref desc) = t.description
                && let Some(m) = obj.as_object_mut()
            {
                m.insert("description".to_owned(), Value::String(desc.clone()));
            }
            if let Some(ref fmt) = t.custom_format
                && let Some(m) = obj.as_object_mut()
            {
                let sanitized_fmt = if fmt.get("type").and_then(Value::as_str) == Some("text") {
                    json!({ "type": "text" })
                } else {
                    fmt.clone()
                };
                m.insert("format".to_owned(), sanitized_fmt);
            }
            tools_json.push(obj);
        } else {
            let mut obj = json!({
                "type": "function",
                "name": t.name,
                "parameters": t.input_schema,
            });
            if let Some(ref desc) = t.description
                && let Some(m) = obj.as_object_mut()
            {
                m.insert("description".to_owned(), Value::String(desc.clone()));
            }
            tools_json.push(obj);
        }
    }
    if input.enable_native_web_search || input.enable_native_web_fetch {
        let mut tool = json!({"type":"web_search"});
        let policy = &input.hosted_web_policy;
        if policy.offline_only {
            tool["external_web_access"] = Value::Bool(false);
        }
        let limits = if policy.search == Default::default() {
            &policy.fetch
        } else {
            &policy.search
        };
        if !limits.allowed_domains.is_empty() || !limits.blocked_domains.is_empty() {
            tool["filters"] = json!(limits);
        }
        tools_json.push(tool);
    }

    let mut body = Map::new();
    body.insert("model".to_owned(), Value::String(input.model.clone()));
    body.insert("stream".to_owned(), Value::Bool(true));
    body.insert("store".to_owned(), Value::Bool(false));
    let official_openai = is_official_openai_endpoint(&input.endpoint);
    let joined_sys = input
        .system_blocks
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    if !joined_sys.is_empty() {
        if official_openai && uses_turn_scoped_instructions(&input.model) {
            // GPT-6.2 appends top-level instructions after the cacheable history.
            items.insert(
                0,
                json!({"type":"message","role":"developer","content":joined_sys}),
            );
        } else {
            body.insert("instructions".to_owned(), Value::String(joined_sys));
        }
    }
    body.insert("input".to_owned(), Value::Array(items));
    if input.forced_web_tool.is_some() {
        body.insert("tool_choice".to_owned(), json!({"type":"web_search"}));
    }
    if !tools_json.is_empty() {
        body.insert("parallel_tool_calls".to_owned(), Value::Bool(true));
        body.insert("tools".to_owned(), Value::Array(tools_json));
    }
    if let Some(eff) = input.effort {
        body.insert(
            "reasoning".to_owned(),
            json!({
                "effort": eff.as_suffix(),
                "summary": "auto",
            }),
        );
    }
    if let Some(max_tok) = input.max_output_tokens {
        body.insert(
            "max_output_tokens".to_owned(),
            Value::Number(max_tok.into()),
        );
    }
    if let Some(ref cache_key) = input.prompt_cache_key
        && !cache_key.is_empty()
        && official_openai
    {
        body.insert(
            "prompt_cache_key".to_owned(),
            Value::String(cache_key.clone()),
        );
    }

    let raw_bytes =
        serde_json::to_vec(&Value::Object(body)).map_err(|e| PlatformApiError::Protocol {
            message: format!("failed encoding OpenAI Responses payload: {e}"),
        })?;
    let wire_len = raw_bytes.len();

    let mut headers = vec![
        ("Content-Type".to_owned(), "application/json".to_owned()),
        ("Accept".to_owned(), "text/event-stream".to_owned()),
    ];
    if let Some(ref key) = input.api_key
        && !key.trim().is_empty()
    {
        headers.push(("Authorization".to_owned(), format!("Bearer {}", key.trim())));
    }

    Ok((
        HttpRequestSpec {
            method: "POST",
            url,
            headers,
            body: Some(Bytes::from(raw_bytes)),
            proxy: input.proxy.clone(),
            force_direct_proxy: input.force_direct_proxy,
            connect_timeout: input.connect_timeout,
            total_timeout: input.total_timeout,
        },
        PreparedWireMetrics {
            wire_body_bytes: wire_len,
            cache_breakpoints_aligned: usize::from(
                official_openai
                    && input
                        .prompt_cache_key
                        .as_deref()
                        .is_some_and(|k| !k.is_empty()),
            ),
        },
    ))
}

/// Responses models starting at GPT-6.2 place top-level instructions after the input.
fn uses_turn_scoped_instructions(model: &str) -> bool {
    let Some(version) = model.strip_prefix("gpt-").and_then(|s| s.split('-').next()) else {
        return false;
    };
    let (major, minor) = version.split_once('.').unwrap_or((version, "0"));
    major
        .parse::<u32>()
        .ok()
        .zip(minor.parse::<u32>().ok())
        .is_some_and(|version| version >= (6, 2))
}

fn ensure_json_function_arguments(name: &str, raw: &str, is_custom: bool) -> String {
    if !is_custom
        && serde_json::from_str::<Value>(raw)
            .ok()
            .is_some_and(|v| v.is_object())
    {
        return raw.to_owned();
    }
    if serde_json::from_str::<Value>(raw)
        .ok()
        .is_some_and(|v| v.is_object())
    {
        return raw.to_owned();
    }
    let field = if name == "exec" || name.ends_with("__exec") {
        "code"
    } else if name == "apply_patch" || name.ends_with("__apply_patch") {
        "patch"
    } else {
        "input"
    };
    let mut m = Map::new();
    m.insert(field.to_owned(), Value::String(raw.to_owned()));
    Value::Object(m).to_string()
}

#[derive(Default)]
struct PendingOpenAiItem {
    pub(super) call_id: String,
    pub(super) name: String,
    pub(super) is_custom: bool,
    args_buf: String,
    pub(super) emitted: bool,
}

pub(super) async fn decode_openai_sse(
    rx: &mut mpsc::Receiver<Result<SseFrame, PlatformApiError>>,
    tx: &mpsc::Sender<Result<NativeStreamEvent, PlatformApiError>>,
) -> Result<(), PlatformApiError> {
    let mut items_by_id: HashMap<String, PendingOpenAiItem> = HashMap::new();
    let mut saw_tool_call = false;
    let mut completed = false;

    while let Some(frame_res) = rx.recv().await {
        let frame = frame_res?;
        let data = frame.data.trim();
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        let val: Value = serde_json::from_str(data).map_err(|e| PlatformApiError::Protocol {
            message: format!("malformed OpenAI SSE JSON frame: {e}"),
        })?;
        let ev_type = val
            .get("type")
            .and_then(Value::as_str)
            .or(frame.event.as_deref())
            .unwrap_or("");

        match ev_type {
            "response.output_text.delta" => {
                if let Some(d) = val.get("delta").and_then(Value::as_str)
                    && !d.is_empty()
                {
                    let _ = tx
                        .send(Ok(NativeStreamEvent::TextDelta(d.to_owned())))
                        .await;
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(d) = val.get("delta").and_then(Value::as_str)
                    && !d.is_empty()
                {
                    let _ = tx
                        .send(Ok(NativeStreamEvent::ReasoningDelta(d.to_owned())))
                        .await;
                }
            }
            "response.output_item.added" => {
                if let Some(item) = val.get("item") {
                    let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
                    if matches!(item_type, "function_call" | "custom_tool_call") {
                        let item_id = item
                            .get("id")
                            .or_else(|| item.get("call_id"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let call_id = item
                            .get("call_id")
                            .or_else(|| item.get("id"))
                            .and_then(Value::as_str)
                            .unwrap_or("call_oai")
                            .to_owned();
                        let name = item
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        items_by_id.insert(
                            item_id,
                            PendingOpenAiItem {
                                call_id,
                                name,
                                is_custom: item_type == "custom_tool_call",
                                args_buf: String::new(),
                                emitted: false,
                            },
                        );
                    }
                }
            }
            "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta" => {
                if let Some(item_id) = val.get("item_id").and_then(Value::as_str)
                    && let Some(delta) = val.get("delta").and_then(Value::as_str)
                    && let Some(entry) = items_by_id.get_mut(item_id)
                {
                    entry.args_buf.push_str(delta);
                }
            }
            "response.output_item.done" => {
                if let Some(item) = val.get("item") {
                    let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
                    match item_type {
                        "function_call" | "custom_tool_call" => {
                            let is_custom = item_type == "custom_tool_call";
                            let item_id = item
                                .get("id")
                                .or_else(|| item.get("call_id"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let call_id = item
                                .get("call_id")
                                .or_else(|| item.get("id"))
                                .and_then(Value::as_str)
                                .unwrap_or("call_oai")
                                .to_owned();
                            let name = item
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            let args = item
                                .get(if is_custom { "input" } else { "arguments" })
                                .and_then(Value::as_str)
                                .map(str::to_owned)
                                .or_else(|| items_by_id.get(item_id).map(|e| e.args_buf.clone()))
                                .unwrap_or_else(|| "{}".to_owned());
                            if let Some(entry) = items_by_id.get_mut(item_id) {
                                entry.emitted = true;
                            }
                            saw_tool_call = true;
                            let _ = tx
                                .send(Ok(NativeStreamEvent::ToolCall {
                                    id: call_id,
                                    name,
                                    arguments_json: args,
                                    is_custom,
                                    thought_signature: None,
                                }))
                                .await;
                        }
                        "web_search_call" => {
                            if let Some(action) =
                                liftgate_provider_stateful::adapters::openai_hosted_web_activity(
                                    item,
                                )
                            {
                                let _ = tx.send(Ok(NativeStreamEvent::HostedWeb(action))).await;
                            }
                        }
                        _ => {}
                    }
                }
            }
            "response.completed" | "response.incomplete" => {
                if let Some(resp) = val.get("response")
                    && let Some(u) = resp.get("usage")
                {
                    let raw_input_tokens =
                        u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                    let output_tokens = u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
                    let thought_tokens = u
                        .get("output_tokens_details")
                        .and_then(|d| d.get("reasoning_tokens"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let cached_read_tokens = u
                        .get("input_tokens_details")
                        .and_then(|d| d.get("cached_tokens"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let cached_write_tokens = u
                        .pointer("/input_tokens_details/cache_write_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let uncached_input_tokens = raw_input_tokens
                        .saturating_sub(cached_read_tokens)
                        .saturating_sub(cached_write_tokens);
                    let total_tokens = u
                        .get("total_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or_else(|| raw_input_tokens.saturating_add(output_tokens));
                    let _ = tx
                        .send(Ok(NativeStreamEvent::Usage(AcpUsage {
                            total_tokens,
                            input_tokens: uncached_input_tokens,
                            output_tokens,
                            thought_tokens,
                            cached_read_tokens,
                            cached_write_tokens,
                        })))
                        .await;
                }
                let stop_reason = if saw_tool_call {
                    "tool_use"
                } else if ev_type == "response.incomplete" {
                    "max_tokens"
                } else {
                    "end_turn"
                }
                .to_owned();
                let _ = tx
                    .send(Ok(NativeStreamEvent::Completed { stop_reason }))
                    .await;
                completed = true;
                break;
            }
            "response.failed" | "error" => {
                let err_obj = val
                    .get("response")
                    .and_then(|r| r.get("error"))
                    .or_else(|| val.get("error"));
                let code = err_obj
                    .and_then(|e| e.get("code"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let msg = err_obj
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("upstream OpenAI stream failed")
                    .to_owned();
                let lower = msg.to_ascii_lowercase();
                if code.contains("rate_limit")
                    || lower.contains("rate limit")
                    || lower.contains("429")
                {
                    return Err(PlatformApiError::RateLimited {
                        status: 429,
                        retry_after_ms: None,
                        message: msg,
                    });
                }
                return Err(PlatformApiError::UpstreamServer {
                    status: 500,
                    message: msg,
                });
            }
            _ => {}
        }
    }

    if let Some(pending) = items_by_id.values().find(|p| !p.emitted) {
        return Err(PlatformApiError::Protocol {
            message: format!(
                "OpenAI SSE stream closed with unfinished {} `{}` ({})",
                if pending.is_custom {
                    "custom_tool_call"
                } else {
                    "function_call"
                },
                pending.name,
                pending.call_id,
            ),
        });
    }

    if !completed {
        return Err(PlatformApiError::Protocol {
            message: "OpenAI SSE stream ended before terminal response.completed event".to_owned(),
        });
    }
    Ok(())
}
