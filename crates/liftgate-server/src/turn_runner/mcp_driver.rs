use super::*;

#[expect(
    clippy::too_many_arguments,
    reason = "internal MCP session driver owns explicit moved state across multi-step tool suspensions"
)]
pub(super) async fn run_mcp_session_driver<B: AcpBackend>(
    server: Option<Arc<LoopbackMcpServer>>,
    mut protocol: TaskProtocol,
    mut step_deadline: Instant,
    backend: Arc<B>,
    pool: Weak<SessionPool>,
    initial_lease: SessionLeaseGuard<B>,
    initial_session_reused: bool,
    vision_offload_enabled: bool,
    initial_task_guard: ActiveTaskGuard,
    initial_prompt_blocks: Vec<AcpPromptBlock>,
    initial_full_messages: Vec<CanonicalMessage>,
    initial_route_meta: TurnRoutingMetadata,
    initial_req: NormalizedTurnRequest,
    initial_web_cfg: WebToolBridgeConfig,
    active_model: ModelId,
    acp_mode: AcpModeId,
    initial_retire_after_turn: bool,
    initial_response_id: String,
    initial_timeout_secs: u64,
    channel_cap: usize,
    mut cur_spill_store: Option<SpillStore>,
    initial_optimization: OptimizationPolicy,
    initial_events_tx: mpsc::Sender<TurnEvent>,
    initial_cancel: CancellationToken,
) {
    let Some(mut mcp_handle) = initial_lease.mcp_handle().cloned() else {
        return;
    };
    let mut session_id = initial_lease.session_id().clone();
    let initial_context_used = initial_lease.last_context_used();
    let agy_backends = initial_lease.agy_backends_clone();

    let mut call_rx_guard = mcp_handle.call_rx().lock().await;
    while call_rx_guard.try_recv().is_ok() {}

    let mut cur_cancel = initial_cancel;
    let mut cur_timeout_secs = initial_timeout_secs;
    let mut step = McpStep {
        lease: initial_lease,
        task_guard: initial_task_guard,
        req: initial_req,
        web_cfg: initial_web_cfg,
        optimization: initial_optimization,
        full_messages: initial_full_messages,
        route_meta: initial_route_meta,
        response_id: initial_response_id,
        events_tx: initial_events_tx,
        retire_after_turn: initial_retire_after_turn,
        vision_usage: AcpUsage::default(),
        outbound_blocks: Arc::from(initial_prompt_blocks),
    };
    let mut usage = CascadeUsage {
        usage_epoch: step.task_guard.hub().usage_epoch(),
        initial_context_used,
        latest_context_used: initial_context_used,
        prev_prompt_tokens: initial_context_used,
        accounted_usage: AcpUsage::default(),
        llm_step_idx: 0,
        initial_session_reused,
    };

    if vision_offload_enabled
        && usage.initial_session_reused
        && usage.initial_context_used >= LONG_CONTEXT_VISION_OFFLOAD_THRESHOLD_TOKENS
        && step
            .outbound_blocks
            .iter()
            .any(|b| matches!(b, AcpPromptBlock::Image { .. }))
    {
        match offload_images_via_ephemeral_session(
            &backend,
            &step.outbound_blocks,
            &active_model,
            &acp_mode,
            step_deadline,
            channel_cap,
            &mut cur_spill_store,
            &cur_cancel,
        )
        .await
        {
            VisionOffloadOutcome::Replaced {
                text_blocks,
                usage: vision_usage,
                image_count,
            } => {
                step.vision_usage = vision_usage;
                step.task_guard.record_vision_offload(image_count);
                step.outbound_blocks = Arc::from(text_blocks);
            }
            VisionOffloadOutcome::FallbackOriginal => {}
            VisionOffloadOutcome::RateLimited(err) => {
                step.lease.finish_ephemeral();
                step.task_guard.fail_with_context(
                    format_error_chain(&err),
                    Some(turn_diagnostics(
                        &step.route_meta,
                        &step.req,
                        step.web_cfg,
                        &[],
                        &step.full_messages,
                    )),
                );
                let _ = step.events_tx.send(TurnEvent::Failed(Arc::new(err))).await;
                return;
            }
            VisionOffloadOutcome::Cancelled => return,
        }
    }

    {
        let mut recorded_prompt_tool_turn = false;
        let mut reused_existing_worker = initial_session_reused;
        let mut cascade_tainted = false;
        let mut peak_context_used: u64 = step.lease.last_context_used();

        let (acp_tx, mut acp_rx) = mpsc::channel::<SessionUpdatePayload>(channel_cap);
        let mut acp_closed = false;

        let prompt_backend = Arc::clone(&backend);
        let prompt_sid = session_id.clone();
        let rpc_blocks = Arc::clone(&step.outbound_blocks);
        let mut prompt_fut: UnpinnedPromptFuture = Box::pin(async move {
            prompt_backend
                .start_prompt(&prompt_sid, &rpc_blocks, acp_tx)
                .await
        });

        'step_loop: loop {
            let step_started_ms = unix_timestamp_ms();
            let first_activity_budget = acp_first_activity_budget(
                reused_existing_worker,
                estimate_acp_blocks_bytes(&step.outbound_blocks),
            );
            let candidate_first_deadline = Instant::now() + first_activity_budget;
            let mut first_activity_deadline =
                (candidate_first_deadline < step_deadline).then_some(candidate_first_deadline);
            let mut banner_filter = AcpBannerFilter::new();
            let mut filter_out = String::new();
            let mut state = TurnStreamState::new(usage.latest_context_used);
            state.peak_context_used = peak_context_used;

            let mut suppressed_banners: Vec<String> = Vec::new();
            let mut rejections = McpRejections::default();
            let mut pending_mcp_incoming: Vec<IncomingMcpToolCall> = Vec::new();
            let mut ready_forwarded_calls: Vec<ForwardedMcpCall> = Vec::new();
            let mut prompt_outcome: Option<Result<PromptTurnResult, AcpError>> = None;

            'substep_loop: loop {
                pending_mcp_incoming.clear();
                ready_forwarded_calls.clear();
                let mut upstream_abort: Option<(UpstreamBannerSignal, String)> = None;
                let mut step_timed_out = false;
                let mut first_activity_timed_out = false;
                let mut queued_at_deadline = None;

                loop {
                    tokio::select! {
                        biased;
                        () = cur_cancel.cancelled() => {
                            while call_rx_guard.try_recv().is_ok() {}
                            let can_recycle_warm = step.req.auxiliary_task.is_none()
                                && !step.retire_after_turn
                                && !cascade_tainted
                                && !state.tainted_session
                                && state.seen_fetch_ids.is_empty()
                                && backend.cancel_prompt_for_reuse(&session_id);
                            if can_recycle_warm {
                                let telemetry_hub = Arc::clone(step.task_guard.hub());
                                drop(step.task_guard);
                                let post_cancel_hash = hash_conversation_state(
                                    step.req.system_instructions.as_deref(),
                                    &step.req.client_tools,
                                    step.web_cfg,
                                    step.lease.model_id(),
                                    &step.full_messages,
                                );
                                let alt_pre_cancel_hash = (step.route_meta.delta_start_index > 0)
                                    .then(|| step.full_messages.get(..step.route_meta.delta_start_index))
                                    .flatten()
                                    .map(|prefix| {
                                        hash_conversation_state(
                                            step.req.system_instructions.as_deref(),
                                            &step.req.client_tools,
                                            step.web_cfg,
                                            step.lease.model_id(),
                                            prefix,
                                        )
                                    });
                                let dialogue_hash =
                                    hash_dialogue_state(step.lease.model_id(), &step.full_messages);
                                let mut pending_hashes = vec![post_cancel_hash, dialogue_hash];
                                if let Some(alt_h) = alt_pre_cancel_hash {
                                    pending_hashes.push(alt_h);
                                }
                                let pending_guard =
                                    step.lease.register_pending_checkin(pending_hashes);
                                let message_count = step.full_messages.len();
                                let (retained_messages, retained_slots) =
                                    if step.req.retain_response_history {
                                        (
                                            step.full_messages,
                                            std::mem::take(&mut step.req.developer_slots),
                                        )
                                    } else {
                                        (Vec::new(), Vec::new())
                                    };
                                let declared_tools = step.req.client_tools;
                                let step_bytes = estimate_acp_blocks_bytes(&step.outbound_blocks);
                                let saw_step_usage = state.turn_peak_context_used > 0;
                                let approx_ctx = if saw_step_usage {
                                    state.latest_context_used
                                } else {
                                    usage.latest_context_used.saturating_add(
                                        u64::try_from(step_bytes / 4).unwrap_or(0),
                                    )
                                };
                                tokio::spawn(async move {
                                    let _pending = pending_guard;
                                    match timeout(Duration::from_secs(5), prompt_fut).await {
                                        Ok(Ok(res)) => {
                                            if usage.llm_step_idx > 0 {
                                                telemetry_hub.reconcile_cascade_usage_drift(
                                                    step.lease.model_id().as_str(),
                                                    usage.usage_epoch,
                                                    usage.accounted_usage,
                                                    res.usage,
                                                    usage.initial_session_reused,
                                                );
                                            }
                                            step.lease.reconcile_prior_cascade_tokens(
                                                usage.accounted_usage.total_prompt_tokens(),
                                                usage.accounted_usage.cached_read_tokens,
                                            );
                                            let final_ctx = if saw_step_usage {
                                                approx_ctx
                                            } else if approx_ctx > 0 && res.usage.total_tokens > 0 {
                                                res.usage
                                                    .total_tokens
                                                    .min(approx_ctx.saturating_add(32_768))
                                            } else if res.usage.total_tokens > 0 {
                                                res.usage.total_tokens
                                            } else {
                                                approx_ctx
                                            };
                                            step.lease.commit(CommittedSessionTurn {
                                                post_turn_hash: post_cancel_hash,
                                                alt_post_turn_hash: alt_pre_cancel_hash,
                                                post_turn_dialogue_hash: dialogue_hash,
                                                declared_tools,
                                                last_context_used: final_ctx,
                                                turn_prompt_tokens: res.usage.total_prompt_tokens(),
                                                turn_cached_read_tokens: res.usage.cached_read_tokens,
                                                message_count,
                                                last_response_id: None,
                                                accumulated_messages: retained_messages,
                                                accumulated_developer_slots: retained_slots,
                                            });
                                        }
                                        _ => {
                                            step.lease.finish_ephemeral();
                                        }
                                    }
                                });
                            } else {
                                step.lease.finish_ephemeral();
                            }
                            return;
                        }
                        () = tokio::time::sleep_until(step_deadline) => {
                            step_timed_out = true;
                            break;
                        }
                        () = sleep_until_opt(first_activity_deadline), if first_activity_deadline.is_some() => {
                            // Give updates already in the bounded queue and a ready prompt result
                            // one last poll before declaring this attempt silent.
                            first_activity_deadline = None;
                            queued_at_deadline = Some(acp_rx.len());
                        }
                        () = sleep_until_opt(state.commentary_idle_deadline), if state.commentary_idle_deadline.is_some() => {
                            if !emit_commentary_boundary_if_needed(&mut state, &step.events_tx, &cur_cancel).await {
                                step.lease.finish_ephemeral();
                                return;
                            }
                        }
                        maybe_call = call_rx_guard.recv() => {
                            if let Some(first_call) = maybe_call {
                                first_activity_deadline = None;
                                // `agy acp 1.5.18` executes `mcp_lg_*` `tools/call` RPCs sequentially
                                // (`max_concurrent == 1`, ~820 ms/call), while custom/mock MCP drivers may
                                // still enqueue concurrent calls on the same tick; yield briefly to drain
                                // any co-arriving calls without introducing timer latency.
                                pending_mcp_incoming.push(first_call);
                                tokio::task::yield_now().await;
                                tokio::task::yield_now().await;
                                while let Ok(extra) = call_rx_guard.try_recv() {
                                    pending_mcp_incoming.push(extra);
                                }
                                break;
                            }
                        }
                        maybe_upd = acp_rx.recv(), if !acp_closed && queued_at_deadline != Some(0) => {
                            match maybe_upd {
                                Some(upd) => {
                                    if let Some(remaining) = &mut queued_at_deadline {
                                        *remaining -= 1;
                                    }
                                    if is_meaningful_acp_step_activity(&upd, &state) {
                                        queued_at_deadline = None;
                                        first_activity_deadline = None;
                                    }
                                    if !forward_acp_update(
                                        upd,
                                        &step.req,
                                        &step.task_guard,
                                        &mut banner_filter,
                                        &mut filter_out,
                                        None,
                                        &mut state,
                                        &step.events_tx,
                                        &cur_cancel,
                                    )
                                    .await
                                    {
                                        step.lease.finish_ephemeral();
                                        return;
                                    }
                                    if state.truncated_tool_abort.is_some() {
                                        break;
                                    }
                                    if banner_filter.take_malformed_retry()
                                        || banner_filter.take_transient_retry()
                                    {
                                        if let Some(open_name) = state.take_open_streamed_tool_name() {
                                            state.truncated_tool_abort = Some(open_name);
                                            break;
                                        }
                                        if state.emitted_client_tool
                                        {
                                            state.tainted_session = true;
                                            state.halted_post_tool_runaway = true;
                                        }
                                    }
                                    if let Some((sig, detail)) = banner_filter.take_signal() {
                                        let no_output_yet = state.text_accumulator.is_empty()
                                            && state.assistant_parts.is_empty()
                                            && !state.emitted_client_tool
                                            && state.seen_search_ids.is_empty()
                                            && state.seen_fetch_ids.is_empty();
                                        if state.has_open_streamed_tool()
                                            || no_output_yet
                                            || (sig == UpstreamBannerSignal::QuotaExhausted
                                                && !state.emitted_client_tool)
                                        {
                                            state.active_streaming_tool = None;
                                            upstream_abort = Some((sig, detail));
                                            break;
                                        }
                                        state.tainted_session = true;
                                        state.halted_post_tool_runaway = true;
                                    }
                                    if state.halted_post_tool_runaway
                                        && let Some(open_name) = state.take_open_streamed_tool_name()
                                    {
                                        state.halted_post_tool_runaway = false;
                                        state.truncated_tool_abort = Some(open_name);
                                        break;
                                    }
                                    if state.halted_post_tool_runaway {
                                        backend.cancel_prompt_nonblocking(&session_id);
                                        prompt_outcome = match timeout(
                                            Duration::from_millis(500),
                                            &mut prompt_fut,
                                        )
                                        .await
                                        {
                                            Ok(Ok(mut res)) => {
                                                res.stop_reason = if state.emitted_client_tool {
                                                    "tool_use".to_owned()
                                                } else {
                                                    "end_turn".to_owned()
                                                };
                                                Some(Ok(res))
                                            }
                                            _ => {
                                                state.tainted_session = true;
                                                Some(Ok(PromptTurnResult {
                                                    stop_reason: if state.emitted_client_tool {
                                                        "tool_use".to_owned()
                                                    } else {
                                                        "end_turn".to_owned()
                                                    },
                                                    usage: AcpUsage::default(),
                                                    error: None,
                                                }))
                                            }
                                        };
                                        break;
                                    }
                                }
                                None => {
                                    acp_closed = true;
                                    if prompt_outcome.is_some() {
                                        break;
                                    }
                                }
                            }
                        }
                        res = &mut prompt_fut, if prompt_outcome.is_none() => {
                            prompt_outcome = Some(res);
                            break;
                        }
                        () = std::future::ready(()), if queued_at_deadline == Some(0) => {
                            first_activity_timed_out = true;
                            break;
                        }
                    }
                }

                if !first_activity_timed_out
                    && !step_timed_out
                    && upstream_abort.is_none()
                    && !state.halted_post_tool_runaway
                {
                    while let Ok(upd) = acp_rx.try_recv() {
                        if !forward_acp_update(
                            upd,
                            &step.req,
                            &step.task_guard,
                            &mut banner_filter,
                            &mut filter_out,
                            None,
                            &mut state,
                            &step.events_tx,
                            &cur_cancel,
                        )
                        .await
                        {
                            step.lease.finish_ephemeral();
                            return;
                        }
                        if state.truncated_tool_abort.is_some() {
                            break;
                        }
                        if banner_filter.take_malformed_retry()
                            || banner_filter.take_transient_retry()
                        {
                            if let Some(open_name) = state.take_open_streamed_tool_name() {
                                state.truncated_tool_abort = Some(open_name);
                                break;
                            }
                            if state.emitted_client_tool {
                                state.tainted_session = true;
                                state.halted_post_tool_runaway = true;
                            }
                        }
                        if let Some((sig, detail)) = banner_filter.take_signal() {
                            let no_output_yet = state.text_accumulator.is_empty()
                                && state.assistant_parts.is_empty()
                                && !state.emitted_client_tool
                                && state.seen_search_ids.is_empty()
                                && state.seen_fetch_ids.is_empty();
                            if state.has_open_streamed_tool()
                                || no_output_yet
                                || (sig == UpstreamBannerSignal::QuotaExhausted
                                    && !state.emitted_client_tool)
                            {
                                state.active_streaming_tool = None;
                                upstream_abort = Some((sig, detail));
                                break;
                            }
                            state.tainted_session = true;
                            state.halted_post_tool_runaway = true;
                        }
                        if state.halted_post_tool_runaway {
                            break;
                        }
                    }
                }

                if !step_timed_out && upstream_abort.is_none() && !state.halted_post_tool_runaway {
                    filter_out.clear();
                    banner_filter.finish(&mut filter_out);
                    if let Some((sig, detail)) = banner_filter.take_signal() {
                        let no_output_yet = state.text_accumulator.is_empty()
                            && state.assistant_parts.is_empty()
                            && !state.emitted_client_tool
                            && state.seen_search_ids.is_empty()
                            && state.seen_fetch_ids.is_empty()
                            && filter_out.trim().is_empty();
                        if state.has_open_streamed_tool()
                            || no_output_yet
                            || (sig == UpstreamBannerSignal::QuotaExhausted
                                && !state.emitted_client_tool
                                && filter_out.trim().is_empty())
                        {
                            state.active_streaming_tool = None;
                            upstream_abort = Some((sig, detail));
                        }
                    }
                }
                suppressed_banners.extend(banner_filter.take_suppressed_banners());

                if first_activity_timed_out {
                    let stalled_secs = first_activity_budget.as_secs().max(1);
                    if reused_existing_worker
                        && step.req.auxiliary_task.is_none()
                        && !step.retire_after_turn
                        && !cascade_tainted
                        && !step.full_messages.is_empty()
                        && let Some(server) = server.as_deref()
                        && let Ok(plan) = ColdSessionPlan::prepare(
                            &step.req,
                            &step.full_messages,
                            &active_model,
                            step.web_cfg,
                            &step.optimization,
                            step.route_meta.distill_harness,
                            Some((server, protocol)),
                            &mut cur_spill_store,
                        )
                    {
                        tracing::warn!(%session_id, %active_model, stalled_secs, "replaying stalled MCP step on a fresh session");
                        let pool = Arc::clone(step.lease.pool());
                        let replay_provider_id = step.lease.provider_id().to_owned();
                        let replay_agy_backends = step.lease.agy_backends_clone();
                        drop(prompt_fut);
                        drop(call_rx_guard);
                        drop(mcp_handle);
                        step.lease.finish_ephemeral();
                        let result = tokio::select! {
                            biased;
                            () = cur_cancel.cancelled() => return,
                            result = plan.open(
                                replay_provider_id,
                                &backend,
                                replay_agy_backends,
                                &pool,
                                &acp_mode,
                                step.task_guard.hub(),
                                step_deadline,
                                cur_timeout_secs,
                                false,
                            ) => result,
                        };
                        match result {
                            Ok((fresh, blocks, route)) => {
                                let Some(handle) = fresh.mcp_handle().cloned() else {
                                    return;
                                };
                                mcp_handle = handle;
                                call_rx_guard = mcp_handle.call_rx().lock().await;
                                session_id = fresh.session_id().clone();
                                step.lease = fresh;
                                step.task_guard.bind_session(
                                    session_id.as_str(),
                                    false,
                                    active_model.as_str(),
                                );
                                let catalog = mcp_handle.catalog();
                                step.task_guard.set_tool_context(
                                    catalog.profile_id,
                                    catalog.orchestrator_contract().map(|c| c.mode_id()),
                                    1,
                                );
                                step.route_meta = route;
                                step.outbound_blocks = blocks.into();
                                usage = CascadeUsage {
                                    usage_epoch: step.task_guard.hub().usage_epoch(),
                                    initial_context_used: 0,
                                    latest_context_used: 0,
                                    prev_prompt_tokens: 0,
                                    accounted_usage: AcpUsage::default(),
                                    llm_step_idx: 0,
                                    initial_session_reused: false,
                                };
                                peak_context_used = 0;
                                reused_existing_worker = false;
                                recorded_prompt_tool_turn = false;
                                let (tx, rx) = mpsc::channel(channel_cap);
                                acp_rx = rx;
                                acp_closed = false;
                                let prompt_backend = Arc::clone(&backend);
                                let sid = session_id.clone();
                                let blocks = Arc::clone(&step.outbound_blocks);
                                prompt_fut = Box::pin(async move {
                                    prompt_backend.start_prompt(&sid, &blocks, tx).await
                                });
                                continue 'step_loop;
                            }
                            Err(err) => {
                                let err = upgrade_acp_error(err, &active_model);
                                step.task_guard.fail_with_context(
                                    format_error_chain(&err),
                                    Some(turn_diagnostics(
                                        &step.route_meta,
                                        &step.req,
                                        step.web_cfg,
                                        &step.outbound_blocks,
                                        &step.full_messages,
                                    )),
                                );
                                let _ = step.events_tx.send(TurnEvent::Failed(Arc::new(err))).await;
                                return;
                            }
                        }
                    }

                    tracing::warn!(
                        session_id = %session_id,
                        model = %active_model,
                        stalled_secs,
                        "ACP session produced zero activity before first-token deadline; aborting stalled turn"
                    );
                    step.lease.finish_ephemeral();
                    let err = AcpError::TurnTimeout {
                        seconds: stalled_secs,
                    };
                    step.task_guard.fail_with_context(
                        format_error_chain(&err),
                        Some(turn_diagnostics(
                            &step.route_meta,
                            &step.req,
                            step.web_cfg,
                            &step.outbound_blocks,
                            &step.full_messages,
                        )),
                    );
                    let _ = step.events_tx.send(TurnEvent::Failed(Arc::new(err))).await;
                    return;
                }

                if step_timed_out {
                    step.lease.finish_ephemeral();
                    let err = AcpError::TurnTimeout {
                        seconds: cur_timeout_secs,
                    };
                    step.task_guard.fail_with_context(
                        format_error_chain(&err),
                        Some(turn_diagnostics(
                            &step.route_meta,
                            &step.req,
                            step.web_cfg,
                            &step.outbound_blocks,
                            &step.full_messages,
                        )),
                    );
                    let _ = step.events_tx.send(TurnEvent::Failed(Arc::new(err))).await;
                    return;
                }

                if let Some((sig, detail)) = upstream_abort {
                    step.lease.finish_ephemeral();
                    let err = signal_to_acp_error(sig, &active_model, detail);
                    step.task_guard.fail_with_context(
                        format_error_chain(&err),
                        Some(turn_diagnostics(
                            &step.route_meta,
                            &step.req,
                            step.web_cfg,
                            &step.outbound_blocks,
                            &step.full_messages,
                        )),
                    );
                    let _ = step.events_tx.send(TurnEvent::Failed(Arc::new(err))).await;
                    return;
                }

                if !state.halted_post_tool_runaway
                    && !filter_out.is_empty()
                    && state.truncated_tool_abort.is_none()
                {
                    state.parsed_buf.clear();
                    state
                        .parsed_buf
                        .push(ParsedStreamItem::TextDelta(std::mem::take(&mut filter_out)));
                    if !emit_parsed_items(
                        &step.req,
                        &step.task_guard,
                        &mut state,
                        &step.events_tx,
                        &cur_cancel,
                    )
                    .await
                    {
                        step.lease.finish_ephemeral();
                        return;
                    }
                }

                if let Some(aborted_tool) = state.truncated_tool_abort.take() {
                    step.lease.finish_ephemeral();
                    let err = AcpError::CorruptedToolCallStream { tool: aborted_tool };
                    step.task_guard.fail_with_context(
                        format_error_chain(&err),
                        Some(turn_diagnostics(
                            &step.route_meta,
                            &step.req,
                            step.web_cfg,
                            &step.outbound_blocks,
                            &step.full_messages,
                        )),
                    );
                    let _ = step.events_tx.send(TurnEvent::Failed(Arc::new(err))).await;
                    return;
                }

                if state.tainted_session {
                    cascade_tainted = true;
                    if state.turn_peak_context_used > 0 {
                        peak_context_used = state.latest_context_used;
                    }
                } else {
                    peak_context_used = peak_context_used.max(state.peak_context_used);
                }
                if state.turn_peak_context_used > 0 {
                    usage.latest_context_used = state.latest_context_used;
                }

                if !pending_mcp_incoming.is_empty() && prompt_outcome.is_none() {
                    if !emit_commentary_boundary_if_needed(&mut state, &step.events_tx, &cur_cancel)
                        .await
                    {
                        step.lease.finish_ephemeral();
                        return;
                    }
                    let exceeded_rejection_reason = rejections.dispatch(
                        &mcp_handle,
                        &step.req.client_tools,
                        &step.task_guard,
                        cur_spill_store.as_ref(),
                        pending_mcp_incoming.drain(..),
                        &mut ready_forwarded_calls,
                    );
                    if let Some(abort_msg) = exceeded_rejection_reason {
                        ready_forwarded_calls.clear();
                        state.tainted_session = true;
                        state.halted_post_tool_runaway = true;
                        backend.cancel_prompt_nonblocking(&session_id);
                        prompt_outcome = match timeout(Duration::from_millis(500), &mut prompt_fut)
                            .await
                        {
                            Ok(Ok(mut res)) => {
                                res.stop_reason = if state.emitted_client_tool {
                                    "tool_use".to_owned()
                                } else {
                                    "end_turn".to_owned()
                                };
                                if res.error.is_none() {
                                    res.error = RawValue::from_string(abort_msg.to_owned()).ok();
                                }
                                Some(Ok(res))
                            }
                            _ => Some(Ok(PromptTurnResult {
                                stop_reason: if state.emitted_client_tool {
                                    "tool_use".to_owned()
                                } else {
                                    "end_turn".to_owned()
                                },
                                usage: AcpUsage::default(),
                                error: RawValue::from_string(abort_msg.to_owned()).ok(),
                            })),
                        };
                        break 'substep_loop;
                    }

                    if ready_forwarded_calls.is_empty() {
                        continue 'substep_loop;
                    }
                }
                break 'substep_loop;
            }

            // Case A: Native MCP tool suspension (`POST /mcp/{token} tools/call` parked in-flight).
            if !ready_forwarded_calls.is_empty() && prompt_outcome.is_none() {
                state.flush_text_part();
                let mut pending_infos = Vec::with_capacity(ready_forwarded_calls.len());
                let mut parked_replies: Vec<(String, oneshot::Sender<McpToolCallReply>)> =
                    Vec::with_capacity(ready_forwarded_calls.len());
                let mut step_tool_arg_chars: usize = 0;

                for forwarded in ready_forwarded_calls {
                    let is_first_in_prompt =
                        !std::mem::replace(&mut recorded_prompt_tool_turn, true);
                    let (info, reply_tx, ev, arg_chars) = record_forwarded_mcp_call(
                        forwarded,
                        &step.task_guard,
                        &mut state,
                        is_first_in_prompt,
                        &step.req.client_tools,
                    );
                    step_tool_arg_chars = step_tool_arg_chars.saturating_add(arg_chars);
                    parked_replies.push((info.nonce_suffix.clone(), reply_tx));
                    pending_infos.push(info);
                    if !send_cancel_safe(&step.events_tx, ev, &cur_cancel).await {
                        drop(parked_replies);
                        step.lease.finish_ephemeral();
                        return;
                    }
                }

                let u_k = state.turn_peak_context_used;
                let (telemetry_step_usage, wire_step_usage, step_primary_prompt, step_primary_cr) =
                    if u_k > 0 {
                        let is_cold_first =
                            !usage.initial_session_reused && usage.llm_step_idx == 0;
                        let primary_u = estimate_step_mcp_usage(
                            u_k,
                            is_cold_first,
                            usage.prev_prompt_tokens,
                            state.step_thought_chars,
                            state.step_text_chars,
                            step_tool_arg_chars,
                        );
                        usage.accounted_usage = usage.accounted_usage.saturating_add(primary_u);
                        usage.prev_prompt_tokens = primary_u.total_prompt_tokens();
                        usage.llm_step_idx = usage.llm_step_idx.saturating_add(1);
                        let combined_tel =
                            primary_u.saturating_add(std::mem::take(&mut step.vision_usage));
                        (
                            combined_tel,
                            primary_u,
                            primary_u.total_prompt_tokens(),
                            primary_u.cached_read_tokens,
                        )
                    } else {
                        let wire_u = AcpUsage {
                            cached_read_tokens: usage.latest_context_used,
                            total_tokens: usage.latest_context_used,
                            ..AcpUsage::default()
                        };
                        let tel_u = std::mem::take(&mut step.vision_usage);
                        (tel_u, wire_u, 0, 0)
                    };

                let telemetry_hub_ref = Arc::clone(step.task_guard.hub());
                let pre_step_len = step.full_messages.len();
                let pre_step_hash = hash_conversation_state(
                    step.req.system_instructions.as_deref(),
                    &step.req.client_tools,
                    step.web_cfg,
                    step.lease.model_id(),
                    &step.full_messages,
                );
                let pre_step_dialogue_hash =
                    hash_dialogue_state(step.lease.model_id(), &step.full_messages);
                let alt_pre_user_hash = (step.route_meta.delta_start_index > 0)
                    .then(|| step.full_messages.get(..step.route_meta.delta_start_index))
                    .flatten()
                    .map(|prefix| {
                        hash_conversation_state(
                            step.req.system_instructions.as_deref(),
                            &step.req.client_tools,
                            step.web_cfg,
                            step.lease.model_id(),
                            prefix,
                        )
                    });

                let assistant_msg = CanonicalMessage {
                    role: CanonicalRole::Assistant,
                    parts: state.assistant_parts,
                };
                let post_turn_hash = hash_conversation_with_reply(
                    step.req.system_instructions.as_deref(),
                    &step.req.client_tools,
                    step.web_cfg,
                    step.lease.model_id(),
                    &step.full_messages,
                    &assistant_msg,
                );
                let post_turn_dialogue_hash = hash_dialogue_with_reply(
                    step.lease.model_id(),
                    &step.full_messages,
                    &assistant_msg,
                );

                // Diagnostics flow even before upstream usage arrives: without prompt tokens no
                // cache statistics are derived, but the session's context sample and an enabled
                // full-context capture must not depend on token accounting.
                let pre_reply_slice = step.full_messages.get(..pre_step_len).unwrap_or(&[]);
                let diag = turn_diagnostics(
                    &step.route_meta,
                    &step.req,
                    step.web_cfg,
                    &step.outbound_blocks,
                    pre_reply_slice,
                );
                step.task_guard.complete_with_diagnostics(
                    "tool_use".to_owned(),
                    telemetry_step_usage,
                    step.req.auxiliary_task.is_none().then_some(diag),
                );

                step.full_messages.push(assistant_msg);
                let message_count = step.full_messages.len();
                let (retained_messages, retained_slots) = if step.req.retain_response_history {
                    (
                        std::mem::take(&mut step.full_messages),
                        std::mem::take(&mut step.req.developer_slots),
                    )
                } else {
                    (Vec::new(), Vec::new())
                };
                let (cmd_tx, mut cmd_rx) = oneshot::channel::<McpDriverCommand>();

                // Park into `SessionPool` BEFORE emitting `TurnEvent::Completed` so any 0ms
                // client follow-up request is guaranteed to find the suspended session in pool.
                let suspended_model = step.lease.model_id().clone();
                step.lease.suspend_on_mcp(SuspendedMcpTurn {
                    mcp_handle: Arc::clone(&mcp_handle),
                    pending_calls: pending_infos,
                    cmd_tx,
                    post_turn_hash,
                    post_turn_dialogue_hash,
                    pre_step_hash,
                    pre_step_dialogue_hash,
                    alt_pre_user_hash,
                    declared_tools: std::mem::take(&mut step.req.client_tools),
                    last_context_used: usage.latest_context_used,
                    step_prompt_tokens: step_primary_prompt,
                    step_cached_read_tokens: step_primary_cr,
                    message_count,
                    pre_step_message_count: pre_step_len,
                    last_response_id: Some(step.response_id.clone()),
                    accumulated_messages: retained_messages,
                    accumulated_developer_slots: retained_slots,
                });

                let _ = step
                    .events_tx
                    .send(TurnEvent::Completed {
                        usage: wire_step_usage,
                        stop_reason: "tool_use".to_owned(),
                    })
                    .await;
                drop(step.events_tx);

                // Parked state: wait for next HTTP tool-result continuation, unwind, or eviction.
                loop {
                    tokio::select! {
                        biased;
                        cmd_res = &mut cmd_rx => {
                            match cmd_res {
                                Ok(McpDriverCommand::ResumeStep(next_step)) => {
                                    let McpResumedStepInput {
                                        protocol: next_protocol,
                                        raw_lease,
                                        task_guard: next_tg,
                                        req: next_req,
                                        web_cfg: next_wcfg,
                                        full_messages: next_msgs,
                                        route_meta: next_rmeta,
                                        outbound_diag_blocks: next_diag_blocks,
                                        response_id: next_resp_id,
                                        tool_replies,
                                        vision_offload_usage: next_vis_usage,
                                        events_tx: next_ev_tx,
                                        step_cancel: next_cancel,
                                        spill_store: next_spill,
                                        optimization: next_opt,
                                        retire_after_turn: next_retire,
                                        timeout_secs: next_tsecs,
                                        deadline: next_deadline,
                                    } = *next_step;

                                    step.lease = SessionLeaseGuard::from_raw_parts(
                                        raw_lease,
                                        Arc::clone(&backend),
                                    )
                                    .with_agy_backends(agy_backends.clone());
                                    step.task_guard = next_tg;
                                    step.req = next_req;
                                    step.web_cfg = next_wcfg;
                                    step.full_messages = next_msgs;
                                    step.route_meta = next_rmeta;
                                    step.outbound_blocks = next_diag_blocks;
                                    step.response_id = next_resp_id;
                                    step.vision_usage = next_vis_usage;
                                    step.events_tx = next_ev_tx;
                                    cur_cancel = next_cancel;
                                    cur_spill_store = next_spill;
                                    step.optimization = next_opt;
                                    step.retire_after_turn = next_retire || cascade_tainted;
                                    cur_timeout_secs = next_tsecs;
                                    reused_existing_worker = true;
                                    step_deadline = next_deadline;
                                    protocol = next_protocol;

                                    let mut reply_map: HashMap<String, McpToolCallReply> =
                                        tool_replies.into_iter().collect();
                                    for (suffix, reply_tx) in parked_replies {
                                        let reply = reply_map.remove(&suffix).unwrap_or(
                                            McpToolCallReply {
                                                content: vec![McpContentItem::Text {
                                                    text: String::new(),
                                                }],
                                                is_error: false,
                                            },
                                        );
                                        let _ = reply_tx.send(reply);
                                    }
                                    break;
                                }
                                Ok(McpDriverCommand::CancelForUnwind { done_tx }) => {
                                    drop(parked_replies);
                                    while call_rx_guard.try_recv().is_ok() {}
                                    match timeout(Duration::from_secs(3), &mut prompt_fut).await {
                                        Ok(Ok(res)) => {
                                            if usage.llm_step_idx > 0 {
                                                telemetry_hub_ref.reconcile_cascade_usage_drift(
                                                    suspended_model.as_str(),
                                                    usage.usage_epoch,
                                                    usage.accounted_usage,
                                                    res.usage,
                                                    usage.initial_session_reused,
                                                );
                                            }
                                            let unwound_delta =
                                                res.usage.saturating_sub(usage.accounted_usage);
                                            let final_ctx = if usage.latest_context_used > 0 {
                                                usage.latest_context_used
                                            } else {
                                                res.usage.total_tokens
                                            };
                                            let _ = done_tx.send(Ok((
                                                final_ctx,
                                                unwound_delta,
                                                Arc::clone(&mcp_handle),
                                            )));
                                        }
                                        _ => {
                                            backend.abort_session_nonblocking(&session_id);
                                            let _ = done_tx.send(Err(()));
                                        }
                                    }
                                    return;
                                }
                                Err(_) => {
                                    drop(parked_replies);
                                    backend.abort_session_nonblocking(&session_id);
                                    return;
                                }
                            }
                        }
                        maybe_upd = acp_rx.recv(), if !acp_closed => {
                            match maybe_upd {
                                Some(SessionUpdatePayload::UsageUpdate { used, .. }) => {
                                    if used > 0 {
                                        peak_context_used = peak_context_used.max(used);
                                        usage.latest_context_used = used;
                                    }
                                }
                                Some(_) => {}
                                None => {
                                    acp_closed = true;
                                }
                            }
                        }
                        _ = &mut prompt_fut => {
                            drop(parked_replies);
                            if let Some(p) = pool.upgrade() {
                                p.remove_dead_suspended(&session_id);
                            }
                            return;
                        }
                    }
                }
                continue 'step_loop;
            }

            state.tainted_session |= cascade_tainted;
            step.finish(
                backend.as_ref(),
                &active_model,
                usage,
                PromptCompletion {
                    state,
                    prompt_outcome,
                    suppressed_banners,
                    step_started_ms,
                },
            )
            .await;
            return;
        }
    }
}
