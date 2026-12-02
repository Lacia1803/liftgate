use super::*;

impl SessionPool {
    #[must_use]
    pub fn new(limits: GatewayLimits) -> Self {
        let max_body = limits.max_body_bytes().get();
        let max_idle_retained_bytes = max_body
            .saturating_mul(6)
            .min(MAX_IDLE_RETAINED_CAP_BYTES)
            .max(max_body);
        let max_stored_response_bytes = max_body
            .saturating_mul(2)
            .min(MAX_STORED_RESPONSES_CAP_BYTES)
            .max(max_body);
        let (lifecycle_seq, _) = watch::channel(0u64);

        Self {
            limits,
            max_idle_retained_bytes,
            max_stored_response_bytes,
            lifecycle_seq,
            inner: Mutex::new(PoolInner {
                active_leases: BTreeMap::new(),
                suspended_sessions: VecDeque::with_capacity(limits.max_idle_sessions().get()),
                idle_sessions: VecDeque::with_capacity(limits.max_idle_sessions().get()),
                pending_checkins: Vec::new(),
                next_pending_id: 1,
                retained_idle_bytes: 0,
                stored_responses: VecDeque::with_capacity(limits.max_stored_responses().get()),
                retained_response_bytes: 0,
                mcp_continuations: 0,
                total_sessions_created: 0,
                total_sessions_reused: 0,
                total_sessions_closed_or_evicted: 0,
                last_activity_unix_ms: unix_timestamp_ms(),
            }),
            codex_rollovers: RolloverLedger::default(),
        }
    }

    /// Requests that recently got a context-overflow rollover (see `codex_rollover`).
    pub(crate) const fn codex_rollovers(&self) -> &RolloverLedger {
        &self.codex_rollovers
    }

    /// Global byte ceiling across cached idle ACP sessions.
    #[must_use]
    pub const fn max_idle_retained_bytes(&self) -> usize {
        self.max_idle_retained_bytes
    }

    /// Global byte ceiling across cached `GET /v1/responses/{id}` objects.
    #[must_use]
    pub const fn max_stored_response_bytes(&self) -> usize {
        self.max_stored_response_bytes
    }

    /// Returns `(retained_idle_session_bytes, retained_stored_response_bytes)` currently held.
    #[must_use]
    pub fn retained_memory_bytes(&self) -> (usize, usize) {
        let guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        (guard.retained_idle_bytes, guard.retained_response_bytes)
    }

    /// Atomically checks out a suspended MCP session matching `previous_response_id` for `provider_id`.
    #[must_use]
    pub fn checkout_suspended_by_response_id<B: AcpBackend>(
        self: &Arc<Self>,
        provider_id: &str,
        response_id: &str,
        backend: Arc<B>,
    ) -> Option<SuspendedCheckoutGuard<B>> {
        self.checkout_suspended_where(backend, |e| {
            e.provider_id == provider_id
                && !e.accumulated_messages.is_empty()
                && e.last_response_id.as_deref() == Some(response_id)
        })
    }

    /// Atomically checks out a suspended MCP session whose `post_turn_hash` matches `hash` for `provider_id`.
    #[must_use]
    pub fn checkout_suspended_by_post_hash<B: AcpBackend>(
        self: &Arc<Self>,
        provider_id: &str,
        hash: &ConversationHash,
        backend: Arc<B>,
    ) -> Option<SuspendedCheckoutGuard<B>> {
        self.checkout_suspended_where(backend, |e| {
            e.provider_id == provider_id && &e.post_turn_hash == hash
        })
    }

    /// Atomically checks out a suspended MCP session whose `pre_step_hash` matches `hash`
    /// (e.g. client cancelled/discarded the pending assistant tool turn and sent a new prompt).
    #[must_use]
    pub fn checkout_suspended_by_pre_hash<B: AcpBackend>(
        self: &Arc<Self>,
        provider_id: &str,
        hash: &ConversationHash,
        backend: Arc<B>,
    ) -> Option<SuspendedCheckoutGuard<B>> {
        self.checkout_suspended_where(backend, |e| {
            e.provider_id == provider_id && &e.pre_step_hash == hash
        })
    }

    /// Atomically checks out a suspended MCP session whose `alt_pre_user_hash` matches `hash`
    /// (e.g. client rolled back both the assistant tool turn and its triggering user message).
    #[must_use]
    pub fn checkout_suspended_by_alt_pre_user_hash<B: AcpBackend>(
        self: &Arc<Self>,
        provider_id: &str,
        hash: &ConversationHash,
        backend: Arc<B>,
    ) -> Option<SuspendedCheckoutGuard<B>> {
        self.checkout_suspended_where(backend, |e| {
            e.provider_id == provider_id && e.alt_pre_user_hash.as_ref() == Some(hash)
        })
    }

    /// Atomically checks out a suspended MCP session matching a pure dialogue hash (`/compact`).
    #[must_use]
    pub fn checkout_suspended_by_dialogue_hash<B: AcpBackend>(
        self: &Arc<Self>,
        provider_id: &str,
        hash: &ConversationHash,
        backend: Arc<B>,
    ) -> Option<SuspendedCheckoutGuard<B>> {
        self.checkout_suspended_where(backend, |e| {
            e.provider_id == provider_id
                && (&e.post_turn_dialogue_hash == hash || &e.pre_step_dialogue_hash == hash)
        })
    }

    fn checkout_suspended_where<B, F>(
        self: &Arc<Self>,
        backend: Arc<B>,
        predicate: F,
    ) -> Option<SuspendedCheckoutGuard<B>>
    where
        B: AcpBackend,
        F: Fn(&SuspendedMcpEntry) -> bool,
    {
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.purge_closed_suspended();
        let pos = guard
            .suspended_sessions
            .iter()
            .rposition(|e| !e.cmd_tx.is_closed() && predicate(e))?;
        guard.last_activity_unix_ms = unix_timestamp_ms();
        let entry = guard.suspended_sessions.remove(pos)?;
        guard.retained_idle_bytes = guard
            .retained_idle_bytes
            .saturating_sub(entry.retained_bytes);
        drop(guard);
        Some(SuspendedCheckoutGuard::new(
            entry,
            Arc::clone(self),
            backend,
        ))
    }

    /// Purges a suspended MCP session whose background `session/prompt` exited unexpectedly while parked.
    pub fn remove_dead_suspended(&self, session_id: &SessionId) {
        let removed = {
            let mut guard = match self.inner.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            let Some(pos) = guard
                .suspended_sessions
                .iter()
                .position(|e| &e.session_id == session_id)
            else {
                return;
            };
            guard.total_sessions_closed_or_evicted += 1;
            let entry = guard.suspended_sessions.remove(pos);
            if let Some(ref e) = entry {
                guard.retained_idle_bytes =
                    guard.retained_idle_bytes.saturating_sub(e.retained_bytes);
            }
            entry.is_some()
        };
        if removed {
            self.bump_lifecycle_seq();
        }
    }

    /// Atomically removes an idle session matching `previous_response_id` wrapped in a
    /// cancel-safe [`IdleCheckoutGuard`].
    #[must_use]
    pub fn checkout_by_response_id<B: AcpBackend>(
        self: &Arc<Self>,
        provider_id: &str,
        response_id: &str,
        backend: Arc<B>,
    ) -> Option<IdleCheckoutGuard<B>> {
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let pos = guard.idle_sessions.iter().rposition(|e| {
            e.provider_id == provider_id
                && !e.accumulated_messages.is_empty()
                && e.last_response_id.as_deref() == Some(response_id)
        })?;
        guard.total_sessions_reused += 1;
        guard.last_activity_unix_ms = unix_timestamp_ms();
        let entry = guard.idle_sessions.remove(pos)?;
        guard.retained_idle_bytes = guard
            .retained_idle_bytes
            .saturating_sub(entry.retained_bytes);
        drop(guard);
        Some(IdleCheckoutGuard::new(entry, Arc::clone(self), backend))
    }

    /// Atomically removes an idle session matching a canonical prefix hash wrapped in a
    /// cancel-safe [`IdleCheckoutGuard`].
    #[must_use]
    pub fn checkout_by_hash<B: AcpBackend>(
        self: &Arc<Self>,
        provider_id: &str,
        hash: &ConversationHash,
        backend: Arc<B>,
    ) -> Option<IdleCheckoutGuard<B>> {
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let pos = guard
            .idle_sessions
            .iter()
            .rposition(|e| e.provider_id == provider_id && &e.post_turn_hash == hash)?;
        guard.total_sessions_reused += 1;
        guard.last_activity_unix_ms = unix_timestamp_ms();
        let entry = guard.idle_sessions.remove(pos)?;
        guard.retained_idle_bytes = guard
            .retained_idle_bytes
            .saturating_sub(entry.retained_bytes);
        drop(guard);
        Some(IdleCheckoutGuard::new(entry, Arc::clone(self), backend))
    }

    /// Atomically removes an idle session whose secondary `alt_post_turn_hash` matches `hash`
    /// (for example when a prior turn was cancelled mid-flight and the client harness rolled back
    /// the cancelled turn's user message before submitting a replacement prompt).
    #[must_use]
    pub fn checkout_by_alt_hash<B: AcpBackend>(
        self: &Arc<Self>,
        provider_id: &str,
        hash: &ConversationHash,
        backend: Arc<B>,
    ) -> Option<IdleCheckoutGuard<B>> {
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let pos = guard.idle_sessions.iter().rposition(|e| {
            e.provider_id == provider_id && e.alt_post_turn_hash.as_ref() == Some(hash)
        })?;
        guard.total_sessions_reused += 1;
        guard.last_activity_unix_ms = unix_timestamp_ms();
        let entry = guard.idle_sessions.remove(pos)?;
        guard.retained_idle_bytes = guard
            .retained_idle_bytes
            .saturating_sub(entry.retained_bytes);
        drop(guard);
        Some(IdleCheckoutGuard::new(entry, Arc::clone(self), backend))
    }

    /// Registers an in-flight soft-cancelled session drain so an immediate follow-up turn
    /// arriving within milliseconds waits briefly for `session/cancel` to finish instead of
    /// spawning a duplicate cold session.
    #[must_use]
    pub fn register_pending_checkin(
        self: &Arc<Self>,
        hashes: Vec<ConversationHash>,
    ) -> PendingCheckinGuard {
        let id = {
            let mut guard = match self.inner.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            let id = guard.next_pending_id;
            guard.next_pending_id = guard.next_pending_id.wrapping_add(1);
            guard.pending_checkins.push((id, hashes));
            id
        };
        PendingCheckinGuard {
            id,
            pool: Arc::clone(self),
        }
    }

    /// Waits up to `max_wait` if a warm session matching any hash in `candidates` is currently
    /// active or completing a non-destructive `session/cancel` drain.
    pub async fn wait_for_pending_checkin(
        &self,
        candidates: &[ConversationHash],
        max_wait: Duration,
    ) {
        if candidates.is_empty() {
            return;
        }
        let deadline = tokio::time::Instant::now() + max_wait;
        let mut rx = self.lifecycle_seq.subscribe();
        loop {
            {
                let guard = match self.inner.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                let _ = *rx.borrow_and_update();
                let already_idle = guard.idle_sessions.iter().any(|e| {
                    candidates.contains(&e.post_turn_hash)
                        || e.alt_post_turn_hash
                            .as_ref()
                            .is_some_and(|alt| candidates.contains(alt))
                        || candidates.contains(&e.post_turn_dialogue_hash)
                }) || guard.suspended_sessions.iter().any(|e| {
                    !e.cmd_tx.is_closed()
                        && (candidates.contains(&e.post_turn_hash)
                            || candidates.contains(&e.pre_step_hash)
                            || e.alt_pre_user_hash
                                .as_ref()
                                .is_some_and(|alt| candidates.contains(alt))
                            || candidates.contains(&e.post_turn_dialogue_hash)
                            || candidates.contains(&e.pre_step_dialogue_hash))
                });
                if already_idle {
                    return;
                }
                let in_flight_or_draining = guard
                    .pending_checkins
                    .iter()
                    .any(|(_, hashes)| hashes.iter().any(|h| candidates.contains(h)))
                    || guard
                        .active_leases
                        .values()
                        .any(|meta| meta.in_flight_hashes.iter().any(|h| candidates.contains(h)));
                if !in_flight_or_draining {
                    return;
                }
            }

            if !matches!(
                tokio::time::timeout_at(deadline, rx.changed()).await,
                Ok(Ok(()))
            ) {
                return;
            }
        }
    }

    /// Atomically removes an idle session matching a pure dialogue hash wrapped in a
    /// cancel-safe [`IdleCheckoutGuard`]
    /// (used to run `/compact` summarization against the warm pre-compaction ACP session).
    #[must_use]
    pub fn checkout_by_dialogue_hash<B: AcpBackend>(
        self: &Arc<Self>,
        provider_id: &str,
        hash: &ConversationHash,
        backend: Arc<B>,
    ) -> Option<IdleCheckoutGuard<B>> {
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let pos = guard
            .idle_sessions
            .iter()
            .rposition(|e| e.provider_id == provider_id && &e.post_turn_dialogue_hash == hash)?;
        guard.total_sessions_reused += 1;
        guard.last_activity_unix_ms = unix_timestamp_ms();
        let entry = guard.idle_sessions.remove(pos)?;
        guard.retained_idle_bytes = guard
            .retained_idle_bytes
            .saturating_sub(entry.retained_bytes);
        drop(guard);
        Some(IdleCheckoutGuard::new(entry, Arc::clone(self), backend))
    }

    /// Returns `(active_leased_sessions, idle_cached_sessions)` without cloning session entries.
    #[must_use]
    pub fn idle_and_active_counts(&self) -> (usize, usize) {
        let guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        (guard.active_leases.len(), guard.idle_sessions.len())
    }

    /// Returns the number of currently parked MCP-suspended sessions.
    #[must_use]
    pub fn suspended_count(&self) -> usize {
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.purge_closed_suspended();
        guard.suspended_sessions.len()
    }

    /// Returns the Unix millisecond timestamp of the most recent turn lease checkout or checkin.
    #[must_use]
    pub fn last_activity_unix_ms(&self) -> u64 {
        let guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.last_activity_unix_ms
    }

    /// Drains all cached idle and MCP-suspended sessions during gateway shutdown so parked
    /// session driver tasks exit cleanly and release their capability handles.
    pub fn clear_for_shutdown(&self) {
        let (dropped_suspended, dropped_idle) = {
            let mut guard = match self.inner.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            let removed = guard
                .suspended_sessions
                .len()
                .saturating_add(guard.idle_sessions.len());
            guard.total_sessions_closed_or_evicted = guard
                .total_sessions_closed_or_evicted
                .saturating_add(removed as u64);
            guard.retained_idle_bytes = 0;
            (
                std::mem::take(&mut guard.suspended_sessions),
                std::mem::take(&mut guard.idle_sessions),
            )
        };
        let had_entries = !dropped_suspended.is_empty() || !dropped_idle.is_empty();
        drop(dropped_suspended);
        drop(dropped_idle);
        if had_entries {
            self.bump_lifecycle_seq();
        }
    }

    /// Atomically drains all idle cached sessions (used before an idle `agy` binary hot-swap).
    pub fn take_all_idle_sessions(&self) -> Vec<IdleSessionEntry> {
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let mut idle_bytes = 0usize;
        for e in &guard.idle_sessions {
            idle_bytes = idle_bytes.saturating_add(e.retained_bytes);
        }
        let count = guard.idle_sessions.len() as u64;
        guard.total_sessions_closed_or_evicted += count;
        guard.retained_idle_bytes = guard.retained_idle_bytes.saturating_sub(idle_bytes);
        guard.idle_sessions.drain(..).collect()
    }

    fn take_idle_or_suspended_session(&self, session_id: &str) -> Option<(String, SessionId)> {
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(pos) = guard
            .idle_sessions
            .iter()
            .position(|e| e.session_id.as_str() == session_id)
        {
            guard.total_sessions_closed_or_evicted += 1;
            let entry = guard.idle_sessions.remove(pos)?;
            guard.retained_idle_bytes = guard
                .retained_idle_bytes
                .saturating_sub(entry.retained_bytes);
            Some((entry.provider_id, entry.session_id))
        } else if let Some(pos) = guard
            .suspended_sessions
            .iter()
            .position(|e| e.session_id.as_str() == session_id)
        {
            guard.total_sessions_closed_or_evicted += 1;
            let entry = guard.suspended_sessions.remove(pos)?;
            guard.retained_idle_bytes = guard
                .retained_idle_bytes
                .saturating_sub(entry.retained_bytes);
            Some((entry.provider_id, entry.session_id))
        } else {
            None
        }
    }

    /// Manually closes and evicts an idle or suspended session from the pool (used by operator dashboard).
    pub fn close_idle_session<B: AcpBackend>(&self, session_id: &str, backend: &B) -> bool {
        if let Some((_, sid)) = self.take_idle_or_suspended_session(session_id) {
            backend.abort_session_nonblocking(&sid);
            self.bump_lifecycle_seq();
            true
        } else {
            false
        }
    }

    /// Manually closes and evicts an idle or suspended session, routing the abort to the
    /// owning provider instance's cached backend in `backends` (skipping abort if already evicted).
    pub fn close_idle_session_with_pool<B: AcpBackend>(
        &self,
        session_id: &str,
        backends: &crate::agy_instances::AgyBackendPool<B>,
    ) -> bool {
        if let Some((provider_id, sid)) = self.take_idle_or_suspended_session(session_id) {
            if let Some(backend) = backends.cached_backend(&provider_id) {
                backend.abort_session_nonblocking(&sid);
            }
            self.bump_lifecycle_seq();
            true
        } else {
            false
        }
    }

    /// Returns the `provider_id` owning `session_id` across active, suspended, and idle sessions.
    #[must_use]
    pub fn session_provider_id(&self, session_id: &str) -> Option<String> {
        let guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(meta) = guard.active_leases.get(session_id) {
            return Some(meta.provider_id.clone());
        }
        if let Some(susp) = guard
            .suspended_sessions
            .iter()
            .find(|e| e.session_id.as_str() == session_id)
        {
            return Some(susp.provider_id.clone());
        }
        guard
            .idle_sessions
            .iter()
            .find(|e| e.session_id.as_str() == session_id)
            .map(|e| e.provider_id.clone())
    }

    /// Evicts all idle and suspended sessions owned by `provider_id` and aborts them on `backend`.
    pub fn evict_provider_sessions<B: AcpBackend>(&self, provider_id: &str, backend: &B) -> usize {
        let evicted_sids = {
            let mut guard = match self.inner.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.purge_closed_suspended();
            let mut evicted = Vec::new();
            let mut kept_idle = VecDeque::with_capacity(guard.idle_sessions.len());
            while let Some(entry) = guard.idle_sessions.pop_front() {
                if entry.provider_id == provider_id {
                    guard.retained_idle_bytes = guard
                        .retained_idle_bytes
                        .saturating_sub(entry.retained_bytes);
                    guard.total_sessions_closed_or_evicted += 1;
                    evicted.push(entry.session_id);
                } else {
                    kept_idle.push_back(entry);
                }
            }
            guard.idle_sessions = kept_idle;

            let mut kept_susp = VecDeque::with_capacity(guard.suspended_sessions.len());
            while let Some(entry) = guard.suspended_sessions.pop_front() {
                if entry.provider_id == provider_id {
                    guard.retained_idle_bytes = guard
                        .retained_idle_bytes
                        .saturating_sub(entry.retained_bytes);
                    guard.total_sessions_closed_or_evicted += 1;
                    evicted.push(entry.session_id);
                } else {
                    kept_susp.push_back(entry);
                }
            }
            guard.suspended_sessions = kept_susp;
            evicted
        };

        let count = evicted_sids.len();
        if count > 0 {
            self.bump_lifecycle_seq();
        }
        for sid in evicted_sids {
            backend.abort_session_nonblocking(&sid);
        }
        count
    }

    /// Stores a completed OpenAI `ResponseObject` for `GET /v1/responses/{id}` inspection.
    pub fn store_response(&self, response: ResponseObject) {
        if !response.store {
            return;
        }
        let Ok(serialized) = serde_json::to_vec(&response) else {
            return;
        };
        let raw_json = Bytes::from(serialized);
        let resp_bytes = std::mem::size_of::<StoredResponseEntry>()
            .saturating_add(response.id.len())
            .saturating_add(raw_json.len());
        if resp_bytes > self.max_stored_response_bytes {
            return;
        }
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        while guard.stored_responses.len() >= self.limits.max_stored_responses().get()
            || (!guard.stored_responses.is_empty()
                && guard.retained_response_bytes.saturating_add(resp_bytes)
                    > self.max_stored_response_bytes)
        {
            if let Some(old) = guard.stored_responses.pop_front() {
                guard.retained_response_bytes = guard
                    .retained_response_bytes
                    .saturating_sub(old.retained_bytes);
            } else {
                break;
            }
        }
        guard.retained_response_bytes = guard.retained_response_bytes.saturating_add(resp_bytes);
        guard.stored_responses.push_back(StoredResponseEntry {
            id: response.id,
            retained_bytes: resp_bytes,
            raw_json,
        });
    }

    #[must_use]
    pub fn get_response_json(&self, response_id: &str) -> Option<Bytes> {
        let guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard
            .stored_responses
            .iter()
            .rev()
            .find(|entry| entry.id == response_id)
            .map(|entry| entry.raw_json.clone())
    }

    fn take_expired_idle_sessions(
        &self,
        now_unix_ms: u64,
        max_idle_age_ms: u64,
    ) -> Vec<(String, SessionId)> {
        if max_idle_age_ms == 0 {
            return Vec::new();
        }
        let expired = {
            let mut guard = match self.inner.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.purge_closed_suspended();
            let mut reaped = Vec::new();
            let mut kept_idle = VecDeque::with_capacity(guard.idle_sessions.len());
            while let Some(entry) = guard.idle_sessions.pop_front() {
                if now_unix_ms.saturating_sub(entry.last_active_unix_ms) >= max_idle_age_ms {
                    guard.retained_idle_bytes = guard
                        .retained_idle_bytes
                        .saturating_sub(entry.retained_bytes);
                    guard.total_sessions_closed_or_evicted += 1;
                    reaped.push((entry.provider_id, entry.session_id));
                } else {
                    kept_idle.push_back(entry);
                }
            }
            guard.idle_sessions = kept_idle;

            let mut kept_susp = VecDeque::with_capacity(guard.suspended_sessions.len());
            while let Some(entry) = guard.suspended_sessions.pop_front() {
                if now_unix_ms.saturating_sub(entry.last_active_unix_ms) >= max_idle_age_ms {
                    guard.retained_idle_bytes = guard
                        .retained_idle_bytes
                        .saturating_sub(entry.retained_bytes);
                    guard.total_sessions_closed_or_evicted += 1;
                    reaped.push((entry.provider_id, entry.session_id));
                } else {
                    kept_susp.push_back(entry);
                }
            }
            guard.suspended_sessions = kept_susp;
            reaped
        };

        if !expired.is_empty() {
            self.bump_lifecycle_seq();
        }
        expired
    }

    /// Closes and evicts idle or suspended sessions whose `last_active_unix_ms` is at least
    /// `max_idle_age_ms` behind `now_unix_ms`, returning the number of reaped sessions.
    pub fn reap_expired_idle_sessions<B: AcpBackend>(
        &self,
        now_unix_ms: u64,
        max_idle_age_ms: u64,
        backend: &B,
    ) -> usize {
        let expired = self.take_expired_idle_sessions(now_unix_ms, max_idle_age_ms);
        let count = expired.len();
        for (_, sid) in expired {
            backend.abort_session_nonblocking(&sid);
        }
        count
    }

    /// Closes and evicts expired idle or suspended sessions, routing each abort to the
    /// owning provider instance's cached backend in `backends` (skipping abort if already evicted).
    pub fn reap_expired_idle_sessions_with_pool<B: AcpBackend>(
        &self,
        now_unix_ms: u64,
        max_idle_age_ms: u64,
        backends: &crate::agy_instances::AgyBackendPool<B>,
    ) -> usize {
        let expired = self.take_expired_idle_sessions(now_unix_ms, max_idle_age_ms);
        let count = expired.len();
        for (provider_id, sid) in expired {
            if let Some(backend) = backends.cached_backend(&provider_id) {
                backend.abort_session_nonblocking(&sid);
            }
        }
        count
    }

    pub(super) fn register_lease(&self, sid: &SessionId, meta: ActiveLeaseMeta, is_new: bool) {
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if is_new {
            guard.total_sessions_created += 1;
        }
        guard.last_activity_unix_ms = meta.last_active_unix_ms;
        guard.active_leases.insert(sid.as_str().to_owned(), meta);
    }

    pub(super) fn update_lease_model(&self, sid: &SessionId, model_id: &ModelId) {
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(meta) = guard.active_leases.get_mut(sid.as_str()) {
            meta.model_id = model_id.clone();
        }
    }

    pub(super) fn update_lease_mcp_summary(
        &self,
        sid: &SessionId,
        summary: Option<SessionMcpSummary>,
    ) {
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(meta) = guard.active_leases.get_mut(sid.as_str()) {
            meta.mcp_summary = summary;
        }
    }

    pub(super) fn update_lease_mcp(
        &self,
        sid: &SessionId,
        summary: Option<SessionMcpSummary>,
        handle: Option<Arc<McpSessionHandle>>,
    ) {
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(meta) = guard.active_leases.get_mut(sid.as_str()) {
            meta.mcp_summary = summary;
            meta.mcp_handle = handle;
        }
    }

    /// MCP handle and model of a running, suspended, or idle session, for the tool catalog view.
    #[must_use]
    pub fn mcp_handle_for(&self, session_id: &str) -> Option<(Arc<McpSessionHandle>, String)> {
        let guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(meta) = guard.active_leases.get(session_id)
            && let Some(handle) = meta.mcp_handle.as_ref()
        {
            return Some((Arc::clone(handle), meta.model_id.as_str().to_owned()));
        }
        if let Some(entry) = guard
            .suspended_sessions
            .iter()
            .find(|e| e.session_id.as_str() == session_id)
        {
            return Some((
                Arc::clone(&entry.mcp_handle),
                entry.model_id.as_str().to_owned(),
            ));
        }
        guard
            .idle_sessions
            .iter()
            .find(|e| e.session_id.as_str() == session_id)
            .and_then(|e| {
                e.mcp_handle
                    .as_ref()
                    .map(|h| (Arc::clone(h), e.model_id.as_str().to_owned()))
            })
    }

    pub(super) fn set_lease_in_flight_hashes(
        &self,
        sid: &SessionId,
        hashes: Vec<ConversationHash>,
    ) {
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(meta) = guard.active_leases.get_mut(sid.as_str()) {
            meta.in_flight_hashes = hashes;
        }
    }

    pub(super) fn unregister_aborted_lease(&self, sid: &SessionId) {
        {
            let mut guard = match self.inner.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            let _ = guard.active_leases.remove(sid.as_str());
            guard.total_sessions_closed_or_evicted += 1;
            guard.last_activity_unix_ms = unix_timestamp_ms();
        }
        self.bump_lifecycle_seq();
    }

    fn abort_evicted_sessions<B: AcpBackend>(
        incoming_provider_id: &str,
        incoming_backend: &B,
        agy_backends: Option<&AgyBackendPool<B>>,
        evicted: Vec<(String, SessionId)>,
    ) {
        for (old_provider_id, old_sid) in evicted {
            if old_provider_id == incoming_provider_id {
                incoming_backend.abort_session_nonblocking(&old_sid);
            } else if let Some(backends) = agy_backends
                && let Some(owner_backend) = backends.cached_backend(&old_provider_id)
            {
                owner_backend.abort_session_nonblocking(&old_sid);
            }
        }
    }

    /// Returns a checked-out idle session back to the LRU pool when turn admission is rejected
    /// before any RPC mutates the underlying ACP session.
    pub(crate) fn restore_idle_on_reject<B: AcpBackend>(
        &self,
        entry: IdleSessionEntry,
        backend: &B,
        agy_backends: Option<&AgyBackendPool<B>>,
    ) {
        {
            let mut guard = match self.inner.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.total_sessions_reused = guard.total_sessions_reused.saturating_sub(1);
        }
        self.checkin(entry, backend, agy_backends);
    }

    pub(super) fn checkin<B: AcpBackend>(
        &self,
        mut entry: IdleSessionEntry,
        backend: &B,
        agy_backends: Option<&AgyBackendPool<B>>,
    ) {
        let mut entry_bytes = entry.estimated_retained_bytes();
        if entry_bytes > self.max_idle_retained_bytes && !entry.accumulated_messages.is_empty() {
            entry.accumulated_messages.clear();
            entry.accumulated_messages.shrink_to_fit();
            entry.accumulated_developer_slots.clear();
            entry.accumulated_developer_slots.shrink_to_fit();
            entry_bytes = entry.estimated_retained_bytes();
        }
        entry.retained_bytes = entry_bytes;

        if entry_bytes > self.max_idle_retained_bytes {
            {
                let mut guard = match self.inner.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                guard.last_activity_unix_ms = entry.last_active_unix_ms;
                let _ = guard.active_leases.remove(entry.session_id.as_str());
                guard.total_sessions_closed_or_evicted += 1;
            }
            backend.abort_session_nonblocking(&entry.session_id);
            self.bump_lifecycle_seq();
            return;
        }

        let incoming_provider_id = entry.provider_id.clone();
        let evicted = {
            let mut guard = match self.inner.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.purge_closed_suspended();
            guard.last_activity_unix_ms = entry.last_active_unix_ms;
            let _ = guard.active_leases.remove(entry.session_id.as_str());
            let mut evicted = Vec::new();
            while guard.cached_slot_count() >= self.limits.max_idle_sessions().get()
                || (guard.cached_slot_count() > 0
                    && guard
                        .retained_idle_bytes
                        .saturating_add(entry.retained_bytes)
                        > self.max_idle_retained_bytes)
            {
                if let Some(old_slot) = guard.evict_oldest_cached_slot() {
                    evicted.push(old_slot);
                } else {
                    break;
                }
            }
            guard.retained_idle_bytes = guard
                .retained_idle_bytes
                .saturating_add(entry.retained_bytes);
            guard.idle_sessions.push_back(entry);
            evicted
        };

        self.bump_lifecycle_seq();
        Self::abort_evicted_sessions(&incoming_provider_id, backend, agy_backends, evicted);
    }

    pub(super) fn park_suspended<B: AcpBackend>(
        &self,
        mut entry: SuspendedMcpEntry,
        backend: &B,
        agy_backends: Option<&AgyBackendPool<B>>,
    ) {
        if entry.cmd_tx.is_closed() {
            {
                let mut guard = match self.inner.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                let _ = guard.active_leases.remove(entry.session_id.as_str());
                guard.total_sessions_closed_or_evicted += 1;
            }
            backend.abort_session_nonblocking(&entry.session_id);
            self.bump_lifecycle_seq();
            return;
        }

        let mut entry_bytes = entry.estimated_retained_bytes();
        if entry_bytes > self.max_idle_retained_bytes && !entry.accumulated_messages.is_empty() {
            entry.accumulated_messages.clear();
            entry.accumulated_messages.shrink_to_fit();
            entry.accumulated_developer_slots.clear();
            entry.accumulated_developer_slots.shrink_to_fit();
            entry_bytes = entry.estimated_retained_bytes();
        }
        entry.retained_bytes = entry_bytes;

        if entry_bytes > self.max_idle_retained_bytes {
            let abort_sid = entry.session_id.clone();
            {
                let mut guard = match self.inner.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                guard.last_activity_unix_ms = entry.last_active_unix_ms;
                let _ = guard.active_leases.remove(abort_sid.as_str());
                guard.total_sessions_closed_or_evicted += 1;
            }
            drop(entry);
            backend.abort_session_nonblocking(&abort_sid);
            self.bump_lifecycle_seq();
            return;
        }

        let incoming_provider_id = entry.provider_id.clone();
        let evicted = {
            let mut guard = match self.inner.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.purge_closed_suspended();
            guard.last_activity_unix_ms = entry.last_active_unix_ms;
            let _ = guard.active_leases.remove(entry.session_id.as_str());
            let mut evicted = Vec::new();
            while guard.cached_slot_count() >= self.limits.max_idle_sessions().get()
                || (guard.cached_slot_count() > 0
                    && guard
                        .retained_idle_bytes
                        .saturating_add(entry.retained_bytes)
                        > self.max_idle_retained_bytes)
            {
                if let Some(old_slot) = guard.evict_oldest_cached_slot() {
                    evicted.push(old_slot);
                } else {
                    break;
                }
            }
            guard.retained_idle_bytes = guard
                .retained_idle_bytes
                .saturating_add(entry.retained_bytes);
            guard.suspended_sessions.push_back(entry);
            evicted
        };

        self.bump_lifecycle_seq();
        Self::abort_evicted_sessions(&incoming_provider_id, backend, agy_backends, evicted);
    }

    pub(super) fn record_mcp_continuation(&self) {
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.mcp_continuations += 1;
        guard.total_sessions_reused += 1;
    }

    pub(super) fn record_unwound_session_reused(&self) {
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.total_sessions_reused += 1;
    }

    pub(super) fn bump_lifecycle_seq(&self) {
        self.lifecycle_seq
            .send_modify(|seq| *seq = seq.wrapping_add(1));
    }
}

mod snapshot;

#[cfg(test)]
mod eviction_tests {
    use std::num::NonZeroUsize;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use liftgate_tool_virtualizer::partition_tools_for_mcp;
    use liftgate_types::acp::{
        AcpPromptBlock, AvailableModel, ModelsCatalog, ModesCatalog, PromptTurnResult,
        SessionNewResult, SessionUpdatePayload,
    };
    use liftgate_types::config::AcpModeId;
    use liftgate_types::provider::{ProviderDriverKind, ProviderId, ProviderProfileConfig};
    use liftgate_types::session_key::NoopSpillSink;
    use tokio::sync::mpsc;

    use super::*;
    use crate::agy_instances::AgyBackendFactory;
    use crate::error::AcpError;
    use crate::mcp_bridge::LoopbackMcpServer;

    struct CountingAbortBackend {
        aborts: Arc<AtomicUsize>,
    }

    impl CountingAbortBackend {
        fn new() -> (Arc<Self>, Arc<AtomicUsize>) {
            let aborts = Arc::new(AtomicUsize::new(0));
            (
                Arc::new(Self {
                    aborts: Arc::clone(&aborts),
                }),
                aborts,
            )
        }
    }

    impl liftgate_agy_instances::ManagedAgyBackend for CountingAbortBackend {}

    impl AcpBackend for CountingAbortBackend {
        fn available_models(&self) -> Vec<AvailableModel> {
            Vec::new()
        }

        async fn create_session(&self, _system_append: &str) -> Result<SessionNewResult, AcpError> {
            Ok(SessionNewResult {
                session_id: SessionId::try_new("unused").unwrap(),
                modes: ModesCatalog::default(),
                models: ModelsCatalog::default(),
            })
        }

        async fn set_session_mode(
            &self,
            _session_id: &SessionId,
            _mode_id: &AcpModeId,
        ) -> Result<(), AcpError> {
            Ok(())
        }

        async fn set_session_model(
            &self,
            _session_id: &SessionId,
            _model_id: &ModelId,
        ) -> Result<(), AcpError> {
            Ok(())
        }

        async fn start_prompt(
            &self,
            _session_id: &SessionId,
            _prompt: &[AcpPromptBlock],
            _updates_tx: mpsc::Sender<SessionUpdatePayload>,
        ) -> Result<PromptTurnResult, AcpError> {
            Ok(PromptTurnResult {
                stop_reason: "end_turn".to_owned(),
                usage: AcpUsage::default(),
                error: None,
            })
        }

        fn abort_session_nonblocking(&self, _session_id: &SessionId) {
            self.aborts.fetch_add(1, Ordering::SeqCst);
        }

        async fn close_session(&self, _session_id: &SessionId) -> Result<(), AcpError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn park_suspended_and_checkin_route_eviction_aborts_to_owning_backend() {
        let (default_backend, default_aborts) = CountingAbortBackend::new();
        let (agy2_backend, agy2_aborts) = CountingAbortBackend::new();
        let agy2_for_factory = Arc::clone(&agy2_backend);
        let factory: AgyBackendFactory<CountingAbortBackend> =
            Arc::new(move |_profile, _data_dir, _proxy| {
                let backend = Arc::clone(&agy2_for_factory);
                Box::pin(async move { Ok(backend) })
            });
        let agy_backends = Arc::new(AgyBackendPool::with_factory(
            Arc::clone(&default_backend),
            factory,
        ));
        let mut agy2_profile = ProviderProfileConfig::builtin(
            ProviderId::try_new("agy-2").unwrap(),
            ProviderDriverKind::AgyAcp,
        );
        agy2_profile.data_dir = Some(std::path::PathBuf::from("/tmp/agy-2-evict"));
        let _ = agy_backends
            .resolve(&agy2_profile, agy2_profile.data_dir.as_deref(), None)
            .await
            .unwrap();

        let limits =
            GatewayLimits::try_new(16 * 1024 * 1024, 8 * 1024 * 1024, 128, 1, 32, 60).unwrap();
        let pool = Arc::new(SessionPool::new(limits));
        let srv = LoopbackMcpServer::bind(
            NonZeroUsize::new(1024 * 1024).unwrap(),
            NonZeroUsize::new(16).unwrap(),
        )
        .await
        .unwrap();
        let mcp_handle = srv.register_session(partition_tools_for_mcp(&[], &mut NoopSpillSink));

        // 1. Park a suspended session owned by `agy`.
        let (cmd_tx_1, _cmd_rx_1) = oneshot::channel();
        let lease_agy = SessionLeaseGuard::new_fresh(
            SessionId::try_new("agy-susp-1").unwrap(),
            ProviderId::AGY.to_owned(),
            Arc::from("n1"),
            ModelId::fallback_primary(),
            Vec::new(),
            1,
            Arc::clone(&pool),
            Arc::clone(&default_backend),
        )
        .with_agy_backends(Some(Arc::clone(&agy_backends)));
        lease_agy.suspend_on_mcp(SuspendedMcpTurn {
            mcp_handle: Arc::clone(&mcp_handle),
            pending_calls: Vec::new(),
            cmd_tx: cmd_tx_1,
            post_turn_hash: [1u8; 32],
            post_turn_dialogue_hash: [2u8; 32],
            pre_step_hash: [3u8; 32],
            pre_step_dialogue_hash: [4u8; 32],
            alt_pre_user_hash: None,
            declared_tools: Vec::new(),
            last_context_used: 0,
            step_prompt_tokens: 0,
            step_cached_read_tokens: 0,
            last_response_id: None,
            accumulated_messages: Vec::new(),
            accumulated_developer_slots: Vec::new(),
            message_count: 1,
            pre_step_message_count: 1,
        });
        assert_eq!(default_aborts.load(Ordering::SeqCst), 0);
        assert_eq!(agy2_aborts.load(Ordering::SeqCst), 0);

        // 2. Park a suspended session owned by `agy-2`, evicting `agy`'s suspended slot.
        let (cmd_tx_2, _cmd_rx_2) = oneshot::channel();
        let lease_agy2 = SessionLeaseGuard::new_fresh(
            SessionId::try_new("agy2-susp-1").unwrap(),
            "agy-2".to_owned(),
            Arc::from("n2"),
            ModelId::fallback_primary(),
            Vec::new(),
            1,
            Arc::clone(&pool),
            Arc::clone(&agy2_backend),
        )
        .with_agy_backends(Some(Arc::clone(&agy_backends)));
        lease_agy2.suspend_on_mcp(SuspendedMcpTurn {
            mcp_handle,
            pending_calls: Vec::new(),
            cmd_tx: cmd_tx_2,
            post_turn_hash: [5u8; 32],
            post_turn_dialogue_hash: [6u8; 32],
            pre_step_hash: [7u8; 32],
            pre_step_dialogue_hash: [8u8; 32],
            alt_pre_user_hash: None,
            declared_tools: Vec::new(),
            last_context_used: 0,
            step_prompt_tokens: 0,
            step_cached_read_tokens: 0,
            last_response_id: None,
            accumulated_messages: Vec::new(),
            accumulated_developer_slots: Vec::new(),
            message_count: 1,
            pre_step_message_count: 1,
        });
        assert_eq!(
            default_aborts.load(Ordering::SeqCst),
            1,
            "evicted `agy` suspended session must be aborted on `agy`'s backend"
        );
        assert_eq!(
            agy2_aborts.load(Ordering::SeqCst),
            0,
            "incoming `agy-2` backend must not receive abort for `agy`'s evicted session"
        );

        // 3. If `agy-2` is evicted from `AgyBackendPool` before its slot is pushed out by `agy`,
        // `agy`'s backend must not receive a misrouted abort for `agy-2`'s session.
        let _ = agy_backends.evict("agy-2");
        let lease_agy_idle = SessionLeaseGuard::new_fresh(
            SessionId::try_new("agy-idle-2").unwrap(),
            ProviderId::AGY.to_owned(),
            Arc::from("n3"),
            ModelId::fallback_primary(),
            Vec::new(),
            1,
            Arc::clone(&pool),
            Arc::clone(&default_backend),
        )
        .with_agy_backends(Some(Arc::clone(&agy_backends)));
        lease_agy_idle.commit(CommittedSessionTurn {
            post_turn_hash: [9u8; 32],
            alt_post_turn_hash: None,
            post_turn_dialogue_hash: [10u8; 32],
            declared_tools: Vec::new(),
            last_context_used: 0,
            turn_prompt_tokens: 0,
            turn_cached_read_tokens: 0,
            message_count: 1,
            last_response_id: None,
            accumulated_messages: Vec::new(),
            accumulated_developer_slots: Vec::new(),
        });
        assert_eq!(default_aborts.load(Ordering::SeqCst), 1);
        assert_eq!(agy2_aborts.load(Ordering::SeqCst), 0);
    }
}
