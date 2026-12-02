use super::*;

/// State owned by a single HTTP step in a suspended ACP prompt.
pub(super) struct McpStep<B: AcpBackend> {
    pub(super) lease: SessionLeaseGuard<B>,
    pub(super) task_guard: ActiveTaskGuard,
    pub(super) req: NormalizedTurnRequest,
    pub(super) full_messages: Vec<CanonicalMessage>,
    pub(super) route_meta: TurnRoutingMetadata,
    pub(super) web_cfg: WebToolBridgeConfig,
    pub(super) optimization: OptimizationPolicy,
    pub(super) retire_after_turn: bool,
    pub(super) response_id: String,
    pub(super) events_tx: mpsc::Sender<TurnEvent>,
    pub(super) outbound_blocks: Arc<[AcpPromptBlock]>,
    pub(super) vision_usage: AcpUsage,
}

/// Token accounting shared across the initial and resumed HTTP steps.
pub(super) struct CascadeUsage {
    pub(super) accounted_usage: AcpUsage,
    pub(super) initial_context_used: u64,
    pub(super) latest_context_used: u64,
    pub(super) prev_prompt_tokens: u64,
    pub(super) llm_step_idx: u32,
    pub(super) initial_session_reused: bool,
    pub(super) usage_epoch: u64,
}

impl<B: AcpBackend> McpStep<B> {
    pub(super) async fn finish(
        mut self,
        backend: &B,
        active_model: &ModelId,
        usage: CascadeUsage,
        result: PromptCompletion,
    ) {
        let PromptCompletion {
            mut state,
            prompt_outcome,
            suppressed_banners,
            step_started_ms,
        } = result;
        match prompt_outcome {
            Some(Ok(turn_res)) => {
                let last_turn_error = turn_res
                    .error
                    .as_ref()
                    .map(|raw| raw.get().trim().to_owned())
                    .filter(|s| !s.is_empty() && s != "null" && s != "{}");

                if !state.emitted_client_tool && !state.text_accumulator.is_empty() {
                    let trailing = std::mem::take(&mut state.text_accumulator);
                    if !trailing.trim().is_empty() {
                        state.assistant_parts.push(CanonicalPart::Text(trailing));
                    }
                }

                let has_non_ws_part = state.assistant_parts.iter().any(|part| match part {
                    CanonicalPart::Text(t) => !t.trim().is_empty(),
                    CanonicalPart::ToolCall { .. }
                    | CanonicalPart::ImageBase64 { .. }
                    | CanonicalPart::Reasoning(_)
                    | CanonicalPart::SignedThinking { .. }
                    | CanonicalPart::RedactedThinking { .. }
                    | CanonicalPart::ToolResult { .. } => true,
                });
                let produced_any_output = has_non_ws_part
                    || state.emitted_client_tool
                    || !state.seen_search_ids.is_empty()
                    || !state.seen_fetch_ids.is_empty();

                let final_stop_reason = if state.emitted_client_tool {
                    "tool_use".to_owned()
                } else if !turn_res.stop_reason.is_empty() {
                    turn_res.stop_reason.clone()
                } else {
                    "end_turn".to_owned()
                };

                if !produced_any_output {
                    self.lease.finish_ephemeral();
                    let recent_stderr = backend.recent_stderr_since(step_started_ms);
                    let err = build_zero_output_error(
                        active_model,
                        &final_stop_reason,
                        last_turn_error.as_deref(),
                        &suppressed_banners,
                        &recent_stderr,
                    );
                    self.task_guard.fail_with_context(
                        format_error_chain(&err),
                        Some(turn_diagnostics(
                            &self.route_meta,
                            &self.req,
                            self.web_cfg,
                            &self.outbound_blocks,
                            &self.full_messages,
                        )),
                    );
                    let _ = self.events_tx.send(TurnEvent::Failed(Arc::new(err))).await;
                    return;
                }

                let step_outbound_bytes: usize = self
                    .outbound_blocks
                    .iter()
                    .map(|b| match b {
                        AcpPromptBlock::Text { text } => text.len(),
                        AcpPromptBlock::Image { .. } => 8_192,
                    })
                    .sum();

                let (
                    telemetry_step_usage,
                    wire_usage,
                    commit_prompt_tokens,
                    commit_cr_tokens,
                    reconcile_cascade_auth,
                ) = if usage.llm_step_idx > 0 {
                    let auth = turn_res.usage;
                    let step_m = compute_final_mcp_step_usage(
                        auth,
                        usage.accounted_usage,
                        state.turn_peak_context_used,
                        usage.latest_context_used,
                    );
                    let wire_m = if state.turn_peak_context_used > 0 {
                        step_m
                    } else {
                        reconcile_turn_context_usage(
                            step_m,
                            &state,
                            usage.latest_context_used.max(usage.prev_prompt_tokens),
                            step_outbound_bytes,
                        )
                    };
                    let combined_tel = step_m.saturating_add(self.vision_usage);
                    (
                        combined_tel,
                        wire_m,
                        auth.total_prompt_tokens(),
                        auth.cached_read_tokens,
                        Some((usage.accounted_usage.saturating_add(step_m), auth)),
                    )
                } else {
                    let wire_u = reconcile_turn_context_usage(
                        turn_res.usage,
                        &state,
                        usage.initial_context_used,
                        step_outbound_bytes,
                    );
                    let tel_u = turn_res.usage.saturating_add(self.vision_usage);
                    (
                        tel_u,
                        wire_u,
                        tel_u.total_prompt_tokens(),
                        tel_u.cached_read_tokens,
                        None,
                    )
                };

                let telemetry_hub_ref = Arc::clone(self.task_guard.hub());
                let cascade_model = self.lease.model_id().clone();
                let complete_stop = final_stop_reason.clone();
                let req_auxiliary = self.req.auxiliary_task;
                let req_sys_inst = self.req.system_instructions.clone();

                if self.retire_after_turn
                    || self.req.auxiliary_task.is_some()
                    || state.tainted_session
                {
                    self.lease.finish_ephemeral();
                    let diag = turn_diagnostics(
                        &self.route_meta,
                        &self.req,
                        self.web_cfg,
                        &self.outbound_blocks,
                        &self.full_messages,
                    );
                    self.task_guard.complete_with_diagnostics(
                        complete_stop,
                        telemetry_step_usage,
                        req_auxiliary.is_none().then_some(diag),
                    );
                } else {
                    let pre_reply_len = self.full_messages.len();
                    let assistant_msg = CanonicalMessage {
                        role: CanonicalRole::Assistant,
                        parts: state.assistant_parts,
                    };
                    let post_hash = hash_conversation_with_reply(
                        req_sys_inst.as_deref(),
                        &self.req.client_tools,
                        self.web_cfg,
                        self.lease.model_id(),
                        &self.full_messages,
                        &assistant_msg,
                    );
                    let alt_post_hash = compute_merged_text_alt_hash(
                        req_sys_inst.as_deref(),
                        &self.req.client_tools,
                        self.web_cfg,
                        self.lease.model_id(),
                        &self.full_messages,
                        &assistant_msg,
                        &state.raw_merged_text,
                    );
                    let dialogue_hash = hash_dialogue_with_reply(
                        self.lease.model_id(),
                        &self.full_messages,
                        &assistant_msg,
                    );
                    {
                        let pre_reply_slice =
                            self.full_messages.get(..pre_reply_len).unwrap_or(&[]);
                        let diag = turn_diagnostics(
                            &self.route_meta,
                            &self.req,
                            self.web_cfg,
                            &self.outbound_blocks,
                            pre_reply_slice,
                        );
                        self.task_guard.complete_with_diagnostics(
                            complete_stop,
                            telemetry_step_usage,
                            Some(diag),
                        );
                    }
                    self.full_messages.push(assistant_msg);
                    let message_count = self.full_messages.len();
                    let (retained_messages, retained_slots) = if self.req.retain_response_history {
                        (
                            self.full_messages,
                            std::mem::take(&mut self.req.developer_slots),
                        )
                    } else {
                        (Vec::new(), Vec::new())
                    };
                    let committed_context_used = if state.turn_peak_context_used > 0 {
                        state.latest_context_used
                    } else if usage.llm_step_idx > 0 && usage.latest_context_used > 0 {
                        wire_usage
                            .total_tokens
                            .min(
                                usage.latest_context_used.saturating_add(
                                    u64::try_from(step_outbound_bytes / 3)
                                        .unwrap_or(0)
                                        .max(16_384),
                                ),
                            )
                            .max(usage.latest_context_used)
                    } else {
                        wire_usage.total_tokens.max(usage.latest_context_used)
                    };
                    if usage.llm_step_idx > 0 {
                        self.lease.reconcile_prior_cascade_tokens(
                            usage.accounted_usage.total_prompt_tokens(),
                            usage.accounted_usage.cached_read_tokens,
                        );
                    }
                    self.lease.commit(CommittedSessionTurn {
                        post_turn_hash: post_hash,
                        alt_post_turn_hash: alt_post_hash,
                        post_turn_dialogue_hash: dialogue_hash,
                        declared_tools: self.req.client_tools,
                        last_context_used: committed_context_used,
                        turn_prompt_tokens: commit_prompt_tokens,
                        turn_cached_read_tokens: commit_cr_tokens,
                        message_count,
                        last_response_id: Some(self.response_id),
                        accumulated_messages: retained_messages,
                        accumulated_developer_slots: retained_slots,
                    });
                }

                if let Some((accounted_total, auth)) = reconcile_cascade_auth {
                    telemetry_hub_ref.reconcile_cascade_usage_drift(
                        cascade_model.as_str(),
                        usage.usage_epoch,
                        accounted_total,
                        auth,
                        usage.initial_session_reused,
                    );
                }

                let _ = self
                    .events_tx
                    .send(TurnEvent::Completed {
                        usage: wire_usage,
                        stop_reason: final_stop_reason,
                    })
                    .await;
            }
            Some(Err(err)) => {
                self.lease.finish_ephemeral();
                let err = upgrade_acp_error(err, active_model);
                self.task_guard.fail_with_context(
                    format_error_chain(&err),
                    Some(turn_diagnostics(
                        &self.route_meta,
                        &self.req,
                        self.web_cfg,
                        &self.outbound_blocks,
                        &self.full_messages,
                    )),
                );
                let _ = self.events_tx.send(TurnEvent::Failed(Arc::new(err))).await;
            }
            None => {
                self.lease.finish_ephemeral();
            }
        }
    }
}

pub(super) struct PromptCompletion {
    pub(super) state: TurnStreamState,
    pub(super) prompt_outcome: Option<Result<PromptTurnResult, AcpError>>,
    pub(super) suppressed_banners: Vec<String>,
    pub(super) step_started_ms: u64,
}
