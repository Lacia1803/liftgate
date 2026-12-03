use super::*;

/// Cumulative gateway throughput and token accounting counters.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
pub struct GatewayMetricsSummary {
    pub total_requests: u64,
    pub active_requests: usize,
    pub completed_requests: u64,
    pub failed_requests: u64,
    pub cancelled_requests: u64,
    pub openai_requests: u64,
    pub anthropic_requests: u64,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_thought_tokens: u64,
    pub total_cached_tokens: u64,
    #[serde(default)]
    pub total_cached_write_tokens: u64,
    #[serde(default)]
    pub cache_hit_rate_bps: Option<u16>,
}

/// Cumulative Elastic I/O, 0-RTT MCP resolution, `< 9.6 KB` inline budget, and tool virtualization telemetry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct ElasticIoTelemetry {
    /// MCP sessions registered in 1:1 Direct Eager passthrough (`<= 36` tools, `<= 28 KiB`, `0` hubs).
    #[serde(default)]
    pub passthrough_sessions: u64,
    /// MCP sessions registered with 3-tier `mcp_lg_ns__*` namespace hub virtualization.
    #[serde(default)]
    pub virtualized_sessions: u64,
    /// Total top-level `mcp_lg_*` client tool calls forwarded over HTTP/SSE.
    #[serde(default)]
    pub mcp_forwarded_tool_calls: u64,
    /// Forwarded calls targeting compound orchestrator / Bash-first tools (`exec`, `execute`, `eval`, `REPL`, `Bash`, `exec_command`, `shell`, `bash`).
    #[serde(default)]
    pub mcp_orchestrator_calls: u64,
    /// Completed or suspended turns that emitted at least one forwarded client tool call.
    #[serde(default)]
    pub mcp_tool_using_turns: u64,
    /// Forwarded V4A `apply_patch` / `patch` calls containing at least one file operation header.
    #[serde(default)]
    pub mcp_patch_calls: u64,
    /// Forwarded V4A patch calls coalescing `>= 2` target files in a single atomic call.
    #[serde(default)]
    pub mcp_multi_file_patch_calls: u64,
    /// Total file operation headers (`*** Add/Update/Delete File:`) across V4A patch calls.
    #[serde(default)]
    pub mcp_patch_files_total: u64,
    /// Gateway-local 0-RTT `mcp_lg_search_client_tools` lookups resolved in-memory (`< 0.1 ms`).
    #[serde(default)]
    pub mcp_zero_rtt_searches: u64,
    /// Gateway-local 0-RTT `mcp_lg_read_context_spill` slices/queries resolved in-memory.
    #[serde(default)]
    pub mcp_zero_rtt_spill_reads: u64,
    /// Gateway-local 0-RTT schema & V4A preflight self-healing rejections answered in-memory.
    #[serde(default)]
    pub mcp_zero_rtt_preflight_heals: u64,
    /// Total MCP client tool results sanitized by the gateway.
    #[serde(default)]
    pub mcp_tool_results_total: u64,
    /// MCP client tool results that exceeded `9,600 B` (`MAX_INLINE_MCP_TOOL_RESULT_WITH_SPILL_BYTES`) and spilled.
    #[serde(default)]
    pub mcp_tool_results_spilled: u64,
    /// Cumulative lossless spill files persisted to `~/.liftgate/spills` (prompts, tool results, schemas).
    #[serde(default)]
    pub context_spills_created: u64,
    /// Cumulative UTF-8 bytes persisted across lossless spill files.
    #[serde(default)]
    pub context_spills_bytes: u64,
}

pub(super) const fn default_true() -> bool {
    true
}

/// Outcome recorded by the most recent idle auto-update check or upgrade attempt for a target.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoUpdateLastOutcome {
    #[default]
    NeverChecked,
    UpToDate,
    UpdateAvailable,
    Updated,
    DeferredBusy,
    NotInstalled,
    Skipped,
    Failed,
    #[serde(other)]
    Unknown,
}

/// Per-component status entry inside [`AutoUpdateTelemetrySummary`].
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AutoUpdateTargetTelemetry {
    pub target: AutoUpdateTarget,
    pub enabled: bool,
    #[serde(default)]
    pub installed_version: Option<String>,
    #[serde(default)]
    pub binary_path: Option<String>,
    #[serde(default)]
    pub latest_seen_version: Option<String>,
    #[serde(default)]
    pub last_check_unix_ms: Option<u64>,
    #[serde(default)]
    pub last_update_unix_ms: Option<u64>,
    #[serde(default)]
    pub last_updated_from: Option<String>,
    #[serde(default)]
    pub last_updated_to: Option<String>,
    #[serde(default)]
    pub last_status: AutoUpdateLastOutcome,
    #[serde(default)]
    pub note: Option<String>,
}

/// Fleet-wide idle auto-update configuration and status published by the gateway daemon.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AutoUpdateTelemetrySummary {
    pub interval_mins: u64,
    pub idle_ready: bool,
    #[serde(default)]
    pub busy_reason: Option<String>,
    #[serde(default)]
    pub sweep_in_progress: bool,
    #[serde(default)]
    pub active_target: Option<AutoUpdateTarget>,
    #[serde(default)]
    pub targets: Vec<AutoUpdateTargetTelemetry>,
}

/// Live status of one configured upstream provider surfaced on telemetry snapshots.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct ProviderTelemetrySummary {
    pub id: String,
    pub display_name: String,
    pub driver: ProviderDriverKind,
    pub family: ProviderFamily,
    pub wire_protocol: UpstreamWireProtocol,
    pub tool_wire_mode: ToolWireMode,
    pub enabled: bool,
    pub active: bool,
    /// Whether the provider can serve a request right now (see [`ProviderReadiness`]).
    #[serde(default)]
    pub status: ProviderReadiness,
    pub auth_configured: bool,
    pub auth_source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    pub default_model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fast_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_model: Option<String>,
    pub spill_enabled: bool,
    /// Opaque value that changes whenever a setting deciding which account the provider signs
    /// in to changes (driver, command, arguments, auth source, endpoint). Keyed per gateway
    /// process, so it reveals none of them; absent on gateways older than 0.3.3.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_revision: Option<String>,
    #[serde(default)]
    pub is_builtin: bool,
    #[serde(default)]
    pub isolated_state: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_dir: Option<String>,
}

/// Request-time readiness of a configured provider, shared by `lg provider`, `lg top` and the dashboard.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderReadiness {
    /// Enabled and holding (or not needing) credentials.
    #[default]
    Ready,
    /// Enabled, but the configured API key source resolves to nothing.
    MissingCredentials,
    /// Explicitly disabled; requests routed to it are rejected.
    Disabled,
    /// A status this build does not know (newer gateway).
    #[serde(other)]
    Unknown,
}

impl ProviderReadiness {
    /// Derives readiness from the enabled flag and credential resolution.
    #[must_use]
    pub const fn derive(enabled: bool, auth_configured: bool) -> Self {
        match (enabled, auth_configured) {
            (false, _) => Self::Disabled,
            (true, false) => Self::MissingCredentials,
            (true, true) => Self::Ready,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::MissingCredentials => "missing_credentials",
            Self::Disabled => "disabled",
            Self::Unknown => "unknown",
        }
    }

    #[must_use]
    pub const fn is_ready(self) -> bool {
        matches!(self, Self::Ready)
    }
}

/// Top-level observability payload served over `GET /api/telemetry/snapshot` and SSE.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct GatewayTelemetrySnapshot {
    pub generated_at_unix_ms: u64,
    pub gateway_version: Cow<'static, str>,
    #[serde(default = "default_provider_id_string")]
    pub active_provider: String,
    #[serde(default)]
    pub optimization_mode: OptimizationMode,
    #[serde(default)]
    pub optimization_policy: OptimizationPolicy,
    #[serde(default)]
    pub providers: Vec<ProviderTelemetrySummary>,
    /// Configured model orchestration routes (`routes.json`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<crate::route::RouteConfig>,
    /// Active passive cooldowns on route members.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub route_cooldowns: Vec<crate::route::RouteCooldownSnapshot>,
    /// Recent route fallback events (newest first, bounded).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub route_fallbacks: Vec<crate::route::RouteFallbackEvent>,
    #[serde(default)]
    pub vision_offload_enabled: bool,
    #[serde(default = "default_true")]
    pub mcp_tool_bridge_enabled: bool,
    pub acp_process: AcpProcessTelemetry,
    pub session_pool: SessionPoolTelemetry,
    pub metrics: GatewayMetricsSummary,
    #[serde(default)]
    pub elastic_io: ElasticIoTelemetry,
    #[serde(default)]
    pub cache_telemetry: CacheTelemetrySummary,
    #[serde(default)]
    pub tool_call_telemetry: ToolCallTelemetrySummary,
    #[serde(default)]
    pub context_capture: ContextCaptureSummary,
    /// Recorded token usage and its cost.
    #[serde(default)]
    pub usage: UsageSummary,
    /// Fleet idle auto-update configuration and latest check/update status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_update: Option<AutoUpdateTelemetrySummary>,
    pub active_tasks: Vec<TaskSnapshot>,
    pub recent_tasks: Vec<TaskSnapshot>,
    pub available_models: Vec<AvailableModel>,
}
