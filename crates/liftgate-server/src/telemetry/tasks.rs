use super::*;
use liftgate_types::provider::ProviderRouteSource;

impl ActiveTaskGuard {
    #[must_use]
    pub const fn hub(&self) -> &Arc<TelemetryHub> {
        &self.hub
    }

    #[must_use]
    pub fn task_id(&self) -> &str {
        &self.task_id
    }

    #[must_use]
    pub fn provider_id(&self) -> String {
        self.lock_tool_ctx().provider_id.clone()
    }

    fn lock_tool_ctx(&self) -> std::sync::MutexGuard<'_, ToolCallTaskContext> {
        match self.tool_ctx.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        }
    }

    /// Tags this turn with its resolved upstream provider, the rule that chose it and the
    /// optimization mode.
    pub fn set_provider_and_optimization(
        &self,
        provider_id: &str,
        route: ProviderRouteSource,
        opt_mode: OptimizationMode,
    ) {
        self.set_provider(provider_id, Some(route), Some(opt_mode));
    }

    pub(super) fn set_provider(
        &self,
        provider_id: &str,
        route: Option<ProviderRouteSource>,
        opt_mode: Option<OptimizationMode>,
    ) {
        {
            let mut ctx = self.lock_tool_ctx();
            provider_id.clone_into(&mut ctx.provider_id);
        }
        {
            let mut guard = self.hub.lock_inner();
            if let Some(task) = guard.active_tasks.get_mut(&self.task_id) {
                provider_id.clone_into(&mut task.provider_id);
                task.route = route;
                task.optimization_mode = opt_mode;
            }
        }
        self.hub.notify_change();
    }

    /// Attaches Stage-3 upstream wire delivery metrics for full-context 3-stage comparison.
    pub fn set_upstream_wire_summary(&self, summary: UpstreamWireSummary) {
        match self.upstream_wire.lock() {
            Ok(mut g) => *g = Some(summary),
            Err(p) => *p.into_inner() = Some(summary),
        }
    }

    /// `true` when this turn keeps a full-context capture; callers skip building capture-only data otherwise.
    #[must_use]
    pub const fn captures_context(&self) -> bool {
        self.text_capture.is_some()
    }

    /// Keeps the tool definitions sent upstream and the system blocks the gateway injected.
    pub fn record_forwarded_context(&self, tools: Vec<CapturedForwardedTool>, injected: &[String]) {
        let Some(capture) = self.text_capture.as_ref() else {
            return;
        };
        let per_part = CONTEXT_STRUCTURE_BUDGET.per_part;
        let mut remaining = CONTEXT_STRUCTURE_BUDGET.total;
        let mut truncated = false;
        let injected_system = injected
            .iter()
            .map(|text| CapturedInjectedBlock {
                kind: classify_injected_block(text),
                bytes: text.len(),
                text: bound_part_string(text, &mut remaining, per_part, &mut truncated),
            })
            .collect();
        let forwarded_tools = tools
            .into_iter()
            .map(|mut tool| {
                tool.description = tool
                    .description
                    .map(|d| bound_part_string(&d, &mut remaining, per_part, &mut truncated));
                tool.input_schema =
                    bound_part_string(&tool.input_schema, &mut remaining, per_part, &mut truncated);
                tool
            })
            .collect();
        let mut buf = match capture.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        buf.forwarded_tools = forwarded_tools;
        buf.injected_system = injected_system;
        buf.structure_truncated = truncated;
    }

    pub fn bind_session(&self, session_id: &str, reused: bool, resolved_model: &str) {
        {
            let mut ctx = self.lock_tool_ctx();
            ctx.session_id = Some(session_id.to_owned());
            resolved_model.clone_into(&mut ctx.model_id);
        }
        {
            let mut guard = match self.hub.inner.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if let Some(task) = guard.active_tasks.get_mut(&self.task_id) {
                task.session_id = Some(session_id.to_owned());
                task.session_reused = reused;
                task.resolved_model = resolved_model.to_owned();
                if task.phase == TaskPhase::InitializingSession {
                    task.phase = TaskPhase::Thinking;
                }
            }
        }
        self.hub.notify_change();
    }

    /// Attributes this turn's tool calls to a harness profile, orchestration mode, and the
    /// session turn index.
    pub fn set_tool_context(
        &self,
        harness_profile: &'static str,
        orchestrator_mode: Option<&'static str>,
        turn_index: u64,
    ) {
        {
            let mut ctx = self.lock_tool_ctx();
            ctx.harness_profile = harness_profile;
            ctx.orchestrator_mode = orchestrator_mode;
            ctx.turn_index = turn_index;
        }
        let changed = {
            let mut guard = self.hub.lock_inner();
            match guard.active_tasks.get_mut(&self.task_id) {
                Some(task) if task.harness_profile.as_deref() != Some(harness_profile) => {
                    task.harness_profile = Some(harness_profile.to_owned());
                    true
                }
                _ => false,
            }
        };
        if changed {
            self.hub.notify_change();
        }
    }

    /// Harness profile attributed to this turn.
    #[must_use]
    pub fn harness_profile(&self) -> &'static str {
        self.lock_tool_ctx().harness_profile
    }

    fn next_tool_context(&self) -> (ToolCallTaskContext, u32) {
        let step = self.next_tool_step.fetch_add(1, Ordering::Relaxed);
        (self.lock_tool_ctx().clone(), step)
    }

    /// Records a call emitted to the caller; it stays pending until its result arrives.
    pub fn begin_tool_call(&self, start: ToolCallStart) {
        let (ctx, step) = self.next_tool_context();
        let now_ms = unix_timestamp_ms();
        self.hub
            .lock_inner()
            .tool_calls
            .begin(&ctx, step, start, now_ms);
        self.hub.notify_change();
    }

    /// Records a call answered inside the gateway (0-RTT replies, preflight, web fetch).
    pub fn record_local_tool_call(
        &self,
        start: ToolCallStart,
        outcome: ToolCallOutcome,
        started_ms: u64,
    ) {
        let (ctx, step) = self.next_tool_context();
        let now_ms = unix_timestamp_ms();
        let pending_flush = {
            let mut guard = self.hub.lock_inner();
            guard
                .tool_calls
                .record_local(&ctx, step, start, outcome, started_ms, now_ms);
            guard.tool_calls.take_pending_failure_flush()
        };
        self.hub.flush_pending_tool_failures(pending_flush);
        self.hub.notify_change();
    }

    /// Keeps a client tool result the gateway changed before forwarding, for full-context capture.
    pub fn record_tool_result_rewrite(
        &self,
        call_id: &str,
        nonce_suffix: &str,
        tool_name: &str,
        original: &str,
        rewritten: &str,
        spilled: bool,
    ) {
        let Some(capture) = self.text_capture.as_ref() else {
            return;
        };
        let mut buf = match capture.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let mut truncated = false;
        let bounded_original =
            bound_rewrite_text(original, &mut buf.tool_result_rewrite_bytes, &mut truncated);
        let bounded_rewritten = bound_rewrite_text(
            rewritten,
            &mut buf.tool_result_rewrite_bytes,
            &mut truncated,
        );
        let entry = PendingToolResultRewrite {
            call_id: call_id.to_owned(),
            nonce_suffix: nonce_suffix.to_owned(),
            tool_name: tool_name.to_owned(),
            original_bytes: original.len(),
            rewritten_bytes: rewritten.len(),
            original: bounded_original,
            rewritten: bounded_rewritten,
            spilled,
            truncated,
        };
        buf.tool_result_rewrites.push(entry);
    }

    fn capture_text(&self, delta: &str, reasoning: bool) {
        let Some(capture) = self.text_capture.as_ref() else {
            return;
        };
        let mut buf = match capture.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let TurnTextCapture {
            reasoning: reasoning_text,
            output,
            reasoning_truncated,
            output_truncated,
            ..
        } = &mut *buf;
        let (target, truncated) = if reasoning {
            (reasoning_text, reasoning_truncated)
        } else {
            (output, output_truncated)
        };
        if push_bounded(target, delta, MAX_CAPTURED_TURN_TEXT_BYTES) {
            *truncated = true;
        }
    }

    pub fn record_vision_offload(&self, image_count: usize) {
        if image_count == 0 {
            return;
        }
        {
            let mut guard = match self.hub.inner.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if let Some(task) = guard.active_tasks.get_mut(&self.task_id) {
                task.vision_offloaded_images =
                    task.vision_offloaded_images.saturating_add(image_count);
            }
        }
        self.hub.notify_change();
    }

    pub fn record_thought(&self, delta: &str) {
        let delta_chars = delta.chars().count();
        self.capture_text(delta, true);
        let now_ms = unix_timestamp_ms();
        let should_notify = {
            let mut guard = match self.hub.inner.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if let Some(task) = guard.active_tasks.get_mut(&self.task_id) {
                let first_ttft = stamp_ttft_if_first(task, now_ms);
                let phase_changed = task.phase != TaskPhase::Thinking;
                task.phase = TaskPhase::Thinking;
                task.thought_chars = task.thought_chars.saturating_add(delta_chars);
                phase_changed || first_ttft
            } else {
                false
            }
        };
        if should_notify {
            self.hub.notify_change();
        }
    }

    pub fn record_web_search(&self) {
        let now_ms = unix_timestamp_ms();
        {
            let mut guard = match self.hub.inner.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if let Some(task) = guard.active_tasks.get_mut(&self.task_id) {
                let _ = stamp_ttft_if_first(task, now_ms);
                task.phase = TaskPhase::SearchingWeb;
                task.native_web_searches = task.native_web_searches.saturating_add(1);
            }
        }
        self.hub.notify_change();
    }

    pub fn record_web_fetch(&self) {
        let now_ms = unix_timestamp_ms();
        {
            let mut guard = match self.hub.inner.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if let Some(task) = guard.active_tasks.get_mut(&self.task_id) {
                let _ = stamp_ttft_if_first(task, now_ms);
                task.phase = TaskPhase::FetchingWeb;
                task.native_web_fetches = task.native_web_fetches.saturating_add(1);
            }
        }
        self.hub.notify_change();
    }

    pub fn record_text(&self, delta: &str) {
        self.capture_text(delta, false);
        let now_ms = unix_timestamp_ms();
        let should_notify = {
            let mut guard = match self.hub.inner.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if let Some(task) = guard.active_tasks.get_mut(&self.task_id) {
                let first_ttft = stamp_ttft_if_first(task, now_ms);
                let phase_changed = task.phase != TaskPhase::StreamingText;
                task.phase = TaskPhase::StreamingText;
                task.output_chars = task.output_chars.saturating_add(delta.chars().count());
                append_preview_bounded(&mut task.output_preview, delta, MAX_OUTPUT_PREVIEW_CHARS);
                phase_changed || first_ttft
            } else {
                false
            }
        };
        if should_notify {
            self.hub.notify_change();
        }
    }

    pub fn mark_thinking_ttft(&self) {
        let now_ms = unix_timestamp_ms();
        let should_notify = {
            let mut guard = match self.hub.inner.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if let Some(task) = guard.active_tasks.get_mut(&self.task_id) {
                let first_ttft = stamp_ttft_if_first(task, now_ms);
                let phase_changed = if task.phase == TaskPhase::InitializingSession {
                    task.phase = TaskPhase::Thinking;
                    true
                } else {
                    false
                };
                phase_changed || first_ttft
            } else {
                false
            }
        };
        if should_notify {
            self.hub.notify_change();
        }
    }

    pub fn mark_calling_client_tool(&self) {
        let now_ms = unix_timestamp_ms();
        let should_notify = {
            let mut guard = match self.hub.inner.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if let Some(task) = guard.active_tasks.get_mut(&self.task_id) {
                let first_ttft = stamp_ttft_if_first(task, now_ms);
                let phase_changed = task.phase != TaskPhase::CallingClientTool;
                task.phase = TaskPhase::CallingClientTool;
                phase_changed || first_ttft
            } else {
                false
            }
        };
        if should_notify {
            self.hub.notify_change();
        }
    }

    pub fn record_client_tool(&self, tool_name: &str) {
        let now_ms = unix_timestamp_ms();
        {
            let mut guard = match self.hub.inner.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if let Some(task) = guard.active_tasks.get_mut(&self.task_id) {
                let _ = stamp_ttft_if_first(task, now_ms);
                task.phase = TaskPhase::CallingClientTool;
                task.client_tool_calls.push(tool_name.to_owned());
            }
        }
        self.hub.notify_change();
    }

    /// Records a validated native MCP client tool call forwarded over SSE/JSON to the caller,
    /// classifying compound orchestrators (`exec`/`execute`/`eval`/`Bash`/shell) and V4A multi-file patches.
    pub fn record_mcp_forwarded_tool(
        &self,
        tool_name: &str,
        arguments: &str,
        is_first_in_prompt_turn: bool,
    ) {
        let now_ms = unix_timestamp_ms();
        let is_compound = is_compound_orchestrator_or_shell_tool(tool_name);
        let patch_files = extract_v4a_patch_file_count(tool_name, arguments);
        {
            let mut guard = match self.hub.inner.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if let Some(task) = guard.active_tasks.get_mut(&self.task_id) {
                let _ = stamp_ttft_if_first(task, now_ms);
                task.phase = TaskPhase::CallingClientTool;
                task.client_tool_calls.push(tool_name.to_owned());
            }
            guard.elastic_io.mcp_forwarded_tool_calls =
                guard.elastic_io.mcp_forwarded_tool_calls.saturating_add(1);
            if is_first_in_prompt_turn {
                guard.elastic_io.mcp_tool_using_turns =
                    guard.elastic_io.mcp_tool_using_turns.saturating_add(1);
            }
            if is_compound {
                guard.elastic_io.mcp_orchestrator_calls =
                    guard.elastic_io.mcp_orchestrator_calls.saturating_add(1);
            }
            if let Some(files) = patch_files {
                guard.elastic_io.mcp_patch_calls =
                    guard.elastic_io.mcp_patch_calls.saturating_add(1);
                guard.elastic_io.mcp_patch_files_total = guard
                    .elastic_io
                    .mcp_patch_files_total
                    .saturating_add(files as u64);
                if files >= 2 {
                    guard.elastic_io.mcp_multi_file_patch_calls = guard
                        .elastic_io
                        .mcp_multi_file_patch_calls
                        .saturating_add(1);
                }
            }
        }
        self.hub.notify_change();
    }

    pub fn record_zero_rtt_search(&self) {
        let now_ms = unix_timestamp_ms();
        {
            let mut guard = match self.hub.inner.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            guard.elastic_io.mcp_zero_rtt_searches =
                guard.elastic_io.mcp_zero_rtt_searches.saturating_add(1);
            if let Some(task) = guard.active_tasks.get_mut(&self.task_id) {
                let _ = stamp_ttft_if_first(task, now_ms);
                task.zero_rtt_mcp_ops = task.zero_rtt_mcp_ops.saturating_add(1);
            }
        }
        self.hub.notify_change();
    }

    pub fn record_zero_rtt_spill_read(&self) {
        let now_ms = unix_timestamp_ms();
        {
            let mut guard = match self.hub.inner.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            guard.elastic_io.mcp_zero_rtt_spill_reads =
                guard.elastic_io.mcp_zero_rtt_spill_reads.saturating_add(1);
            if let Some(task) = guard.active_tasks.get_mut(&self.task_id) {
                let _ = stamp_ttft_if_first(task, now_ms);
                task.zero_rtt_mcp_ops = task.zero_rtt_mcp_ops.saturating_add(1);
            }
        }
        self.hub.notify_change();
    }

    pub fn record_zero_rtt_preflight_heal(&self) {
        let now_ms = unix_timestamp_ms();
        {
            let mut guard = match self.hub.inner.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            guard.elastic_io.mcp_zero_rtt_preflight_heals = guard
                .elastic_io
                .mcp_zero_rtt_preflight_heals
                .saturating_add(1);
            if let Some(task) = guard.active_tasks.get_mut(&self.task_id) {
                let _ = stamp_ttft_if_first(task, now_ms);
                task.zero_rtt_mcp_ops = task.zero_rtt_mcp_ops.saturating_add(1);
            }
        }
        self.hub.notify_change();
    }

    pub fn record_mcp_tool_results(&self, total: usize, spilled: usize) {
        if total == 0 {
            return;
        }
        {
            let mut guard = match self.hub.inner.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            guard.elastic_io.mcp_tool_results_total = guard
                .elastic_io
                .mcp_tool_results_total
                .saturating_add(total as u64);
            guard.elastic_io.mcp_tool_results_spilled = guard
                .elastic_io
                .mcp_tool_results_spilled
                .saturating_add(spilled as u64);
            if spilled > 0
                && let Some(task) = guard.active_tasks.get_mut(&self.task_id)
            {
                task.spilled_tool_results = task.spilled_tool_results.saturating_add(spilled);
            }
        }
        if spilled > 0 {
            self.hub.notify_change();
        }
    }

    pub fn record_tool_delta(&self, delta_chars: usize) {
        if delta_chars == 0 {
            return;
        }
        let mut guard = match self.hub.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if let Some(task) = guard.active_tasks.get_mut(&self.task_id) {
            task.output_chars = task.output_chars.saturating_add(delta_chars);
        }
    }
}

impl Drop for ActiveTaskGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        let now_ms = unix_timestamp_ms();
        {
            let mut guard = match self.hub.inner.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if let Some(mut task) = guard.active_tasks.remove(&self.task_id) {
                task.phase = TaskPhase::Cancelled;
                task.finished_at_unix_ms = Some(now_ms);
                task.elapsed_ms = now_ms.saturating_sub(task.started_at_unix_ms);
                task.error_message = Some("client disconnected or turn cancelled".to_owned());
                push_recent(&mut guard.recent_tasks, task);
            }
            guard.metrics.active_requests = guard.active_tasks.len();
            guard.metrics.cancelled_requests += 1;
        }
        self.hub.notify_change();
    }
}

mod completion;
