//! Multi-provider runtime registry, credential vault, stateless native 0-RTT turn runner,
//! and stateful stdio dialect dispatcher.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, atomic::Ordering};
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, StatusCode};
use liftgate_provider_http::{
    DefaultHttpTransport, DiscoveredHttpModel, NativeDriverInput, NativeStreamEvent,
    NativeWireTool, PlatformApiError, discover_http_models, open_driver_sse_step,
    pump_opened_driver_sse_step,
};
use liftgate_provider_registry::{
    RouteHints, lookup_by_call_id_or_stem, normalize_tool_call_stem, push_affinity_key,
    which_in_path,
};
use liftgate_provider_stateful::{
    adapters::{
        DialectTurnOutcome, DynamicToolDisposition, HostedWebActivity, ResumedToolOutput,
        StatefulClientToolSpec, StatefulDialect, StatefulInputImage, StatefulStreamEvent,
        StatefulTurnInput, alias_reserved_codex_tool_names, codex_tool_alias_note,
        execute_session_turn_step, is_grok_cli_program, resume_suspended_session_step,
        start_dialect_session_with_auth,
    },
    pool::{
        PooledDialectSession, StatefulCheckout, StatefulSessionPool, hash_conversation_prefix,
        hash_system_instructions, hash_tool_specs,
    },
    stdio_rpc::{StatefulRpcError, StdioRpcPeer, StdioSpawnConfig},
};
use liftgate_tool_virtualizer::{
    LocalReplyKind, McpSessionCatalog, McpSessionOptions, ProtocolHint, VirtualizationTargetMode,
    VirtualizedCallDecision, VirtualizerBudget, VirtualizerPlanConfig, normalize_mcp_object_schema,
    partition_tools_with_config,
};
use liftgate_types::{
    acp::{AcpUsage, AvailableModel},
    canonical::{
        AuxiliaryTaskKind, CanonicalMessage, CanonicalPart, CanonicalRole, CanonicalToolKind,
        CanonicalToolSpec, NormalizedTurnRequest,
    },
    config::{ModelId, ProxyUrl},
    error::ProtocolError,
    harness_prompt::detect_harness_by_tools,
    model::resolve_model_id,
    provider::{
        ApiKeySource, OptimizationMode, PromptCacheSemantics, ProviderDriverKind, ProviderFamily,
        ProviderId, ProviderModelEntry, ProviderProfileConfig, ProviderRegistryConfig,
        build_codex_app_server_bridge_rules, build_grok_acp_bridge_rules,
        build_native_api_bridge_rules, context_limits_for_driver,
    },
    session_key::{
        NoopSpillSink, WebToolBridgeConfig, format_conversation_hash_hex, hash_conversation_state,
        is_code_mode_orchestrator_tool, scrub_terminal_control_noise, strip_billing_noise,
    },
    telemetry::{
        CapturedForwardedTool, CatalogWireRole, ForwardedToolKind, LowCacheRoutingStrategy,
        ProviderReadiness, TaskProtocol, ToolCallErrorKind, ToolCallRoute, ToolCallStatus,
        UpstreamWireSummary,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::{
    acp_client::AcpBackend,
    error::{AcpError, GatewayError},
    mcp_bridge::{McpContentItem, McpSessionHandle, McpToolCallReply, ResolvedMcpIncoming},
    session_pool::SessionPool,
    telemetry::{
        TelemetryHub, TurnCompletionDiagnostics, forwarded_tools_from_description,
        unix_timestamp_ms,
    },
    tool_calls::{ToolCallOutcome, ToolCallStart},
    turn_runner::{
        ActiveTurnStream, GatewayRuntimeConfig, TurnEvent, execute_normalized_turn_with_provider,
    },
    web_fetch::WebFetchOutcome,
};

pub const HEADER_PROVIDER_ID: &str = "x-liftgate-provider";
pub const HEADER_OPTIMIZATION_MODE: &str = "x-liftgate-optimization";
const MAX_LOCAL_CONTINUATION_STEPS: usize = 8;

pub use liftgate_provider_registry::{
    ProviderRegistry, ProviderRegistryError, ProviderSnapshot,
    ResolvedProvider as ResolvedRequestProvider, StoredResponseContinuation,
};

/// Gateway-side provider registry: the persisted [`ProviderRegistry`] (profiles, credentials,
/// session pins, continuation stores) plus runtime-only resources owned by this process — the
/// warm stateful-dialect session pool — and live connectivity probes.
///
/// Dereferences to [`ProviderRegistry`] so control-plane calls read the same either way.
pub struct ProviderRuntimeRegistry {
    core: ProviderRegistry,
    stateful_pool: StatefulSessionPool,
    quota_cache: liftgate_provider_quota::QuotaCache,
}

impl std::fmt::Debug for ProviderRuntimeRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderRuntimeRegistry")
            .finish_non_exhaustive()
    }
}

impl Default for ProviderRuntimeRegistry {
    fn default() -> Self {
        Self::from_registry(ProviderRegistry::default())
    }
}

impl std::ops::Deref for ProviderRuntimeRegistry {
    type Target = ProviderRegistry;

    fn deref(&self) -> &ProviderRegistry {
        &self.core
    }
}

/// Outcome of a live provider connectivity probe (`lg provider test`, dashboard "Test").
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProviderProbeReport {
    pub ok: bool,
    pub provider_id: String,
    pub driver: ProviderDriverKind,
    pub latency_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models_discovered: Option<usize>,
}

/// Why a provider connectivity probe failed.
#[derive(Debug, thiserror::Error)]
pub enum ProviderProbeError {
    #[error(transparent)]
    Registry(#[from] ProviderRegistryError),

    #[error("provider `{provider_id}` has no HTTP endpoint configured")]
    MissingEndpoint { provider_id: String },

    #[error("executable `{binary}` for provider `{provider_id}` was not found in PATH")]
    BinaryNotFound { provider_id: String, binary: String },

    #[error("provider `{provider_id}` has no API key ({source_label})")]
    MissingCredentials {
        provider_id: String,
        source_label: String,
    },

    #[error("provider `{provider_id}` failed the connectivity probe")]
    Upstream {
        provider_id: String,
        #[source]
        source: PlatformApiError,
    },
}

impl ProviderProbeError {
    /// Stable machine-readable tag for API clients and the dashboard.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Registry(ProviderRegistryError::UnknownProvider { .. }) => "unknown_provider",
            Self::Registry(
                ProviderRegistryError::ProviderDisabled { .. }
                | ProviderRegistryError::ActiveProviderCannotBeDisabled { .. },
            ) => "provider_disabled",
            Self::Registry(_) => "provider_state_error",
            Self::MissingEndpoint { .. } => "missing_endpoint",
            Self::MissingCredentials { .. } => "missing_credentials",
            Self::BinaryNotFound { .. } => "binary_not_found",
            Self::Upstream { source, .. } => match source {
                PlatformApiError::MissingCredentials { .. } => "missing_credentials",
                PlatformApiError::AuthenticationFailed { .. } => "authentication_failed",
                PlatformApiError::RateLimited { .. } => "rate_limited",
                PlatformApiError::QuotaExhausted { .. } => "quota_exhausted",
                PlatformApiError::Timeout { .. } => "timeout",
                PlatformApiError::NotFound { .. } => "not_found",
                PlatformApiError::InvalidUrl { .. } => "invalid_endpoint",
                PlatformApiError::InvalidRequest { .. } => "invalid_request",
                PlatformApiError::UpstreamServer { .. } => "upstream_error",
                PlatformApiError::Transport { .. } => "unreachable",
                PlatformApiError::Protocol { .. } => "protocol_error",
            },
        }
    }
}

impl ProviderRuntimeRegistry {
    #[must_use]
    pub fn in_memory(config: ProviderRegistryConfig, default_proxy: Option<ProxyUrl>) -> Self {
        Self::from_registry(ProviderRegistry::in_memory(config, default_proxy))
    }

    /// Loads `providers.json` / `credentials.json` from `state_dir`; a corrupt file is an error.
    pub fn load_from_dir(
        state_dir: &Path,
        fallback_agy_model: &ModelId,
        default_proxy: Option<ProxyUrl>,
    ) -> Result<Self, ProviderRegistryError> {
        ProviderRegistry::load_from_dir(state_dir, fallback_agy_model, default_proxy)
            .map(Self::from_registry)
    }

    #[must_use]
    pub fn from_registry(core: ProviderRegistry) -> Self {
        Self {
            core,
            stateful_pool: StatefulSessionPool::default(),
            quota_cache: liftgate_provider_quota::QuotaCache::default(),
        }
    }

    /// Short-lived per-provider plan-quota answers (`GET /api/telemetry/quota`).
    #[must_use]
    pub const fn quota_cache(&self) -> &liftgate_provider_quota::QuotaCache {
        &self.quota_cache
    }

    /// Forgets the quota answers and reads of providers that are not in `profiles` (removed
    /// from `providers.json`), keeping only the permit of a CLI still running. Called when a
    /// provider is removed or the file is reloaded, so one added back starts with nothing.
    pub fn forget_removed_quota(&self, profiles: &[(ProviderProfileConfig, Option<ProxyUrl>)]) {
        self.quota_cache.retain(|id| {
            profiles
                .iter()
                .any(|(profile, _)| profile.id.as_str() == id)
        });
    }

    #[must_use]
    pub const fn stateful_pool(&self) -> &StatefulSessionPool {
        &self.stateful_pool
    }

    /// Resolves the provider for a non-turn request (model catalogs, token counting).
    pub fn resolve_for_request(
        &self,
        uri_path: &str,
        headers: &HeaderMap,
    ) -> Result<ResolvedRequestProvider, GatewayError> {
        let (resolved, _) = self.resolve_for_turn_request(uri_path, headers, &[], None, None)?;
        Ok(resolved)
    }

    /// Resolves the provider for a turn: explicit `/p/<spec>` or `x-liftgate-provider` overrides
    /// first, then the provider the caller session is pinned to, then the active provider.
    /// The flag is `true` when the caller chose the provider explicitly.
    pub fn resolve_for_turn_request(
        &self,
        uri_path: &str,
        headers: &HeaderMap,
        body_session_keys: &[String],
        previous_response_id: Option<&str>,
        conv_anchor: Option<&str>,
    ) -> Result<(ResolvedRequestProvider, bool), GatewayError> {
        let session_keys = collect_all_session_lookup_keys(
            headers,
            body_session_keys,
            previous_response_id,
            conv_anchor,
        );
        let header_value = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };
        let hints = RouteHints {
            url_spec: extract_url_provider_spec(uri_path),
            provider_header: header_value(HEADER_PROVIDER_ID),
            optimization_header: header_value(HEADER_OPTIMIZATION_MODE),
            session_keys: &session_keys,
        };
        Ok(self.core.resolve(&hints)?)
    }

    /// Live connectivity check behind `POST /api/telemetry/providers/test` and `lg provider test`.
    pub async fn probe_provider<B: AcpBackend>(
        &self,
        provider_id: &ProviderId,
        agy_backend: &B,
    ) -> Result<ProviderProbeReport, ProviderProbeError> {
        let (profile, api_key, proxy) = self.core.probe_target(provider_id)?;
        let started = Instant::now();
        let elapsed_ms = || u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let mut report = ProviderProbeReport {
            ok: true,
            provider_id: profile.id.as_str().to_owned(),
            driver: profile.driver,
            latency_ms: 0,
            endpoint: None,
            binary: None,
            models_discovered: None,
        };
        match profile.driver {
            ProviderDriverKind::AgyAcp => {
                let models = agy_backend.refresh_models_if_empty().await;
                report.models_discovered = Some(models.len());
            }
            ProviderDriverKind::CodexAppServer | ProviderDriverKind::GrokAcp => {
                let binary = profile
                    .command
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .or_else(|| profile.driver.default_binary_name().map(str::to_owned))
                    .unwrap_or_default();
                let found =
                    which_in_path(&binary).ok_or_else(|| ProviderProbeError::BinaryNotFound {
                        provider_id: profile.id.as_str().to_owned(),
                        binary: binary.clone(),
                    })?;
                report.binary = Some(found.display().to_string());
            }
            ProviderDriverKind::OpenAiResponses
            | ProviderDriverKind::AnthropicMessages
            | ProviderDriverKind::GoogleGemini => {
                // A configured key source that resolves to nothing would only earn a 401/403.
                if api_key.is_none() && !matches!(profile.auth, ApiKeySource::None) {
                    return Err(ProviderProbeError::MissingCredentials {
                        provider_id: profile.id.as_str().to_owned(),
                        source_label: profile.auth.summary_label(),
                    });
                }
                let endpoint = profile.effective_endpoint().ok_or_else(|| {
                    ProviderProbeError::MissingEndpoint {
                        provider_id: profile.id.as_str().to_owned(),
                    }
                })?;
                let models = discover_http_models(
                    &DefaultHttpTransport,
                    profile.driver,
                    endpoint,
                    api_key.as_deref(),
                    proxy,
                    profile.force_direct_proxy,
                )
                .await
                .map_err(|source| ProviderProbeError::Upstream {
                    provider_id: profile.id.as_str().to_owned(),
                    source,
                })?;
                report.endpoint = Some(endpoint.to_owned());
                report.models_discovered = Some(models.len());
                self.core.set_discovered_models(
                    &profile.id,
                    discovered_to_entries(profile.driver, models),
                );
            }
        }
        report.latency_ms = elapsed_ms();
        Ok(report)
    }
}

impl ProviderRuntimeRegistry {
    /// Refreshes the live model catalog of every enabled HTTP provider whose credentials resolve
    /// (best effort; failures keep the previous catalog). Pass `only` to refresh one provider.
    pub async fn refresh_http_catalogs(&self, only: Option<&ProviderId>) {
        let targets: Vec<ProviderId> = self
            .core
            .config_snapshot()
            .providers
            .iter()
            .filter(|p| p.enabled && p.driver.family() == ProviderFamily::StatelessHttp)
            .filter(|p| only.is_none_or(|id| id == &p.id))
            .map(|p| p.id.clone())
            .collect();
        for id in targets {
            if self.core.readiness(&id) != Some(ProviderReadiness::Ready) {
                continue;
            }
            let no_agy: Option<Arc<crate::acp_client::LiveAcpClient>> = None;
            if let Err(err) = self.probe_provider(&id, &no_agy).await {
                tracing::debug!(provider = %id, error = ?err, "model catalog refresh failed");
            }
        }
    }
}

/// The environment a stateful provider child (`codex app-server`, `grok`) gets on top of the
/// gateway's: the profile's API key under the driver's variables (when it has one), Codex's
/// upstream base URL, and the effective proxy. Quota probes use the same builder without a key,
/// so they run the CLI exactly as a turn does.
pub(crate) fn stateful_child_env(
    profile: &ProviderProfileConfig,
    api_key: Option<&str>,
    proxy: Option<&ProxyUrl>,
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
fn plain_forwarded_tools(wire_tools: &[NativeWireTool]) -> Vec<CapturedForwardedTool> {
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
fn apply_native_wire_kinds(tools: &mut [CapturedForwardedTool], wire_tools: &[NativeWireTool]) {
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

fn discovered_to_entries(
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

#[expect(
    clippy::too_many_arguments,
    reason = "top-level turn entrypoint binds per-session provider affinity before dispatching to the selected driver"
)]
pub async fn execute_provider_aware_turn_with_affinity<B: AcpBackend>(
    backend: Arc<B>,
    pool: Arc<SessionPool>,
    telemetry: &Arc<TelemetryHub>,
    cfg: &GatewayRuntimeConfig,
    resolved: ResolvedRequestProvider,
    protocol: TaskProtocol,
    mut req: NormalizedTurnRequest,
    response_id: String,
    req_headers: &HeaderMap,
    body_session_keys: &[String],
    conv_anchor: Option<&str>,
    is_explicit_override: bool,
) -> Result<ActiveTurnStream, GatewayError> {
    if !resolved.optimization.prompt_distillation {
        req.allow_prompt_distillation = false;
    }

    if let Err(err) = apply_hosted_web_policy(&mut req, &resolved) {
        return Err(reject_before_task(
            telemetry,
            &resolved,
            protocol,
            &req,
            &response_id,
            err.into(),
        ));
    }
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
    if !client_keys.is_empty() {
        telemetry.provider_registry().record_session_affinity(
            &client_keys,
            &resolved,
            is_explicit_override,
        );
    }

    // For stateless multi-turn harnesses that send neither session headers nor metadata IDs
    // (e.g. Claude Desktop), capture `(User_1, Assistant_1)` at the end of Turn 1 so Turn 2+
    // stays deterministically pinned to this session's provider.
    let turn1_anchor_seed =
        if !has_explicit_client_id && conv_anchor.is_none() && req.auxiliary_task.is_none() {
            first_conversational_user_message(&req.messages)
                .cloned()
                .map(|u0| (req.detected_harness, u0, resolved.clone()))
        } else {
            None
        };

    let mut turn_stream = match resolved.profile.driver {
        ProviderDriverKind::AgyAcp => {
            execute_normalized_turn_with_provider(
                backend,
                pool,
                telemetry,
                cfg,
                resolved.profile.id.as_str().to_owned(),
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
            let mut conversation_keys = client_keys.clone();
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
    }?;

    if let Some((harness, first_user, pinned_resolved)) = turn1_anchor_seed {
        let mut inner_rx = std::mem::replace(&mut turn_stream.rx, {
            let (_tx, rx) = mpsc::channel(1);
            rx
        });
        let (proxy_tx, proxy_rx) = mpsc::channel(cfg.limits.channel_capacity().get());
        turn_stream.rx = proxy_rx;
        let telemetry_ref = Arc::clone(telemetry);
        tokio::spawn(async move {
            let mut acc_text = String::new();
            let mut acc_thought = String::new();
            let mut acc_calls: Vec<CanonicalPart> = Vec::new();
            while let Some(ev) = inner_rx.recv().await {
                match &ev {
                    TurnEvent::TextDelta(d) => acc_text.push_str(d),
                    TurnEvent::ThoughtDelta(d) => acc_thought.push_str(d),
                    TurnEvent::ClientToolCall {
                        call_id,
                        name,
                        arguments,
                        is_custom,
                    } => {
                        acc_calls.push(CanonicalPart::ToolCall {
                            call_id: call_id.clone(),
                            name: name.clone(),
                            arguments: arguments.clone(),
                            is_custom: *is_custom,
                        });
                    }
                    TurnEvent::Completed { .. } => {
                        let mut parts = Vec::new();
                        if !acc_thought.is_empty() {
                            parts.push(CanonicalPart::Reasoning(std::mem::take(&mut acc_thought)));
                        }
                        if !acc_text.is_empty() {
                            parts.push(CanonicalPart::Text(std::mem::take(&mut acc_text)));
                        }
                        parts.extend(std::mem::take(&mut acc_calls));
                        if !parts.is_empty()
                            && let Some(anchor) = compute_conversation_anchor_from_pair(
                                harness,
                                &first_user,
                                &CanonicalMessage {
                                    role: CanonicalRole::Assistant,
                                    parts,
                                },
                            )
                        {
                            telemetry_ref.provider_registry().record_session_affinity(
                                &[anchor],
                                &pinned_resolved,
                                is_explicit_override,
                            );
                        }
                    }
                    TurnEvent::ThoughtSignature(_)
                    | TurnEvent::RedactedThinking(_)
                    | TurnEvent::WebSearch { .. }
                    | TurnEvent::WebFetchStart { .. }
                    | TurnEvent::WebFetchComplete { .. }
                    | TurnEvent::CommentaryBoundary
                    | TurnEvent::ClientToolCallStart { .. }
                    | TurnEvent::ClientToolCallDelta { .. }
                    | TurnEvent::Failed(_) => {}
                }
                if proxy_tx.send(ev).await.is_err() {
                    break;
                }
            }
        });
    }

    Ok(turn_stream)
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
const HOSTED_WEB_NOTE: &str = "<web_tools>Use the provider’s built-in web tools for current information. Invoke them directly, not through the workspace orchestrator.</web_tools>";

fn response_id_stem(response_id: &str) -> &str {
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

fn collect_all_session_lookup_keys(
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

fn resolve_non_agy_model(profile: &ProviderProfileConfig, req: &NormalizedTurnRequest) -> ModelId {
    if let Some(aux) = req.auxiliary_task {
        if matches!(aux, AuxiliaryTaskKind::SessionTitleOrTopic)
            && let Some(ref tm) = profile.title_model
        {
            return tm.clone();
        }
        if let Some(ref fm) = profile.fast_model {
            return fm.clone();
        }
    }
    if let Some(raw_req) = req
        .requested_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let catalog: Vec<AvailableModel> = profile
            .effective_models()
            .into_iter()
            .map(|m| AvailableModel {
                model_id: m.id,
                name: m.display_name,
            })
            .collect();
        if catalog
            .iter()
            .any(|m| m.model_id.eq_ignore_ascii_case(raw_req))
        {
            return resolve_model_id(
                Some(raw_req),
                req.reasoning_effort,
                &catalog,
                &profile.default_model,
            );
        }
        // When a harness built on another vendor sends a foreign default slug (e.g. `claude-sonnet-*`
        // sent to OpenAI, or `gpt-*` sent to Anthropic), map cleanly to this provider's default model;
        // otherwise honor custom same-family model IDs verbatim!
        let lower = raw_req.to_ascii_lowercase();
        let foreign_slug = match profile.driver {
            ProviderDriverKind::OpenAiResponses | ProviderDriverKind::CodexAppServer => {
                lower.starts_with("claude-")
                    || lower.starts_with("gemini-")
                    || lower.starts_with("grok-")
            }
            ProviderDriverKind::AnthropicMessages => {
                lower.starts_with("gpt-")
                    || lower.starts_with("o3")
                    || lower.starts_with("o4")
                    || lower.starts_with("gemini-")
                    || lower.starts_with("grok-")
            }
            ProviderDriverKind::GoogleGemini => {
                lower.starts_with("claude-")
                    || lower.starts_with("gpt-")
                    || lower.starts_with("o3")
                    || lower.starts_with("o4")
                    || lower.starts_with("grok-")
            }
            ProviderDriverKind::GrokAcp => {
                lower.starts_with("claude-")
                    || lower.starts_with("gemini-")
                    || lower.starts_with("gpt-")
                    || lower.starts_with("o3")
                    || lower.starts_with("o4")
            }
            ProviderDriverKind::AgyAcp => false,
        };
        if foreign_slug {
            return profile.default_model.clone();
        }
        if let Ok(custom_id) = ModelId::try_new(raw_req) {
            return custom_id;
        }
    }
    profile.default_model.clone()
}

fn estimate_raw_tool_bytes(tools: &[CanonicalToolSpec]) -> usize {
    tools.iter().fold(0usize, |acc, t| {
        let schema_len = match &t.kind {
            CanonicalToolKind::Function { parameters_json } => parameters_json.len(),
            CanonicalToolKind::Custom { format_json } => format_json.as_deref().map_or(0, str::len),
        };
        acc.saturating_add(t.name.len())
            .saturating_add(t.description.as_deref().map_or(0, str::len))
            .saturating_add(schema_len)
    })
}

fn measure_system_slot_bytes(messages: &[CanonicalMessage]) -> usize {
    messages
        .iter()
        .flat_map(|m| m.parts.iter())
        .filter_map(|p| match p {
            CanonicalPart::Text(t) if t.contains("<developer_instructions>") => Some(t.len()),
            _ => None,
        })
        .sum()
}

fn split_system_and_conversation_messages(
    rendered: &[CanonicalMessage],
    strip_billing: bool,
) -> (Vec<String>, Vec<CanonicalMessage>) {
    let mut sys_blocks: Vec<String> = Vec::new();
    let mut out_msgs: Vec<CanonicalMessage> = Vec::with_capacity(rendered.len());

    for (msg_idx, msg) in rendered.iter().enumerate() {
        let mut kept_parts: Vec<CanonicalPart> = Vec::with_capacity(msg.parts.len());
        for part in &msg.parts {
            match part {
                CanonicalPart::Text(raw_text) => {
                    let cleaned = if strip_billing {
                        strip_billing_noise(raw_text)
                    } else {
                        raw_text.clone()
                    };
                    if msg_idx == 0
                        && msg.role == CanonicalRole::User
                        && let Some(inner) = extract_pure_developer_block(&cleaned)
                    {
                        if !inner.is_empty() {
                            sys_blocks.push(inner);
                        }
                    } else if !cleaned.trim().is_empty() {
                        kept_parts.push(CanonicalPart::Text(cleaned));
                    }
                }
                CanonicalPart::ToolResult {
                    call_id,
                    output,
                    is_error,
                } => {
                    let cleaned = if strip_billing {
                        let s = strip_billing_noise(output);
                        scrub_terminal_control_noise(&s).into_owned()
                    } else {
                        output.clone()
                    };
                    let patch_failed = crate::tool_calls::reports_apply_patch_failure(&cleaned);
                    let final_output = crate::tool_calls::diagnose_apply_patch_failure(&cleaned)
                        .unwrap_or(cleaned);
                    kept_parts.push(CanonicalPart::ToolResult {
                        call_id: call_id.clone(),
                        output: final_output,
                        is_error: *is_error || patch_failed,
                    });
                }
                other => kept_parts.push(other.clone()),
            }
        }
        if !kept_parts.is_empty() {
            out_msgs.push(CanonicalMessage {
                role: msg.role,
                parts: kept_parts,
            });
        }
    }

    if out_msgs.is_empty() {
        out_msgs.push(CanonicalMessage {
            role: CanonicalRole::User,
            parts: vec![CanonicalPart::Text(".".to_owned())],
        });
    }
    (sys_blocks, out_msgs)
}

fn extract_pure_developer_block(text: &str) -> Option<String> {
    let trimmed = text.trim();
    let rest = trimmed.strip_prefix("<developer_instructions>")?;
    let inner = rest.strip_suffix("</developer_instructions>")?;
    if inner.contains("<developer_instructions>") {
        return None;
    }
    Some(inner.trim().to_owned())
}

fn map_platform_error_to_acp(err: PlatformApiError, model: &str) -> AcpError {
    match err {
        PlatformApiError::RateLimited { message, .. } => AcpError::UpstreamRateLimited {
            model: model.to_owned(),
            detail: message,
        },
        PlatformApiError::QuotaExhausted { message, .. } => AcpError::UpstreamQuotaExhausted {
            model: model.to_owned(),
            detail: message,
        },
        PlatformApiError::Timeout { elapsed_ms } => AcpError::TurnTimeout {
            seconds: (elapsed_ms / 1_000).max(1),
        },
        PlatformApiError::InvalidRequest { message, .. }
            if message.to_ascii_lowercase().contains("context")
                || message.to_ascii_lowercase().contains("too long")
                || message.to_ascii_lowercase().contains("maximum") =>
        {
            AcpError::ContextLengthExceeded {
                model: model.to_owned(),
                detail: message,
            }
        }
        other => AcpError::Rpc {
            method: "http_sse",
            code: -32000,
            message: other.to_string(),
        },
    }
}

fn map_platform_error_to_gateway(err: PlatformApiError, model: &str) -> GatewayError {
    match err {
        PlatformApiError::RateLimited { message, .. } => GatewayError::Acp {
            source: AcpError::UpstreamRateLimited {
                model: model.to_owned(),
                detail: message,
            },
        },
        PlatformApiError::QuotaExhausted { message, .. } => GatewayError::Acp {
            source: AcpError::UpstreamQuotaExhausted {
                model: model.to_owned(),
                detail: message,
            },
        },
        PlatformApiError::Timeout { elapsed_ms } => GatewayError::Acp {
            source: AcpError::TurnTimeout {
                seconds: (elapsed_ms / 1_000).max(1),
            },
        },
        PlatformApiError::AuthenticationFailed { status, message } => {
            let (http_status, oai_type, oai_code, anth_type) = if status == 403 {
                (
                    StatusCode::FORBIDDEN,
                    "permission_error",
                    "permission_denied",
                    "permission_error",
                )
            } else {
                (
                    StatusCode::UNAUTHORIZED,
                    "authentication_error",
                    "invalid_api_key",
                    "authentication_error",
                )
            };
            GatewayError::UpstreamProviderHttp {
                status: http_status,
                openai_type: oai_type,
                openai_code: oai_code,
                anthropic_type: anth_type,
                message,
            }
        }
        PlatformApiError::MissingCredentials { provider_id, hint } => {
            GatewayError::UpstreamProviderHttp {
                status: StatusCode::UNAUTHORIZED,
                openai_type: "authentication_error",
                openai_code: "missing_api_key",
                anthropic_type: "authentication_error",
                message: format!("missing credentials for provider `{provider_id}`: {hint}"),
            }
        }
        PlatformApiError::NotFound { message, .. } => GatewayError::UpstreamProviderHttp {
            status: StatusCode::NOT_FOUND,
            openai_type: "not_found_error",
            openai_code: "model_not_found",
            anthropic_type: "not_found_error",
            message,
        },
        PlatformApiError::InvalidUrl { url, reason } => GatewayError::UpstreamProviderHttp {
            status: StatusCode::BAD_REQUEST,
            openai_type: "invalid_request_error",
            openai_code: "invalid_url",
            anthropic_type: "invalid_request_error",
            message: format!("invalid upstream URL `{url}`: {reason}"),
        },
        PlatformApiError::InvalidRequest { message, .. } => {
            let lower = message.to_ascii_lowercase();
            if lower.contains("context") || lower.contains("too long") || lower.contains("maximum")
            {
                GatewayError::Acp {
                    source: AcpError::ContextLengthExceeded {
                        model: model.to_owned(),
                        detail: message,
                    },
                }
            } else {
                GatewayError::UpstreamProviderHttp {
                    status: StatusCode::BAD_REQUEST,
                    openai_type: "invalid_request_error",
                    openai_code: "invalid_request",
                    anthropic_type: "invalid_request_error",
                    message,
                }
            }
        }
        PlatformApiError::UpstreamServer { status, message } => {
            GatewayError::UpstreamProviderHttp {
                status: if status == 503 {
                    StatusCode::SERVICE_UNAVAILABLE
                } else {
                    StatusCode::BAD_GATEWAY
                },
                openai_type: "api_error",
                openai_code: "upstream_error",
                anthropic_type: "api_error",
                message,
            }
        }
        PlatformApiError::Transport { message, .. } | PlatformApiError::Protocol { message } => {
            GatewayError::UpstreamProviderHttp {
                status: StatusCode::BAD_GATEWAY,
                openai_type: "api_error",
                openai_code: "upstream_transport_error",
                anthropic_type: "api_error",
                message,
            }
        }
    }
}

/// Enforce the selected provider's policy before recording affinity or starting a driver.
fn apply_hosted_web_policy(
    req: &mut NormalizedTurnRequest,
    resolved: &ResolvedRequestProvider,
) -> Result<(), ProtocolError> {
    if !req.enable_native_web_fetch && !req.enable_native_web_search {
        return Ok(());
    }
    let driver = resolved.profile.driver;
    req.hosted_web_policy.validate(driver)?;
    if !resolved.capabilities.supports_native_web_search {
        if req.force_native_web_search || req.force_native_web_fetch {
            return Err(ProtocolError::UnsupportedWebPolicy {
                reason: "hosted web tools are disabled",
            });
        }
        req.enable_native_web_search = false;
        req.enable_native_web_fetch = false;
    } else if matches!(driver, ProviderDriverKind::GoogleGemini)
        && (req.force_native_web_fetch || req.force_native_web_search)
    {
        return Err(ProtocolError::UnsupportedWebPolicy {
            reason: "this Gemini dialect cannot require a specific hosted tool",
        });
    }
    Ok(())
}

/// Records a turn the driver rejects before `begin_task` so failure capture keeps its request,
/// then hands the error back for the HTTP response.
fn reject_before_task(
    telemetry: &Arc<TelemetryHub>,
    resolved: &ResolvedRequestProvider,
    protocol: TaskProtocol,
    req: &NormalizedTurnRequest,
    response_id: &str,
    err: GatewayError,
) -> GatewayError {
    telemetry.record_rejected_turn(
        response_id.to_owned(),
        protocol,
        Some(resolved.profile.id.as_str()),
        Some(resolved.optimization.mode()),
        req,
        liftgate_types::error::format_error_chain(&err),
    );
    err
}

/// HTTP and CLI drivers use the same auxiliary-tool policy and continuation history.
fn prepare_driver_request(
    telemetry: &Arc<TelemetryHub>,
    resolved: &ResolvedRequestProvider,
    protocol: TaskProtocol,
    req: &mut NormalizedTurnRequest,
    response_id: &str,
) -> Result<(), GatewayError> {
    if let Some(aux_kind) = req.auxiliary_task {
        req.client_tools.clear();
        if !matches!(aux_kind, AuxiliaryTaskKind::WebSearchSubrequest) {
            req.enable_native_web_search = false;
            req.enable_native_web_fetch = false;
        }
    }
    telemetry
        .provider_registry()
        .restore_continuation_into_request(req)
        .map_err(|err| {
            reject_before_task(telemetry, resolved, protocol, req, response_id, err.into())
        })?;
    req.materialize_system_instructions();
    Ok(())
}

async fn execute_stateless_http_turn(
    telemetry: &Arc<TelemetryHub>,
    cfg: &GatewayRuntimeConfig,
    resolved: ResolvedRequestProvider,
    protocol: TaskProtocol,
    mut req: NormalizedTurnRequest,
    response_id: String,
    conversation_keys: &[String],
) -> Result<ActiveTurnStream, GatewayError> {
    prepare_driver_request(telemetry, &resolved, protocol, &mut req, &response_id)?;
    let Some(endpoint) = resolved.profile.effective_endpoint().map(str::to_owned) else {
        let err = GatewayError::NotFound {
            resource: format!("endpoint:{}", resolved.profile.id),
        };
        return Err(reject_before_task(
            telemetry,
            &resolved,
            protocol,
            &req,
            &response_id,
            err,
        ));
    };

    // Fail fast before opening SSE if official HTTPS provider lacks an API key.
    let is_official_https = endpoint.starts_with("https://api.openai.com")
        || endpoint.starts_with("https://api.anthropic.com")
        || endpoint.starts_with("https://generativelanguage.googleapis.com");
    if is_official_https && resolved.api_key.is_none() {
        let hint = resolved.profile.auth.summary_label();
        let err = GatewayError::UpstreamProviderHttp {
            status: StatusCode::UNAUTHORIZED,
            openai_type: "authentication_error",
            openai_code: "missing_api_key",
            anthropic_type: "authentication_error",
            message: format!(
                "missing API key for provider `{}` ({hint}); set environment variable or run `lg provider add {}`",
                resolved.profile.id, resolved.profile.id
            ),
        };
        return Err(reject_before_task(
            telemetry,
            &resolved,
            protocol,
            &req,
            &response_id,
            err,
        ));
    }

    let resolved_model = resolve_non_agy_model(&resolved.profile, &req);
    let requested_label = req
        .requested_model
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| resolved_model.as_str().to_owned());

    let opt_mode = resolved.optimization.mode();
    let provider_id_str = resolved.profile.id.as_str().to_owned();

    let task_guard = telemetry.begin_task(
        response_id.clone(),
        protocol,
        req.stream,
        requested_label,
        req.auxiliary_task,
        &req.messages,
    );
    task_guard.set_provider_and_optimization(&provider_id_str, opt_mode);
    // Stateless APIs keep no session, but the harness conversation continues across turns:
    // label it stably so telemetry shows one warm session instead of a new one per request.
    let (session_label, session_turn_index, conversation_continued) =
        if req.auxiliary_task.is_some() {
            (format!("native:{provider_id_str}:aux"), 1, false)
        } else {
            let turn = telemetry
                .provider_registry()
                .record_conversation_turn(conversation_keys);
            (
                format!("native:{provider_id_str}:{}", turn.conversation_id),
                turn.turn_index,
                turn.continued,
            )
        };
    task_guard.bind_session(
        &session_label,
        conversation_continued,
        resolved_model.as_str(),
    );

    let detected_harness = req
        .detected_harness
        .or_else(|| detect_harness_by_tools(&req.client_tools));
    let raw_system_bytes = measure_system_slot_bytes(&req.messages);
    let raw_tool_count = req.client_tools.len();
    let raw_tool_bytes = estimate_raw_tool_bytes(&req.client_tools);

    let proto_hint = match protocol {
        TaskProtocol::OpenaiResponses => ProtocolHint::OpenAiResponses,
        TaskProtocol::AnthropicMessages => ProtocolHint::AnthropicMessages,
    };

    let mut noop_spill = NoopSpillSink;
    let native_catalog: Option<McpSessionCatalog> = if (resolved.optimization.tool_virtualization
        || resolved.optimization.code_mode_enhancements)
        && !req.client_tools.is_empty()
    {
        Some(partition_tools_with_config(
            proto_hint,
            &req.client_tools,
            VirtualizerPlanConfig {
                session: McpSessionOptions {
                    enable_context_spill_reader: false,
                },
                target_mode: VirtualizationTargetMode::NativeApiTools,
                budget_override: Some(VirtualizerBudget::NATIVE_PLATFORM_API),
                disable_virtualization: !resolved.optimization.tool_virtualization,
                disable_code_mode_enhancements: !resolved.optimization.code_mode_enhancements,
            },
            &mut noop_spill,
        ))
    } else {
        None
    };

    let harness_id = native_catalog
        .as_ref()
        .map(|c| c.profile_id)
        .or_else(|| detected_harness.map(|h| h.id()))
        .unwrap_or("generic");
    let orch_mode = native_catalog
        .as_ref()
        .and_then(|c| c.orchestrator_contract().map(|o| o.mode_id()));
    task_guard.set_tool_context(harness_id, orch_mode, session_turn_index);

    let custom_tool_names: std::collections::HashSet<String> = req
        .client_tools
        .iter()
        .filter(|t| matches!(t.kind, CanonicalToolKind::Custom { .. }))
        .map(|t| t.name.clone())
        .collect();

    let wire_tools: Vec<NativeWireTool> = if let Some(ref cat) = native_catalog {
        cat.wire_tools
            .iter()
            .map(|wt| {
                let orig_spec = cat
                    .lookup(&wt.name)
                    .and_then(|b| req.client_tools.iter().find(|s| s.name == b.client_name));
                let is_custom_freeform = resolved.capabilities.supports_custom_freeform_tools
                    && orig_spec
                        .is_some_and(|s| matches!(s.kind, CanonicalToolKind::Custom { .. }));
                let custom_format = orig_spec.and_then(|s| match &s.kind {
                    CanonicalToolKind::Custom {
                        format_json: Some(fmt),
                    } => serde_json::from_str::<Value>(fmt).ok(),
                    _ => None,
                });
                NativeWireTool {
                    name: wt.name.clone(),
                    description: wt.description.clone(),
                    input_schema: wt.input_schema.clone(),
                    is_custom_freeform,
                    custom_format,
                }
            })
            .collect()
    } else {
        req.client_tools
            .iter()
            .map(|spec| match &spec.kind {
                CanonicalToolKind::Function { parameters_json } => NativeWireTool {
                    name: spec.name.clone(),
                    description: spec.description.clone(),
                    input_schema: normalize_mcp_object_schema(parameters_json),
                    is_custom_freeform: false,
                    custom_format: None,
                },
                CanonicalToolKind::Custom { format_json } => {
                    let is_freeform = resolved.capabilities.supports_custom_freeform_tools;
                    let fmt = format_json
                        .as_deref()
                        .and_then(|f| serde_json::from_str::<Value>(f).ok());
                    NativeWireTool {
                        name: spec.name.clone(),
                        description: spec.description.clone(),
                        input_schema: json!({
                            "type": "object",
                            "properties": {
                                "input": { "type": "string", "description": "Raw tool input text." }
                            },
                            "required": ["input"]
                        }),
                        is_custom_freeform: is_freeform,
                        custom_format: fmt,
                    }
                }
            })
            .collect()
    };

    let hosted_web = resolved.capabilities.supports_native_web_search
        && (!matches!(resolved.profile.driver, ProviderDriverKind::GoogleGemini)
            || wire_tools.is_empty()
            || liftgate_provider_http::codecs::gemini_supports_tool_combination(
                resolved_model.as_str(),
            ));
    let forced_web_tool = if req.force_native_web_fetch {
        Some("web_fetch")
    } else if req.force_native_web_search {
        Some("web_search")
    } else {
        None
    };
    let forwarded_tool_count = wire_tools.len();
    let forwarded_tool_bytes: usize = wire_tools.iter().fold(0usize, |acc, t| {
        acc.saturating_add(t.name.len())
            .saturating_add(t.description.as_deref().map_or(0, str::len))
            .saturating_add(t.input_schema.to_string().len())
    });

    let rendered_cow = req.render_messages_for_outbound(0, None);
    let forwarded_system_bytes = measure_system_slot_bytes(&rendered_cow);
    let (mut sys_blocks, mut working_messages) = split_system_and_conversation_messages(
        &rendered_cow,
        resolved.optimization.strip_billing_noise,
    );
    let harness_sys_block_count = sys_blocks.len();

    let bridge_rules = if resolved.optimization.code_mode_enhancements
        || native_catalog
            .as_ref()
            .is_some_and(|c| c.has_virtualized_dispatch)
    {
        native_catalog.as_ref().and_then(|cat| {
            build_native_api_bridge_rules(
                &resolved.capabilities,
                cat.orchestrator_contract(),
                &cat.virtualized_hubs,
                cat.has_virtualized_dispatch,
            )
        })
    } else {
        None
    };
    if let Some(ref rules) = bridge_rules {
        sys_blocks.push(rules.clone());
    }
    if !matches!(resolved.optimization.mode(), OptimizationMode::Passthrough)
        && (req.gateway_web_search_injected || req.gateway_web_fetch_injected)
        && hosted_web
    {
        sys_blocks.push(HOSTED_WEB_NOTE.to_owned());
    }
    if task_guard.captures_context() {
        let forwarded = native_catalog.as_ref().map_or_else(
            || plain_forwarded_tools(&wire_tools),
            |cat| {
                let mut tools = forwarded_tools_from_description(&cat.routing_table.describe(cat));
                apply_native_wire_kinds(&mut tools, &wire_tools);
                tools
            },
        );
        task_guard.record_forwarded_context(
            forwarded,
            sys_blocks
                .get(harness_sys_block_count..)
                .unwrap_or_default(),
        );
    }

    let cap = cfg.limits.channel_capacity().get();
    let (events_tx, events_rx) = mpsc::channel::<TurnEvent>(cap);
    let turn_cancel = CancellationToken::new();
    let cancel_child = turn_cancel.clone();
    let cancel_guard = turn_cancel.drop_guard();
    let timeout_secs = cfg.limits.turn_timeout_secs().get();
    let resolved_model_for_worker = resolved_model.clone();
    let response_id_for_store = response_id.clone();
    let telemetry_for_worker = Arc::clone(telemetry);
    let (step0_ready_tx, step0_ready_rx) =
        tokio::sync::oneshot::channel::<Result<(), GatewayError>>();

    let worker = tokio::spawn(async move {
        let mut step0_ready_tx = Some(step0_ready_tx);
        let turn_deadline = Instant::now() + Duration::from_secs(timeout_secs);
        let mut total_usage = AcpUsage::default();
        let mut continuations: usize = 0;
        let mut last_wire_bytes: usize = 0;
        let mut last_breakpoints: usize = 0;
        let mut final_stop_reason = "end_turn".to_owned();
        let mut accumulated_messages = req.messages.clone();
        let mut final_assistant_parts: Vec<CanonicalPart> = Vec::new();
        let mut local_thought_signatures: HashMap<String, String> = HashMap::new();
        let mut hosted_web_seq: u64 = 0;
        let resp_stem = response_id_stem(&response_id_for_store).to_owned();

        let prompt_cache_key = Some(format!("lg:{provider_id_str}:{harness_id}"));

        for _step in 0..=MAX_LOCAL_CONTINUATION_STEPS {
            if cancel_child.is_cancelled() {
                return;
            }
            let remaining_timeout = turn_deadline.saturating_duration_since(Instant::now());
            if remaining_timeout.is_zero() {
                if let Some(tx) = step0_ready_tx.take() {
                    let acp_err = AcpError::TurnTimeout {
                        seconds: timeout_secs,
                    };
                    task_guard.fail_with_context(
                        acp_err.to_string(),
                        Some(TurnCompletionDiagnostics::for_failure(
                            &req,
                            bridge_rules.as_deref(),
                        )),
                    );
                    let _ = tx.send(Err(GatewayError::Acp { source: acp_err }));
                    return;
                }
                let acp_err = AcpError::TurnTimeout {
                    seconds: timeout_secs,
                };
                task_guard.fail_with_context(
                    acp_err.to_string(),
                    Some(TurnCompletionDiagnostics::for_failure(
                        &req,
                        bridge_rules.as_deref(),
                    )),
                );
                let _ = events_tx.send(TurnEvent::Failed(Arc::new(acp_err))).await;
                return;
            }
            if matches!(
                resolved.profile.driver,
                ProviderDriverKind::AnthropicMessages
            ) {
                telemetry_for_worker
                    .provider_registry()
                    .restore_anthropic_thinking(&mut working_messages);
            }
            let mut step_thought_signatures = telemetry_for_worker
                .provider_registry()
                .collect_thought_signatures(&working_messages);
            for msg in &working_messages {
                for part in &msg.parts {
                    if let CanonicalPart::ToolCall { call_id, .. } = part
                        && let Some(sig) =
                            lookup_by_call_id_or_stem(&local_thought_signatures, call_id)
                    {
                        step_thought_signatures.insert(call_id.clone(), sig.clone());
                    }
                }
            }
            let driver_input = NativeDriverInput {
                provider_id: provider_id_str.clone(),
                driver: resolved.profile.driver,
                endpoint: endpoint.clone(),
                api_key: resolved.api_key.clone(),
                proxy: resolved.effective_proxy.clone(),
                force_direct_proxy: resolved.profile.force_direct_proxy,
                model: resolved_model_for_worker.as_str().to_owned(),
                effort: req.reasoning_effort,
                max_output_tokens: None,
                system_blocks: sys_blocks.clone(),
                messages: working_messages.clone(),
                tools: wire_tools.clone(),
                enable_native_web_search: req.enable_native_web_search && hosted_web,
                enable_native_web_fetch: req.enable_native_web_fetch && hosted_web,
                hosted_web_policy: req.hosted_web_policy.clone(),
                forced_web_tool,
                thought_signatures: step_thought_signatures,
                prompt_cache_key: prompt_cache_key.clone(),
                align_cache_breakpoints: matches!(
                    resolved.capabilities.cache_semantics,
                    PromptCacheSemantics::ExplicitBreakpoints
                ),
                connect_timeout: Duration::from_secs(25).min(remaining_timeout),
                total_timeout: remaining_timeout,
            };

            let opened = tokio::select! {
                biased;
                () = cancel_child.cancelled() => return,
                res = open_driver_sse_step(&DefaultHttpTransport, &driver_input) => match res {
                    Ok(opened) => {
                        if let Some(tx) = step0_ready_tx.take() {
                            let _ = tx.send(Ok(()));
                        }
                        opened
                    }
                    Err(err) => {
                        if let Some(tx) = step0_ready_tx.take() {
                            let gw_err = map_platform_error_to_gateway(
                                err,
                                resolved_model_for_worker.as_str(),
                            );
                            task_guard.fail_with_context(
                                gw_err.client_message(),
                                Some(TurnCompletionDiagnostics::for_failure(
                                    &req,
                                    bridge_rules.as_deref(),
                                )),
                            );
                            let _ = tx.send(Err(gw_err));
                            return;
                        }
                        let acp_err =
                            map_platform_error_to_acp(err, resolved_model_for_worker.as_str());
                        task_guard.fail_with_context(
                            acp_err.to_string(),
                            Some(TurnCompletionDiagnostics::for_failure(
                                &req,
                                bridge_rules.as_deref(),
                            )),
                        );
                        let _ = events_tx.send(TurnEvent::Failed(Arc::new(acp_err))).await;
                        return;
                    }
                }
            };

            let (step_tx, mut step_rx) =
                mpsc::channel::<Result<NativeStreamEvent, PlatformApiError>>(128);
            let step_fut = async {
                let step_tx = step_tx;
                pump_opened_driver_sse_step(opened, &step_tx).await
            };
            tokio::pin!(step_fut);

            let mut step_done = false;
            let mut step_reasoning = String::new();
            let mut step_signed_thinking_parts: Vec<CanonicalPart> = Vec::new();
            let mut step_text = String::new();
            let mut emitted_raw_calls: Vec<(String, String, String, bool)> = Vec::new();
            let mut stream_err: Option<PlatformApiError> = None;

            loop {
                tokio::select! {
                    biased;
                    () = cancel_child.cancelled() => return,
                    maybe_ev = step_rx.recv() => {
                        match maybe_ev {
                            Some(Ok(ev)) => match ev {
                                NativeStreamEvent::ReasoningDelta(d) => {
                                    step_reasoning.push_str(&d);
                                    task_guard.record_thought(&d);
                                    let _ = events_tx.send(TurnEvent::ThoughtDelta(d)).await;
                                }
                                NativeStreamEvent::ThinkingSignatureDelta(sig) => {
                                    let _ = sig;
                                }
                                NativeStreamEvent::SignedThinkingBlock {
                                    thinking,
                                    signature,
                                } => {
                                    let _ = events_tx
                                        .send(TurnEvent::ThoughtSignature(signature.clone()))
                                        .await;
                                    step_signed_thinking_parts.push(CanonicalPart::SignedThinking {
                                        thinking,
                                        signature,
                                    });
                                }
                                NativeStreamEvent::RedactedThinkingBlock { data } => {
                                    step_signed_thinking_parts.push(
                                        CanonicalPart::RedactedThinking { data: data.clone() },
                                    );
                                    let _ =
                                        events_tx.send(TurnEvent::RedactedThinking(data)).await;
                                }
                                NativeStreamEvent::TextDelta(d) => {
                                    step_text.push_str(&d);
                                    task_guard.record_text(&d);
                                    let _ = events_tx.send(TurnEvent::TextDelta(d)).await;
                                }
                                NativeStreamEvent::HostedFetchResult { url, content } => {
                                    let fetch = HostedWebActivity::Fetch { id: String::new(), url, pattern: None };
                                    record_hosted_web_activity(
                                        &task_guard, &events_tx, &resp_stem, &mut hosted_web_seq, fetch, Some(content),
                                    ).await;
                                }
                                NativeStreamEvent::HostedWeb(action) => {
                                    record_hosted_web_activity(
                                        &task_guard, &events_tx, &resp_stem, &mut hosted_web_seq, action, None,
                                    ).await;
                                }
                                NativeStreamEvent::WebSearch { query } => {
                                    record_hosted_web_activity(
                                        &task_guard,
                                        &events_tx,
                                        &resp_stem,
                                        &mut hosted_web_seq,
                                        HostedWebActivity::Search {
                                            id: String::new(),
                                            query: (!query.is_empty()).then_some(query),
                                        },
                                        None,
                                    )
                                    .await;
                                }
                                NativeStreamEvent::ToolCall {
                                    id,
                                    name,
                                    arguments_json,
                                    is_custom,
                                    thought_signature,
                                } => {
                                    if let Some(sig) = thought_signature
                                        && !sig.is_empty()
                                    {
                                        local_thought_signatures.insert(id.clone(), sig.clone());
                                        telemetry_for_worker
                                            .provider_registry()
                                            .save_thought_signature(id.clone(), sig);
                                    }
                                    emitted_raw_calls.push((id, name, arguments_json, is_custom));
                                }
                                NativeStreamEvent::Usage(u) => {
                                    total_usage.input_tokens = total_usage.input_tokens.saturating_add(u.input_tokens);
                                    total_usage.output_tokens = total_usage.output_tokens.saturating_add(u.output_tokens);
                                    total_usage.thought_tokens = total_usage.thought_tokens.saturating_add(u.thought_tokens);
                                    total_usage.cached_read_tokens = total_usage.cached_read_tokens.saturating_add(u.cached_read_tokens);
                                    total_usage.cached_write_tokens = total_usage.cached_write_tokens.saturating_add(u.cached_write_tokens);
                                    total_usage.total_tokens = total_usage.total_tokens.saturating_add(u.total_tokens);
                                }
                                NativeStreamEvent::Completed { stop_reason } => {
                                    final_stop_reason = stop_reason;
                                }
                            },
                            Some(Err(err)) => {
                                stream_err = Some(err);
                                break;
                            }
                            None => {
                                break;
                            }
                        }
                    }
                    res = &mut step_fut, if !step_done => {
                        step_done = true;
                        match res {
                            Ok(metrics) => {
                                last_wire_bytes = metrics.wire_body_bytes;
                                last_breakpoints = metrics.cache_breakpoints_aligned;
                            }
                            Err(err) => {
                                stream_err = Some(err);
                                break;
                            }
                        }
                    }
                }
            }

            if let Some(err) = stream_err {
                let acp_err = map_platform_error_to_acp(err, resolved_model_for_worker.as_str());
                task_guard.fail_with_context(
                    acp_err.to_string(),
                    Some(TurnCompletionDiagnostics::for_failure(
                        &req,
                        bridge_rules.as_deref(),
                    )),
                );
                let _ = events_tx.send(TurnEvent::Failed(Arc::new(acp_err))).await;
                return;
            }

            if emitted_raw_calls.is_empty() {
                if !step_signed_thinking_parts.is_empty() {
                    final_assistant_parts.extend(step_signed_thinking_parts);
                } else if !step_reasoning.is_empty() {
                    final_assistant_parts.push(CanonicalPart::Reasoning(step_reasoning));
                }
                if !step_text.is_empty() {
                    final_assistant_parts.push(CanonicalPart::Text(step_text));
                }
                break;
            }

            if !step_signed_thinking_parts.is_empty()
                && let Some((first_call_id, ..)) = emitted_raw_calls.first()
            {
                telemetry_for_worker
                    .provider_registry()
                    .save_anthropic_thinking(
                        first_call_id.clone(),
                        step_signed_thinking_parts.clone(),
                    );
            }

            let mut local_continuation_parts: Vec<CanonicalPart> = Vec::new();
            let mut local_result_parts: Vec<CanonicalPart> = Vec::new();
            let mut client_forwarded_parts: Vec<CanonicalPart> = Vec::new();
            let mut forwarded_any_to_client = false;

            if !step_signed_thinking_parts.is_empty() {
                local_continuation_parts.extend(step_signed_thinking_parts.clone());
                client_forwarded_parts.extend(step_signed_thinking_parts);
            } else if !step_reasoning.is_empty() {
                local_continuation_parts.push(CanonicalPart::Reasoning(step_reasoning.clone()));
                client_forwarded_parts.push(CanonicalPart::Reasoning(step_reasoning));
            }
            if !step_text.is_empty() {
                client_forwarded_parts.push(CanonicalPart::Text(step_text.clone()));
                local_continuation_parts.push(CanonicalPart::Text(step_text));
            }

            for (call_id, wire_name, raw_args, raw_is_custom) in emitted_raw_calls {
                let started_ms = unix_timestamp_ms();
                if let Some(ref cat) = native_catalog {
                    let parsed_args = if raw_is_custom {
                        json!({ "code": raw_args, "patch": raw_args, "input": raw_args })
                    } else {
                        serde_json::from_str::<Value>(&raw_args).unwrap_or_else(|_| json!({}))
                    };
                    let decision =
                        cat.routing_table
                            .resolve_call(&wire_name, &parsed_args, &req.client_tools);
                    match decision {
                        VirtualizedCallDecision::LocalReply {
                            text,
                            is_error,
                            kind,
                        } => {
                            let (route, status, error_kind) = match kind {
                                LocalReplyKind::Search => {
                                    task_guard.record_zero_rtt_search();
                                    (
                                        ToolCallRoute::ZeroRttSearch,
                                        if is_error {
                                            ToolCallStatus::Error
                                        } else {
                                            ToolCallStatus::Ok
                                        },
                                        is_error.then_some(ToolCallErrorKind::ToolError),
                                    )
                                }
                                LocalReplyKind::PreflightError => {
                                    task_guard.record_zero_rtt_preflight_heal();
                                    (
                                        ToolCallRoute::ZeroRttPreflight,
                                        ToolCallStatus::PreflightRejected,
                                        Some(ToolCallErrorKind::PreflightRejected),
                                    )
                                }
                                LocalReplyKind::DisabledTool => {
                                    task_guard.record_zero_rtt_preflight_heal();
                                    (
                                        ToolCallRoute::ZeroRttPreflight,
                                        ToolCallStatus::PreflightRejected,
                                        Some(ToolCallErrorKind::DisabledTool),
                                    )
                                }
                                LocalReplyKind::SpillRead => (
                                    ToolCallRoute::ZeroRttSpillRead,
                                    if is_error {
                                        ToolCallStatus::Error
                                    } else {
                                        ToolCallStatus::Ok
                                    },
                                    is_error.then_some(ToolCallErrorKind::ToolError),
                                ),
                            };
                            task_guard.record_local_tool_call(
                                ToolCallStart {
                                    call_id: call_id.clone(),
                                    route,
                                    wire_tool_name: wire_name.clone(),
                                    client_tool_name: None,
                                    is_orchestrator: false,
                                    code_language: None,
                                    wire_arguments: raw_args.clone(),
                                    client_arguments: None,
                                    v4a_auto_repaired: false,
                                },
                                ToolCallOutcome {
                                    status,
                                    error_kind,
                                    raw_bytes: text.len(),
                                    text: text.clone(),
                                    images: Vec::new(),
                                    forwarded_output: None,
                                    sanitized: false,
                                    spilled: false,
                                },
                                started_ms,
                            );
                            local_continuation_parts.push(CanonicalPart::ToolCall {
                                call_id: call_id.clone(),
                                name: wire_name,
                                arguments: raw_args,
                                is_custom: raw_is_custom,
                            });
                            local_result_parts.push(CanonicalPart::ToolResult {
                                call_id,
                                output: text,
                                is_error,
                            });
                        }
                        VirtualizedCallDecision::ReadContextSpill { path, .. } => {
                            local_continuation_parts.push(CanonicalPart::ToolCall {
                                call_id: call_id.clone(),
                                name: wire_name,
                                arguments: raw_args,
                                is_custom: raw_is_custom,
                            });
                            local_result_parts.push(CanonicalPart::ToolResult {
                                call_id,
                                output: format!(
                                    "Spill file `{path}` not active on native API turn."
                                ),
                                is_error: true,
                            });
                        }
                        VirtualizedCallDecision::ForwardToClient {
                            client_name,
                            arguments,
                            is_custom,
                            patch_repaired,
                        } => {
                            let route = if wire_name.starts_with("ns__") {
                                ToolCallRoute::NamespaceHub
                            } else if wire_name == "call_client_tool" {
                                ToolCallRoute::GenericDispatcher
                            } else {
                                ToolCallRoute::ClientRoundtrip
                            };
                            let is_orch = req
                                .client_tools
                                .iter()
                                .find(|t| t.name == client_name)
                                .is_some_and(is_code_mode_orchestrator_tool);
                            task_guard.record_client_tool(&client_name);
                            task_guard.begin_tool_call(ToolCallStart {
                                call_id: call_id.clone(),
                                route,
                                wire_tool_name: wire_name,
                                client_tool_name: Some(client_name.clone()),
                                is_orchestrator: is_orch,
                                code_language: is_orch.then(|| "js".to_owned()),
                                wire_arguments: raw_args,
                                client_arguments: Some(arguments.clone()),
                                v4a_auto_repaired: patch_repaired,
                            });
                            forwarded_any_to_client = true;
                            final_stop_reason = "tool_use".to_owned();
                            client_forwarded_parts.push(CanonicalPart::ToolCall {
                                call_id: call_id.clone(),
                                name: client_name.clone(),
                                arguments: arguments.clone(),
                                is_custom,
                            });
                            let _ = events_tx
                                .send(TurnEvent::ClientToolCall {
                                    call_id,
                                    name: client_name,
                                    arguments,
                                    is_custom,
                                })
                                .await;
                        }
                    }
                } else {
                    let is_custom = raw_is_custom || custom_tool_names.contains(&wire_name);
                    let unwrapped_args = if is_custom && !raw_is_custom {
                        serde_json::from_str::<Value>(&raw_args)
                            .ok()
                            .and_then(|v| {
                                v.get("input")
                                    .or_else(|| v.get("code"))
                                    .or_else(|| v.get("patch"))
                                    .and_then(Value::as_str)
                                    .map(str::to_owned)
                            })
                            .unwrap_or_else(|| raw_args.clone())
                    } else {
                        raw_args.clone()
                    };
                    let is_orch = req
                        .client_tools
                        .iter()
                        .find(|t| t.name == wire_name)
                        .is_some_and(is_code_mode_orchestrator_tool);
                    task_guard.record_client_tool(&wire_name);
                    task_guard.begin_tool_call(ToolCallStart {
                        call_id: call_id.clone(),
                        route: ToolCallRoute::ClientRoundtrip,
                        wire_tool_name: wire_name.clone(),
                        client_tool_name: Some(wire_name.clone()),
                        is_orchestrator: is_orch,
                        code_language: is_orch.then(|| "js".to_owned()),
                        wire_arguments: raw_args,
                        client_arguments: None,
                        v4a_auto_repaired: false,
                    });
                    forwarded_any_to_client = true;
                    final_stop_reason = "tool_use".to_owned();
                    client_forwarded_parts.push(CanonicalPart::ToolCall {
                        call_id: call_id.clone(),
                        name: wire_name.clone(),
                        arguments: unwrapped_args.clone(),
                        is_custom,
                    });
                    let _ = events_tx
                        .send(TurnEvent::ClientToolCall {
                            call_id,
                            name: wire_name,
                            arguments: unwrapped_args,
                            is_custom,
                        })
                        .await;
                }
            }

            if forwarded_any_to_client || local_result_parts.is_empty() {
                final_assistant_parts = client_forwarded_parts;
                break;
            }

            // Gateway answered 100% of this step's tool calls locally in 0-RTT; continue seamlessly!
            continuations = continuations.saturating_add(1);
            accumulated_messages.push(CanonicalMessage {
                role: CanonicalRole::Assistant,
                parts: local_continuation_parts.clone(),
            });
            accumulated_messages.push(CanonicalMessage {
                role: CanonicalRole::User,
                parts: local_result_parts.clone(),
            });
            working_messages.push(CanonicalMessage {
                role: CanonicalRole::Assistant,
                parts: local_continuation_parts,
            });
            working_messages.push(CanonicalMessage {
                role: CanonicalRole::User,
                parts: local_result_parts,
            });
        }

        if req.auxiliary_task.is_none() && req.retain_response_history {
            if !final_assistant_parts.is_empty() {
                accumulated_messages.push(CanonicalMessage {
                    role: CanonicalRole::Assistant,
                    parts: final_assistant_parts,
                });
            }
            telemetry_for_worker.provider_registry().save_continuation(
                response_id_for_store,
                StoredResponseContinuation {
                    messages: accumulated_messages,
                    developer_slots: req.developer_slots.clone(),
                    client_tools: req.client_tools.clone(),
                    detected_harness,
                },
            );
        }

        let upstream_wire = UpstreamWireSummary {
            provider_id: provider_id_str,
            driver: resolved.profile.driver,
            wire_protocol: resolved.capabilities.wire_protocol,
            optimization_mode: opt_mode,
            isomorphic_wire: resolved.capabilities.is_isomorphic_ingress(protocol),
            raw_system_bytes,
            forwarded_system_bytes: forwarded_system_bytes
                .max(last_wire_bytes.min(forwarded_system_bytes)),
            raw_tool_count,
            raw_tool_bytes,
            forwarded_tool_count,
            forwarded_tool_bytes,
            spill_enabled: resolved
                .capabilities
                .effective_spill_limit(&resolved.optimization)
                .is_some(),
            cache_breakpoints_aligned: last_breakpoints,
            zero_rtt_continuations: continuations,
        };
        task_guard.set_upstream_wire_summary(upstream_wire);

        let web_cfg = WebToolBridgeConfig {
            enable_native_web_search: req.enable_native_web_search,
            force_native_web_search: req.force_native_web_search,
            enable_native_web_fetch: req.enable_native_web_fetch,
            force_native_web_fetch: req.force_native_web_fetch,
        };
        let base_hash = format_conversation_hash_hex(&hash_conversation_state(
            None,
            &req.client_tools,
            web_cfg,
            &resolved_model_for_worker,
            &req.messages,
        ));
        let distill_harness = req.distillation_harness();
        let diag = TurnCompletionDiagnostics {
            routing_strategy: if conversation_continued {
                LowCacheRoutingStrategy::PrefixHash
            } else {
                LowCacheRoutingStrategy::ColdNewSession
            },
            delta_start_index: 0,
            session_turn_index,
            session_idle_ms: None,
            previous_session_context_tokens: 0,
            model_switched: false,
            previous_model: None,
            previous_response_id: req.previous_response_id.as_deref(),
            prefix_hash_hex: None,
            base_state_hash_hex: &base_hash,
            reasoning_effort: req.reasoning_effort,
            web_cfg,
            acp_system_append: bridge_rules.as_deref(),
            tools_delta_xml: None,
            outbound_acp_blocks: &[],
            messages: &req.messages,
            client_tools: &req.client_tools,
            distill_harness,
            developer_slots: &req.developer_slots,
        };
        task_guard.complete_with_diagnostics(final_stop_reason.clone(), total_usage, Some(diag));
        let _ = events_tx
            .send(TurnEvent::Completed {
                usage: total_usage,
                stop_reason: final_stop_reason,
            })
            .await;
    });

    match step0_ready_rx.await {
        Ok(Ok(())) => Ok(ActiveTurnStream::from_parts(
            resolved_model,
            response_id,
            events_rx,
            cancel_guard,
            worker,
        )),
        Ok(Err(gw_err)) => Err(gw_err),
        Err(_) => Err(GatewayError::UpstreamProviderHttp {
            status: StatusCode::BAD_GATEWAY,
            openai_type: "api_error",
            openai_code: "upstream_cancelled",
            anthropic_type: "api_error",
            message: "upstream HTTP turn terminated before response headers".to_owned(),
        }),
    }
}

fn execute_stateful_dialect_turn(
    telemetry: &Arc<TelemetryHub>,
    cfg: &GatewayRuntimeConfig,
    resolved: ResolvedRequestProvider,
    protocol: TaskProtocol,
    mut req: NormalizedTurnRequest,
    response_id: String,
) -> Result<ActiveTurnStream, GatewayError> {
    prepare_driver_request(telemetry, &resolved, protocol, &mut req, &response_id)?;

    let dialect = match resolved.profile.driver {
        ProviderDriverKind::CodexAppServer => StatefulDialect::CodexAppServer,
        ProviderDriverKind::GrokAcp => StatefulDialect::GrokAcp,
        _ => {
            let err = GatewayError::NotFound {
                resource: resolved.profile.id.as_str().to_owned(),
            };
            return Err(reject_before_task(
                telemetry,
                &resolved,
                protocol,
                &req,
                &response_id,
                err,
            ));
        }
    };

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
    // Claude Code's WebSearch / WebFetch are deferred tools a running Codex thread cannot load;
    // give `codex app-server` its own live web search (which also opens pages) instead.
    let (caller_search, caller_fetch) =
        liftgate_types::canonical::declared_web_tools(&req.client_tools);
    let is_passthrough = matches!(resolved.optimization.mode(), OptimizationMode::Passthrough);
    let codex_hosted_web = !is_passthrough
        && matches!(dialect, StatefulDialect::CodexAppServer)
        && (caller_search || caller_fetch);
    let effective_native_web_search =
        (req.enable_native_web_search || req.enable_native_web_fetch || codex_hosted_web)
            && resolved.capabilities.supports_native_web_search;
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

    let resolved_model = resolve_non_agy_model(&resolved.profile, &req);
    let requested_label = req
        .requested_model
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| resolved_model.as_str().to_owned());
    let opt_mode = resolved.optimization.mode();
    let provider_id_str = resolved.profile.id.as_str().to_owned();

    let task_guard = telemetry.begin_task(
        response_id.clone(),
        protocol,
        req.stream,
        requested_label,
        req.auxiliary_task,
        &req.messages,
    );
    task_guard.set_provider_and_optimization(&provider_id_str, opt_mode);
    let sess_label = format!("stateful:{}:{}", provider_id_str, resolved_model.as_str());
    task_guard.bind_session(&sess_label, false, resolved_model.as_str());

    let raw_system_bytes = measure_system_slot_bytes(&req.messages);
    let raw_tool_count = req.client_tools.len();
    let raw_tool_bytes = estimate_raw_tool_bytes(&req.client_tools);
    let detected_harness = req
        .detected_harness
        .or_else(|| detect_harness_by_tools(&req.client_tools));

    let rendered = req.render_messages_for_outbound(0, None);
    let forwarded_system_bytes = measure_system_slot_bytes(&rendered);
    let (mut sys_blocks, conv_msgs) = split_system_and_conversation_messages(
        &rendered,
        resolved.optimization.strip_billing_noise,
    );
    let harness_sys_block_count = sys_blocks.len();

    let (full_prompt_text, full_turn_images) = format_stateful_prompt_slice(&conv_msgs);

    let env = stateful_child_env(
        &resolved.profile,
        resolved.api_key.as_deref(),
        resolved.effective_proxy.as_ref(),
    );

    let spawn_cfg = StdioSpawnConfig {
        program,
        args,
        cwd: cfg
            .isolated_session_cwd
            .clone()
            .unwrap_or_else(std::env::temp_dir),
        env,
        max_line_bytes: cfg.limits.max_line_bytes().get(),
    };

    let proto_hint = match protocol {
        TaskProtocol::OpenaiResponses => ProtocolHint::OpenAiResponses,
        TaskProtocol::AnthropicMessages => ProtocolHint::AnthropicMessages,
    };
    let mcp_enabled = cfg.mcp_tool_bridge.load(Ordering::Relaxed);
    let use_loopback_mcp = matches!(dialect, StatefulDialect::GrokAcp)
        && !req.client_tools.is_empty()
        && mcp_enabled
        && cfg.mcp_server.is_some();

    let mut noop_spill = NoopSpillSink;
    let mut fresh_mcp_catalog: Option<McpSessionCatalog> = None;
    let mut dynamic_catalog: Option<McpSessionCatalog> = None;
    let mut dynamic_tools = Vec::new();
    let mut bridge_rules_for_mcp: Option<String> = None;

    if use_loopback_mcp {
        let catalog = partition_tools_with_config(
            proto_hint,
            &req.client_tools,
            VirtualizerPlanConfig {
                session: McpSessionOptions {
                    enable_context_spill_reader: false,
                },
                target_mode: VirtualizationTargetMode::AcpLoopbackMcp,
                budget_override: None,
                disable_virtualization: !resolved.optimization.tool_virtualization,
                disable_code_mode_enhancements: !resolved.optimization.code_mode_enhancements,
            },
            &mut noop_spill,
        );
        if !matches!(resolved.optimization.mode(), OptimizationMode::Passthrough) {
            let rules = build_grok_acp_bridge_rules(
                "lg",
                catalog.orchestrator_contract(),
                &catalog.virtualized_hubs,
                catalog.has_virtualized_dispatch,
            );
            if !rules.trim().is_empty() {
                bridge_rules_for_mcp = Some(rules.clone());
                sys_blocks.push(rules);
            }
        }
        fresh_mcp_catalog = Some(catalog);
    } else if !req.client_tools.is_empty() {
        if resolved.optimization.tool_virtualization || resolved.optimization.code_mode_enhancements
        {
            let cat = partition_tools_with_config(
                proto_hint,
                &req.client_tools,
                VirtualizerPlanConfig {
                    session: McpSessionOptions {
                        enable_context_spill_reader: false,
                    },
                    target_mode: VirtualizationTargetMode::NativeApiTools,
                    budget_override: Some(VirtualizerBudget::NATIVE_PLATFORM_API),
                    disable_virtualization: !resolved.optimization.tool_virtualization,
                    disable_code_mode_enhancements: !resolved.optimization.code_mode_enhancements,
                },
                &mut noop_spill,
            );
            if !matches!(resolved.optimization.mode(), OptimizationMode::Passthrough) {
                match dialect {
                    StatefulDialect::CodexAppServer => {
                        let rules = build_codex_app_server_bridge_rules(
                            &resolved.capabilities,
                            cat.orchestrator_contract(),
                            &cat.virtualized_hubs,
                            cat.has_virtualized_dispatch,
                        );
                        if !rules.trim().is_empty() {
                            sys_blocks.push(rules);
                        }
                    }
                    StatefulDialect::GrokAcp => {
                        if let Some(rules) = build_native_api_bridge_rules(
                            &resolved.capabilities,
                            cat.orchestrator_contract(),
                            &cat.virtualized_hubs,
                            cat.has_virtualized_dispatch,
                        ) {
                            sys_blocks.push(rules);
                        }
                    }
                }
            }
            dynamic_tools = cat
                .wire_tools
                .iter()
                .map(|wt| {
                    let orig_spec = cat
                        .lookup(&wt.name)
                        .and_then(|b| req.client_tools.iter().find(|s| s.name == b.client_name));
                    StatefulClientToolSpec {
                        name: wt.name.clone(),
                        description: wt.description.clone().unwrap_or_default(),
                        input_schema: wt.input_schema.clone(),
                        is_custom_freeform: orig_spec
                            .is_some_and(|s| matches!(s.kind, CanonicalToolKind::Custom { .. })),
                    }
                })
                .collect();
            dynamic_catalog = Some(cat);
        } else {
            dynamic_tools = req
                .client_tools
                .iter()
                .map(|t| match &t.kind {
                    CanonicalToolKind::Function { parameters_json } => StatefulClientToolSpec {
                        name: t.name.clone(),
                        description: t.description.clone().unwrap_or_default(),
                        input_schema: normalize_mcp_object_schema(parameters_json),
                        is_custom_freeform: false,
                    },
                    CanonicalToolKind::Custom { .. } => StatefulClientToolSpec {
                        name: t.name.clone(),
                        description: t.description.clone().unwrap_or_default(),
                        input_schema: json!({
                            "type": "object",
                            "properties": {
                                "input": { "type": "string", "description": "Raw tool input text." }
                            },
                            "required": ["input"]
                        }),
                        is_custom_freeform: true,
                    },
                })
                .collect();
        }
    }

    if codex_hosted_web && effective_native_web_search {
        // Only callers with deferred tools (Claude Code's `ToolSearch`) need the warning; for
        // OpenCode `webfetch` is an ordinary tool and stays usable.
        let defers_tools = req
            .client_tools
            .iter()
            .any(|t| t.name.eq_ignore_ascii_case("ToolSearch"));
        sys_blocks.push(if defers_tools {
            "<web_tools>\n- For web lookups use your built-in web search (it can also open a page by URL). The caller's deferred WebSearch / WebFetch tools cannot be loaded in this session, so do not call ToolSearch for them.\n</web_tools>"
                .to_owned()
        } else {
            "<web_tools>\n- For web search use your built-in web search (it can also open a page by URL); do not answer web questions from memory.\n</web_tools>"
                .to_owned()
        });
    } else if !is_passthrough
        && matches!(dialect, StatefulDialect::GrokAcp)
        && effective_native_web_search
    {
        // Our system prompt replaces Grok's default one (and bridge rules forbid Grok host
        // tools), so explicitly authorize Grok's built-in WebSearch / WebFetch tools here.
        sys_blocks.push(
            "<web_tools>\n- Use the built-in `WebSearch` tool for anything that needs current web results and `WebFetch` to read a specific URL (top-level built-in tools, not inside `eval` or Code Mode scripts); do not answer such requests from memory.\n</web_tools>"
                .to_owned(),
        );
    } else if !is_passthrough && req.gateway_web_search_injected && effective_native_web_search {
        sys_blocks.push(HOSTED_WEB_NOTE.to_owned());
    }
    // `codex app-server` rejects `mcp__*` names and silently shadows caller tools that share a
    // built-in's name (`apply_patch`, `update_plan`, …): expose those under reversible aliases.
    let codex_aliases = if matches!(dialect, StatefulDialect::CodexAppServer) {
        alias_reserved_codex_tool_names(&mut dynamic_tools)
    } else {
        Vec::new()
    };
    if let Some(note) = codex_tool_alias_note(&codex_aliases) {
        sys_blocks.push(note);
    }
    let alias_to_client: Arc<HashMap<String, String>> =
        Arc::new(codex_aliases.iter().cloned().collect());

    let forwarded_tool_count = if let Some(ref c) = fresh_mcp_catalog {
        c.wire_tools.len()
    } else {
        dynamic_tools.len()
    };
    let forwarded_tool_bytes = if let Some(ref c) = fresh_mcp_catalog {
        c.wire_tool_bytes
    } else {
        dynamic_tools.iter().fold(0usize, |acc, t| {
            acc.saturating_add(t.name.len())
                .saturating_add(t.description.len())
                .saturating_add(t.input_schema.to_string().len())
        })
    };
    let harness_id = fresh_mcp_catalog
        .as_ref()
        .map(|c| c.profile_id)
        .or_else(|| dynamic_catalog.as_ref().map(|c| c.profile_id))
        .or_else(|| detected_harness.map(|h| h.id()))
        .unwrap_or("generic");
    let orch_mode = fresh_mcp_catalog
        .as_ref()
        .and_then(|c| c.orchestrator_contract().map(|o| o.mode_id()))
        .or_else(|| {
            dynamic_catalog
                .as_ref()
                .and_then(|c| c.orchestrator_contract().map(|o| o.mode_id()))
        });

    if task_guard.captures_context() {
        let catalog = fresh_mcp_catalog.as_ref().or(dynamic_catalog.as_ref());
        let mut forwarded = catalog.map_or_else(Vec::new, |cat| {
            forwarded_tools_from_description(&cat.routing_table.describe(cat))
        });
        if fresh_mcp_catalog.is_none() {
            // `dynamic_tools` carries the final (possibly `lg_*`-aliased) names sent upstream.
            forwarded = dynamic_tools
                .iter()
                .map(|t| {
                    let original = alias_to_client
                        .get(&t.name)
                        .map_or(t.name.as_str(), String::as_str);
                    let described = forwarded.iter().find(|f| f.name == original);
                    CapturedForwardedTool {
                        name: t.name.clone(),
                        role: described.map_or(CatalogWireRole::Direct, |f| f.role),
                        kind: ForwardedToolKind::Function,
                        description: (!t.description.is_empty()).then(|| t.description.clone()),
                        input_schema: t.input_schema.to_string(),
                        bytes: t
                            .name
                            .len()
                            .saturating_add(t.description.len())
                            .saturating_add(t.input_schema.to_string().len()),
                        serves: described
                            .map_or_else(|| vec![original.to_owned()], |f| f.serves.clone()),
                    }
                })
                .collect();
        }
        task_guard.record_forwarded_context(
            forwarded,
            sys_blocks
                .get(harness_sys_block_count..)
                .unwrap_or_default(),
        );
    }

    let joined_system_instructions = (!sys_blocks.is_empty()).then(|| sys_blocks.join("\n\n"));
    let system_fp = hash_system_instructions(
        joined_system_instructions.as_deref(),
        effective_native_web_search,
    );
    let tools_fp = hash_tool_specs(&dynamic_tools, forwarded_tool_count);
    let checkout = if req.auxiliary_task.is_some() {
        StatefulCheckout::ColdNew
    } else {
        telemetry.provider_registry().stateful_pool().checkout(
            &provider_id_str,
            dialect,
            req.previous_response_id.as_deref(),
            &conv_msgs,
            system_fp,
            tools_fp,
        )
    };
    let (initial_label, initial_reused, initial_turn_idx) = match &checkout {
        StatefulCheckout::ResumedSuspended { session, .. }
        | StatefulCheckout::WarmIdle { session, .. } => (
            session.session_label.clone(),
            true,
            session.turn_count.saturating_add(1),
        ),
        StatefulCheckout::ColdNew => (sess_label.clone(), false, 1u64),
    };
    task_guard.bind_session(&initial_label, initial_reused, resolved_model.as_str());
    task_guard.set_tool_context(harness_id, orch_mode, initial_turn_idx);

    let mcp_server_for_worker = cfg.mcp_server.clone();
    let enable_native_web_search = effective_native_web_search;
    let client_emits_web_search = req.enable_native_web_search && !req.gateway_web_search_injected;
    let client_emits_web_fetch = req.enable_native_web_fetch && !req.gateway_web_fetch_injected;
    let is_grok_native = is_grok_cli_program(&spawn_cfg.program);

    let cap = cfg.limits.channel_capacity().get();
    let (events_tx, events_rx) = mpsc::channel::<TurnEvent>(cap);
    let turn_cancel = CancellationToken::new();
    let cancel_child = turn_cancel.clone();
    let cancel_guard = turn_cancel.drop_guard();
    let resolved_model_worker = resolved_model.clone();
    let response_id_for_store = response_id.clone();
    let telemetry_for_worker = Arc::clone(telemetry);
    let timeout_secs = cfg.limits.turn_timeout_secs().get();
    let custom_tool_names: std::collections::HashSet<String> = req
        .client_tools
        .iter()
        .filter(|t| matches!(t.kind, CanonicalToolKind::Custom { .. }))
        .map(|t| t.name.clone())
        .collect();

    let worker = tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
        let (st_tx, mut st_rx) =
            mpsc::channel::<Result<StatefulStreamEvent, StatefulRpcError>>(128);
        let (mcp_suspend_tx, mcp_suspend_rx) = watch::channel(false);
        let (mcp_gen_tx, mut mcp_gen_rx) = watch::channel(0u64);
        let shared_mcp_handle: Arc<Mutex<Option<Arc<McpSessionHandle>>>> =
            Arc::new(Mutex::new(None));
        let shared_mcp_for_run = Arc::clone(&shared_mcp_handle);
        let any_client_event_emitted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let any_emitted_for_run = Arc::clone(&any_client_event_emitted);

        let dyn_cat_for_peer = dynamic_catalog.clone();
        let tools_for_peer = req.client_tools.clone();
        let dyn_searches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let dyn_heals = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let dyn_searches_c = Arc::clone(&dyn_searches);
        let dyn_heals_c = Arc::clone(&dyn_heals);
        let conv_msgs_for_run = conv_msgs.clone();
        let provider_id_for_run = provider_id_str.clone();
        let model_str_for_run = resolved_model_worker.as_str().to_owned();
        let effort_for_run = req.reasoning_effort;
        let mut custom_names_for_run = custom_tool_names.clone();
        for (alias, original) in &codex_aliases {
            if custom_tool_names.contains(original) {
                custom_names_for_run.insert(alias.clone());
            }
        }
        let aliases_for_peer = Arc::clone(&alias_to_client);

        let run_fut = async {
            let st_tx = st_tx;
            let mut on_tool_call = |wire_name: String, args_val: Value| {
                let wire_name = aliases_for_peer
                    .get(&wire_name)
                    .cloned()
                    .unwrap_or(wire_name);
                let dyn_cat = dyn_cat_for_peer.clone();
                let tools = tools_for_peer.clone();
                let searches = Arc::clone(&dyn_searches_c);
                let heals = Arc::clone(&dyn_heals_c);
                async move {
                    if let Some(ref cat) = dyn_cat {
                        match cat
                            .routing_table
                            .resolve_call(&wire_name, &args_val, &tools)
                        {
                            VirtualizedCallDecision::LocalReply {
                                text,
                                is_error,
                                kind,
                            } => {
                                match kind {
                                    LocalReplyKind::Search => {
                                        searches.fetch_add(1, Ordering::Relaxed);
                                    }
                                    LocalReplyKind::PreflightError
                                    | LocalReplyKind::DisabledTool => {
                                        heals.fetch_add(1, Ordering::Relaxed);
                                    }
                                    LocalReplyKind::SpillRead => {}
                                }
                                return DynamicToolDisposition::LocalReply { text, is_error };
                            }
                            VirtualizedCallDecision::ReadContextSpill { path, .. } => {
                                return DynamicToolDisposition::LocalReply {
                                    text: format!("Spill file `{path}` unavailable."),
                                    is_error: true,
                                };
                            }
                            VirtualizedCallDecision::ForwardToClient { .. } => {}
                        }
                    }
                    DynamicToolDisposition::SuspendToClient
                }
            };

            tokio::time::timeout_at(
                deadline,
                drive_stateful_session_step(
                    checkout,
                    &spawn_cfg,
                    dialect,
                    &provider_id_for_run,
                    &model_str_for_run,
                    effort_for_run,
                    joined_system_instructions.as_deref(),
                    system_fp,
                    tools_fp,
                    &dynamic_tools,
                    &custom_names_for_run,
                    &conv_msgs_for_run,
                    &full_prompt_text,
                    &full_turn_images,
                    enable_native_web_search,
                    is_grok_native,
                    &tools_for_peer,
                    mcp_server_for_worker.as_ref(),
                    fresh_mcp_catalog,
                    bridge_rules_for_mcp.as_deref(),
                    &shared_mcp_for_run,
                    &mcp_gen_tx,
                    mcp_suspend_rx,
                    &any_emitted_for_run,
                    &st_tx,
                    &mut on_tool_call,
                ),
            )
            .await
            .map_err(|_| StatefulRpcError::Timeout {
                elapsed_ms: timeout_secs.saturating_mul(1_000),
            })?
        };
        tokio::pin!(run_fut);

        let mut run_done = false;
        let mut run_outcome: Option<StatefulStepCompletion> = None;
        let mut usage = AcpUsage::default();
        let mut saw_call_usage = false;
        let mut seen_hosted_web: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let mut stop_reason = "end_turn".to_owned();
        let mut rpc_err: Option<StatefulRpcError> = None;
        let mut assistant_reasoning = String::new();
        let mut assistant_text = String::new();
        let mut assistant_tool_calls: Vec<CanonicalPart> = Vec::new();
        let mut parked_mcp_calls: Vec<ParkedMcpCall> = Vec::new();
        let mut mcp_coalesce_deadline: Option<tokio::time::Instant> = None;
        let mut mcp_call_seq = 0u64;
        let mut hosted_web_seq = 0u64;
        let mut zero_rtt_count = 0usize;
        let resp_stem = response_id_stem(&response_id_for_store).to_owned();

        loop {
            let cur_mcp_handle = match shared_mcp_handle.lock() {
                Ok(g) => g.clone(),
                Err(p) => p.into_inner().clone(),
            };
            let has_mcp = cur_mcp_handle.is_some();
            let mcp_recv_fut = async {
                match cur_mcp_handle.as_ref() {
                    Some(handle) => {
                        let mut rx_guard = handle.call_rx().lock().await;
                        rx_guard.recv().await
                    }
                    None => std::future::pending().await,
                }
            };
            let coalesce_sleep_fut = async {
                match mcp_coalesce_deadline {
                    Some(dl) => tokio::time::sleep_until(dl).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                () = cancel_child.cancelled() => return,
                () = coalesce_sleep_fut, if mcp_coalesce_deadline.is_some() => {
                    mcp_coalesce_deadline = None;
                    let _ = mcp_suspend_tx.send(true);
                }
                Ok(()) = mcp_gen_rx.changed(), if !has_mcp && !run_done => {}
                Some(incoming) = mcp_recv_fut, if has_mcp => {
                    let Some(ref handle) = cur_mcp_handle else { continue };
                    match handle.resolve_incoming_call(incoming, &req.client_tools) {
                        ResolvedMcpIncoming::ImmediateLocalReply { reply_tx, reply, kind } => {
                            zero_rtt_count = zero_rtt_count.saturating_add(1);
                            match kind {
                                LocalReplyKind::Search => task_guard.record_zero_rtt_search(),
                                LocalReplyKind::PreflightError | LocalReplyKind::DisabledTool => {
                                    task_guard.record_zero_rtt_preflight_heal();
                                }
                                LocalReplyKind::SpillRead => {}
                            }
                            let _ = reply_tx.send(reply);
                        }
                        ResolvedMcpIncoming::ReadContextSpill { path, reply_tx, .. } => {
                            let _ = reply_tx.send(McpToolCallReply {
                                content: vec![McpContentItem::Text {
                                    text: format!("Spill file `{path}` unavailable."),
                                }],
                                is_error: true,
                            });
                        }
                        ResolvedMcpIncoming::ForwardToClient {
                            client_name,
                            arguments,
                            is_custom,
                            patch_repaired,
                            reply_tx,
                        } => {
                            any_client_event_emitted.store(true, Ordering::Release);
                            mcp_call_seq = mcp_call_seq.saturating_add(1);
                            let call_id = format!("call_{resp_stem}_{mcp_call_seq}");
                            task_guard.record_client_tool(&client_name);
                            task_guard.begin_tool_call(ToolCallStart {
                                call_id: call_id.clone(),
                                route: ToolCallRoute::ClientRoundtrip,
                                wire_tool_name: client_name.clone(),
                                client_tool_name: Some(client_name.clone()),
                                is_orchestrator: false,
                                code_language: None,
                                wire_arguments: arguments.clone(),
                                client_arguments: Some(arguments.clone()),
                                v4a_auto_repaired: patch_repaired,
                            });
                            assistant_tool_calls.push(CanonicalPart::ToolCall {
                                call_id: call_id.clone(),
                                name: client_name.clone(),
                                arguments: arguments.clone(),
                                is_custom,
                            });
                            parked_mcp_calls.push(ParkedMcpCall {
                                call_id: call_id.clone(),
                                tool_name: client_name.clone(),
                                reply_tx,
                            });
                            stop_reason = "tool_use".to_owned();
                            let _ = events_tx
                                .send(TurnEvent::ClientToolCall {
                                    call_id,
                                    name: client_name,
                                    arguments,
                                    is_custom,
                                })
                                .await;
                            if mcp_coalesce_deadline.is_none() {
                                mcp_coalesce_deadline = Some(
                                    tokio::time::Instant::now() + Duration::from_millis(15),
                                );
                            }
                        }
                    }
                }
                maybe_ev = st_rx.recv() => {
                    match maybe_ev {
                        Some(Ok(ev)) => match ev {
                            StatefulStreamEvent::ReasoningDelta(d) => {
                                any_client_event_emitted.store(true, Ordering::Release);
                                assistant_reasoning.push_str(&d);
                                task_guard.record_thought(&d);
                                let _ = events_tx.send(TurnEvent::ThoughtDelta(d)).await;
                            }
                            StatefulStreamEvent::TextDelta(d) => {
                                any_client_event_emitted.store(true, Ordering::Release);
                                assistant_text.push_str(&d);
                                task_guard.record_text(&d);
                                let _ = events_tx.send(TurnEvent::TextDelta(d)).await;
                            }
                            StatefulStreamEvent::ToolCall {
                                id,
                                name: wire_name,
                                arguments_json: raw_args,
                                is_custom: raw_is_custom,
                            } => {
                                any_client_event_emitted.store(true, Ordering::Release);
                                let wire_name = alias_to_client
                                    .get(&wire_name)
                                    .cloned()
                                    .unwrap_or(wire_name);
                                let (client_name, client_args, is_custom, patch_repaired) =
                                    if let Some(ref cat) = dynamic_catalog {
                                        let parsed = if raw_is_custom {
                                            json!({ "code": raw_args, "patch": raw_args, "input": raw_args })
                                        } else {
                                            serde_json::from_str::<Value>(&raw_args)
                                                .unwrap_or_else(|_| json!({}))
                                        };
                                        match cat.routing_table.resolve_call(
                                            &wire_name,
                                            &parsed,
                                            &req.client_tools,
                                        ) {
                                            VirtualizedCallDecision::ForwardToClient {
                                                client_name,
                                                arguments,
                                                is_custom,
                                                patch_repaired,
                                            } => (client_name, arguments, is_custom, patch_repaired),
                                            _ => (
                                                wire_name.clone(),
                                                raw_args.clone(),
                                                raw_is_custom
                                                    || custom_tool_names.contains(&wire_name),
                                                false,
                                            ),
                                        }
                                    } else {
                                        (
                                            wire_name.clone(),
                                            raw_args.clone(),
                                            raw_is_custom || custom_tool_names.contains(&wire_name),
                                            false,
                                        )
                                    };
                                task_guard.record_client_tool(&client_name);
                                task_guard.begin_tool_call(ToolCallStart {
                                    call_id: id.clone(),
                                    route: ToolCallRoute::ClientRoundtrip,
                                    wire_tool_name: wire_name,
                                    client_tool_name: Some(client_name.clone()),
                                    is_orchestrator: false,
                                    code_language: None,
                                    wire_arguments: raw_args,
                                    client_arguments: Some(client_args.clone()),
                                    v4a_auto_repaired: patch_repaired,
                                });
                                assistant_tool_calls.push(CanonicalPart::ToolCall {
                                    call_id: id.clone(),
                                    name: client_name.clone(),
                                    arguments: client_args.clone(),
                                    is_custom,
                                });
                                stop_reason = "tool_use".to_owned();
                                let _ = events_tx
                                    .send(TurnEvent::ClientToolCall {
                                        call_id: id,
                                        name: client_name,
                                        arguments: client_args,
                                        is_custom,
                                    })
                                    .await;
                            }
                            StatefulStreamEvent::HostedWeb(activity) => {
                                let should_record = activity.id().is_empty()
                                    || seen_hosted_web.insert(activity.id().to_owned());
                                if should_record {
                                    let emits_to_client = match &activity {
                                        HostedWebActivity::Search { .. } => client_emits_web_search,
                                        HostedWebActivity::Fetch { .. } => {
                                            client_emits_web_fetch
                                                || (matches!(
                                                    protocol,
                                                    TaskProtocol::OpenaiResponses
                                                ) && client_emits_web_search)
                                        }
                                    };
                                    if emits_to_client {
                                        any_client_event_emitted.store(true, Ordering::Release);
                                    }
                                    record_hosted_web_activity(
                                        &task_guard,
                                        &events_tx,
                                        &resp_stem,
                                        &mut hosted_web_seq,
                                        activity,
                                        None,
                                    )
                                    .await;
                                }
                            }
                            StatefulStreamEvent::Usage(u) => {
                                // Per model call: a turn may span several calls (gateway-local
                                // 0-RTT tool replies, Grok tool loops), so sum them.
                                usage = usage.saturating_add(u);
                                saw_call_usage = true;
                            }
                            StatefulStreamEvent::PromptUsageTotals(u) => {
                                // Whole-prompt totals only stand in when no per-call usage
                                // arrived; otherwise earlier turns already accounted for it.
                                if !saw_call_usage {
                                    usage = u;
                                }
                            }
                            StatefulStreamEvent::Completed { stop_reason: sr } => {
                                stop_reason = sr;
                            }
                        },
                        Some(Err(e)) => {
                            rpc_err = Some(e);
                            break;
                        }
                        None => {
                            if !run_done {
                                match (&mut run_fut).await {
                                    Ok(fin) => run_outcome = Some(fin),
                                    Err(e) => rpc_err = Some(e),
                                }
                            }
                            break;
                        }
                    }
                }
                res = &mut run_fut, if !run_done => {
                    run_done = true;
                    match res {
                        Ok(fin) => run_outcome = Some(fin),
                        Err(e) => {
                            rpc_err = Some(e);
                            break;
                        }
                    }
                }
            }
        }

        if let Some(err) = rpc_err {
            for _ in 0..dyn_searches.load(Ordering::Relaxed) {
                task_guard.record_zero_rtt_search();
            }
            for _ in 0..dyn_heals.load(Ordering::Relaxed) {
                task_guard.record_zero_rtt_preflight_heal();
            }
            let acp_err = match err {
                StatefulRpcError::RateLimited { message, .. } => AcpError::UpstreamRateLimited {
                    model: resolved_model_worker.as_str().to_owned(),
                    detail: message,
                },
                StatefulRpcError::Timeout { elapsed_ms } => AcpError::TurnTimeout {
                    seconds: (elapsed_ms / 1_000).max(1),
                },
                other => AcpError::Rpc {
                    method: "stateful_stdio",
                    code: -32000,
                    message: other.to_string(),
                },
            };
            task_guard.fail_with_context(
                acp_err.to_string(),
                Some(TurnCompletionDiagnostics::for_failure(&req, None)),
            );
            let _ = events_tx.send(TurnEvent::Failed(Arc::new(acp_err))).await;
            return;
        }

        let mut final_parts = Vec::new();
        if !assistant_reasoning.is_empty() {
            final_parts.push(CanonicalPart::Reasoning(assistant_reasoning));
        }
        if !assistant_text.is_empty() {
            final_parts.push(CanonicalPart::Text(assistant_text));
        }
        final_parts.extend(assistant_tool_calls);

        let mut committed_conv = conv_msgs.clone();
        if !final_parts.is_empty() {
            committed_conv.push(CanonicalMessage {
                role: CanonicalRole::Assistant,
                parts: final_parts.clone(),
            });
        }

        if req.auxiliary_task.is_none() && req.retain_response_history {
            let mut accumulated = req.messages.clone();
            if !final_parts.is_empty() {
                accumulated.push(CanonicalMessage {
                    role: CanonicalRole::Assistant,
                    parts: final_parts,
                });
            }
            telemetry_for_worker.provider_registry().save_continuation(
                response_id_for_store.clone(),
                StoredResponseContinuation {
                    messages: accumulated,
                    developer_slots: req.developer_slots.clone(),
                    client_tools: req.client_tools.clone(),
                    detected_harness,
                },
            );
        }

        let mut final_routing_strategy = LowCacheRoutingStrategy::ColdNewSession;
        let mut final_delta_start = 0usize;
        let mut final_turn_index = 1u64;
        let mut final_idle_ms: Option<u64> = None;

        if let Some(mut fin) = run_outcome {
            final_delta_start = fin.delta_start;
            final_idle_ms = fin.idle_ms;
            if fin.reused {
                final_routing_strategy = LowCacheRoutingStrategy::PrefixHash;
            }
            fin.session.turn_count = fin.session.turn_count.saturating_add(1);
            final_turn_index = fin.session.turn_count;
            task_guard.bind_session(
                &fin.session.session_label,
                fin.reused,
                resolved_model_worker.as_str(),
            );
            task_guard.set_tool_context(harness_id, orch_mode, final_turn_index);

            let mut pending_ids: Vec<String> = match &fin.outcome {
                DialectTurnOutcome::CompletedIdle => Vec::new(),
                DialectTurnOutcome::SuspendedCodexTools { pending } => {
                    pending.iter().map(|p| p.call_id.clone()).collect()
                }
                DialectTurnOutcome::SuspendedAcpPrompt { pending_rpc, .. } => {
                    pending_rpc.iter().map(|p| p.call_id.clone()).collect()
                }
            };
            for pm in &parked_mcp_calls {
                if !pending_ids.contains(&pm.call_id) {
                    pending_ids.push(pm.call_id.clone());
                }
            }

            let active_mcp = match shared_mcp_handle.lock() {
                Ok(g) => g.clone(),
                Err(p) => p.into_inner().clone(),
            };
            fin.session.attached_state = active_mcp.map(|handle| {
                Box::new(AttachedGrokMcpState {
                    handle,
                    parked_calls: parked_mcp_calls,
                }) as Box<dyn std::any::Any + Send + Sync>
            });
            fin.session.tools_fingerprint = tools_fp;
            fin.session.last_response_id = Some(response_id_for_store);
            fin.session.pending_tool_call_ids = pending_ids;
            fin.session.suspension = fin.outcome;
            fin.session.conversation_len = committed_conv.len();
            fin.session.conversation_hash = hash_conversation_prefix(&committed_conv);

            if req.auxiliary_task.is_none() {
                telemetry_for_worker
                    .provider_registry()
                    .stateful_pool()
                    .checkin(fin.session);
            }
        }

        let ds = dyn_searches.load(Ordering::Relaxed);
        let dh = dyn_heals.load(Ordering::Relaxed);
        for _ in 0..ds {
            task_guard.record_zero_rtt_search();
        }
        for _ in 0..dh {
            task_guard.record_zero_rtt_preflight_heal();
        }
        zero_rtt_count = zero_rtt_count.saturating_add(ds + dh);

        task_guard.set_upstream_wire_summary(UpstreamWireSummary {
            provider_id: provider_id_str,
            driver: resolved.profile.driver,
            wire_protocol: resolved.capabilities.wire_protocol,
            optimization_mode: opt_mode,
            isomorphic_wire: false,
            raw_system_bytes,
            forwarded_system_bytes,
            raw_tool_count,
            raw_tool_bytes,
            forwarded_tool_count,
            forwarded_tool_bytes,
            spill_enabled: false,
            cache_breakpoints_aligned: 0,
            zero_rtt_continuations: zero_rtt_count,
        });

        let web_cfg = WebToolBridgeConfig::default();
        let base_hash = format_conversation_hash_hex(&hash_conversation_state(
            None,
            &req.client_tools,
            web_cfg,
            &resolved_model_worker,
            &req.messages,
        ));
        let diag = TurnCompletionDiagnostics {
            routing_strategy: final_routing_strategy,
            delta_start_index: final_delta_start,
            session_turn_index: final_turn_index,
            session_idle_ms: final_idle_ms,
            previous_session_context_tokens: 0,
            model_switched: false,
            previous_model: None,
            previous_response_id: req.previous_response_id.as_deref(),
            prefix_hash_hex: None,
            base_state_hash_hex: &base_hash,
            reasoning_effort: req.reasoning_effort,
            web_cfg,
            acp_system_append: None,
            tools_delta_xml: None,
            outbound_acp_blocks: &[],
            messages: &req.messages,
            client_tools: &req.client_tools,
            distill_harness: req.distillation_harness(),
            developer_slots: &req.developer_slots,
        };
        task_guard.complete_with_diagnostics(stop_reason.clone(), usage, Some(diag));
        let _ = events_tx
            .send(TurnEvent::Completed { usage, stop_reason })
            .await;
    });

    Ok(ActiveTurnStream::from_parts(
        resolved_model,
        response_id,
        events_rx,
        cancel_guard,
        worker,
    ))
}

/// Records a web search / fetch the provider ran with its own built-in tools and mirrors it to
/// the client as the standard hosted web events.
async fn record_hosted_web_activity(
    task_guard: &crate::telemetry::ActiveTaskGuard,
    events_tx: &mpsc::Sender<TurnEvent>,
    resp_stem: &str,
    hosted_web_seq: &mut u64,
    activity: HostedWebActivity,
    provider_result: Option<Value>,
) {
    *hosted_web_seq = hosted_web_seq.saturating_add(1);
    let seq = *hosted_web_seq;
    let started_ms = unix_timestamp_ms();
    let succeeded = provider_result.as_ref().is_none_or(|content| {
        content.get("type").and_then(Value::as_str) == Some("web_fetch_result")
    });
    let (call_id, wire_tool, input, summary) = match activity {
        HostedWebActivity::Search { id: _, query } => {
            let call_id = format!("ws_{resp_stem}_{seq}");
            task_guard.record_web_search();
            let _ = events_tx
                .send(TurnEvent::WebSearch {
                    call_id: call_id.clone(),
                    status: "completed".to_owned(),
                    query: query.clone(),
                })
                .await;
            let q = query.unwrap_or_default();
            (
                call_id,
                "web_search",
                json!({ "query": q }),
                format!("searched: {q}"),
            )
        }
        HostedWebActivity::Fetch {
            id: _,
            url,
            pattern,
        } => {
            let call_id = format!("wf_{resp_stem}_{seq}");
            task_guard.record_web_fetch();
            let _ = events_tx
                .send(TurnEvent::WebFetchStart {
                    call_id: call_id.clone(),
                    url: url.clone(),
                    pattern: pattern.clone(),
                })
                .await;
            let _ = events_tx
                .send(TurnEvent::WebFetchComplete {
                    call_id: call_id.clone(),
                    pattern: pattern.clone(),
                    outcome: match provider_result {
                        Some(content) => WebFetchOutcome::Provider {
                            url: url.clone(),
                            content,
                        },
                        None => WebFetchOutcome::Success {
                            url: url.clone(),
                            title: None,
                            media_type: "text/plain".into(),
                            content: String::new(),
                        },
                    },
                })
                .await;
            (
                call_id,
                "web_fetch",
                json!({ "url": url, "pattern": pattern }),
                format!(
                    "{}: {url}",
                    if succeeded { "fetched" } else { "fetch failed" }
                ),
            )
        }
    };
    task_guard.record_local_tool_call(
        ToolCallStart {
            call_id,
            route: ToolCallRoute::ProviderHosted,
            wire_tool_name: wire_tool.to_owned(),
            client_tool_name: None,
            is_orchestrator: false,
            code_language: None,
            wire_arguments: input.to_string(),
            client_arguments: None,
            v4a_auto_repaired: false,
        },
        ToolCallOutcome {
            status: if succeeded {
                ToolCallStatus::Ok
            } else {
                ToolCallStatus::Error
            },
            error_kind: (!succeeded).then_some(ToolCallErrorKind::ToolError),
            raw_bytes: summary.len(),
            text: summary,
            images: Vec::new(),
            forwarded_output: None,
            sanitized: false,
            spilled: false,
        },
        started_ms,
    );
}

struct ParkedMcpCall {
    call_id: String,
    tool_name: String,
    reply_tx: oneshot::Sender<McpToolCallReply>,
}

struct AttachedGrokMcpState {
    handle: Arc<McpSessionHandle>,
    parked_calls: Vec<ParkedMcpCall>,
}

struct StatefulStepCompletion {
    session: Box<PooledDialectSession>,
    outcome: DialectTurnOutcome,
    reused: bool,
    delta_start: usize,
    idle_ms: Option<u64>,
}

fn is_retryable_dead_peer_error(err: &StatefulRpcError) -> bool {
    matches!(
        err,
        StatefulRpcError::ChannelClosed | StatefulRpcError::Spawn { .. }
    )
}

fn format_stateful_prompt_slice(msgs: &[CanonicalMessage]) -> (String, Vec<StatefulInputImage>) {
    let mut turn_images: Vec<StatefulInputImage> = Vec::new();
    if let [single] = msgs
        && single.role == CanonicalRole::User
        && single.parts.iter().all(|p| {
            matches!(
                p,
                CanonicalPart::Text(_) | CanonicalPart::ImageBase64 { .. }
            )
        })
    {
        let mut text_blocks = Vec::new();
        for part in &single.parts {
            match part {
                CanonicalPart::Text(t) if !t.is_empty() => text_blocks.push(t.as_str()),
                CanonicalPart::ImageBase64 { media_type, data } => {
                    turn_images.push(StatefulInputImage {
                        media_type: media_type.clone(),
                        data: data.clone(),
                    });
                }
                _ => {}
            }
        }
        return (text_blocks.join("\n\n"), turn_images);
    }

    let mut prompt_buf = String::with_capacity(1024);
    for m in msgs {
        let tag = match m.role {
            CanonicalRole::User => "user",
            CanonicalRole::Assistant => "assistant",
        };
        for p in &m.parts {
            match p {
                CanonicalPart::Text(t) => {
                    prompt_buf.push_str(&format!("<{tag}>\n{t}\n</{tag}>\n"));
                }
                CanonicalPart::Reasoning(r) | CanonicalPart::SignedThinking { thinking: r, .. } => {
                    prompt_buf.push_str(&format!(
                        "<{tag}>\n<thinking>\n{r}\n</thinking>\n</{tag}>\n"
                    ));
                }
                CanonicalPart::RedactedThinking { .. } => {}
                CanonicalPart::ToolCall {
                    call_id,
                    name,
                    arguments,
                    ..
                } => {
                    let rendered_args: std::borrow::Cow<'_, str> = if (name
                        .eq_ignore_ascii_case("apply_patch")
                        || name.eq_ignore_ascii_case("patch"))
                        && arguments.len() > 1_024
                    {
                        std::borrow::Cow::Owned(format!(
                            "[completed V4A patch ({} bytes)]",
                            arguments.len()
                        ))
                    } else {
                        std::borrow::Cow::Borrowed(arguments.as_str())
                    };
                    prompt_buf.push_str(&format!(
                        "<assistant>\n<tool_call id=\"{call_id}\" name=\"{name}\">\n{rendered_args}\n</tool_call>\n</assistant>\n"
                    ));
                }
                CanonicalPart::ToolResult {
                    call_id,
                    output,
                    is_error,
                } => {
                    let effective_err =
                        *is_error || crate::tool_calls::reports_apply_patch_failure(output);
                    let compact_out = crate::tool_calls::diagnose_apply_patch_failure(output);
                    let out_ref = compact_out.as_deref().unwrap_or(output.as_str());
                    prompt_buf.push_str(&format!(
                        "<user>\n<tool_result call_id=\"{call_id}\" is_error=\"{effective_err}\">\n{out_ref}\n</tool_result>\n</user>\n"
                    ));
                }
                CanonicalPart::ImageBase64 { media_type, data } => {
                    let img_idx = turn_images.len() + 1;
                    turn_images.push(StatefulInputImage {
                        media_type: media_type.clone(),
                        data: data.clone(),
                    });
                    prompt_buf.push_str(&format!(
                        "<{tag}>[image #{img_idx}: {media_type}]</{tag}>\n"
                    ));
                }
            }
        }
    }
    (prompt_buf, turn_images)
}

fn extract_resumed_tool_outputs(
    delta_msgs: &[CanonicalMessage],
) -> (Vec<ResumedToolOutput>, Option<String>) {
    let mut outputs: Vec<ResumedToolOutput> = Vec::new();
    let mut notes: Vec<&str> = Vec::new();
    let mut trailing_images: Vec<StatefulInputImage> = Vec::new();

    for msg in delta_msgs {
        for part in &msg.parts {
            match part {
                CanonicalPart::ToolResult {
                    call_id,
                    output,
                    is_error,
                } => {
                    let effective_err =
                        *is_error || crate::tool_calls::reports_apply_patch_failure(output);
                    let compact_out = crate::tool_calls::diagnose_apply_patch_failure(output);
                    let final_out = compact_out.unwrap_or_else(|| output.clone());
                    outputs.push(ResumedToolOutput {
                        call_id: call_id.clone(),
                        output: final_out,
                        is_error: effective_err,
                        images: Vec::new(),
                    });
                }
                CanonicalPart::Text(t)
                    if msg.role == CanonicalRole::User && !t.trim().is_empty() =>
                {
                    notes.push(t.trim());
                }
                CanonicalPart::ImageBase64 { media_type, data }
                    if msg.role == CanonicalRole::User =>
                {
                    trailing_images.push(StatefulInputImage {
                        media_type: media_type.clone(),
                        data: data.clone(),
                    });
                }
                _ => {}
            }
        }
    }
    if !trailing_images.is_empty()
        && let Some(last) = outputs.last_mut()
    {
        last.images.extend(trailing_images);
    }
    let joined_note = (!notes.is_empty()).then(|| notes.join("\n\n"));
    (outputs, joined_note)
}

#[expect(
    clippy::too_many_arguments,
    reason = "stateful session driver threads checkout, cold-spawn fallback, and loopback MCP handles"
)]
async fn drive_stateful_session_step<F, Fut>(
    checkout: StatefulCheckout,
    spawn_cfg: &StdioSpawnConfig,
    dialect: StatefulDialect,
    provider_id: &str,
    model: &str,
    effort: Option<liftgate_types::canonical::ReasoningEffort>,
    system_instructions: Option<&str>,
    system_fp: u64,
    tools_fp: u64,
    dynamic_tools: &[StatefulClientToolSpec],
    custom_tool_names: &std::collections::HashSet<String>,
    conv_msgs: &[CanonicalMessage],
    full_prompt_text: &str,
    full_turn_images: &[StatefulInputImage],
    enable_native_web_search: bool,
    is_grok_native: bool,
    active_client_tools: &[CanonicalToolSpec],
    mcp_server: Option<&Arc<crate::mcp_bridge::LoopbackMcpServer>>,
    fresh_mcp_catalog: Option<McpSessionCatalog>,
    bridge_rules_for_mcp: Option<&str>,
    shared_mcp_handle: &Arc<Mutex<Option<Arc<McpSessionHandle>>>>,
    mcp_gen_tx: &watch::Sender<u64>,
    mut external_mcp_suspend: watch::Receiver<bool>,
    any_client_event_emitted: &std::sync::atomic::AtomicBool,
    st_tx: &mpsc::Sender<Result<StatefulStreamEvent, StatefulRpcError>>,
    on_tool_call: &mut F,
) -> Result<StatefulStepCompletion, StatefulRpcError>
where
    F: FnMut(String, Value) -> Fut + Send,
    Fut: std::future::Future<Output = DynamicToolDisposition> + Send,
{
    match checkout {
        StatefulCheckout::ResumedSuspended {
            mut session,
            delta_start,
        } => {
            let idle_ms =
                u64::try_from(session.last_active.elapsed().as_millis()).unwrap_or(u64::MAX);
            let delta_slice = conv_msgs.get(delta_start..).unwrap_or(&[]);
            let (tool_outputs, mut trailing_note) = extract_resumed_tool_outputs(delta_slice);

            if let Some(attached) = session
                .attached_state
                .as_mut()
                .and_then(|b| b.downcast_mut::<AttachedGrokMcpState>())
            {
                attached.handle.sync_client_tools(active_client_tools);
                match shared_mcp_handle.lock() {
                    Ok(mut g) => *g = Some(Arc::clone(&attached.handle)),
                    Err(p) => *p.into_inner() = Some(Arc::clone(&attached.handle)),
                }
                mcp_gen_tx.send_modify(|v| *v = v.wrapping_add(1));

                let parked_len = attached.parked_calls.len();
                for (idx, parked) in attached.parked_calls.drain(..).enumerate() {
                    let target_stem = normalize_tool_call_stem(&parked.call_id);
                    let matched = tool_outputs
                        .iter()
                        .find(|o| normalize_tool_call_stem(&o.call_id) == target_stem);
                    let (mut text, is_error, imgs) = match matched {
                        Some(o) => (o.output.clone(), o.is_error, o.images.as_slice()),
                        None => (
                            format!(
                                "Tool call `{}` was not executed by caller.",
                                parked.tool_name
                            ),
                            true,
                            &[][..],
                        ),
                    };
                    if idx + 1 == parked_len
                        && let Some(note) = trailing_note.take()
                    {
                        if !text.is_empty() {
                            text.push_str("\n\n");
                        }
                        text.push_str("[User follow-up]: ");
                        text.push_str(&note);
                    }
                    let mut content = Vec::with_capacity(1 + imgs.len());
                    content.push(McpContentItem::Text { text });
                    for img in imgs {
                        content.push(McpContentItem::Image {
                            data: img.data.clone(),
                            mime_type: img.media_type.clone(),
                        });
                    }
                    let _ = parked.reply_tx.send(McpToolCallReply { content, is_error });
                }
            }

            let suspended =
                std::mem::replace(&mut session.suspension, DialectTurnOutcome::CompletedIdle);
            match resume_suspended_session_step(
                &session.peer,
                &mut session.handle,
                &session.custom_tool_names,
                suspended,
                &tool_outputs,
                trailing_note.as_deref(),
                st_tx,
                &mut external_mcp_suspend,
                on_tool_call,
            )
            .await
            {
                Ok(outcome) => {
                    return Ok(StatefulStepCompletion {
                        session,
                        outcome,
                        reused: true,
                        delta_start,
                        idle_ms: Some(idle_ms),
                    });
                }
                Err(err)
                    if !any_client_event_emitted.load(Ordering::Acquire)
                        && is_retryable_dead_peer_error(&err) =>
                {
                    match shared_mcp_handle.lock() {
                        Ok(mut g) => *g = None,
                        Err(p) => *p.into_inner() = None,
                    }
                }
                Err(err) => return Err(err),
            }
        }
        StatefulCheckout::WarmIdle {
            mut session,
            delta_start,
        } => {
            let idle_ms =
                u64::try_from(session.last_active.elapsed().as_millis()).unwrap_or(u64::MAX);
            if let Some(attached) = session
                .attached_state
                .as_ref()
                .and_then(|b| b.downcast_ref::<AttachedGrokMcpState>())
            {
                attached.handle.sync_client_tools(active_client_tools);
                match shared_mcp_handle.lock() {
                    Ok(mut g) => *g = Some(Arc::clone(&attached.handle)),
                    Err(p) => *p.into_inner() = Some(Arc::clone(&attached.handle)),
                }
                mcp_gen_tx.send_modify(|v| *v = v.wrapping_add(1));
            }

            let delta_slice = conv_msgs.get(delta_start..).unwrap_or(&[]);
            let (delta_text, delta_images) = format_stateful_prompt_slice(delta_slice);
            match execute_session_turn_step(
                &session.peer,
                &mut session.handle,
                &session.custom_tool_names,
                model,
                effort,
                None,
                &delta_text,
                &delta_images,
                st_tx,
                &mut external_mcp_suspend,
                on_tool_call,
            )
            .await
            {
                Ok(outcome) => {
                    return Ok(StatefulStepCompletion {
                        session,
                        outcome,
                        reused: true,
                        delta_start,
                        idle_ms: Some(idle_ms),
                    });
                }
                Err(err)
                    if !any_client_event_emitted.load(Ordering::Acquire)
                        && is_retryable_dead_peer_error(&err) =>
                {
                    match shared_mcp_handle.lock() {
                        Ok(mut g) => *g = None,
                        Err(p) => *p.into_inner() = None,
                    }
                }
                Err(err) => return Err(err),
            }
        }
        StatefulCheckout::ColdNew => {}
    }

    let mut mcp_servers = Vec::new();
    if let (Some(mcp_srv), Some(cat)) = (mcp_server, fresh_mcp_catalog) {
        let handle = match dialect {
            StatefulDialect::GrokAcp => mcp_srv.register_session_single_underscore_safe(cat),
            StatefulDialect::CodexAppServer => mcp_srv.register_session(cat),
        };
        if let Some(rules) = bridge_rules_for_mcp {
            handle.record_bridge_rules(rules);
        }
        mcp_servers.push(handle.server_config().clone());
        match shared_mcp_handle.lock() {
            Ok(mut g) => *g = Some(handle),
            Err(p) => *p.into_inner() = Some(handle),
        }
        mcp_gen_tx.send_modify(|v| *v = v.wrapping_add(1));
    }

    let turn_input = StatefulTurnInput {
        dialect,
        model: model.to_owned(),
        effort,
        system_instructions: system_instructions.map(str::to_owned),
        prompt_text: full_prompt_text.to_owned(),
        images: full_turn_images.to_vec(),
        cwd: spawn_cfg.cwd.clone(),
        mcp_servers,
        dynamic_tools: dynamic_tools.to_vec(),
    };

    let peer = StdioRpcPeer::spawn(spawn_cfg)?;
    let codex_api_key = spawn_cfg
        .env
        .iter()
        .find_map(|(k, v)| (k == "CODEX_API_KEY").then_some(v.as_str()));
    let mut handle = start_dialect_session_with_auth(
        &peer,
        &turn_input,
        enable_native_web_search,
        is_grok_native,
        codex_api_key,
    )
    .await?;
    let outcome = execute_session_turn_step(
        &peer,
        &mut handle,
        custom_tool_names,
        model,
        effort,
        system_instructions,
        full_prompt_text,
        full_turn_images,
        st_tx,
        &mut external_mcp_suspend,
        on_tool_call,
    )
    .await?;

    let session = Box::new(PooledDialectSession::new(
        provider_id.to_owned(),
        dialect,
        peer,
        handle,
        system_fp,
        tools_fp,
        custom_tool_names.clone(),
        None,
    ));
    Ok(StatefulStepCompletion {
        session,
        outcome,
        reused: false,
        delta_start: 0,
        idle_ms: None,
    })
}
