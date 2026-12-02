use super::*;
use liftgate_types::{error::ProtocolError, harness_prompt::DetectedHarness};

/// The same full-history prompt, tool registration and lease setup serve both first
/// checkout and recovery from a stalled worker.
pub(super) struct ColdSessionPlan<'a> {
    req: &'a NormalizedTurnRequest,
    messages: &'a [CanonicalMessage],
    model: &'a ModelId,
    web_cfg: WebToolBridgeConfig,
    harness: Option<DetectedHarness>,
    nonce: Arc<str>,
    handle: Option<Arc<McpSessionHandle>>,
    system_append: String,
    tools_spill: Option<String>,
    blocks: Vec<AcpPromptBlock>,
}

impl<'a> ColdSessionPlan<'a> {
    #[expect(
        clippy::too_many_arguments,
        reason = "cold checkout renders canonical history with the caller's protocol and optimization policy"
    )]
    pub(super) fn prepare(
        req: &'a NormalizedTurnRequest,
        messages: &'a [CanonicalMessage],
        model: &'a ModelId,
        web_cfg: WebToolBridgeConfig,
        optimization: &OptimizationPolicy,
        harness: Option<DetectedHarness>,
        bridge: Option<(&LoopbackMcpServer, TaskProtocol)>,
        spill_store: &mut Option<SpillStore>,
    ) -> Result<Self, ProtocolError> {
        let nonce = gateway_process_tool_nonce();
        let mut mcp_session_handle: Option<Arc<McpSessionHandle>> = None;
        let (system_append, initial_tools_spill) = if let Some((mcp_srv, protocol)) = bridge {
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
                spill_store,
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
                    spill_store,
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
                spill_store,
            )
        };

        let outbound = crate::provider_runtime::retain_outbound_media(
            req.render_message_slice_for_outbound(messages, 0, harness),
            optimization,
        );
        let blocks = build_acp_prompt_plan_with_options(
            &outbound,
            &nonce,
            true,
            initial_tools_spill.as_deref(),
            optimization.strip_billing_noise,
            spill_store,
        )?;
        Ok(Self {
            req,
            messages,
            model,
            web_cfg,
            harness: req.distillation_harness_with(harness),
            nonce,
            handle: mcp_session_handle,
            system_append,
            tools_spill: initial_tools_spill,
            blocks,
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "applies one checkout deadline across session creation and configuration"
    )]
    pub(super) async fn open<B: AcpBackend>(
        self,
        provider_id: String,
        backend: &Arc<B>,
        agy_backends: Option<Arc<crate::agy_instances::AgyBackendPool<B>>>,
        pool: &Arc<SessionPool>,
        mode: &AcpModeId,
        telemetry: &TelemetryHub,
        deadline: Instant,
        timeout_secs: u64,
        retire: bool,
    ) -> Result<
        (
            SessionLeaseGuard<B>,
            Vec<AcpPromptBlock>,
            TurnRoutingMetadata,
        ),
        AcpError,
    > {
        let guard = timeout_at(deadline, async {
            let created = if let Some(handle) = &self.handle {
                let created = backend
                    .create_session_with_mcp(
                        &self.system_append,
                        std::slice::from_ref(handle.server_config()),
                    )
                    .await?;
                telemetry.record_mcp_session_registered(handle.catalog().is_passthrough);
                created
            } else {
                backend.create_session(&self.system_append).await?
            };
            // From this point every return, including a dropped configuration future,
            // retires the process-per-session worker unless the lease is handed off.
            let guard = SessionLeaseGuard::new_fresh(
                created.session_id,
                provider_id,
                self.nonce,
                self.model.clone(),
                self.req.client_tools.clone(),
                self.messages.len(),
                Arc::clone(pool),
                Arc::clone(backend),
            )
            .with_agy_backends(agy_backends)
            .with_mcp_handle(self.handle);
            configure_new_session(
                backend.as_ref(),
                guard.session_id(),
                self.model,
                mode,
                created.modes.current_mode_id.as_deref(),
            )
            .await?;
            Ok::<_, AcpError>(guard)
        })
        .await
        .map_err(|_| AcpError::TurnTimeout {
            seconds: timeout_secs,
        })??;
        let mut route = TurnRoutingMetadata {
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
            distill_harness: self.harness,
        };
        if self.req.auxiliary_task.is_none() {
            let routing = compute_routing_plan(
                self.req.system_instructions.as_deref(),
                &self.req.client_tools,
                self.web_cfg,
                self.model,
                self.messages,
            );
            if self
                .messages
                .iter()
                .any(|m| m.role == CanonicalRole::Assistant)
            {
                route.routing_strategy = LowCacheRoutingStrategy::ColdMidConversationRebuild;
            }
            route.prefix_hash_hex = routing
                .prefix_lookup
                .map(|(hash, _)| format_conversation_hash_hex(&hash));
            route.base_state_hash_hex =
                format_conversation_hash_hex(&routing.base_state_hash_before_reply);
            route.acp_system_append = Some(self.system_append);
            route.tools_delta_xml = self.tools_spill;
            if !retire {
                guard.set_in_flight_hashes(vec![
                    routing.base_state_hash_before_reply,
                    hash_dialogue_state(self.model, self.messages),
                ]);
            }
        }
        Ok((guard, self.blocks, route))
    }
}
