use super::*;

/// Central bounded telemetry store and real-time event notifier for the companion web UI.
pub struct TelemetryHub {
    pub(super) inner: Mutex<TelemetryInner>,
    providers: RwLock<Arc<ProviderRuntimeRegistry>>,
    persist_lock: Mutex<u64>,
    context_persist_lock: Mutex<u64>,
    pricing_persist_lock: Mutex<u64>,
    usage_writer: Arc<SnapshotWriter<PreparedLedger>>,
    tool_failure_writer: Arc<SnapshotWriter<PendingLedgerFlush>>,
    /// One permit per full-context capture allowed to wait for, or be in, its disk write.
    pub(super) context_write_slots: Arc<Semaphore>,
    pub(super) settings_path: Option<PathBuf>,
    notify_tx: broadcast::Sender<()>,
    shutdown_tx: watch::Sender<bool>,
}

impl fmt::Debug for TelemetryHub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelemetryHub").finish_non_exhaustive()
    }
}

pub(super) struct TelemetryInner {
    pub(super) metrics: GatewayMetricsSummary,
    pub(super) elastic_io: ElasticIoTelemetry,
    pub(super) cache_store: CacheTelemetryStore,
    pub(super) tool_calls: ToolCallStore,
    pub(super) context_store: ContextCaptureStore,
    pub(super) pricing: PriceBook,
    pub(super) usage: UsageLedger,
    auto_update: Option<AutoUpdateTelemetrySummary>,
    session_contexts: HashMap<String, SessionContextSample>,
    pub(super) active_tasks: BTreeMap<String, TaskSnapshot>,
    pub(super) recent_tasks: VecDeque<TaskSnapshot>,
}

impl TelemetryInner {
    pub(super) fn store_session_sample(&mut self, session_id: &str, sample: SessionContextSample) {
        if !self.session_contexts.contains_key(session_id)
            && self.session_contexts.len() >= MAX_SESSION_CONTEXT_SAMPLES
            && let Some(oldest) = self
                .session_contexts
                .iter()
                .min_by_key(|(_, s)| s.captured_at_unix_ms)
                .map(|(k, _)| k.clone())
        {
            let _ = self.session_contexts.remove(&oldest);
        }
        self.session_contexts.insert(session_id.to_owned(), sample);
    }
}

impl Default for TelemetryHub {
    fn default() -> Self {
        Self::new()
    }
}

impl TelemetryHub {
    #[must_use]
    pub fn new() -> Self {
        Self::with_config(CacheTelemetryConfig::default())
    }

    #[must_use]
    pub fn with_config(config: CacheTelemetryConfig) -> Self {
        Self::with_telemetry_config(TelemetryConfig {
            cache: config,
            ..TelemetryConfig::default()
        })
    }

    #[must_use]
    pub fn with_telemetry_config(config: TelemetryConfig) -> Self {
        let (notify_tx, _) = broadcast::channel(64);
        let (shutdown_tx, _) = watch::channel(false);
        let settings_path = config.cache.settings_path.clone();
        let context_write_slots = Arc::new(Semaphore::new(
            config.context_capture.max_pending_writes.get(),
        ));
        let cache_store = CacheTelemetryStore::from_config(config.cache);
        let tool_calls = ToolCallStore::with_failure_ledger(
            config.tool_calls,
            config.tool_failures_path,
            config.tool_failure_limits,
        );
        Self {
            inner: Mutex::new(TelemetryInner {
                metrics: GatewayMetricsSummary::default(),
                elastic_io: ElasticIoTelemetry::default(),
                cache_store,
                tool_calls,
                context_store: ContextCaptureStore::load(config.context_capture),
                pricing: PriceBook::load(config.pricing_path),
                usage: UsageLedger::load(config.usage_path, unix_timestamp_ms()),
                auto_update: None,
                session_contexts: HashMap::new(),
                active_tasks: BTreeMap::new(),
                recent_tasks: VecDeque::with_capacity(MAX_RECENT_TASKS),
            }),
            providers: RwLock::new(Arc::new(ProviderRuntimeRegistry::default())),
            persist_lock: Mutex::new(0),
            context_persist_lock: Mutex::new(0),
            pricing_persist_lock: Mutex::new(0),
            usage_writer: Arc::new(SnapshotWriter::new(write_usage_snapshot)),
            tool_failure_writer: Arc::new(SnapshotWriter::new(write_tool_failure_snapshot)),
            context_write_slots,
            settings_path,
            notify_tx,
            shutdown_tx,
        }
    }

    pub(super) fn lock_inner(&self) -> std::sync::MutexGuard<'_, TelemetryInner> {
        match self.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        }
    }

    pub(super) fn flush_pending_tool_failures(&self, pending: Option<(u64, PendingLedgerFlush)>) {
        if let Some((seq, flush)) = pending {
            self.tool_failure_writer.submit(seq, flush);
        }
    }

    /// Publishes the latest idle auto-update fleet summary and notifies SSE subscribers.
    pub fn set_auto_update_summary(&self, summary: AutoUpdateTelemetrySummary) {
        self.lock_inner().auto_update = Some(summary);
        self.notify_change();
    }

    /// Returns the most recently published idle auto-update fleet summary, if available.
    #[must_use]
    pub fn auto_update_summary(&self) -> Option<AutoUpdateTelemetrySummary> {
        self.lock_inner().auto_update.clone()
    }

    pub(super) fn flush_prepared_persist(
        &self,
        prepared: Option<(PathBuf, u64, PersistedCacheTelemetryFile)>,
    ) {
        let Some((path, seq, payload)) = prepared else {
            return;
        };
        let mut written_seq = match self.persist_lock.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if seq <= *written_seq {
            return;
        }
        match persist_cache_file_atomic(&path, &payload) {
            Ok(()) => {
                *written_seq = seq;
            }
            Err(err) => {
                tracing::warn!(
                    path = %path.display(),
                    error = ?err,
                    "failed to persist cache telemetry store"
                );
            }
        }
    }

    /// Hands a usage ledger snapshot to the background writer.
    pub(super) fn persist_usage(&self, prepared: Option<PreparedLedger>) {
        if let Some(prepared) = prepared {
            self.usage_writer.submit(prepared.seq, prepared);
        }
    }

    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<()> {
        self.notify_tx.subscribe()
    }

    pub fn notify_change(&self) {
        let _ = self.notify_tx.send(());
    }

    /// Subscribes to gateway shutdown so long-lived telemetry SSE streams close immediately
    /// instead of blocking `axum`'s graceful connection drain.
    /// Returns the active multi-provider runtime registry attached to this hub.
    #[must_use]
    pub fn provider_registry(&self) -> Arc<ProviderRuntimeRegistry> {
        match self.providers.read() {
            Ok(g) => Arc::clone(&g),
            Err(p) => Arc::clone(&p.into_inner()),
        }
    }

    /// Attaches a disk-backed or pre-configured [`ProviderRuntimeRegistry`] to this hub.
    pub fn set_provider_registry(&self, registry: Arc<ProviderRuntimeRegistry>) {
        match self.providers.write() {
            Ok(mut g) => *g = registry,
            Err(p) => *p.into_inner() = registry,
        }
        self.notify_change();
    }

    #[must_use]
    pub fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    /// Signals all open telemetry SSE streams to close cleanly.
    pub fn signal_shutdown(&self) {
        let _ = self.shutdown_tx.send_replace(true);
    }

    /// Records a turn rejected before its driver started (unroutable provider, unknown
    /// continuation, missing endpoint or key, unsupported dialect) as a failed task so failure
    /// capture keeps its request. `route` and `opt_mode` are `None` when no provider was resolved.
    #[expect(
        clippy::too_many_arguments,
        reason = "a rejected turn records each routing decision made before it failed"
    )]
    pub fn record_rejected_turn(
        self: &Arc<Self>,
        task_id: String,
        protocol: TaskProtocol,
        provider_id: Option<&str>,
        route: Option<liftgate_types::provider::ProviderRouteSource>,
        opt_mode: Option<OptimizationMode>,
        req: &NormalizedTurnRequest,
        error_message: String,
    ) {
        let guard = self.begin_task(
            task_id,
            protocol,
            req.stream,
            req.requested_model.clone().unwrap_or_default(),
            req.auxiliary_task,
            &req.messages,
        );
        if let Some(provider_id) = provider_id {
            guard.set_provider(provider_id, route, opt_mode);
        }
        if let Some(harness) = req.detected_harness {
            guard.set_tool_context(harness.id(), None, 0);
        }
        guard.fail_with_context(
            error_message,
            Some(TurnCompletionDiagnostics::for_failure(req, None)),
        );
    }

    /// Records an authenticated turn whose body could not be parsed or normalized (malformed
    /// JSON, unknown item shape, no input, unsupported image URL) as a failed task; failure
    /// capture keeps the body verbatim, up to 8 MiB, with the error.
    /// `provider_id` is `None` when the body failed before routing (recorded as `unresolved`).
    pub fn record_unparsed_turn(
        self: &Arc<Self>,
        task_id: String,
        protocol: TaskProtocol,
        requested_model: Option<String>,
        provider_id: Option<&str>,
        raw_body: &[u8],
        error_message: String,
    ) {
        let guard = self.begin_task(
            task_id,
            protocol,
            false,
            requested_model.unwrap_or_default(),
            None,
            &[],
        );
        guard.set_provider(provider_id.unwrap_or("unresolved"), None, None);
        guard.fail_with_raw_request(error_message, raw_body);
    }

    /// Registers a newly arrived API turn and returns an RAII `ActiveTaskGuard` that guarantees
    /// cleanup into `recent_tasks` even on SSE client disconnect, timeout, or early `?`.
    #[must_use]
    pub fn begin_task(
        self: &Arc<Self>,
        task_id: String,
        protocol: TaskProtocol,
        stream: bool,
        requested_model: String,
        auxiliary_task: Option<AuxiliaryTaskKind>,
        messages: &[CanonicalMessage],
    ) -> ActiveTaskGuard {
        let now_ms = unix_timestamp_ms();
        let prompt_preview = extract_last_user_preview(messages);
        let requested_model_for_ctx = requested_model.clone();

        let snapshot = TaskSnapshot {
            task_id: task_id.clone(),
            provider_id: "agy".to_owned(),
            route: None,
            optimization_mode: None,
            protocol,
            stream,
            requested_model: requested_model.clone(),
            resolved_model: requested_model,
            session_id: None,
            session_reused: false,
            harness_profile: None,
            auxiliary_task,
            phase: TaskPhase::InitializingSession,
            started_at_unix_ms: now_ms,
            finished_at_unix_ms: None,
            elapsed_ms: 0,
            ttft_ms: None,
            thought_chars: 0,
            output_chars: 0,
            client_tool_calls: Vec::new(),
            native_web_searches: 0,
            native_web_fetches: 0,
            vision_offloaded_images: 0,
            zero_rtt_mcp_ops: 0,
            spilled_tool_results: 0,
            prompt_preview,
            output_preview: String::new(),
            stop_reason: None,
            error_message: None,
            usage: None,
            cache_hit_rate_bps: None,
            cost_usd: None,
        };

        let (capturing, pending_failure_flush) = {
            let mut guard = self.lock_inner();
            guard.metrics.total_requests += 1;
            match protocol {
                TaskProtocol::OpenaiResponses => guard.metrics.openai_requests += 1,
                TaskProtocol::AnthropicMessages => guard.metrics.anthropic_requests += 1,
            }
            if guard.tool_calls.pending_count() > 0 {
                guard.tool_calls.sweep_stale(now_ms);
                let _ = guard.tool_calls.complete_from_messages(messages, now_ms);
            }
            let pending_flush = guard.tool_calls.take_pending_failure_flush();
            guard.active_tasks.insert(task_id.clone(), snapshot);
            guard.metrics.active_requests = guard.active_tasks.len();
            // Failure-only capture also needs the turn's forwarded tools and output text.
            let cap = auxiliary_task.is_none()
                && (guard.context_store.is_capturing() || guard.context_store.captures_failures());
            (cap, pending_flush)
        };
        self.flush_pending_tool_failures(pending_failure_flush);
        self.notify_change();

        ActiveTaskGuard {
            hub: Arc::clone(self),
            tool_ctx: Mutex::new(ToolCallTaskContext {
                task_id: task_id.clone(),
                provider_id: "agy".to_owned(),
                session_id: None,
                model_id: requested_model_for_ctx,
                harness_profile: GENERIC_HARNESS_PROFILE,
                orchestrator_mode: None,
                turn_index: 0,
            }),
            next_tool_step: AtomicU32::new(0),
            text_capture: capturing.then(|| Mutex::new(TurnTextCapture::default())),
            upstream_wire: Mutex::new(None),
            task_id,
            armed: true,
        }
    }

    /// Returns a copy of cumulative Elastic I/O & `agy acp 1.5.18` MCP virtualization counters.
    #[must_use]
    pub fn elastic_io_snapshot(&self) -> ElasticIoTelemetry {
        let guard = match self.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard.elastic_io
    }

    /// Records registration of a new MCP-bridged session (`1:1` Direct Passthrough vs `ns__*` Virtualized).
    pub fn record_mcp_session_registered(&self, is_passthrough: bool) {
        {
            let mut guard = match self.inner.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if is_passthrough {
                guard.elastic_io.passthrough_sessions =
                    guard.elastic_io.passthrough_sessions.saturating_add(1);
            } else {
                guard.elastic_io.virtualized_sessions =
                    guard.elastic_io.virtualized_sessions.saturating_add(1);
            }
        }
        self.notify_change();
    }

    /// Records creation of a new lossless context spill file in `~/.liftgate/spills`.
    pub fn record_context_spill(&self, bytes: u64) {
        let mut guard = match self.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard.elastic_io.context_spills_created =
            guard.elastic_io.context_spills_created.saturating_add(1);
        guard.elastic_io.context_spills_bytes =
            guard.elastic_io.context_spills_bytes.saturating_add(bytes);
    }

    // ---- per-call tool I/O -------------------------------------------------------------

    /// Ring-buffer status; also resolves calls that stayed pending past their TTL.
    #[must_use]
    pub fn tool_call_summary(&self) -> ToolCallTelemetrySummary {
        let mut guard = self.lock_inner();
        guard.tool_calls.sweep_stale(unix_timestamp_ms());
        guard.tool_calls.summary()
    }

    /// Tool calls changed after `since` (all retained calls when `None`), oldest first.
    #[must_use]
    pub fn tool_calls(&self, since: Option<u64>) -> ToolCallsResponse {
        self.lock_inner().tool_calls.list(since)
    }

    #[must_use]
    pub fn tool_call_detail(&self, call_id: &str) -> Option<ToolCallDetail> {
        self.lock_inner().tool_calls.detail(call_id)
    }

    /// Durable failed tool-call records retained in `tool-failures.jsonl`, newest first.
    #[must_use]
    pub fn persisted_tool_failures(&self, limit: usize) -> PersistedToolFailuresResponse {
        let mut guard = self.lock_inner();
        guard.tool_calls.sweep_stale(unix_timestamp_ms());
        PersistedToolFailuresResponse {
            summary: guard.tool_calls.summary(),
            entries: guard.tool_calls.persisted_failures(limit),
        }
    }

    /// Clears the durable `tool-failures.jsonl` ledger and schedules an atomic truncation write.
    pub fn clear_persisted_tool_failures(&self) -> ToolCallTelemetrySummary {
        let (summary, pending_flush) = {
            let mut guard = self.lock_inner();
            let flush = guard.tool_calls.clear_persisted_failures();
            (guard.tool_calls.summary(), flush)
        };
        self.flush_pending_tool_failures(pending_flush);
        self.notify_change();
        summary
    }

    /// Completes a client round-trip with the result the caller returned. When the request scan
    /// already completed it, attaches the gateway-forwarded output and spill state.
    pub fn finish_client_tool_call(
        &self,
        call_id: &str,
        raw_output: &str,
        forwarded_output: Option<&str>,
        is_error: bool,
        spilled: bool,
        images: Vec<crate::tool_calls::ToolOutputImage>,
    ) {
        let state = self.lock_inner().tool_calls.is_pending(call_id);
        let (changed, pending_flush) = match state {
            None => (false, None),
            Some(true) => {
                let mut outcome = ToolCallOutcome::from_client(raw_output, is_error);
                outcome.spilled = spilled;
                outcome.forwarded_output = forwarded_output.map(str::to_owned);
                outcome.images = images;
                let mut guard = self.lock_inner();
                let did_change = guard
                    .tool_calls
                    .complete(call_id, outcome, unix_timestamp_ms());
                let flush = guard.tool_calls.take_pending_failure_flush();
                (did_change, flush)
            }
            Some(false) => (
                self.lock_inner().tool_calls.record_forwarded_output(
                    call_id,
                    forwarded_output,
                    spilled,
                ),
                None,
            ),
        };
        self.flush_pending_tool_failures(pending_flush);
        if changed {
            self.notify_change();
        }
    }

    // ---- session context composition ---------------------------------------------------

    /// Latest context composition recorded for `session_id`.
    #[must_use]
    pub fn session_context_sample(&self, session_id: &str) -> Option<SessionContextSample> {
        self.lock_inner().session_contexts.get(session_id).cloned()
    }

    // ---- usage & pricing ---------------------------------------------------------------

    /// Reset epoch of the usage ledger, captured when an MCP cascade starts so its final drift
    /// correction is dropped if usage was reset in between.
    #[must_use]
    pub fn usage_epoch(&self) -> u64 {
        self.lock_inner().usage.epoch()
    }

    /// Usage totals and their cost, carried on every snapshot.
    #[must_use]
    pub fn usage_summary(&self) -> UsageSummary {
        let guard = self.lock_inner();
        guard.usage.report(&guard.pricing, None).summary
    }

    /// Per-model usage and cost: everything recorded, or the usage within `[from, to)`.
    #[must_use]
    pub fn usage_report(&self, range: Option<(u64, u64)>) -> UsageResponse {
        let guard = self.lock_inner();
        guard.usage.report(&guard.pricing, range)
    }

    /// Usage per interval between consecutive `bounds`, e.g. the caller's local days.
    #[must_use]
    pub fn usage_series(&self, bounds: &[u64]) -> UsageSeriesResponse {
        let guard = self.lock_inner();
        guard.usage.series(&guard.pricing, bounds)
    }

    /// Prices of every shipped family plus every catalog, recorded, or custom-priced model.
    #[must_use]
    pub fn pricing_report(&self, catalog: &[AvailableModel]) -> PricingResponse {
        let guard = self.lock_inner();
        guard
            .pricing
            .report(catalog, &guard.usage, unix_timestamp_ms())
    }

    /// Sets (`Some`) or clears (`None`) the custom price of a pricing key and persists the price
    /// book.
    pub fn set_custom_price(&self, key: &str, price: Option<ModelPrice>) -> PriceUpdate {
        let (outcome, prepared) = {
            let mut guard = self.lock_inner();
            let outcome = guard.pricing.set(key, price);
            let prepared = if outcome == PriceUpdate::Changed {
                guard.pricing.prepare_persist()
            } else {
                None
            };
            (outcome, prepared)
        };
        if let Some((path, seq, bytes)) = prepared {
            let mut written_seq = match self.pricing_persist_lock.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if seq > *written_seq {
                match write_bytes_atomic_private(&path, &bytes) {
                    Ok(()) => *written_seq = seq,
                    Err(err) => tracing::warn!(
                        path = %path.display(),
                        error = ?err,
                        "failed to persist model pricing"
                    ),
                }
            }
        }
        if outcome == PriceUpdate::Changed {
            self.notify_change();
        }
        outcome
    }

    /// Drops all recorded usage and starts counting again now.
    pub fn reset_usage(&self) -> UsageSummary {
        let now_ms = unix_timestamp_ms();
        let (summary, prepared) = {
            let mut guard = self.lock_inner();
            guard.usage.reset(now_ms);
            let summary = guard.usage.report(&guard.pricing, None).summary;
            (summary, guard.usage.prepare_persist())
        };
        self.persist_usage(prepared);
        self.notify_change();
        summary
    }

    // ---- full-context capture ----------------------------------------------------------

    #[must_use]
    pub fn context_capture_summary(&self) -> ContextCaptureSummary {
        self.lock_inner().context_store.summary()
    }

    /// Captured turns, newest first.
    #[must_use]
    pub fn context_captures(&self) -> ContextCapturesResponse {
        self.lock_inner().context_store.list()
    }

    /// Loads the payload of a captured turn; `Ok(None)` when the turn is not captured.
    pub fn context_capture_detail(
        &self,
        task_id: &str,
    ) -> Result<Option<ContextCaptureDetailResponse>, ContextCaptureIoError> {
        let located = self.lock_inner().context_store.locate(task_id);
        match located {
            Some((record, path)) => read_payload(record, &path).map(Some),
            None => Ok(None),
        }
    }

    /// Updates capture settings at runtime, enforcing a smaller quota immediately and syncing
    /// `settings.json` (and this process' `daemon.json`).
    pub fn update_context_capture(&self, update: ContextCaptureUpdate) -> ContextCaptureSummary {
        let (summary, evicted, prepared, dir, settings) = {
            let mut guard = self.lock_inner();
            let evicted = guard.context_store.update_config(update);
            let prepared = if evicted.is_empty() {
                None
            } else {
                guard.context_store.prepare_index()
            };
            (
                guard.context_store.summary(),
                evicted,
                prepared,
                guard.context_store.dir().map(Path::to_path_buf),
                guard.context_store.settings(),
            )
        };
        remove_capture_files(dir.as_deref(), &evicted);
        self.flush_context_index(prepared);
        if let Some(path) = self.settings_path.as_deref() {
            let ContextCaptureUpdate {
                enabled,
                capture_failures,
                max_records,
                max_disk,
            } = settings;
            sync_settings_json_fields(
                path,
                &[
                    ("capture_full_context", serde_json::Value::from(enabled)),
                    (
                        "capture_failed_turns",
                        serde_json::Value::from(capture_failures),
                    ),
                    (
                        "max_context_captures",
                        serde_json::Value::from(max_records.map(ContextCaptureRecordLimit::get)),
                    ),
                    (
                        "max_context_capture_mib",
                        serde_json::Value::from(max_disk.map(ContextCaptureDiskMib::get)),
                    ),
                ],
            );
        }
        self.notify_change();
        summary
    }

    /// Deletes every captured payload.
    pub fn clear_context_captures(&self) -> ContextCaptureSummary {
        let (summary, cleared, prepared, dir) = {
            let mut guard = self.lock_inner();
            let cleared = guard.context_store.clear();
            let prepared = guard.context_store.prepare_index();
            (
                guard.context_store.summary(),
                cleared,
                prepared,
                guard.context_store.dir().map(Path::to_path_buf),
            )
        };
        remove_capture_files(dir.as_deref(), &cleared);
        self.flush_context_index(prepared);
        self.notify_change();
        summary
    }

    fn flush_context_index(&self, prepared: Option<(PathBuf, u64, Vec<u8>)>) {
        let Some((path, seq, bytes)) = prepared else {
            return;
        };
        let mut written_seq = match self.context_persist_lock.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if seq <= *written_seq {
            return;
        }
        match write_bytes_atomic_private(&path, &bytes) {
            Ok(()) => *written_seq = seq,
            Err(err) => tracing::warn!(
                path = %path.display(),
                error = ?err,
                "failed to persist full-context capture index"
            ),
        }
    }

    /// Writes a capture off the async workers when a runtime is available.
    pub(super) fn persist_context_capture(self: &Arc<Self>, capture: PendingContextCapture) {
        let hub = Arc::clone(self);
        let job = move || hub.write_context_capture(capture);
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => drop(handle.spawn_blocking(job)),
            Err(_) => job(),
        }
    }

    fn write_context_capture(&self, capture: PendingContextCapture) {
        // `_slot` is held until this write finishes, bounding payloads waiting on the disk.
        let PendingContextCapture {
            slot: _slot,
            ticket,
            mut record,
            payload,
        } = capture;
        let dir = {
            let guard = self.lock_inner();
            if !guard.context_store.accepts(ticket) {
                // Cleared or switched off since this turn completed.
                return;
            }
            let Some(dir) = guard.context_store.dir().map(Path::to_path_buf) else {
                return;
            };
            dir
        };
        let Some(file_name) = payload_file_name(&record.task_id) else {
            tracing::warn!(task_id = %record.task_id, "skipping full-context capture with unusable task id");
            return;
        };
        let bytes = match encode_payload(&record.task_id, &payload) {
            Ok(bytes) => bytes,
            Err(err) => {
                tracing::warn!(error = ?err, "failed to encode full-context capture");
                return;
            }
        };
        drop(payload);
        let payload_path = dir.join(file_name);
        if let Err(err) = write_bytes_atomic_private(&payload_path, &bytes) {
            tracing::warn!(error = ?err, "failed to write full-context capture");
            return;
        }
        record.payload_bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        let committed = {
            let mut guard = self.lock_inner();
            match guard.context_store.commit(ticket, record) {
                CaptureCommit::Stored(evicted) => {
                    Some((evicted, guard.context_store.prepare_index()))
                }
                CaptureCommit::Stale => None,
            }
        };
        let Some((evicted, prepared)) = committed else {
            // Cleared or switched off while the payload was being written: it must not survive.
            let _ = fs::remove_file(&payload_path);
            return;
        };
        remove_capture_files(Some(&dir), &evicted);
        self.flush_context_index(prepared);
        self.notify_change();
    }

    /// Returns `(metrics, cache_telemetry, active_tasks, recent_tasks)` with live `elapsed_ms`.
    #[must_use]
    pub fn snapshot_tasks(
        &self,
    ) -> (
        GatewayMetricsSummary,
        CacheTelemetrySummary,
        Vec<TaskSnapshot>,
        Vec<TaskSnapshot>,
    ) {
        let now_ms = unix_timestamp_ms();
        let guard = match self.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };

        let mut active: Vec<TaskSnapshot> = guard
            .active_tasks
            .values()
            .cloned()
            .map(|mut t| {
                t.elapsed_ms = now_ms.saturating_sub(t.started_at_unix_ms);
                t
            })
            .collect();
        active.sort_by_key(|b| std::cmp::Reverse(b.started_at_unix_ms));

        let recent: Vec<TaskSnapshot> = guard
            .recent_tasks
            .iter()
            .rev()
            .cloned()
            .map(|mut t| {
                // Priced on read, so a price edit shows up on every listed request at once.
                t.cost_usd = t.usage.and_then(|usage| {
                    guard.pricing.cost_of(
                        &t.resolved_model,
                        &UsageTokens::from_acp(&usage),
                        t.finished_at_unix_ms.unwrap_or(now_ms),
                    )
                });
                t
            })
            .collect();
        let mut metrics = guard.metrics;
        metrics.active_requests = active.len();
        let cache_summary = guard.cache_store.summary();

        (metrics, cache_summary, active, recent)
    }
}

mod cache_metrics;
