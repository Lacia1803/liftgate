//! Bounded warm session pool for non-`agy` stateful stdio dialects (`codex app-server` & `grok-acp`).
//!
//! Preserves live child OS processes, native `threadId` / `sessionId` KV caches, and in-flight
//! suspended tool-call continuations (`item/tool/call` and loopback MCP) across HTTP turns.

use std::any::Any;
use std::collections::{HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

use liftgate_types::canonical::{CanonicalMessage, CanonicalPart, CanonicalRole};

use crate::adapters::{
    DialectSessionHandle, DialectTurnOutcome, StatefulClientToolSpec, StatefulDialect,
    normalize_tool_call_stem,
};
use crate::stdio_rpc::StdioRpcPeer;

/// Default cap on resident non-`agy` stateful child processes across providers.
pub const DEFAULT_MAX_POOLED_STATEFUL_SESSIONS: usize = 16;
/// Default idle TTL (`45 minutes`) before an untouched stateful session is reaped.
pub const DEFAULT_STATEFUL_IDLE_TTL: Duration = Duration::from_secs(45 * 60);

static NEXT_POOL_SLOT_ID: AtomicU64 = AtomicU64::new(1);

/// Live session checked out from or parked in [`StatefulSessionPool`].
pub struct PooledDialectSession {
    pub slot_id: u64,
    pub session_label: String,
    pub provider_id: String,
    pub dialect: StatefulDialect,
    pub peer: StdioRpcPeer,
    pub handle: DialectSessionHandle,
    pub system_fingerprint: u64,
    pub tools_fingerprint: u64,
    pub custom_tool_names: HashSet<String>,
    pub conversation_len: usize,
    pub conversation_hash: u64,
    pub turn_count: u64,
    pub last_response_id: Option<String>,
    pub pending_tool_call_ids: Vec<String>,
    pub suspension: DialectTurnOutcome,
    /// Opaque carrier allowing `liftgate-server` to keep `Arc<McpSessionHandle>` and parked
    /// loopback MCP `oneshot::Sender`s alive across turns without crate-cycle coupling.
    pub attached_state: Option<Box<dyn Any + Send + Sync>>,
    pub created_at: Instant,
    pub last_active: Instant,
}

impl PooledDialectSession {
    /// Constructs a newly initialized pooled session wrapper before running its first turn.
    #[must_use]
    #[expect(
        clippy::too_many_arguments,
        reason = "session constructor initializes all invariant fields once"
    )]
    pub fn new(
        provider_id: String,
        dialect: StatefulDialect,
        peer: StdioRpcPeer,
        handle: DialectSessionHandle,
        system_fingerprint: u64,
        tools_fingerprint: u64,
        custom_tool_names: HashSet<String>,
        attached_state: Option<Box<dyn Any + Send + Sync>>,
    ) -> Self {
        let slot_id = NEXT_POOL_SLOT_ID.fetch_add(1, Ordering::Relaxed);
        let dialect_tag = match dialect {
            StatefulDialect::CodexAppServer => "codex",
            StatefulDialect::GrokAcp => "grok-acp",
        };
        let session_label = format!(
            "{dialect_tag}:{provider_id}:{}:#{slot_id}",
            handle.remote_id()
        );
        let now = Instant::now();
        Self {
            slot_id,
            session_label,
            provider_id,
            dialect,
            peer,
            handle,
            system_fingerprint,
            tools_fingerprint,
            custom_tool_names,
            conversation_len: 0,
            conversation_hash: 0,
            turn_count: 0,
            last_response_id: None,
            pending_tool_call_ids: Vec::new(),
            suspension: DialectTurnOutcome::CompletedIdle,
            attached_state,
            created_at: now,
            last_active: now,
        }
    }

    #[must_use]
    pub const fn is_suspended(&self) -> bool {
        !matches!(self.suspension, DialectTurnOutcome::CompletedIdle)
    }
}

/// Result of matching an incoming conversation turn against [`StatefulSessionPool`].
pub enum StatefulCheckout {
    /// Resumes an in-flight turn paused on `item/tool/call` or loopback MCP tool execution.
    ResumedSuspended {
        session: Box<PooledDialectSession>,
        delta_start: usize,
    },
    /// Reuses an idle warm session at a turn boundary, sending only new messages from `delta_start`.
    WarmIdle {
        session: Box<PooledDialectSession>,
        delta_start: usize,
    },
    /// No matching warm session exists; caller should spawn and initialize a new session.
    ColdNew,
}

#[derive(Default)]
struct PoolInner {
    entries: VecDeque<Box<PooledDialectSession>>,
}

/// Bounded LRU session pool for `codex app-server` and `grok-acp` child processes.
#[derive(Clone)]
pub struct StatefulSessionPool {
    inner: Arc<Mutex<PoolInner>>,
    max_sessions: usize,
    idle_ttl: Duration,
}

impl std::fmt::Debug for StatefulSessionPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let len = match self.inner.lock() {
            Ok(g) => g.entries.len(),
            Err(p) => p.into_inner().entries.len(),
        };
        f.debug_struct("StatefulSessionPool")
            .field("cached_sessions", &len)
            .field("max_sessions", &self.max_sessions)
            .finish()
    }
}

impl Default for StatefulSessionPool {
    fn default() -> Self {
        Self::new(
            DEFAULT_MAX_POOLED_STATEFUL_SESSIONS,
            DEFAULT_STATEFUL_IDLE_TTL,
        )
    }
}

impl StatefulSessionPool {
    #[must_use]
    pub fn new(max_sessions: usize, idle_ttl: Duration) -> Self {
        Self {
            inner: Arc::new(Mutex::new(PoolInner::default())),
            max_sessions: max_sessions.max(1),
            idle_ttl,
        }
    }

    /// Checks out either a suspended tool-continuation session or an idle prefix-matched warm session.
    #[must_use]
    pub fn checkout(
        &self,
        provider_id: &str,
        dialect: StatefulDialect,
        previous_response_id: Option<&str>,
        conv_msgs: &[CanonicalMessage],
        system_fingerprint: u64,
        tools_fingerprint: u64,
    ) -> StatefulCheckout {
        let now = Instant::now();
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };

        guard.entries.retain(|entry| {
            !entry.peer.is_closed()
                && now.saturating_duration_since(entry.last_active) <= self.idle_ttl
        });

        // 1. Priority match: suspended session awaiting tool results for its open turn.
        if let Some(idx) = guard.entries.iter().rposition(|entry| {
            entry.provider_id == provider_id
                && entry.dialect == dialect
                && entry.is_suspended()
                && entry.system_fingerprint == system_fingerprint
                && matches_suspended_entry(entry, previous_response_id, conv_msgs)
        }) && let Some(session) = guard.entries.remove(idx)
        {
            let delta_start = session.conversation_len.min(conv_msgs.len());
            return StatefulCheckout::ResumedSuspended {
                session,
                delta_start,
            };
        }

        // 2. Prefix match: warm idle session at a completed turn boundary.
        if let Some(idx) = guard.entries.iter().rposition(|entry| {
            entry.provider_id == provider_id
                && entry.dialect == dialect
                && !entry.is_suspended()
                && entry.system_fingerprint == system_fingerprint
                && entry.tools_fingerprint == tools_fingerprint
                && matches_idle_prefix(entry, previous_response_id, conv_msgs)
        }) && let Some(session) = guard.entries.remove(idx)
        {
            let delta_start = session.conversation_len;
            return StatefulCheckout::WarmIdle {
                session,
                delta_start,
            };
        }

        StatefulCheckout::ColdNew
    }

    /// Parks a live session back into the bounded LRU pool after a completed or suspended step.
    pub fn checkin(&self, mut session: Box<PooledDialectSession>) {
        if session.peer.is_closed() {
            return;
        }
        session.last_active = Instant::now();
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard.entries.retain(|entry| {
            !entry.peer.is_closed()
                && session
                    .last_active
                    .saturating_duration_since(entry.last_active)
                    <= self.idle_ttl
        });
        while guard.entries.len() >= self.max_sessions {
            if let Some(idle_pos) = guard.entries.iter().position(|e| !e.is_suspended()) {
                guard.entries.remove(idle_pos);
            } else {
                guard.entries.pop_front();
            }
        }
        guard.entries.push_back(session);
    }

    /// Evicts all pooled sessions belonging to `provider_id`, returning the number removed.
    pub fn evict_provider(&self, provider_id: &str) -> usize {
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let before = guard.entries.len();
        guard
            .entries
            .retain(|entry| entry.provider_id != provider_id);
        before.saturating_sub(guard.entries.len())
    }

    /// Evicts all pooled sessions across every provider, returning the number removed.
    pub fn evict_all(&self) -> usize {
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let count = guard.entries.len();
        guard.entries.clear();
        count
    }
}

fn matches_suspended_entry(
    entry: &PooledDialectSession,
    previous_response_id: Option<&str>,
    conv_msgs: &[CanonicalMessage],
) -> bool {
    if entry.pending_tool_call_ids.is_empty() || conv_msgs.len() <= entry.conversation_len {
        return false;
    }
    let delta_slice = conv_msgs.get(entry.conversation_len..).unwrap_or(&[]);
    let supplied_results: Vec<&str> = delta_slice
        .iter()
        .flat_map(|m| m.parts.iter())
        .filter_map(|p| match p {
            CanonicalPart::ToolResult { call_id, .. } => Some(normalize_tool_call_stem(call_id)),
            _ => None,
        })
        .collect();
    if supplied_results.is_empty() {
        return false;
    }
    let all_pending_present = entry
        .pending_tool_call_ids
        .iter()
        .all(|cid| supplied_results.contains(&normalize_tool_call_stem(cid)));
    if !all_pending_present {
        return false;
    }
    if let Some(prev_id) = previous_response_id {
        return entry.last_response_id.as_deref() == Some(prev_id);
    }
    let prefix_slice = conv_msgs.get(..entry.conversation_len).unwrap_or(&[]);
    hash_conversation_prefix(prefix_slice) == entry.conversation_hash
}

fn matches_idle_prefix(
    entry: &PooledDialectSession,
    previous_response_id: Option<&str>,
    conv_msgs: &[CanonicalMessage],
) -> bool {
    if entry.conversation_len == 0 || conv_msgs.len() <= entry.conversation_len {
        return false;
    }
    if let Some(prev_id) = previous_response_id
        && entry.last_response_id.as_deref() == Some(prev_id)
    {
        return true;
    }
    let Some(prefix) = conv_msgs.get(..entry.conversation_len) else {
        return false;
    };
    hash_conversation_prefix(prefix) == entry.conversation_hash
}

/// Computes a stable 64-bit fingerprint for normalized conversation prefix matching.
#[must_use]
pub fn hash_conversation_prefix(messages: &[CanonicalMessage]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    messages.len().hash(&mut hasher);
    for msg in messages {
        match msg.role {
            CanonicalRole::User => 1u8.hash(&mut hasher),
            CanonicalRole::Assistant => 2u8.hash(&mut hasher),
        }
        for part in &msg.parts {
            match part {
                CanonicalPart::Text(t) => {
                    let stable = liftgate_types::session_key::strip_unstable_harness_noise(t);
                    10u8.hash(&mut hasher);
                    stable.trim().hash(&mut hasher);
                }
                CanonicalPart::ImageBase64 { media_type, data } => {
                    11u8.hash(&mut hasher);
                    media_type.hash(&mut hasher);
                    data.len().hash(&mut hasher);
                }
                CanonicalPart::ToolCall {
                    call_id,
                    name,
                    arguments: _,
                    is_custom: _,
                } => {
                    12u8.hash(&mut hasher);
                    normalize_tool_call_stem(call_id).hash(&mut hasher);
                    name.hash(&mut hasher);
                }
                CanonicalPart::ToolResult {
                    call_id,
                    output,
                    is_error,
                } => {
                    13u8.hash(&mut hasher);
                    normalize_tool_call_stem(call_id).hash(&mut hasher);
                    output.len().hash(&mut hasher);
                    is_error.hash(&mut hasher);
                }
                CanonicalPart::Reasoning(_)
                | CanonicalPart::SignedThinking { .. }
                | CanonicalPart::RedactedThinking { .. } => {}
            }
        }
    }
    hasher.finish()
}

/// Computes a stable 64-bit fingerprint for system instructions.
#[must_use]
pub fn hash_system_instructions(sys: Option<&str>, hosted_web: bool) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    // CLI web access is set when starting the thread, not on individual prompts. An
    // otherwise identical prompt must not reuse a process with a different permission.
    hosted_web.hash(&mut hasher);
    if let Some(s) = sys {
        let stable = liftgate_types::session_key::strip_unstable_harness_noise(s);
        stable.trim().hash(&mut hasher);
    }
    hasher.finish()
}

/// Computes a stable 64-bit fingerprint for declared client tool schemas.
#[must_use]
pub fn hash_tool_specs(tools: &[StatefulClientToolSpec], mcp_count: usize) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    mcp_count.hash(&mut hasher);
    tools.len().hash(&mut hasher);
    for t in tools {
        t.name.hash(&mut hasher);
        t.is_custom_freeform.hash(&mut hasher);
    }
    hasher.finish()
}
