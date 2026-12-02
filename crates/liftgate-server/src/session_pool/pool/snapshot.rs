use super::*;

impl SessionPool {
    /// Captures a telemetry snapshot of all running and cached ACP sessions.
    #[must_use]
    pub fn snapshot(&self) -> SessionPoolTelemetry {
        self.snapshot_at(unix_timestamp_ms())
    }

    /// Captures a telemetry snapshot using an explicit `now_unix_ms` clock for deterministic
    /// KV-cache warmth classification in tests and live telemetry.
    #[must_use]
    pub fn snapshot_at(&self, now_unix_ms: u64) -> SessionPoolTelemetry {
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.purge_closed_suspended();

        let mut sessions = Vec::with_capacity(
            guard.active_leases.len() + guard.suspended_sessions.len() + guard.idle_sessions.len(),
        );
        for (sid, meta) in &guard.active_leases {
            sessions.push(SessionSummary {
                session_id: sid.clone(),
                provider_id: meta.provider_id.clone(),
                model_id: meta.model_id.as_str().to_owned(),
                state: SessionSlotState::Running,
                cache_warmth: PromptCacheWarmth::classify(
                    SessionSlotState::Running,
                    meta.last_active_unix_ms,
                    now_unix_ms,
                ),
                turn_count: meta.turn_count,
                message_count: meta.message_count,
                last_context_tokens: meta.last_context_used,
                total_prompt_tokens: meta.total_prompt_tokens,
                total_cached_read_tokens: meta.total_cached_read_tokens,
                cache_hit_rate_bps: compute_cache_hit_bps(
                    meta.total_cached_read_tokens,
                    meta.total_prompt_tokens,
                ),
                created_at_unix_ms: meta.created_at_unix_ms,
                last_active_unix_ms: meta.last_active_unix_ms,
                last_response_id: meta.last_response_id.clone(),
                mcp: meta.mcp_summary.clone(),
            });
        }
        for susp in guard.suspended_sessions.iter().rev() {
            sessions.push(SessionSummary {
                session_id: susp.session_id.as_str().to_owned(),
                provider_id: susp.provider_id.clone(),
                model_id: susp.model_id.as_str().to_owned(),
                state: SessionSlotState::Suspended,
                cache_warmth: PromptCacheWarmth::classify(
                    SessionSlotState::Suspended,
                    susp.last_active_unix_ms,
                    now_unix_ms,
                ),
                turn_count: susp.turn_count,
                message_count: susp.message_count,
                last_context_tokens: susp.last_context_used,
                total_prompt_tokens: susp.total_prompt_tokens,
                total_cached_read_tokens: susp.total_cached_read_tokens,
                cache_hit_rate_bps: compute_cache_hit_bps(
                    susp.total_cached_read_tokens,
                    susp.total_prompt_tokens,
                ),
                created_at_unix_ms: susp.created_at_unix_ms,
                last_active_unix_ms: susp.last_active_unix_ms,
                last_response_id: susp.last_response_id.clone(),
                mcp: Some(susp.mcp_handle.telemetry_summary(susp.declared_tools.len())),
            });
        }
        for idle in guard.idle_sessions.iter().rev() {
            sessions.push(SessionSummary {
                session_id: idle.session_id.as_str().to_owned(),
                provider_id: idle.provider_id.clone(),
                model_id: idle.model_id.as_str().to_owned(),
                state: SessionSlotState::Idle,
                cache_warmth: PromptCacheWarmth::classify(
                    SessionSlotState::Idle,
                    idle.last_active_unix_ms,
                    now_unix_ms,
                ),
                turn_count: idle.turn_count,
                message_count: idle.message_count,
                last_context_tokens: idle.last_context_used,
                total_prompt_tokens: idle.total_prompt_tokens,
                total_cached_read_tokens: idle.total_cached_read_tokens,
                cache_hit_rate_bps: compute_cache_hit_bps(
                    idle.total_cached_read_tokens,
                    idle.total_prompt_tokens,
                ),
                created_at_unix_ms: idle.created_at_unix_ms,
                last_active_unix_ms: idle.last_active_unix_ms,
                last_response_id: idle.last_response_id.clone(),
                mcp: idle
                    .mcp_handle
                    .as_ref()
                    .map(|h| h.telemetry_summary(idle.declared_tools.len())),
            });
        }

        SessionPoolTelemetry {
            active_leased_sessions: guard.active_leases.len(),
            suspended_mcp_sessions: guard.suspended_sessions.len(),
            idle_cached_sessions: guard.idle_sessions.len(),
            mcp_continuations: guard.mcp_continuations,
            max_idle_sessions: self.limits.max_idle_sessions().get(),
            stored_responses: guard.stored_responses.len(),
            max_stored_responses: self.limits.max_stored_responses().get(),
            total_sessions_created: guard.total_sessions_created,
            total_sessions_reused: guard.total_sessions_reused,
            total_sessions_closed_or_evicted: guard.total_sessions_closed_or_evicted,
            sessions,
        }
    }
}
