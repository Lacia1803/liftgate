use liftgate_acp_banners::is_malformed_function_call_banner;
use std::collections::{HashMap, HashSet};
use std::sync::{
    Arc, OnceLock, Weak,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use liftgate_types::{
    acp::{AcpPromptBlock, AcpUsage, PromptTurnResult, SessionUpdatePayload},
    canonical::{
        AuxiliaryTaskKind, CanonicalMessage, CanonicalPart, CanonicalRole, CanonicalToolKind,
        CanonicalToolSpec, NormalizedTurnRequest, ReasoningEffort,
    },
    config::{AcpModeId, GatewayLimits, ModelId},
    error::format_error_chain,
    harness_prompt::detect_harness_by_tools,
    model::{resolve_model_id, select_fastest_gemini_model},
    parser::{IncrementalToolParser, ParsedStreamItem, ParsedToolCall},
    provider::OptimizationPolicy,
    session_key::{
        ConversationHash, MAX_ACP_PROMPT_TEXT_BYTES, McpBridgePromptSpec, WebToolBridgeConfig,
        build_acp_prompt_plan_with_options, build_client_tools_delta_xml_with_spill,
        build_compaction_directive_xml_with_spill,
        build_mcp_virtualized_tools_delta_xml_with_spill,
        build_session_system_append_for_mcp_with_spill_sink,
        build_session_system_append_with_spill_sink, compute_routing_plan,
        format_conversation_hash_hex, hash_conversation_state, hash_conversation_with_reply,
        hash_dialogue_state, hash_dialogue_with_reply, is_code_mode_orchestrator_tool,
        scrub_terminal_control_noise, strip_billing_noise, truncate_head_tail_lines_with_spill,
    },
    telemetry::{
        LowCacheRoutingStrategy, TaskProtocol, ToolCallErrorKind, ToolCallRoute, ToolCallStatus,
    },
};
use serde::Deserialize;
use serde_json::value::RawValue;
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{Instant, timeout, timeout_at},
};
use tokio_util::sync::{CancellationToken, DropGuard};
use uuid::Uuid;

use crate::{
    acp_client::AcpBackend,
    error::{AcpError, GatewayError},
    mcp_bridge::{
        ACP_MCP_TOOL_PREFIX, CALL_CLIENT_TOOL_MCP_NAME, IncomingMcpToolCall, LocalReplyKind,
        LoopbackMcpServer, McpContentItem, McpSessionHandle, McpToolCallReply,
        NAMESPACE_HUB_MCP_PREFIX, ProtocolHint, READ_CONTEXT_SPILL_MCP_NAME, ResolvedMcpIncoming,
        SEARCH_CLIENT_TOOLS_MCP_NAME, detect_harness, strip_call_prefix,
    },
    session_pool::{
        CommittedSessionTurn, IdleCheckoutGuard, IdleSessionEntry, McpDriverCommand,
        McpResumedStepInput, PendingMcpCallInfo, PromotedMcpSession, SessionLeaseGuard,
        SessionPool, SuspendedCheckoutGuard, SuspendedMcpTurn,
    },
    spill_store::SpillStore,
    telemetry::{
        ActiveTaskGuard, GENERIC_HARNESS_PROFILE, TelemetryHub, TurnCompletionDiagnostics,
        unix_timestamp_ms,
    },
    tool_calls::{
        ToolCallOutcome, ToolCallStart, patch_was_repaired, script_language, trailing_tool_results,
    },
    web_fetch::WebFetchOutcome,
};

static PROCESS_TOOL_NONCE: OnceLock<Arc<str>> = OnceLock::new();

/// Process-wide stable XML tool-call nonce so `<api_gateway_bridge_rules>` remains 100%
/// byte-identical across sessions (preserving Gemini KV prefix cache hits) while remaining
/// unpredictable across gateway restarts.
fn gateway_process_tool_nonce() -> Arc<str> {
    Arc::clone(PROCESS_TOOL_NONCE.get_or_init(|| {
        let s = generate_short_nonce();
        Arc::from(s.as_str())
    }))
}

/// Normalized streaming event emitted during an ACP prompt turn.
#[derive(Clone, Debug)]
pub enum TurnEvent {
    ThoughtDelta(String),
    ThoughtSignature(String),
    RedactedThinking(String),
    WebSearch {
        call_id: String,
        status: String,
        query: Option<String>,
    },
    WebFetchStart {
        call_id: String,
        url: String,
        pattern: Option<String>,
    },
    WebFetchComplete {
        call_id: String,
        pattern: Option<String>,
        outcome: WebFetchOutcome,
    },
    CommentaryBoundary,
    /// The answer text is complete; web activity that follows was reported about it after the
    /// fact (Gemini grounding metadata), so it must not turn the answer into commentary.
    AnswerComplete,
    TextDelta(String),
    ClientToolCallStart {
        call_id: String,
        name: String,
        is_custom: bool,
    },
    ClientToolCallDelta {
        call_id: String,
        delta: String,
    },
    ClientToolCall {
        call_id: String,
        name: String,
        arguments: String,
        is_custom: bool,
    },
    Completed {
        usage: AcpUsage,
        stop_reason: String,
    },
    Failed(Arc<AcpError>),
}

/// Active turn stream handle; dropping it before completion cancels the turn immediately.
pub struct ActiveTurnStream {
    pub resolved_model: ModelId,
    pub response_id: String,
    pub rx: mpsc::Receiver<TurnEvent>,
    _cancel_guard: DropGuard,
    _worker: JoinHandle<()>,
}

impl ActiveTurnStream {
    /// Constructs an [`ActiveTurnStream`] from a custom provider worker task.
    #[must_use]
    pub(crate) fn from_parts(
        resolved_model: ModelId,
        response_id: String,
        rx: mpsc::Receiver<TurnEvent>,
        cancel_guard: DropGuard,
        worker: JoinHandle<()>,
    ) -> Self {
        Self {
            resolved_model,
            response_id,
            rx,
            _cancel_guard: cancel_guard,
            _worker: worker,
        }
    }
}

impl Drop for ActiveTurnStream {
    fn drop(&mut self) {
        // `_cancel_guard` drops immediately after this hook, signalling `CancellationToken`
        // so `run_turn_pipeline` can soft-cancel & recycle the live ACP session (`session/cancel`
        // without `session/close`) instead of destroying warm context on steering interrupts.
    }
}

type BoxedPromptFuture = std::pin::Pin<
    Box<
        dyn std::future::Future<
                Output = Result<Result<PromptTurnResult, AcpError>, tokio::time::error::Elapsed>,
            > + Send,
    >,
>;

/// Lightweight routing & payload metadata retained across a turn so low-cache-hit diagnostics
/// can inspect exact hashes, idle duration, and ACP payloads with zero cloning on cache hits.
pub(crate) struct TurnRoutingMetadata {
    routing_strategy: LowCacheRoutingStrategy,
    delta_start_index: usize,
    session_turn_index: u64,
    session_idle_ms: Option<u64>,
    previous_session_context_tokens: u64,
    model_switched: bool,
    previous_model: Option<String>,
    prefix_hash_hex: Option<String>,
    base_state_hash_hex: String,
    acp_system_append: Option<String>,
    tools_delta_xml: Option<String>,
    distill_harness: Option<liftgate_types::harness_prompt::DetectedHarness>,
}

/// Shared gateway runtime configuration.
#[derive(Clone, Debug)]
pub struct GatewayRuntimeConfig {
    pub title_model_file: Option<std::path::PathBuf>,
    pub spill_dir: Option<std::path::PathBuf>,
    pub settings_path: Option<std::path::PathBuf>,
    pub default_model: ModelId,
    pub acp_mode: AcpModeId,
    pub api_key: Option<Arc<str>>,
    pub limits: GatewayLimits,
    /// Live runtime toggle for `>=300k`-token ephemeral vision sub-session offload (`false` by default).
    pub vision_offload: Arc<AtomicBool>,
    /// Live runtime toggle for Hybrid Loopback MCP Tool Bridge (`true` by default).
    pub mcp_tool_bridge: Arc<AtomicBool>,
    /// Dedicated loopback-only (`127.0.0.1:0`) HTTP MCP server for native ACP tool suspension.
    pub mcp_server: Option<Arc<LoopbackMcpServer>>,
    /// Empty, isolated working directory for stateful provider children (`codex app-server`,
    /// `grok`), the same one `agy acp` sessions use; `None` falls back to the system temp dir.
    /// Never the gateway's own working directory, which may be a user's project.
    pub isolated_session_cwd: Option<std::path::PathBuf>,
}

/// Prepares an ACP session (reusing a matching multi-turn session when available, or creating
/// a new isolated one) and starts streaming `TurnEvent`s.
pub async fn execute_normalized_turn<B: AcpBackend>(
    backend: Arc<B>,
    pool: Arc<SessionPool>,
    telemetry: &Arc<TelemetryHub>,
    cfg: &GatewayRuntimeConfig,
    protocol: TaskProtocol,
    req: NormalizedTurnRequest,
    response_id: String,
) -> Result<ActiveTurnStream, GatewayError> {
    execute_normalized_turn_with_provider(
        backend,
        None,
        pool,
        telemetry,
        cfg,
        "agy".to_owned(),
        liftgate_types::provider::ProviderRouteSource::Default,
        liftgate_types::provider::OptimizationPolicy::optimized(),
        protocol,
        req,
        response_id,
    )
    .await
}

pub use liftgate_acp_banners::{
    AcpBannerFilter, UpstreamBannerSignal, classify_upstream_error_text,
};

#[cfg(test)]
mod tests;

mod cold_session;
use cold_session::ColdSessionPlan;
mod checkout;
pub use checkout::*;

mod vision;
pub use vision::*;

mod stream_state;
use stream_state::*;

mod pipeline;
use pipeline::*;

mod updates;
use updates::*;

mod tool_events;
use tool_events::*;

mod mcp_resume;
use mcp_resume::*;

mod mcp_replies;
use mcp_replies::*;

mod mcp_driver;
use mcp_driver::run_mcp_session_driver;

mod mcp_completion;
use mcp_completion::{CascadeUsage, McpStep, PromptCompletion};

mod mcp_dispatch;
use mcp_dispatch::McpRejections;

#[must_use]
pub fn generate_short_nonce() -> String {
    let simple = Uuid::new_v4().simple().to_string();
    simple.get(..12).unwrap_or(&simple).to_owned()
}
