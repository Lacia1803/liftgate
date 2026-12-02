use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use liftgate_types::{
    acp::{AcpUsage, compute_cache_hit_bps},
    canonical::{CanonicalMessage, CanonicalToolSpec, ProtocolDeveloperSlot},
    config::{GatewayLimits, ModelId, SessionId},
    openai::ResponseObject,
    session_key::ConversationHash,
    telemetry::{
        PromptCacheWarmth, SessionMcpSummary, SessionPoolTelemetry, SessionSlotState,
        SessionSummary,
    },
};
use tokio::sync::{oneshot, watch};

use crate::{
    acp_client::AcpBackend,
    agy_instances::AgyBackendPool,
    codex_rollover::RolloverLedger,
    mcp_bridge::{McpSessionHandle, McpToolCallReply},
    telemetry::unix_timestamp_ms,
};

const MAX_IDLE_RETAINED_CAP_BYTES: usize = 192 * 1024 * 1024;
const MAX_STORED_RESPONSES_CAP_BYTES: usize = 64 * 1024 * 1024;

/// Default maximum idle age (`45 minutes`) before an untouched `--process-per-session` ACP
/// worker is closed by the background reaper to reclaim resident child memory once upstream
/// prompt caches have long expired.
pub const DEFAULT_MAX_IDLE_SESSION_AGE_MS: u64 = 45 * 60 * 1_000;

/// Cached metadata for an idle ACP session awaiting a multi-turn continuation.
#[derive(Clone, Debug)]
pub struct IdleSessionEntry {
    pub session_id: SessionId,
    pub provider_id: String,
    pub tool_nonce: Arc<str>,
    pub model_id: ModelId,
    pub mcp_handle: Option<Arc<McpSessionHandle>>,
    pub post_turn_hash: ConversationHash,
    pub alt_post_turn_hash: Option<ConversationHash>,
    pub post_turn_dialogue_hash: ConversationHash,
    pub declared_tools: Vec<CanonicalToolSpec>,
    pub last_context_used: u64,
    pub total_prompt_tokens: u64,
    pub total_cached_read_tokens: u64,
    pub last_response_id: Option<String>,
    pub accumulated_messages: Vec<CanonicalMessage>,
    pub accumulated_developer_slots: Vec<ProtocolDeveloperSlot>,
    pub message_count: usize,
    pub turn_count: u64,
    pub created_at_unix_ms: u64,
    pub last_active_unix_ms: u64,
    pub(crate) retained_bytes: usize,
}

impl IdleSessionEntry {
    /// Estimates total heap + structural bytes retained while cached in `SessionPool`.
    #[must_use]
    pub fn estimated_retained_bytes(&self) -> usize {
        let tool_bytes = self.declared_tools.iter().fold(0usize, |acc, t| {
            acc.saturating_add(t.estimated_heap_bytes())
        });
        let msg_bytes = self.accumulated_messages.iter().fold(0usize, |acc, m| {
            acc.saturating_add(m.estimated_heap_bytes())
        });
        let slot_bytes = self
            .accumulated_developer_slots
            .iter()
            .fold(0usize, |acc, s| {
                acc.saturating_add(s.estimated_heap_bytes())
            });
        let mcp_bytes = self
            .mcp_handle
            .as_deref()
            .map_or(0, McpSessionHandle::estimated_retained_bytes);

        std::mem::size_of::<Self>()
            .saturating_add(self.session_id.as_str().len())
            .saturating_add(self.provider_id.len())
            .saturating_add(self.tool_nonce.len())
            .saturating_add(self.model_id.as_str().len())
            .saturating_add(self.last_response_id.as_deref().map_or(0, str::len))
            .saturating_add(tool_bytes)
            .saturating_add(msg_bytes)
            .saturating_add(slot_bytes)
            .saturating_add(mcp_bytes)
    }
}

/// Metadata for a single pending client tool call parked inside a suspended MCP `session/prompt`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingMcpCallInfo {
    /// Unprefixed call suffix matched against `call_<suffix>` or `toolu_<suffix>`.
    pub nonce_suffix: String,
    /// Canonical `call_<suffix>` identifier recorded in `CanonicalPart::ToolCall`.
    pub call_id: String,
    /// Caller-declared tool name (e.g. `"exec"`, `"wait"`, `"Bash"`).
    pub client_name: String,
}

/// Resumed HTTP step input handed from `execute_normalized_turn` into the parked MCP session driver.
pub(crate) struct McpResumedStepInput {
    pub protocol: liftgate_types::telemetry::TaskProtocol,
    pub raw_lease: RawSessionLease,
    pub task_guard: crate::telemetry::ActiveTaskGuard,
    pub req: liftgate_types::canonical::NormalizedTurnRequest,
    pub web_cfg: liftgate_types::session_key::WebToolBridgeConfig,
    pub full_messages: Vec<CanonicalMessage>,
    pub route_meta: crate::turn_runner::TurnRoutingMetadata,
    pub outbound_diag_blocks: Arc<[liftgate_types::acp::AcpPromptBlock]>,
    pub response_id: String,
    pub tool_replies: Vec<(String, McpToolCallReply)>,
    pub vision_offload_usage: AcpUsage,
    pub events_tx: tokio::sync::mpsc::Sender<crate::turn_runner::TurnEvent>,
    pub step_cancel: tokio_util::sync::CancellationToken,
    pub spill_store: Option<crate::spill_store::SpillStore>,
    pub optimization: liftgate_types::provider::OptimizationPolicy,
    pub retire_after_turn: bool,
    pub deadline: tokio::time::Instant,
    pub timeout_secs: u64,
}

/// Outcome delivered when a parked `McpSessionDriver` finishes unwinding via `session/cancel`.
pub(crate) type McpUnwindOutcome = Result<(u64, AcpUsage, Arc<McpSessionHandle>), ()>;

/// Control message sent to a parked `McpSessionDriver` waiting for client tool execution.
pub(crate) enum McpDriverCommand {
    ResumeStep(Box<McpResumedStepInput>),
    CancelForUnwind {
        done_tx: oneshot::Sender<McpUnwindOutcome>,
    },
}

/// Parked ACP session whose `session/prompt` is actively suspended inside a loopback MCP `tools/call`.
pub struct SuspendedMcpEntry {
    pub session_id: SessionId,
    pub provider_id: String,
    pub tool_nonce: Arc<str>,
    pub model_id: ModelId,
    pub mcp_handle: Arc<McpSessionHandle>,
    pub pending_calls: Vec<PendingMcpCallInfo>,
    pub(crate) cmd_tx: oneshot::Sender<McpDriverCommand>,
    pub post_turn_hash: ConversationHash,
    pub post_turn_dialogue_hash: ConversationHash,
    pub pre_step_hash: ConversationHash,
    pub pre_step_dialogue_hash: ConversationHash,
    pub alt_pre_user_hash: Option<ConversationHash>,
    pub declared_tools: Vec<CanonicalToolSpec>,
    pub last_context_used: u64,
    pub total_prompt_tokens: u64,
    pub total_cached_read_tokens: u64,
    pub last_response_id: Option<String>,
    pub accumulated_messages: Vec<CanonicalMessage>,
    pub accumulated_developer_slots: Vec<ProtocolDeveloperSlot>,
    pub message_count: usize,
    pub pre_step_message_count: usize,
    pub turn_count: u64,
    pub created_at_unix_ms: u64,
    pub last_active_unix_ms: u64,
    retained_bytes: usize,
}

impl std::fmt::Debug for SuspendedMcpEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SuspendedMcpEntry")
            .field("session_id", &self.session_id)
            .field("model_id", &self.model_id)
            .field("pending_calls", &self.pending_calls)
            .field("turn_count", &self.turn_count)
            .finish_non_exhaustive()
    }
}

impl SuspendedMcpEntry {
    #[must_use]
    pub fn estimated_retained_bytes(&self) -> usize {
        let tool_bytes = self.declared_tools.iter().fold(0usize, |acc, t| {
            acc.saturating_add(t.estimated_heap_bytes())
        });
        let msg_bytes = self.accumulated_messages.iter().fold(0usize, |acc, m| {
            acc.saturating_add(m.estimated_heap_bytes())
        });
        let slot_bytes = self
            .accumulated_developer_slots
            .iter()
            .fold(0usize, |acc, s| {
                acc.saturating_add(s.estimated_heap_bytes())
            });
        let pending_bytes = self.pending_calls.iter().fold(0usize, |acc, p| {
            acc.saturating_add(p.nonce_suffix.len() + p.call_id.len() + p.client_name.len())
        });

        std::mem::size_of::<Self>()
            .saturating_add(self.session_id.as_str().len())
            .saturating_add(self.provider_id.len())
            .saturating_add(self.tool_nonce.len())
            .saturating_add(self.model_id.as_str().len())
            .saturating_add(self.last_response_id.as_deref().map_or(0, str::len))
            .saturating_add(tool_bytes)
            .saturating_add(msg_bytes)
            .saturating_add(slot_bytes)
            .saturating_add(pending_bytes)
            .saturating_add(self.mcp_handle.estimated_retained_bytes())
    }
}

/// State extracted when promoting a [`SuspendedCheckoutGuard`] into a live continuation step.
pub(crate) struct PromotedMcpSession {
    pub cmd_tx: oneshot::Sender<McpDriverCommand>,
    pub pending_calls: Vec<PendingMcpCallInfo>,
    pub declared_tools: Vec<CanonicalToolSpec>,
    pub accumulated_messages: Vec<CanonicalMessage>,
    pub accumulated_developer_slots: Vec<ProtocolDeveloperSlot>,
    pub last_context_used: u64,
    pub post_turn_hash: ConversationHash,
}

/// Payload passed to [`SessionLeaseGuard::suspend_on_mcp`] when parking an active step on MCP.
pub(crate) struct SuspendedMcpTurn {
    pub mcp_handle: Arc<McpSessionHandle>,
    pub pending_calls: Vec<PendingMcpCallInfo>,
    pub cmd_tx: oneshot::Sender<McpDriverCommand>,
    pub post_turn_hash: ConversationHash,
    pub post_turn_dialogue_hash: ConversationHash,
    pub pre_step_hash: ConversationHash,
    pub pre_step_dialogue_hash: ConversationHash,
    pub alt_pre_user_hash: Option<ConversationHash>,
    pub declared_tools: Vec<CanonicalToolSpec>,
    pub last_context_used: u64,
    pub step_prompt_tokens: u64,
    pub step_cached_read_tokens: u64,
    pub message_count: usize,
    pub pre_step_message_count: usize,
    pub last_response_id: Option<String>,
    pub accumulated_messages: Vec<CanonicalMessage>,
    pub accumulated_developer_slots: Vec<ProtocolDeveloperSlot>,
}

#[derive(Clone, Debug)]
struct ActiveLeaseMeta {
    provider_id: String,
    model_id: ModelId,
    in_flight_hashes: Vec<ConversationHash>,
    turn_count: u64,
    message_count: usize,
    last_context_used: u64,
    total_prompt_tokens: u64,
    total_cached_read_tokens: u64,
    created_at_unix_ms: u64,
    last_active_unix_ms: u64,
    last_response_id: Option<String>,
    mcp_summary: Option<SessionMcpSummary>,
    mcp_handle: Option<Arc<McpSessionHandle>>,
}

struct StoredResponseEntry {
    id: String,
    retained_bytes: usize,
    raw_json: Bytes,
}

/// Bounded LRU pool of idle ACP sessions, active leases, and recent OpenAI `ResponseObject` records.
pub struct SessionPool {
    limits: GatewayLimits,
    max_idle_retained_bytes: usize,
    max_stored_response_bytes: usize,
    lifecycle_seq: watch::Sender<u64>,
    inner: Mutex<PoolInner>,
    codex_rollovers: RolloverLedger,
}

struct PoolInner {
    active_leases: BTreeMap<String, ActiveLeaseMeta>,
    suspended_sessions: VecDeque<SuspendedMcpEntry>,
    idle_sessions: VecDeque<IdleSessionEntry>,
    pending_checkins: Vec<(u64, Vec<ConversationHash>)>,
    next_pending_id: u64,
    retained_idle_bytes: usize,
    stored_responses: VecDeque<StoredResponseEntry>,
    retained_response_bytes: usize,
    mcp_continuations: u64,
    total_sessions_created: u64,
    total_sessions_reused: u64,
    total_sessions_closed_or_evicted: u64,
    last_activity_unix_ms: u64,
}

impl PoolInner {
    fn purge_closed_suspended(&mut self) {
        let mut kept = VecDeque::with_capacity(self.suspended_sessions.len());
        while let Some(entry) = self.suspended_sessions.pop_front() {
            if entry.cmd_tx.is_closed() {
                self.retained_idle_bytes = self
                    .retained_idle_bytes
                    .saturating_sub(entry.retained_bytes);
                self.total_sessions_closed_or_evicted += 1;
            } else {
                kept.push_back(entry);
            }
        }
        self.suspended_sessions = kept;
    }

    fn cached_slot_count(&self) -> usize {
        self.idle_sessions
            .len()
            .saturating_add(self.suspended_sessions.len())
    }

    fn evict_oldest_cached_slot(&mut self) -> Option<(String, SessionId)> {
        let evict_idle = match (self.idle_sessions.front(), self.suspended_sessions.front()) {
            (Some(idle), Some(susp)) => idle.last_active_unix_ms <= susp.last_active_unix_ms,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => return None,
        };
        if evict_idle {
            let old = self.idle_sessions.pop_front()?;
            self.retained_idle_bytes = self.retained_idle_bytes.saturating_sub(old.retained_bytes);
            self.total_sessions_closed_or_evicted += 1;
            Some((old.provider_id, old.session_id))
        } else {
            let old = self.suspended_sessions.pop_front()?;
            self.retained_idle_bytes = self.retained_idle_bytes.saturating_sub(old.retained_bytes);
            self.total_sessions_closed_or_evicted += 1;
            Some((old.provider_id, old.session_id))
        }
    }
}

mod pool;

mod leases;
pub use leases::*;
