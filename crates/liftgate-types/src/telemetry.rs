use std::borrow::Cow;

use serde::{Deserialize, Serialize};

use crate::acp::{AcpUsage, AvailableModel};
use crate::canonical::{AuxiliaryTaskKind, ReasoningEffort};
use crate::config::AutoUpdateTarget;
use crate::pricing::UsageSummary;
use crate::provider::{
    OptimizationMode, OptimizationPolicy, ProviderDriverKind, ProviderFamily, ProviderId,
    ProviderRouteSource, ToolWireMode, UpstreamWireProtocol,
};

fn default_provider_id_string() -> String {
    ProviderId::AGY.to_owned()
}

/// Single bounded stderr diagnostic line captured from `agy acp`.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct StderrLogEntry {
    pub timestamp_unix_ms: u64,
    pub line: String,
}

/// Real-time health and transport statistics of the supervised `agy acp` master process.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AcpProcessTelemetry {
    pub connected: bool,
    pub pid: Option<u32>,
    pub binary_path: String,
    pub session_cwd: String,
    pub os: Cow<'static, str>,
    pub arch: Cow<'static, str>,
    pub supervision_strategy: Cow<'static, str>,
    pub protocol_version: u32,
    pub agent_name: Option<String>,
    pub agent_version: Option<String>,
    pub started_at_unix_ms: u64,
    pub uptime_secs: u64,
    pub default_model: String,
    pub acp_mode: String,
    pub rpc_requests_sent: u64,
    pub rpc_responses_received: u64,
    pub rpc_notifications_received: u64,
    pub rpc_pending_in_flight: usize,
    pub active_prompt_streams: usize,
    pub recent_stderr: Vec<StderrLogEntry>,
    #[serde(default)]
    pub agy_proxy: Option<String>,
    #[serde(default)]
    pub auto_update_enabled: bool,
    #[serde(default)]
    pub latest_known_version: Option<String>,
    #[serde(default)]
    pub last_update_check_unix_ms: Option<u64>,
    #[serde(default)]
    pub last_auto_update_unix_ms: Option<u64>,
    #[serde(default)]
    pub last_auto_updated_from: Option<String>,
    #[serde(default)]
    pub auto_update_note: Option<String>,
}

/// Current lifecycle state of a tracked ACP session worker (`--process-per-session`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionSlotState {
    Running,
    Suspended,
    Idle,
}

/// Empirical upstream prompt-cache warmth tier derived from elapsed idle time since a session's
/// last completed turn (`<60s`: ~98.6% hit, `60s..300s`: cooling ~65-84% hit, `>=300s`: cold).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptCacheWarmth {
    /// Session currently has an in-flight turn leased.
    Active,
    /// Idle `< 60s` (~98.6% upstream KV cache retention).
    Hot,
    /// Idle `60s .. 300s` (cooling; ~65%–84% upstream KV cache retention).
    Warm,
    /// Idle `>= 300s` (upstream KV cache likely expired; stdio session still avoids cold replay).
    #[default]
    Cold,
    #[serde(other)]
    Unknown,
}

impl PromptCacheWarmth {
    pub const HOT_IDLE_THRESHOLD_MS: u64 = 60_000;
    pub const WARM_IDLE_THRESHOLD_MS: u64 = 300_000;

    /// Classifies upstream KV-cache warmth from session slot state and timestamps.
    #[must_use]
    pub const fn classify(
        state: SessionSlotState,
        last_active_unix_ms: u64,
        now_unix_ms: u64,
    ) -> Self {
        match state {
            SessionSlotState::Running => Self::Active,
            SessionSlotState::Suspended | SessionSlotState::Idle => {
                let idle_ms = now_unix_ms.saturating_sub(last_active_unix_ms);
                if idle_ms < Self::HOT_IDLE_THRESHOLD_MS {
                    Self::Hot
                } else if idle_ms < Self::WARM_IDLE_THRESHOLD_MS {
                    Self::Warm
                } else {
                    Self::Cold
                }
            }
        }
    }
}

/// Per-session loopback MCP virtualization & Elastic I/O orchestration summary.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct SessionMcpSummary {
    /// Detected harness tool profile (`"codex"`, `"claude-code"`, `"opencode"`, `"omp"`, `"generic"`).
    #[serde(default)]
    pub harness_profile: String,
    /// Active orchestration mode (`"codex_exec"`, `"claude_repl"`, `"claude_bash_first"`,
    /// `"opencode_execute_full"`, `"opencode_execute"`, `"omp_eval"`, `"direct"`).
    #[serde(default)]
    pub orchestrator_mode: String,
    /// `true` when all eligible caller tools fit in 1:1 Direct Eager passthrough (`0` namespace hubs).
    #[serde(default)]
    pub is_passthrough: bool,
    /// Total tools declared by the caller on the session's latest turn.
    #[serde(default)]
    pub declared_tools: usize,
    /// Total Eager MCP tools exposed on `lg` `tools/list` (`<= 40` budget).
    #[serde(default)]
    pub eager_tools: usize,
    /// Number of `mcp_lg_ns__*` namespace hubs mounted (`0` when `is_passthrough`).
    #[serde(default)]
    pub virtualized_hubs: usize,
    /// Estimated serialized wire schema bytes on `lg` `tools/list` (`<= 34 KiB` budget, `< 55 KiB` upstream cliff).
    #[serde(default)]
    pub wire_bytes: usize,
}

/// Metadata summary for a single active or cached ACP session worker.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SessionSummary {
    pub session_id: String,
    #[serde(default = "default_provider_id_string")]
    pub provider_id: String,
    pub model_id: String,
    pub state: SessionSlotState,
    #[serde(default)]
    pub cache_warmth: PromptCacheWarmth,
    pub turn_count: u64,
    pub message_count: usize,
    #[serde(default)]
    pub last_context_tokens: u64,
    #[serde(default)]
    pub total_prompt_tokens: u64,
    #[serde(default)]
    pub total_cached_read_tokens: u64,
    #[serde(default)]
    pub cache_hit_rate_bps: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<SessionMcpSummary>,
    pub created_at_unix_ms: u64,
    pub last_active_unix_ms: u64,
    pub last_response_id: Option<String>,
}

/// Real-time utilization and reuse statistics of the bounded LRU `SessionPool`.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SessionPoolTelemetry {
    pub active_leased_sessions: usize,
    #[serde(default)]
    pub suspended_mcp_sessions: usize,
    pub idle_cached_sessions: usize,
    pub max_idle_sessions: usize,
    pub stored_responses: usize,
    pub max_stored_responses: usize,
    pub total_sessions_created: u64,
    pub total_sessions_reused: u64,
    #[serde(default)]
    pub mcp_continuations: u64,
    pub total_sessions_closed_or_evicted: u64,
    pub sessions: Vec<SessionSummary>,
}

/// API surface through which a gateway task arrived.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskProtocol {
    OpenaiResponses,
    AnthropicMessages,
}

/// Fine-grained execution phase of an active or finished gateway turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskPhase {
    InitializingSession,
    Thinking,
    SearchingWeb,
    FetchingWeb,
    StreamingText,
    CallingClientTool,
    Completed,
    Failed,
    Cancelled,
}

/// Live or historical snapshot of a single API request turn.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TaskSnapshot {
    pub task_id: String,
    #[serde(default = "default_provider_id_string")]
    pub provider_id: String,
    /// Which routing rule chose `provider_id`; absent for turns that failed before routing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<ProviderRouteSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub optimization_mode: Option<OptimizationMode>,
    pub protocol: TaskProtocol,
    pub stream: bool,
    pub requested_model: String,
    pub resolved_model: String,
    pub session_id: Option<String>,
    pub session_reused: bool,
    /// Harness profile (`codex`, `claude-code`, `opencode`, `omp`, `generic`) attributed once the
    /// turn binds a session; `None` while initializing or on gateways that predate attribution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auxiliary_task: Option<AuxiliaryTaskKind>,
    pub phase: TaskPhase,
    pub started_at_unix_ms: u64,
    pub finished_at_unix_ms: Option<u64>,
    pub elapsed_ms: u64,
    #[serde(default)]
    pub ttft_ms: Option<u64>,
    pub thought_chars: usize,
    pub output_chars: usize,
    pub client_tool_calls: Vec<String>,
    pub native_web_searches: usize,
    #[serde(default)]
    pub native_web_fetches: usize,
    #[serde(default)]
    pub vision_offloaded_images: usize,
    #[serde(default)]
    pub zero_rtt_mcp_ops: usize,
    #[serde(default)]
    pub spilled_tool_results: usize,
    pub prompt_preview: String,
    pub output_preview: String,
    pub stop_reason: Option<String>,
    pub error_message: Option<String>,
    pub usage: Option<AcpUsage>,
    #[serde(default)]
    pub cache_hit_rate_bps: Option<u16>,
    /// Cost of `usage` in USD at the model's price, `None` while unknown or unpriced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}

#[cfg(test)]
mod tests;

mod cache;
pub use cache::*;

mod gateway;
pub use gateway::*;

mod tools;
pub use tools::*;

mod context;
pub use context::*;
