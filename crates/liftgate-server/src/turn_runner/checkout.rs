use super::*;

/// Like [`execute_normalized_turn`], attributing telemetry to `provider_id` and `optimization`.
#[expect(
    clippy::too_many_arguments,
    reason = "internal provider-attributed ACP turn entry point"
)]
pub async fn execute_normalized_turn_with_provider<B: AcpBackend>(
    backend: Arc<B>,
    agy_backends: Option<Arc<crate::agy_instances::AgyBackendPool<B>>>,
    pool: Arc<SessionPool>,
    telemetry: &Arc<TelemetryHub>,
    cfg: &GatewayRuntimeConfig,
    provider_id: String,
    optimization: liftgate_types::provider::OptimizationPolicy,
    protocol: TaskProtocol,
    mut req: NormalizedTurnRequest,
    response_id: String,
) -> Result<ActiveTurnStream, GatewayError> {
    if let Some(aux_kind) = req.auxiliary_task {
        req.client_tools.clear();
        if !matches!(aux_kind, AuxiliaryTaskKind::WebSearchSubrequest) {
            req.enable_native_web_search = false;
            req.enable_native_web_fetch = false;
        }
    }
    req.materialize_system_instructions();
    if !optimization.prompt_distillation {
        req.allow_prompt_distillation = false;
    }

    let requested_label = req
        .requested_model
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| cfg.default_model.as_str().to_owned());
    let task_guard = telemetry.begin_task(
        response_id.clone(),
        protocol,
        req.stream,
        requested_label,
        req.auxiliary_task,
        &req.messages,
    );
    task_guard.set_provider_and_optimization(&provider_id, optimization.mode());

    let timeout_secs = cfg.limits.turn_timeout_secs().get();
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);

    let available = backend.refresh_models_if_empty().await;
    let resolved_model = match req.auxiliary_task {
        Some(AuxiliaryTaskKind::SessionTitleOrTopic) => {
            crate::title_model::title_model(cfg.title_model_file.as_deref()).await
        }
        Some(_) => select_fastest_gemini_model(&available, &cfg.default_model),
        None => resolve_model_id(
            req.requested_model.as_deref(),
            req.model_selection_effort(),
            &available,
            &cfg.default_model,
        ),
    };
    if let Some(kind) = req.auxiliary_task {
        tracing::debug!(auxiliary_task = ?kind, %resolved_model, "routing harness auxiliary request");
    }

    let web_cfg = WebToolBridgeConfig {
        enable_native_web_search: req.enable_native_web_search,
        force_native_web_search: req.force_native_web_search,
        enable_native_web_fetch: req.enable_native_web_fetch,
        force_native_web_fetch: req.force_native_web_fetch,
    };
    let is_ephemeral_aux = req.auxiliary_task.is_some();
    let mcp_enabled = cfg.mcp_tool_bridge.load(Ordering::Relaxed);
    let vision_offload_enabled = cfg.vision_offload.load(Ordering::Relaxed);
    let cap = cfg.limits.channel_capacity().get();
    let agy_caps = liftgate_types::provider::ProviderCapabilities::for_driver(
        liftgate_types::provider::ProviderDriverKind::AgyAcp,
    );
    let spill_enabled = agy_caps.effective_spill_limit(&optimization).is_some();
    let mut spill_store = if spill_enabled {
        cfg.spill_dir
            .as_ref()
            .map(|dir| SpillStore::new(dir).with_telemetry(Arc::clone(telemetry)))
    } else {
        None
    };

    // 0. Fast-path check for a parked MCP-suspended session (`session/prompt` awaiting `tools/call`
    //    reply). Either resumes directly inside the live `session/prompt` or gracefully unwinds via
    //    `session/cancel` onto the warm session continuation path.
    let mut pre_unwound_resp_checkout: Option<IdleCheckoutGuard<B>> = None;
    let mut pre_unwound_prefix_checkout: Option<(IdleCheckoutGuard<B>, ConversationHash, usize)> =
        None;
    let mut pre_unwound_compaction_checkout: Option<(
        IdleCheckoutGuard<B>,
        ConversationHash,
        usize,
    )> = None;

    if !is_ephemeral_aux {
        if let Some(prev_resp_id) = req.previous_response_id.as_deref()
            && let Some(susp_checkout) = pool
                .checkout_suspended_by_response_id(&provider_id, prev_resp_id, Arc::clone(&backend))
                .map(|g| g.with_agy_backends(agy_backends.clone()))
        {
            if mcp_enabled
                && susp_checkout.entry().model_id == resolved_model
                && (req.client_tools.is_empty()
                    || susp_checkout.entry().mcp_handle.has_virtualized_dispatch()
                        == optimization.tool_virtualization)
                && can_satisfy_pending_mcp_calls(
                    &susp_checkout.entry().pending_calls,
                    &req.messages,
                )
            {
                let outbound_harness =
                    detect_harness_by_tools(&susp_checkout.entry().declared_tools)
                        .or(req.detected_harness);
                let delta_for_reply = req
                    .render_messages_for_outbound(0, outbound_harness)
                    .into_owned();
                let delta_start_index = susp_checkout.entry().accumulated_messages.len();
                let combined_len = delta_start_index.saturating_add(req.messages.len());
                let (mut promoted, step_lease) =
                    susp_checkout.promote_for_mcp_continuation(combined_len);
                req.shift_developer_slots(delta_start_index);
                let mut merged_slots = std::mem::take(&mut promoted.accumulated_developer_slots);
                merged_slots.append(&mut req.developer_slots);
                req.developer_slots = merged_slots;
                promoted
                    .accumulated_messages
                    .extend(std::mem::take(&mut req.messages));
                return Ok(spawn_resumed_mcp_continuation(
                    backend,
                    promoted,
                    step_lease,
                    vision_offload_enabled,
                    task_guard,
                    delta_for_reply,
                    delta_start_index,
                    req,
                    web_cfg,
                    resolved_model,
                    cfg.acp_mode.clone(),
                    response_id,
                    deadline,
                    timeout_secs,
                    cap,
                    spill_store,
                    optimization.clone(),
                ));
            }

            let saved_history = susp_checkout.entry().accumulated_messages.clone();
            let saved_slots = susp_checkout.entry().accumulated_developer_slots.clone();
            let prior_harness = detect_harness_by_tools(&susp_checkout.entry().declared_tools);
            let unwound_opt = if mcp_enabled {
                unwind_suspended_to_idle_entry(&backend, susp_checkout, deadline).await
            } else {
                abort_suspended_checkout(&backend, susp_checkout);
                None
            };
            if let Some(unwound_entry) = unwound_opt {
                pre_unwound_resp_checkout = Some(
                    IdleCheckoutGuard::from_unwound(
                        unwound_entry,
                        Arc::clone(&pool),
                        Arc::clone(&backend),
                    )
                    .with_agy_backends(agy_backends.clone()),
                );
            } else if !saved_history.is_empty() {
                req.prepend_history_with_slots(saved_history, saved_slots);
                if req.detected_harness.is_none() {
                    req.detected_harness = prior_harness;
                }
            }
        } else if req.previous_response_id.is_none() {
            let susp_routing = compute_routing_plan(
                req.system_instructions.as_deref(),
                &req.client_tools,
                web_cfg,
                &resolved_model,
                &req.messages,
            );
            let susp_is_compaction = susp_routing.compaction_lookup.is_some();

            enum SuspHashMatch<B: AcpBackend> {
                PostTurn {
                    checkout: SuspendedCheckoutGuard<B>,
                    hash: ConversationHash,
                    delta_start: usize,
                },
                PreStep {
                    checkout: SuspendedCheckoutGuard<B>,
                    hash: ConversationHash,
                    delta_start: usize,
                },
                Compaction {
                    checkout: SuspendedCheckoutGuard<B>,
                    hash: ConversationHash,
                    delta_start: usize,
                },
            }

            let matched_susp = susp_routing
                .prefix_lookup
                .and_then(|(h, delta_start)| {
                    pool.checkout_suspended_by_post_hash(&provider_id, &h, Arc::clone(&backend))
                        .map(|checkout| SuspHashMatch::PostTurn {
                            checkout: checkout.with_agy_backends(agy_backends.clone()),
                            hash: h,
                            delta_start,
                        })
                })
                .or_else(|| {
                    susp_routing.compaction_lookup.and_then(|(h, delta_start)| {
                        pool.checkout_suspended_by_dialogue_hash(
                            &provider_id,
                            &h,
                            Arc::clone(&backend),
                        )
                        .map(|checkout| SuspHashMatch::Compaction {
                            checkout: checkout.with_agy_backends(agy_backends.clone()),
                            hash: h,
                            delta_start,
                        })
                    })
                })
                .or_else(|| {
                    susp_routing
                        .cancelled_turn_lookup
                        .and_then(|(h, delta_start)| {
                            pool.checkout_suspended_by_pre_hash(
                                &provider_id,
                                &h,
                                Arc::clone(&backend),
                            )
                            .map(|checkout| SuspHashMatch::PreStep {
                                checkout: checkout.with_agy_backends(agy_backends.clone()),
                                hash: h,
                                delta_start,
                            })
                        })
                })
                .or_else(|| {
                    susp_routing.prefix_lookup.and_then(|(h, delta_start)| {
                        pool.checkout_suspended_by_pre_hash(&provider_id, &h, Arc::clone(&backend))
                            .or_else(|| {
                                pool.checkout_suspended_by_alt_pre_user_hash(
                                    &provider_id,
                                    &h,
                                    Arc::clone(&backend),
                                )
                            })
                            .map(|checkout| SuspHashMatch::PreStep {
                                checkout: checkout.with_agy_backends(agy_backends.clone()),
                                hash: h,
                                delta_start,
                            })
                    })
                });

            match matched_susp {
                Some(SuspHashMatch::PostTurn {
                    checkout,
                    hash,
                    delta_start,
                }) => {
                    if mcp_enabled
                        && !susp_is_compaction
                        && checkout.entry().model_id == resolved_model
                        && (req.client_tools.is_empty()
                            || checkout.entry().mcp_handle.has_virtualized_dispatch()
                                == optimization.tool_virtualization)
                        && let Some(delta_slice) = req.messages.get(delta_start..)
                        && can_satisfy_pending_mcp_calls(
                            &checkout.entry().pending_calls,
                            delta_slice,
                        )
                    {
                        let outbound_harness =
                            detect_harness_by_tools(&checkout.entry().declared_tools)
                                .or(req.detected_harness);
                        let delta_for_reply = req
                            .render_messages_for_outbound(delta_start, outbound_harness)
                            .into_owned();
                        let combined_len = req.messages.len();
                        let (mut promoted, step_lease) =
                            checkout.promote_for_mcp_continuation(combined_len);
                        promoted.accumulated_messages = std::mem::take(&mut req.messages);
                        return Ok(spawn_resumed_mcp_continuation(
                            backend,
                            promoted,
                            step_lease,
                            vision_offload_enabled,
                            task_guard,
                            delta_for_reply,
                            delta_start,
                            req,
                            web_cfg,
                            resolved_model,
                            cfg.acp_mode.clone(),
                            response_id,
                            deadline,
                            timeout_secs,
                            cap,
                            spill_store,
                            optimization.clone(),
                        ));
                    }

                    if !mcp_enabled {
                        abort_suspended_checkout(&backend, checkout);
                    } else if let Some(mut unwound_entry) =
                        unwind_suspended_to_idle_entry(&backend, checkout, deadline).await
                    {
                        unwound_entry.post_turn_hash = hash;
                        pre_unwound_prefix_checkout = Some((
                            IdleCheckoutGuard::from_unwound(
                                unwound_entry,
                                Arc::clone(&pool),
                                Arc::clone(&backend),
                            )
                            .with_agy_backends(agy_backends.clone()),
                            hash,
                            delta_start,
                        ));
                    }
                }
                Some(SuspHashMatch::PreStep {
                    checkout,
                    hash,
                    delta_start,
                }) => {
                    if !mcp_enabled {
                        abort_suspended_checkout(&backend, checkout);
                    } else if let Some(mut unwound_entry) =
                        unwind_suspended_to_idle_entry(&backend, checkout, deadline).await
                    {
                        unwound_entry.post_turn_hash = hash;
                        pre_unwound_prefix_checkout = Some((
                            IdleCheckoutGuard::from_unwound(
                                unwound_entry,
                                Arc::clone(&pool),
                                Arc::clone(&backend),
                            )
                            .with_agy_backends(agy_backends.clone()),
                            hash,
                            delta_start,
                        ));
                    }
                }
                Some(SuspHashMatch::Compaction {
                    checkout,
                    hash,
                    delta_start,
                }) => {
                    if !mcp_enabled {
                        abort_suspended_checkout(&backend, checkout);
                    } else if let Some(mut unwound_entry) =
                        unwind_suspended_to_idle_entry(&backend, checkout, deadline).await
                    {
                        unwound_entry.post_turn_dialogue_hash = hash;
                        pre_unwound_compaction_checkout = Some((
                            IdleCheckoutGuard::from_unwound(
                                unwound_entry,
                                Arc::clone(&pool),
                                Arc::clone(&backend),
                            )
                            .with_agy_backends(agy_backends.clone()),
                            hash,
                            delta_start,
                        ));
                    }
                }
                None => {}
            }
        }
    }

    let setup_res: Result<_, GatewayError> = async {
        let mut is_compaction_turn = false;
        // 1. Attempt stateful `previous_response_id` or canonical prefix-hash continuation
        //    ONLY for interactive turns (auxiliary tasks such as forked away-recaps must never
        //    check out or cancel the user's active conversation session).
        if !is_ephemeral_aux {
            let resp_checkout_opt = pre_unwound_resp_checkout.take().or_else(|| {
                req.previous_response_id
                    .as_deref()
                    .and_then(|prev_resp_id| {
                        pool.checkout_by_response_id(
                            &provider_id,
                            prev_resp_id,
                            Arc::clone(&backend),
                        )
                        .map(|g| g.with_agy_backends(agy_backends.clone()))
                    })
            });
            if let Some(checkout) = resp_checkout_opt {
                let mcp_mode_mismatch = (!mcp_enabled && checkout.entry().mcp_handle.is_some())
                    || (mcp_enabled
                        && cfg.mcp_server.is_some()
                        && checkout.entry().mcp_handle.is_none())
                    || (mcp_enabled
                        && !req.client_tools.is_empty()
                        && checkout.entry().mcp_handle.as_ref().is_some_and(|h| {
                            h.has_virtualized_dispatch() != optimization.tool_virtualization
                        }));
                if mcp_mode_mismatch {
                    let prior_harness = detect_harness_by_tools(&checkout.entry().declared_tools);
                    let (retired_lease, saved_history, saved_slots) = checkout.into_lease_guard(0);
                    retired_lease.finish_ephemeral();
                    if !saved_history.is_empty() {
                        req.prepend_history_with_slots(saved_history, saved_slots);
                        if req.detected_harness.is_none() {
                            req.detected_harness = prior_harness;
                        }
                    }
                } else {
                    let delta_start_index = checkout.entry().accumulated_messages.len();
                    let previous_session_context_tokens = checkout.entry().last_context_used;
                    let prefix_hash_hex = Some(format_conversation_hash_hex(
                        &checkout.entry().post_turn_hash,
                    ));
                    let combined_len = checkout
                        .entry()
                        .accumulated_messages
                        .len()
                        .saturating_add(req.messages.len());
                    let tools_delta = sync_and_build_warm_tools_delta(
                        checkout.entry().mcp_handle.as_ref(),
                        &checkout.entry().declared_tools,
                        &req.client_tools,
                        &checkout.entry().tool_nonce,
                        &mut spill_store,
                    );
                    let outbound_harness =
                        detect_harness_by_tools(&checkout.entry().declared_tools)
                            .or(req.detected_harness);
                    let outbound_delta = crate::provider_runtime::retain_outbound_media(
                        req.render_messages_for_outbound(0, outbound_harness),
                        &optimization,
                    );
                    let prompt_blocks = build_acp_prompt_plan_with_options(
                        &outbound_delta,
                        &checkout.entry().tool_nonce,
                        false,
                        tools_delta.as_deref(),
                        optimization.strip_billing_noise,
                        &mut spill_store,
                    )?;
                    let (mut guard, mut combined, mut combined_slots) =
                        checkout.into_lease_guard(combined_len);
                    let session_idle_ms = guard.idle_before_checkout_ms();
                    let session_turn_index = guard.turn_count();
                    guard.refresh_mcp_summary(req.client_tools.len());
                    let mut model_switched = false;
                    let mut previous_model = None;
                    if guard.model_id() != &resolved_model {
                        model_switched = true;
                        previous_model = Some(guard.model_id().as_str().to_owned());
                        timeout_at(
                            deadline,
                            backend.set_session_model(guard.session_id(), &resolved_model),
                        )
                        .await
                        .map_err(|_| AcpError::TurnTimeout {
                            seconds: timeout_secs,
                        })??;
                        guard.set_model_id(resolved_model.clone());
                    }
                    req.shift_developer_slots(delta_start_index);
                    combined_slots.append(&mut req.developer_slots);
                    req.developer_slots = combined_slots;
                    combined.extend(std::mem::take(&mut req.messages));
                    let base_state_hash_hex =
                        format_conversation_hash_hex(&hash_conversation_state(
                            req.system_instructions.as_deref(),
                            &req.client_tools,
                            web_cfg,
                            &resolved_model,
                            &combined,
                        ));
                    let route_meta = TurnRoutingMetadata {
                        routing_strategy: LowCacheRoutingStrategy::PreviousResponseId,
                        delta_start_index,
                        session_turn_index,
                        session_idle_ms,
                        previous_session_context_tokens,
                        model_switched,
                        previous_model,
                        prefix_hash_hex,
                        base_state_hash_hex,
                        acp_system_append: None,
                        tools_delta_xml: tools_delta,
                        distill_harness: req.distillation_harness_with(outbound_harness),
                    };
                    return Ok((guard, true, false, prompt_blocks, combined, route_meta));
                }
            }

            let routing = compute_routing_plan(
                req.system_instructions.as_deref(),
                &req.client_tools,
                web_cfg,
                &resolved_model,
                &req.messages,
            );
            is_compaction_turn = routing.compaction_lookup.is_some();

            if pre_unwound_prefix_checkout.is_none() && pre_unwound_compaction_checkout.is_none() {
                let mut wait_candidates = Vec::with_capacity(4);
                if let Some((h, _)) = routing.prefix_lookup {
                    wait_candidates.push(h);
                }
                if let Some((h, _)) = routing.cancelled_turn_lookup {
                    wait_candidates.push(h);
                }
                if let Some((h, _)) = routing.compaction_lookup {
                    wait_candidates.push(h);
                }
                wait_candidates.push(routing.base_state_hash_before_reply);
                pool.wait_for_pending_checkin(&wait_candidates, Duration::from_secs(2))
                    .await;
            }

            let matched_prefix_checkout = pre_unwound_prefix_checkout.take().or_else(|| {
                routing
                    .prefix_lookup
                    .and_then(|(prefix_hash, delta_start)| {
                        pool.checkout_by_hash(&provider_id, &prefix_hash, Arc::clone(&backend))
                            .map(|checkout| {
                                (
                                    checkout.with_agy_backends(agy_backends.clone()),
                                    prefix_hash,
                                    delta_start,
                                )
                            })
                    })
                    .or_else(|| {
                        routing
                            .cancelled_turn_lookup
                            .and_then(|(cancel_hash, delta_start)| {
                                pool.checkout_by_hash(
                                    &provider_id,
                                    &cancel_hash,
                                    Arc::clone(&backend),
                                )
                                .map(|checkout| {
                                    (
                                        checkout.with_agy_backends(agy_backends.clone()),
                                        cancel_hash,
                                        delta_start,
                                    )
                                })
                            })
                    })
                    .or_else(|| {
                        routing
                            .prefix_lookup
                            .and_then(|(prefix_hash, delta_start)| {
                                pool.checkout_by_alt_hash(
                                    &provider_id,
                                    &prefix_hash,
                                    Arc::clone(&backend),
                                )
                                .map(|checkout| {
                                    (
                                        checkout.with_agy_backends(agy_backends.clone()),
                                        prefix_hash,
                                        delta_start,
                                    )
                                })
                            })
                    })
            });

            if let Some((checkout, prefix_hash, delta_start)) = matched_prefix_checkout {
                let mcp_mode_mismatch = (!mcp_enabled && checkout.entry().mcp_handle.is_some())
                    || (mcp_enabled
                        && cfg.mcp_server.is_some()
                        && checkout.entry().mcp_handle.is_none());
                if mcp_mode_mismatch {
                    let (retired_lease, _, _) = checkout.into_lease_guard(0);
                    retired_lease.finish_ephemeral();
                } else if req.messages.get(delta_start..).is_some() {
                    let previous_session_context_tokens = checkout.entry().last_context_used;
                    let tools_delta = sync_and_build_warm_tools_delta(
                        checkout.entry().mcp_handle.as_ref(),
                        &checkout.entry().declared_tools,
                        &req.client_tools,
                        &checkout.entry().tool_nonce,
                        &mut spill_store,
                    );
                    let outbound_harness =
                        detect_harness_by_tools(&checkout.entry().declared_tools)
                            .or(req.detected_harness);
                    let outbound_delta = crate::provider_runtime::retain_outbound_media(
                        req.render_messages_for_outbound(delta_start, outbound_harness),
                        &optimization,
                    );
                    let prompt_blocks = build_acp_prompt_plan_with_options(
                        &outbound_delta,
                        &checkout.entry().tool_nonce,
                        false,
                        tools_delta.as_deref(),
                        optimization.strip_billing_noise,
                        &mut spill_store,
                    )?;
                    let (mut guard, _, _) = checkout.into_lease_guard(req.messages.len());
                    guard.refresh_mcp_summary(req.client_tools.len());
                    let session_idle_ms = guard.idle_before_checkout_ms();
                    let session_turn_index = guard.turn_count();
                    let mut model_switched = false;
                    let mut previous_model = None;
                    if guard.model_id() != &resolved_model {
                        model_switched = true;
                        previous_model = Some(guard.model_id().as_str().to_owned());
                        timeout_at(
                            deadline,
                            backend.set_session_model(guard.session_id(), &resolved_model),
                        )
                        .await
                        .map_err(|_| AcpError::TurnTimeout {
                            seconds: timeout_secs,
                        })??;
                        guard.set_model_id(resolved_model.clone());
                    }
                    let route_meta = TurnRoutingMetadata {
                        routing_strategy: LowCacheRoutingStrategy::PrefixHash,
                        delta_start_index: delta_start,
                        session_turn_index,
                        session_idle_ms,
                        previous_session_context_tokens,
                        model_switched,
                        previous_model,
                        prefix_hash_hex: Some(format_conversation_hash_hex(&prefix_hash)),
                        base_state_hash_hex: format_conversation_hash_hex(
                            &routing.base_state_hash_before_reply,
                        ),
                        acp_system_append: None,
                        tools_delta_xml: tools_delta,
                        distill_harness: req.distillation_harness_with(outbound_harness),
                    };
                    return Ok((
                        guard,
                        true,
                        is_compaction_turn,
                        prompt_blocks,
                        std::mem::take(&mut req.messages),
                        route_meta,
                    ));
                }
            }

            let matched_compaction_checkout =
                pre_unwound_compaction_checkout.take().or_else(|| {
                    routing
                        .compaction_lookup
                        .and_then(|(dialogue_hash, delta_start)| {
                            pool.checkout_by_dialogue_hash(
                                &provider_id,
                                &dialogue_hash,
                                Arc::clone(&backend),
                            )
                            .map(|checkout| {
                                (
                                    checkout.with_agy_backends(agy_backends.clone()),
                                    dialogue_hash,
                                    delta_start,
                                )
                            })
                        })
                });

            if let Some((checkout, dialogue_hash, delta_start)) = matched_compaction_checkout
                && let Some(delta_slice) = req.messages.get(delta_start..)
            {
                let previous_session_context_tokens = checkout.entry().last_context_used;
                let tools_delta = sync_and_build_warm_tools_delta(
                    checkout.entry().mcp_handle.as_ref(),
                    &checkout.entry().declared_tools,
                    &req.client_tools,
                    &checkout.entry().tool_nonce,
                    &mut spill_store,
                );
                let directive = build_compaction_directive_xml_with_spill(
                    req.system_instructions.as_deref(),
                    tools_delta.as_deref(),
                    &mut spill_store,
                );
                let retained_delta = crate::provider_runtime::retain_outbound_media(
                    std::borrow::Cow::Borrowed(delta_slice),
                    &optimization,
                );
                let prompt_blocks = build_acp_prompt_plan_with_options(
                    &retained_delta,
                    &checkout.entry().tool_nonce,
                    false,
                    directive.as_deref(),
                    optimization.strip_billing_noise,
                    &mut spill_store,
                )?;
                let (mut guard, _, _) = checkout.into_lease_guard(req.messages.len());
                guard.refresh_mcp_summary(req.client_tools.len());
                let session_idle_ms = guard.idle_before_checkout_ms();
                let session_turn_index = guard.turn_count();
                let mut model_switched = false;
                let mut previous_model = None;
                if guard.model_id() != &resolved_model {
                    model_switched = true;
                    previous_model = Some(guard.model_id().as_str().to_owned());
                    timeout_at(
                        deadline,
                        backend.set_session_model(guard.session_id(), &resolved_model),
                    )
                    .await
                    .map_err(|_| AcpError::TurnTimeout {
                        seconds: timeout_secs,
                    })??;
                    guard.set_model_id(resolved_model.clone());
                }
                tracing::info!(
                    session_id = %guard.session_id(),
                    delta_messages = delta_slice.len(),
                    "reusing warm pre-compaction ACP session for harness context compaction"
                );
                let route_meta = TurnRoutingMetadata {
                    routing_strategy: LowCacheRoutingStrategy::CompactionDialogueHash,
                    delta_start_index: delta_start,
                    session_turn_index,
                    session_idle_ms,
                    previous_session_context_tokens,
                    model_switched,
                    previous_model,
                    prefix_hash_hex: Some(format_conversation_hash_hex(&dialogue_hash)),
                    base_state_hash_hex: format_conversation_hash_hex(
                        &routing.base_state_hash_before_reply,
                    ),
                    acp_system_append: None,
                    tools_delta_xml: directive,
                    distill_harness: None,
                };
                return Ok((
                    guard,
                    true,
                    true,
                    prompt_blocks,
                    std::mem::take(&mut req.messages),
                    route_meta,
                ));
            }
        }

        let nonce = gateway_process_tool_nonce();
        let mut mcp_session_handle: Option<Arc<McpSessionHandle>> = None;
        let (system_append, initial_tools_spill) = if !is_ephemeral_aux
            && mcp_enabled
            && let Some(ref mcp_srv) = cfg.mcp_server
        {
            let proto_hint = match protocol {
                TaskProtocol::OpenaiResponses => ProtocolHint::OpenAiResponses,
                TaskProtocol::AnthropicMessages => ProtocolHint::AnthropicMessages,
            };
            let catalog = liftgate_tool_virtualizer::partition_tools_with_config(
                proto_hint,
                &req.client_tools,
                liftgate_tool_virtualizer::VirtualizerPlanConfig {
                    session: crate::mcp_bridge::McpSessionOptions {
                        enable_context_spill_reader: spill_store.is_some(),
                    },
                    target_mode:
                        liftgate_tool_virtualizer::VirtualizationTargetMode::AcpLoopbackMcp,
                    budget_override: None,
                    disable_virtualization: !optimization.tool_virtualization,
                    disable_code_mode_enhancements: !optimization.code_mode_enhancements,
                },
                &mut spill_store,
            );
            let out = if matches!(
                optimization.mode(),
                liftgate_types::provider::OptimizationMode::Passthrough
            ) {
                (req.system_instructions.clone().unwrap_or_default(), None)
            } else {
                build_session_system_append_for_mcp_with_spill_sink(
                    req.system_instructions.as_deref(),
                    McpBridgePromptSpec {
                        bridged_tools: &catalog.bridged_pairs,
                        virtualized_hubs: &catalog.virtualized_hubs,
                        has_virtualized_dispatch: catalog.has_virtualized_dispatch,
                        has_context_spill_reader: catalog.has_context_spill_reader,
                        orchestrator: catalog.orchestrator_contract(),
                    },
                    web_cfg,
                    &nonce,
                    &mut spill_store,
                )
            };
            let handle = mcp_srv.register_session(catalog);
            handle.record_bridge_rules(&out.0);
            mcp_session_handle = Some(handle);
            out
        } else {
            build_session_system_append_with_spill_sink(
                req.system_instructions.as_deref(),
                &req.client_tools,
                web_cfg,
                &nonce,
                &mut spill_store,
            )
        };

        let created = if let Some(ref handle) = mcp_session_handle {
            let created_mcp = timeout_at(
                deadline,
                backend.create_session_with_mcp(
                    &system_append,
                    std::slice::from_ref(handle.server_config()),
                ),
            )
            .await
            .map_err(|_| AcpError::TurnTimeout {
                seconds: timeout_secs,
            })??;
            telemetry.record_mcp_session_registered(handle.catalog().is_passthrough);
            created_mcp
        } else {
            timeout_at(deadline, backend.create_session(&system_append))
                .await
                .map_err(|_| AcpError::TurnTimeout {
                    seconds: timeout_secs,
                })??
        };

        let guard = SessionLeaseGuard::new_fresh(
            created.session_id,
            provider_id.clone(),
            nonce,
            resolved_model.clone(),
            req.client_tools.clone(),
            req.messages.len(),
            Arc::clone(&pool),
            Arc::clone(&backend),
        )
        .with_agy_backends(agy_backends.clone())
        .with_mcp_handle(mcp_session_handle);

        let outbound_messages = crate::provider_runtime::retain_outbound_media(
            req.render_messages_for_outbound(0, req.detected_harness),
            &optimization,
        );
        let prompt_blocks = build_acp_prompt_plan_with_options(
            &outbound_messages,
            guard.tool_nonce(),
            true,
            initial_tools_spill.as_deref(),
            optimization.strip_billing_noise,
            &mut spill_store,
        )?;

        timeout_at(
            deadline,
            configure_new_session(
                backend.as_ref(),
                guard.session_id(),
                &resolved_model,
                &cfg.acp_mode,
                created.modes.current_mode_id.as_deref(),
            ),
        )
        .await
        .map_err(|_| AcpError::TurnTimeout {
            seconds: timeout_secs,
        })??;

        let route_meta = if is_ephemeral_aux {
            TurnRoutingMetadata {
                routing_strategy: LowCacheRoutingStrategy::ColdNewSession,
                delta_start_index: 0,
                session_turn_index: 1,
                session_idle_ms: None,
                previous_session_context_tokens: 0,
                model_switched: false,
                previous_model: None,
                prefix_hash_hex: None,
                base_state_hash_hex: String::new(),
                acp_system_append: None,
                tools_delta_xml: None,
                distill_harness: None,
            }
        } else {
            let cold_routing = compute_routing_plan(
                req.system_instructions.as_deref(),
                &req.client_tools,
                web_cfg,
                &resolved_model,
                &req.messages,
            );
            let has_prior_assistant = req
                .messages
                .iter()
                .any(|m| m.role == CanonicalRole::Assistant);
            TurnRoutingMetadata {
                routing_strategy: if has_prior_assistant {
                    LowCacheRoutingStrategy::ColdMidConversationRebuild
                } else {
                    LowCacheRoutingStrategy::ColdNewSession
                },
                delta_start_index: 0,
                session_turn_index: 1,
                session_idle_ms: None,
                previous_session_context_tokens: 0,
                model_switched: false,
                previous_model: None,
                prefix_hash_hex: cold_routing
                    .prefix_lookup
                    .map(|(h, _)| format_conversation_hash_hex(&h)),
                base_state_hash_hex: format_conversation_hash_hex(
                    &cold_routing.base_state_hash_before_reply,
                ),
                acp_system_append: Some(system_append),
                tools_delta_xml: initial_tools_spill,
                distill_harness: req.distillation_harness(),
            }
        };

        Ok((
            guard,
            false,
            is_ephemeral_aux || is_compaction_turn,
            prompt_blocks,
            std::mem::take(&mut req.messages),
            route_meta,
        ))
    }
    .await;

    let (lease, session_reused, retire_after_turn, prompt_blocks, base_messages, route_meta) =
        match setup_res {
            Ok(t) => t,
            Err(err) => {
                let err = upgrade_gateway_error(err, &resolved_model);
                task_guard.fail_with_context(
                    format_error_chain(&err),
                    Some(TurnCompletionDiagnostics::for_failure(&req, None)),
                );
                return Err(err);
            }
        };

    let active_model = lease.model_id().clone();
    if !retire_after_turn && req.auxiliary_task.is_none() {
        lease.set_in_flight_hashes(vec![
            hash_conversation_state(
                req.system_instructions.as_deref(),
                &req.client_tools,
                web_cfg,
                &active_model,
                &base_messages,
            ),
            hash_dialogue_state(&active_model, &base_messages),
        ]);
    }
    task_guard.bind_session(
        lease.session_id().as_str(),
        session_reused,
        active_model.as_str(),
    );
    if let Some(handle) = lease.mcp_handle() {
        record_mcp_forwarded_tools(&task_guard, handle);
    }
    let (harness_profile, orchestrator_mode) =
        tool_attribution(lease.mcp_handle(), protocol, &req.client_tools);
    task_guard.set_tool_context(
        harness_profile,
        orchestrator_mode,
        route_meta.session_turn_index,
    );

    let turn_cancel = CancellationToken::new();
    let cancel_guard = turn_cancel.clone().drop_guard();
    let (events_tx, events_rx) = mpsc::channel::<TurnEvent>(cap);

    let worker_resp_id = response_id.clone();
    let acp_mode = cfg.acp_mode.clone();
    let worker = if lease.mcp_handle().is_some() {
        tokio::spawn(run_mcp_session_driver(
            backend,
            Arc::downgrade(&pool),
            lease,
            session_reused,
            vision_offload_enabled,
            task_guard,
            prompt_blocks,
            base_messages,
            route_meta,
            req,
            web_cfg,
            active_model,
            acp_mode,
            retire_after_turn,
            worker_resp_id,
            timeout_secs,
            cap,
            spill_store,
            events_tx,
            turn_cancel,
        ))
    } else {
        tokio::spawn(run_turn_pipeline(
            backend,
            lease,
            session_reused,
            vision_offload_enabled,
            task_guard,
            prompt_blocks,
            base_messages,
            route_meta,
            req,
            web_cfg,
            active_model,
            acp_mode,
            retire_after_turn,
            worker_resp_id,
            deadline,
            timeout_secs,
            cap,
            spill_store,
            events_tx,
            turn_cancel,
        ))
    };

    Ok(ActiveTurnStream {
        resolved_model,
        response_id,
        rx: events_rx,
        _cancel_guard: cancel_guard,
        _worker: worker,
    })
}
