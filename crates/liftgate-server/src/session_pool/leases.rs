use super::*;

/// Post-turn session state committed back to `SessionPool` when an interactive turn completes.
pub struct CommittedSessionTurn {
    pub post_turn_hash: ConversationHash,
    pub alt_post_turn_hash: Option<ConversationHash>,
    pub post_turn_dialogue_hash: ConversationHash,
    pub declared_tools: Vec<CanonicalToolSpec>,
    pub last_context_used: u64,
    pub turn_prompt_tokens: u64,
    pub turn_cached_read_tokens: u64,
    pub message_count: usize,
    pub last_response_id: Option<String>,
    pub accumulated_messages: Vec<CanonicalMessage>,
    pub accumulated_developer_slots: Vec<ProtocolDeveloperSlot>,
}

/// RAII guard that notifies any waiting follow-up request as soon as a soft-cancelled warm
/// session finishes draining and checks back into `SessionPool`.
pub struct PendingCheckinGuard {
    pub(super) id: u64,
    pub(super) pool: Arc<SessionPool>,
}

impl Drop for PendingCheckinGuard {
    fn drop(&mut self) {
        {
            let mut guard = match self.pool.inner.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard
                .pending_checkins
                .retain(|(entry_id, _)| *entry_id != self.id);
        }
        self.pool.bump_lifecycle_seq();
    }
}

/// RAII guard for a warm session checked out of `idle_sessions` before it transitions into an
/// active turn lease ([`SessionLeaseGuard`]).
///
/// If dropped before [`Self::into_lease_guard`] (for example on admission rejection, prompt
/// validation failure, early `?`, or caller future cancellation), restores the untouched warm
/// session back to `idle_sessions` (or aborts it if the idle pool has since exceeded capacity).
pub struct IdleCheckoutGuard<B: AcpBackend> {
    pub(super) entry: Option<IdleSessionEntry>,
    pub(super) pool: Arc<SessionPool>,
    pub(super) backend: Arc<B>,
    pub(super) agy_backends: Option<Arc<AgyBackendPool<B>>>,
}

impl<B: AcpBackend> IdleCheckoutGuard<B> {
    #[must_use]
    pub(super) fn new(entry: IdleSessionEntry, pool: Arc<SessionPool>, backend: Arc<B>) -> Self {
        Self {
            entry: Some(entry),
            pool,
            backend,
            agy_backends: None,
        }
    }

    #[must_use]
    pub fn with_agy_backends(mut self, agy_backends: Option<Arc<AgyBackendPool<B>>>) -> Self {
        self.agy_backends = agy_backends;
        self
    }

    /// Wraps a gracefully unwound suspended MCP session as an [`IdleCheckoutGuard`] so standard
    /// warm continuation / model-switch / `/compact` paths reuse the live ACP worker seamlessly.
    #[must_use]
    pub fn from_unwound(entry: IdleSessionEntry, pool: Arc<SessionPool>, backend: Arc<B>) -> Self {
        pool.record_unwound_session_reused();
        Self::new(entry, pool, backend)
    }

    #[must_use]
    pub fn entry(&self) -> &IdleSessionEntry {
        self.entry
            .as_ref()
            .expect("IdleCheckoutGuard entry invariant: populated until into_lease_guard or drop")
    }

    /// Disarms idle-restore-on-drop and promotes this checked-out session into an active
    /// [`SessionLeaseGuard`], returning any previously accumulated messages and protocol
    /// developer-slot metadata by value.
    #[must_use]
    pub fn into_lease_guard(
        mut self,
        new_message_count: usize,
    ) -> (
        SessionLeaseGuard<B>,
        Vec<CanonicalMessage>,
        Vec<ProtocolDeveloperSlot>,
    ) {
        let mut entry = self
            .entry
            .take()
            .expect("IdleCheckoutGuard entry invariant: populated until into_lease_guard or drop");
        let accumulated = std::mem::take(&mut entry.accumulated_messages);
        let accumulated_slots = std::mem::take(&mut entry.accumulated_developer_slots);
        let lease = SessionLeaseGuard::from_cached(
            &entry,
            new_message_count,
            Arc::clone(&self.pool),
            Arc::clone(&self.backend),
        )
        .with_agy_backends(self.agy_backends.take());
        (lease, accumulated, accumulated_slots)
    }
}

impl<B: AcpBackend> Drop for IdleCheckoutGuard<B> {
    fn drop(&mut self) {
        if let Some(entry) = self.entry.take() {
            self.pool
                .restore_idle_on_reject(entry, &*self.backend, self.agy_backends.as_deref());
        }
    }
}

/// Cancel-safe RAII checkout guard for a parked [`SuspendedMcpEntry`].
///
/// Dropping without calling `promote_for_mcp_continuation` or `take_for_unwind`
/// restores the untouched suspended entry back into `SessionPool`.
pub struct SuspendedCheckoutGuard<B: AcpBackend> {
    pub(super) entry: Option<SuspendedMcpEntry>,
    pub(super) pool: Arc<SessionPool>,
    pub(super) backend: Arc<B>,
    pub(super) agy_backends: Option<Arc<AgyBackendPool<B>>>,
}

impl<B: AcpBackend> SuspendedCheckoutGuard<B> {
    #[must_use]
    pub(super) fn new(entry: SuspendedMcpEntry, pool: Arc<SessionPool>, backend: Arc<B>) -> Self {
        Self {
            entry: Some(entry),
            pool,
            backend,
            agy_backends: None,
        }
    }

    #[must_use]
    pub fn with_agy_backends(mut self, agy_backends: Option<Arc<AgyBackendPool<B>>>) -> Self {
        self.agy_backends = agy_backends;
        self
    }

    #[must_use]
    pub fn entry(&self) -> &SuspendedMcpEntry {
        self.entry.as_ref().expect(
            "SuspendedCheckoutGuard entry invariant: populated until promote, unwind, or drop",
        )
    }

    /// Promotes this parked session into an active [`SessionLeaseGuard`] for native MCP
    /// tool-result continuation inside the same running `session/prompt`.
    #[must_use]
    pub(crate) fn promote_for_mcp_continuation(
        mut self,
        new_message_count: usize,
    ) -> (PromotedMcpSession, SessionLeaseGuard<B>) {
        let mut entry = self.entry.take().expect(
            "SuspendedCheckoutGuard entry invariant: populated until promote, unwind, or drop",
        );
        self.pool.record_mcp_continuation();
        let now_ms = unix_timestamp_ms();
        let idle_ms = now_ms.saturating_sub(entry.last_active_unix_ms);
        let next_turn = entry.turn_count.saturating_add(1);
        self.pool.register_lease(
            &entry.session_id,
            ActiveLeaseMeta {
                provider_id: entry.provider_id.clone(),
                model_id: entry.model_id.clone(),
                in_flight_hashes: Vec::new(),
                turn_count: next_turn,
                message_count: new_message_count,
                last_context_used: entry.last_context_used,
                total_prompt_tokens: entry.total_prompt_tokens,
                total_cached_read_tokens: entry.total_cached_read_tokens,
                created_at_unix_ms: entry.created_at_unix_ms,
                last_active_unix_ms: now_ms,
                last_response_id: entry.last_response_id.clone(),
                mcp_summary: Some(
                    entry
                        .mcp_handle
                        .telemetry_summary(entry.declared_tools.len()),
                ),
                mcp_handle: Some(Arc::clone(&entry.mcp_handle)),
            },
            false,
        );
        let lease = SessionLeaseGuard {
            session_id: entry.session_id,
            provider_id: entry.provider_id,
            tool_nonce: entry.tool_nonce,
            model_id: entry.model_id,
            mcp_handle: Some(entry.mcp_handle),
            declared_tools: entry.declared_tools.clone(),
            last_context_used: entry.last_context_used,
            total_prompt_tokens: entry.total_prompt_tokens,
            total_cached_read_tokens: entry.total_cached_read_tokens,
            turn_count: next_turn,
            idle_before_checkout_ms: Some(idle_ms),
            created_at_unix_ms: entry.created_at_unix_ms,
            pool: Arc::clone(&self.pool),
            backend: Arc::clone(&self.backend),
            agy_backends: self.agy_backends.take(),
            armed: true,
        };
        let promoted = PromotedMcpSession {
            cmd_tx: entry.cmd_tx,
            pending_calls: entry.pending_calls,
            declared_tools: entry.declared_tools,
            accumulated_messages: std::mem::take(&mut entry.accumulated_messages),
            accumulated_developer_slots: std::mem::take(&mut entry.accumulated_developer_slots),
            last_context_used: entry.last_context_used,
            post_turn_hash: entry.post_turn_hash,
        };
        (promoted, lease)
    }

    /// Takes ownership of the [`SuspendedMcpEntry`] without restoring on drop so the caller can
    /// unwind its `session/prompt` via `session/cancel` and transition to warm continuation.
    #[must_use]
    pub fn take_for_unwind(mut self) -> SuspendedMcpEntry {
        self.entry.take().expect(
            "SuspendedCheckoutGuard entry invariant: populated until promote, unwind, or drop",
        )
    }
}

impl<B: AcpBackend> Drop for SuspendedCheckoutGuard<B> {
    fn drop(&mut self) {
        if let Some(entry) = self.entry.take() {
            self.pool
                .park_suspended(entry, &*self.backend, self.agy_backends.as_deref());
        }
    }
}

/// Non-generic RAII transfer token used to pass an active lease across `McpDriverCommand`
/// without making `SessionPool` generic over `B: AcpBackend`.
pub(crate) struct RawSessionLease {
    pub(super) session_id: SessionId,
    pub(super) provider_id: String,
    pub(super) tool_nonce: Arc<str>,
    pub(super) model_id: ModelId,
    pub(super) mcp_handle: Option<Arc<McpSessionHandle>>,
    pub(super) declared_tools: Vec<CanonicalToolSpec>,
    pub(super) last_context_used: u64,
    pub(super) total_prompt_tokens: u64,
    pub(super) total_cached_read_tokens: u64,
    pub(super) turn_count: u64,
    idle_before_checkout_ms: Option<u64>,
    pub(super) created_at_unix_ms: u64,
    pub(super) pool: Arc<SessionPool>,
    armed: bool,
}

impl Drop for RawSessionLease {
    fn drop(&mut self) {
        if self.armed {
            self.pool.unregister_aborted_lease(&self.session_id);
        }
    }
}

/// RAII lease guard for an active ACP session turn.
///
/// Created *before* awaiting prompt execution. If dropped without calling `commit`
/// (e.g. HTTP client disconnect, timeout, or early `?`), synchronously triggers
/// `session/cancel` + `session/close` on the backend and removes the active lease.
pub struct SessionLeaseGuard<B: AcpBackend> {
    pub(super) session_id: SessionId,
    pub(super) provider_id: String,
    pub(super) tool_nonce: Arc<str>,
    pub(super) model_id: ModelId,
    pub(super) mcp_handle: Option<Arc<McpSessionHandle>>,
    pub(super) declared_tools: Vec<CanonicalToolSpec>,
    pub(super) last_context_used: u64,
    pub(super) total_prompt_tokens: u64,
    pub(super) total_cached_read_tokens: u64,
    pub(super) turn_count: u64,
    idle_before_checkout_ms: Option<u64>,
    pub(super) created_at_unix_ms: u64,
    pub(super) pool: Arc<SessionPool>,
    pub(super) backend: Arc<B>,
    pub(super) agy_backends: Option<Arc<AgyBackendPool<B>>>,
    armed: bool,
}

impl<B: AcpBackend> SessionLeaseGuard<B> {
    #[must_use]
    #[expect(
        clippy::too_many_arguments,
        reason = "fresh lease constructor initializes all session invariant fields"
    )]
    pub fn new_fresh(
        session_id: SessionId,
        provider_id: String,
        tool_nonce: Arc<str>,
        model_id: ModelId,
        declared_tools: Vec<CanonicalToolSpec>,
        initial_message_count: usize,
        pool: Arc<SessionPool>,
        backend: Arc<B>,
    ) -> Self {
        let now_ms = unix_timestamp_ms();
        pool.register_lease(
            &session_id,
            ActiveLeaseMeta {
                provider_id: provider_id.clone(),
                model_id: model_id.clone(),
                in_flight_hashes: Vec::new(),
                turn_count: 1,
                message_count: initial_message_count,
                last_context_used: 0,
                total_prompt_tokens: 0,
                total_cached_read_tokens: 0,
                created_at_unix_ms: now_ms,
                last_active_unix_ms: now_ms,
                last_response_id: None,
                mcp_summary: None,
                mcp_handle: None,
            },
            true,
        );
        Self {
            session_id,
            provider_id,
            tool_nonce,
            model_id,
            mcp_handle: None,
            declared_tools,
            last_context_used: 0,
            total_prompt_tokens: 0,
            total_cached_read_tokens: 0,
            turn_count: 1,
            idle_before_checkout_ms: None,
            created_at_unix_ms: now_ms,
            pool,
            backend,
            agy_backends: None,
            armed: true,
        }
    }

    #[must_use]
    pub fn with_agy_backends(mut self, agy_backends: Option<Arc<AgyBackendPool<B>>>) -> Self {
        self.agy_backends = agy_backends;
        self
    }

    #[must_use]
    pub(crate) fn agy_backends_clone(&self) -> Option<Arc<AgyBackendPool<B>>> {
        self.agy_backends.clone()
    }

    #[must_use]
    pub fn with_mcp_handle(mut self, mcp_handle: Option<Arc<McpSessionHandle>>) -> Self {
        let summary = mcp_handle
            .as_ref()
            .map(|h| h.telemetry_summary(self.declared_tools.len()));
        self.pool
            .update_lease_mcp(&self.session_id, summary, mcp_handle.clone());
        self.mcp_handle = mcp_handle;
        self
    }

    #[must_use]
    pub fn from_cached(
        cached: &IdleSessionEntry,
        new_message_count: usize,
        pool: Arc<SessionPool>,
        backend: Arc<B>,
    ) -> Self {
        let now_ms = unix_timestamp_ms();
        let idle_ms = now_ms.saturating_sub(cached.last_active_unix_ms);
        let next_turn = cached.turn_count.saturating_add(1);
        pool.register_lease(
            &cached.session_id,
            ActiveLeaseMeta {
                provider_id: cached.provider_id.clone(),
                model_id: cached.model_id.clone(),
                in_flight_hashes: Vec::new(),
                turn_count: next_turn,
                message_count: new_message_count,
                last_context_used: cached.last_context_used,
                total_prompt_tokens: cached.total_prompt_tokens,
                total_cached_read_tokens: cached.total_cached_read_tokens,
                created_at_unix_ms: cached.created_at_unix_ms,
                last_active_unix_ms: now_ms,
                last_response_id: cached.last_response_id.clone(),
                mcp_summary: cached
                    .mcp_handle
                    .as_ref()
                    .map(|h| h.telemetry_summary(cached.declared_tools.len())),
                mcp_handle: cached.mcp_handle.clone(),
            },
            false,
        );
        Self {
            session_id: cached.session_id.clone(),
            provider_id: cached.provider_id.clone(),
            tool_nonce: Arc::clone(&cached.tool_nonce),
            model_id: cached.model_id.clone(),
            mcp_handle: cached.mcp_handle.clone(),
            declared_tools: cached.declared_tools.clone(),
            last_context_used: cached.last_context_used,
            total_prompt_tokens: cached.total_prompt_tokens,
            total_cached_read_tokens: cached.total_cached_read_tokens,
            turn_count: next_turn,
            idle_before_checkout_ms: Some(idle_ms),
            created_at_unix_ms: cached.created_at_unix_ms,
            pool,
            backend,
            agy_backends: None,
            armed: true,
        }
    }

    #[must_use]
    pub(crate) fn into_raw_parts(mut self) -> RawSessionLease {
        self.armed = false;
        RawSessionLease {
            session_id: self.session_id.clone(),
            provider_id: self.provider_id.clone(),
            tool_nonce: Arc::clone(&self.tool_nonce),
            model_id: self.model_id.clone(),
            mcp_handle: self.mcp_handle.take(),
            declared_tools: std::mem::take(&mut self.declared_tools),
            last_context_used: self.last_context_used,
            total_prompt_tokens: self.total_prompt_tokens,
            total_cached_read_tokens: self.total_cached_read_tokens,
            turn_count: self.turn_count,
            idle_before_checkout_ms: self.idle_before_checkout_ms,
            created_at_unix_ms: self.created_at_unix_ms,
            pool: Arc::clone(&self.pool),
            armed: true,
        }
    }

    #[must_use]
    pub(crate) fn from_raw_parts(mut raw: RawSessionLease, backend: Arc<B>) -> Self {
        raw.armed = false;
        Self {
            session_id: raw.session_id.clone(),
            provider_id: raw.provider_id.clone(),
            tool_nonce: Arc::clone(&raw.tool_nonce),
            model_id: raw.model_id.clone(),
            mcp_handle: raw.mcp_handle.take(),
            declared_tools: std::mem::take(&mut raw.declared_tools),
            last_context_used: raw.last_context_used,
            total_prompt_tokens: raw.total_prompt_tokens,
            total_cached_read_tokens: raw.total_cached_read_tokens,
            turn_count: raw.turn_count,
            idle_before_checkout_ms: raw.idle_before_checkout_ms,
            created_at_unix_ms: raw.created_at_unix_ms,
            pool: Arc::clone(&raw.pool),
            backend,
            agy_backends: None,
            armed: true,
        }
    }

    #[must_use]
    pub const fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    #[must_use]
    pub fn provider_id(&self) -> &str {
        &self.provider_id
    }

    #[must_use]
    pub fn tool_nonce(&self) -> &str {
        &self.tool_nonce
    }

    #[must_use]
    pub const fn model_id(&self) -> &ModelId {
        &self.model_id
    }

    #[must_use]
    pub const fn mcp_handle(&self) -> Option<&Arc<McpSessionHandle>> {
        self.mcp_handle.as_ref()
    }

    #[must_use]
    pub fn declared_tools(&self) -> &[CanonicalToolSpec] {
        &self.declared_tools
    }

    #[must_use]
    pub const fn last_context_used(&self) -> u64 {
        self.last_context_used
    }

    #[must_use]
    pub const fn turn_count(&self) -> u64 {
        self.turn_count
    }

    #[must_use]
    pub const fn idle_before_checkout_ms(&self) -> Option<u64> {
        self.idle_before_checkout_ms
    }

    #[must_use]
    pub(crate) const fn pool(&self) -> &Arc<SessionPool> {
        &self.pool
    }

    pub fn set_model_id(&mut self, model_id: ModelId) {
        self.pool.update_lease_model(&self.session_id, &model_id);
        self.model_id = model_id;
    }

    pub fn refresh_mcp_summary(&self, declared_tools_len: usize) {
        if let Some(ref handle) = self.mcp_handle {
            self.pool.update_lease_mcp_summary(
                &self.session_id,
                Some(handle.telemetry_summary(declared_tools_len)),
            );
        }
    }

    /// Reconciles prior step estimates in a multi-step MCP cascade with authoritative cumulative tokens.
    pub fn reconcile_prior_cascade_tokens(
        &mut self,
        accounted_prior_prompt: u64,
        accounted_prior_cached_read: u64,
    ) {
        self.total_prompt_tokens = self
            .total_prompt_tokens
            .saturating_sub(accounted_prior_prompt);
        self.total_cached_read_tokens = self
            .total_cached_read_tokens
            .saturating_sub(accounted_prior_cached_read);
    }

    #[must_use]
    pub fn register_pending_checkin(&self, hashes: Vec<ConversationHash>) -> PendingCheckinGuard {
        self.pool.register_pending_checkin(hashes)
    }

    /// Disarms abort-on-drop and parks this active session into `SessionPool` while its
    /// `session/prompt` remains suspended inside a loopback MCP `tools/call`.
    pub(crate) fn suspend_on_mcp(mut self, suspended: SuspendedMcpTurn) {
        self.armed = false;
        let now_ms = unix_timestamp_ms();
        let entry = SuspendedMcpEntry {
            session_id: self.session_id.clone(),
            provider_id: self.provider_id.clone(),
            tool_nonce: Arc::clone(&self.tool_nonce),
            model_id: self.model_id.clone(),
            mcp_handle: suspended.mcp_handle,
            pending_calls: suspended.pending_calls,
            cmd_tx: suspended.cmd_tx,
            post_turn_hash: suspended.post_turn_hash,
            post_turn_dialogue_hash: suspended.post_turn_dialogue_hash,
            pre_step_hash: suspended.pre_step_hash,
            pre_step_dialogue_hash: suspended.pre_step_dialogue_hash,
            alt_pre_user_hash: suspended.alt_pre_user_hash,
            declared_tools: suspended.declared_tools,
            last_context_used: suspended.last_context_used,
            total_prompt_tokens: self
                .total_prompt_tokens
                .saturating_add(suspended.step_prompt_tokens),
            total_cached_read_tokens: self
                .total_cached_read_tokens
                .saturating_add(suspended.step_cached_read_tokens),
            last_response_id: suspended.last_response_id,
            accumulated_messages: suspended.accumulated_messages,
            accumulated_developer_slots: suspended.accumulated_developer_slots,
            message_count: suspended.message_count,
            pre_step_message_count: suspended.pre_step_message_count,
            turn_count: self.turn_count,
            created_at_unix_ms: self.created_at_unix_ms,
            last_active_unix_ms: now_ms,
            retained_bytes: 0,
        };
        self.pool
            .park_suspended(entry, &*self.backend, self.agy_backends.as_deref());
    }

    /// Disarms abort-on-drop and returns the healthy session to `pool` for future turns.
    pub fn commit(mut self, committed: CommittedSessionTurn) {
        self.armed = false;
        let now_ms = unix_timestamp_ms();
        let entry = IdleSessionEntry {
            session_id: self.session_id.clone(),
            provider_id: self.provider_id.clone(),
            tool_nonce: Arc::clone(&self.tool_nonce),
            model_id: self.model_id.clone(),
            mcp_handle: self.mcp_handle.take(),
            post_turn_hash: committed.post_turn_hash,
            alt_post_turn_hash: committed.alt_post_turn_hash,
            post_turn_dialogue_hash: committed.post_turn_dialogue_hash,
            declared_tools: committed.declared_tools,
            last_context_used: committed.last_context_used,
            total_prompt_tokens: self
                .total_prompt_tokens
                .saturating_add(committed.turn_prompt_tokens),
            total_cached_read_tokens: self
                .total_cached_read_tokens
                .saturating_add(committed.turn_cached_read_tokens),
            last_response_id: committed.last_response_id,
            accumulated_messages: committed.accumulated_messages,
            accumulated_developer_slots: committed.accumulated_developer_slots,
            message_count: committed.message_count,
            turn_count: self.turn_count,
            created_at_unix_ms: self.created_at_unix_ms,
            last_active_unix_ms: now_ms,
            retained_bytes: 0,
        };
        self.pool
            .checkin(entry, &*self.backend, self.agy_backends.as_deref());
    }

    pub fn set_in_flight_hashes(&self, hashes: Vec<ConversationHash>) {
        self.pool
            .set_lease_in_flight_hashes(&self.session_id, hashes);
    }

    /// Disarms abort-on-drop and closes a one-shot auxiliary/classifier session immediately so
    /// ephemeral background calls do not occupy idle session slots or worker processes.
    pub fn finish_ephemeral(mut self) {
        self.armed = false;
        self.pool.unregister_aborted_lease(&self.session_id);
        self.backend.abort_session_nonblocking(&self.session_id);
    }
}

impl<B: AcpBackend> Drop for SessionLeaseGuard<B> {
    fn drop(&mut self) {
        if self.armed {
            self.pool.unregister_aborted_lease(&self.session_id);
            self.backend.abort_session_nonblocking(&self.session_id);
        }
    }
}
