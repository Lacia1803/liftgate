use super::*;

impl LiveAcpClient {
    /// Spawns `agy acp`, attaches a Job Object / process group, completes `initialize`,
    /// and probes the initial `availableModels` catalog.
    pub async fn spawn_and_init(cfg: LiveAcpConfig) -> Result<Self, AcpError> {
        let initial_gen = Arc::new(LiveAcpGeneration::spawn_and_handshake(1, &cfg).await?);
        let (models_tx, models_rx) = watch::channel::<Arc<[AvailableModel]>>(Arc::from([]));
        let initial_auto_update = cfg.auto_update_enabled;

        let client = Self {
            cfg,
            auto_update_enabled: std::sync::atomic::AtomicBool::new(initial_auto_update),
            next_gen_id: AtomicU64::new(2),
            generation: std::sync::RwLock::new(initial_gen),
            respawn_lock: tokio::sync::Mutex::new(()),
            models_tx,
            models_rx,
            auto_update_state: Mutex::new(AutoUpdateTelemetryState::default()),
        };

        // Warm up model catalog so `GET /v1/models` immediately sees all account models; if `agy`
        // requires interactive login first, log a clear hint instead of failing gateway startup.
        match client
            .active_gen()
            .create_session_once("", &[], &client.models_tx)
            .await
        {
            Ok(probe_session) => {
                let _ = client.close_session_inner(&probe_session.session_id).await;
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "initial model catalog probe deferred (run `lg agy login` if sign-in is required); gateway will auto-reconnect on next request"
                );
            }
        }

        Ok(client)
    }

    #[must_use]
    pub fn binary_path(&self) -> &Path {
        &self.cfg.binary_path
    }

    #[must_use]
    pub fn agy_proxy(&self) -> Option<&ProxyUrl> {
        self.cfg.agy_proxy.as_ref()
    }

    /// Dynamically updates the advertised `agy` idle auto-update toggle without restarting `agy acp`.
    pub fn set_auto_update_enabled(&self, enabled: bool) {
        self.auto_update_enabled
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
    }

    #[must_use]
    pub fn is_auto_update_enabled(&self) -> bool {
        self.auto_update_enabled
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Returns the `agentInfo.version` reported by the active `agy acp` handshake, if available.
    #[must_use]
    pub fn current_agent_version(&self) -> Option<String> {
        let active = self.active_gen();
        let guard = match active.inner.agent_meta.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard.2.clone()
    }

    /// Returns `(rpc_pending_in_flight, active_prompt_streams)` on the active ACP generation.
    #[must_use]
    pub fn active_activity_counts(&self) -> (usize, usize) {
        let active = self.active_gen();
        let rpc_pending = match active.inner.pending.lock() {
            Ok(g) => g.len(),
            Err(p) => p.into_inner().len(),
        };
        let streams = match active.inner.session_streams.lock() {
            Ok(g) => g.len(),
            Err(p) => p.into_inner().len(),
        };
        (rpc_pending, streams)
    }

    pub fn record_auto_update_check(&self, latest_version: Option<String>, note: Option<String>) {
        let mut guard = match self.auto_update_state.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard.last_update_check_unix_ms = Some(unix_timestamp_ms());
        if latest_version.is_some() {
            guard.latest_known_version = latest_version;
        }
        guard.auto_update_note = note;
    }

    pub fn record_auto_update_applied(
        &self,
        previous_version: String,
        new_version: String,
        note: Option<String>,
    ) {
        let now = unix_timestamp_ms();
        let mut guard = match self.auto_update_state.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard.last_update_check_unix_ms = Some(now);
        guard.last_auto_update_unix_ms = Some(now);
        guard.last_auto_updated_from = Some(previous_version);
        guard.latest_known_version = Some(new_version);
        guard.auto_update_note = note;
    }

    /// Safely shuts down the active `agy acp` process tree while the gateway is completely idle,
    /// runs `swap_binary` to replace the executable on disk (releasing Windows `.exe` locks),
    /// and immediately spawns & handshakes a fresh `agy acp` generation with automatic rollback.
    pub async fn hot_swap_binary_when_idle<CheckIdle, SwapFn>(
        &self,
        pool: &SessionPool,
        auto_update_record: Option<(String, String, Option<String>)>,
        is_still_idle: CheckIdle,
        swap_binary: SwapFn,
    ) -> Result<Option<String>, AcpError>
    where
        CheckIdle: Fn() -> bool,
        SwapFn: FnOnce(&Path) -> std::io::Result<BinarySwapGuard>,
    {
        let _guard = self.respawn_lock.lock().await;
        if !is_still_idle()
            || self.active_activity_counts() != (0, 0)
            || pool.idle_and_active_counts().0 > 0
            || pool.suspended_count() > 0
        {
            return Ok(None);
        }

        let idle_entries = pool.take_all_idle_sessions();
        for entry in &idle_entries {
            let _ = self.close_session_inner(&entry.session_id).await;
        }

        if !is_still_idle()
            || self.active_activity_counts() != (0, 0)
            || pool.idle_and_active_counts().0 > 0
            || pool.suspended_count() > 0
        {
            return Ok(None);
        }

        let previous = self.active_gen();
        previous.shutdown().await;

        let swap_guard = match swap_binary(&self.cfg.binary_path) {
            Ok(g) => g,
            Err(source) => {
                let recovery_id = self.next_gen_id.fetch_add(1, Ordering::Relaxed);
                if let Ok(recovered) =
                    LiveAcpGeneration::spawn_and_handshake(recovery_id, &self.cfg).await
                {
                    let mut write_guard = match self.generation.write() {
                        Ok(g) => g,
                        Err(p) => p.into_inner(),
                    };
                    *write_guard = Arc::new(recovered);
                }
                return Err(AcpError::SpawnProcess {
                    path: self.cfg.binary_path.clone(),
                    source,
                });
            }
        };

        let new_id = self.next_gen_id.fetch_add(1, Ordering::Relaxed);
        match LiveAcpGeneration::spawn_and_handshake(new_id, &self.cfg).await {
            Ok(fresh_raw) => {
                swap_guard.commit();
                let fresh = Arc::new(fresh_raw);
                if let Ok(probe) = fresh.create_session_once("", &[], &self.models_tx).await {
                    let _: Result<serde::de::IgnoredAny, AcpError> = fresh
                        .inner
                        .call_rpc(
                            "session/close",
                            SessionCloseParams {
                                session_id: probe.session_id.as_str(),
                            },
                        )
                        .await;
                }
                if let Some((previous_version, new_version, note)) = auto_update_record {
                    self.record_auto_update_applied(previous_version, new_version, note);
                }
                {
                    let mut write_guard = match self.generation.write() {
                        Ok(g) => g,
                        Err(p) => p.into_inner(),
                    };
                    *write_guard = Arc::clone(&fresh);
                }
                Ok(Some(
                    self.current_agent_version()
                        .unwrap_or_else(|| "updated".to_owned()),
                ))
            }
            Err(spawn_err) => {
                drop(swap_guard);
                let recovery_id = self.next_gen_id.fetch_add(1, Ordering::Relaxed);
                if let Ok(recovered) =
                    LiveAcpGeneration::spawn_and_handshake(recovery_id, &self.cfg).await
                {
                    let mut write_guard = match self.generation.write() {
                        Ok(g) => g,
                        Err(p) => p.into_inner(),
                    };
                    *write_guard = Arc::new(recovered);
                }
                Err(spawn_err)
            }
        }
    }

    fn active_gen(&self) -> Arc<LiveAcpGeneration> {
        match self.generation.read() {
            Ok(g) => Arc::clone(&*g),
            Err(poisoned) => Arc::clone(&*poisoned.into_inner()),
        }
    }

    async fn respawn_if_still_on(
        &self,
        failed_gen_id: u64,
    ) -> Result<Arc<LiveAcpGeneration>, AcpError> {
        let _guard = self.respawn_lock.lock().await;
        let current = self.active_gen();
        if current.id != failed_gen_id {
            return Ok(current);
        }

        let new_id = self.next_gen_id.fetch_add(1, Ordering::Relaxed);
        tracing::info!(
            previous_generation = failed_gen_id,
            new_generation = new_id,
            "respawning `agy acp` subprocess to recover transport/authentication state"
        );
        let fresh = Arc::new(LiveAcpGeneration::spawn_and_handshake(new_id, &self.cfg).await?);
        let old = {
            let mut write_guard = match self.generation.write() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            std::mem::replace(&mut *write_guard, Arc::clone(&fresh))
        };
        old.shutdown().await;
        Ok(fresh)
    }

    /// Gracefully shuts down background tasks and terminates the active ACP process group.
    pub async fn shutdown(&self) {
        let active = self.active_gen();
        active.shutdown().await;
    }

    /// Gracefully shuts down background tasks and terminates the ACP process group.
    pub async fn close(self) -> Result<(), AcpError> {
        self.shutdown().await;
        Ok(())
    }

    async fn create_session_resilient(
        &self,
        system_append: &str,
        mcp_servers: &[McpServerConfig],
    ) -> Result<SessionNewResult, AcpError> {
        let current = self.active_gen();
        match current
            .create_session_once(system_append, mcp_servers, &self.models_tx)
            .await
        {
            Ok(res) => Ok(res),
            Err(err) if should_respawn_on_session_new_error(&err) => {
                let fresh = self.respawn_if_still_on(current.id).await?;
                fresh
                    .create_session_once(system_append, mcp_servers, &self.models_tx)
                    .await
            }
            Err(err) => Err(err),
        }
    }

    async fn close_session_inner(&self, session_id: &SessionId) -> Result<(), AcpError> {
        let active = self.active_gen();
        let _: serde::de::IgnoredAny = active
            .inner
            .call_rpc(
                "session/close",
                SessionCloseParams {
                    session_id: session_id.as_str(),
                },
            )
            .await?;
        Ok(())
    }
}

const fn should_respawn_on_session_new_error(err: &AcpError) -> bool {
    matches!(
        err,
        AcpError::TransportClosed | AcpError::Rpc { code: -32000, .. }
    )
}

impl liftgate_agy_instances::ManagedAgyBackend for LiveAcpClient {
    async fn shutdown(&self) {
        LiveAcpClient::shutdown(self).await;
    }
}

impl AcpBackend for Arc<LiveAcpClient> {
    fn available_models(&self) -> Vec<AvailableModel> {
        self.models_rx.borrow().to_vec()
    }

    fn agy_launch(&self) -> Option<AgyLaunch> {
        Some(AgyLaunch {
            binary: self.cfg.binary_path.clone(),
            proxy: self.cfg.agy_proxy.clone(),
        })
    }

    async fn refresh_models_if_empty(&self) -> Vec<AvailableModel> {
        let existing = self.available_models();
        if !existing.is_empty() {
            return existing;
        }
        if let Ok(probe) = self.create_session_resilient("", &[]).await {
            let _ = self.close_session_inner(&probe.session_id).await;
        }
        self.available_models()
    }

    async fn create_session(&self, system_append: &str) -> Result<SessionNewResult, AcpError> {
        self.create_session_resilient(system_append, &[]).await
    }

    async fn create_session_with_mcp(
        &self,
        system_append: &str,
        mcp_servers: &[McpServerConfig],
    ) -> Result<SessionNewResult, AcpError> {
        self.create_session_resilient(system_append, mcp_servers)
            .await
    }

    async fn set_session_model(
        &self,
        session_id: &SessionId,
        model_id: &ModelId,
    ) -> Result<(), AcpError> {
        let active = self.active_gen();
        let _: serde::de::IgnoredAny = active
            .inner
            .call_rpc(
                "session/set_model",
                SessionSetModelParams {
                    session_id: session_id.as_str(),
                    model_id: model_id.as_str(),
                },
            )
            .await?;
        Ok(())
    }

    async fn set_session_mode(
        &self,
        session_id: &SessionId,
        mode_id: &AcpModeId,
    ) -> Result<(), AcpError> {
        let active = self.active_gen();
        let _: serde::de::IgnoredAny = active
            .inner
            .call_rpc(
                "session/set_mode",
                SessionSetModeParams {
                    session_id: session_id.as_str(),
                    mode_id: mode_id.as_str(),
                },
            )
            .await?;
        Ok(())
    }

    async fn start_prompt(
        &self,
        session_id: &SessionId,
        prompt: &[AcpPromptBlock],
        updates_tx: mpsc::Sender<SessionUpdatePayload>,
    ) -> Result<PromptTurnResult, AcpError> {
        let active = self.active_gen();
        let _slot_guard = {
            match active.inner.session_streams.lock() {
                Ok(mut guard) => {
                    guard.insert(session_id.clone(), updates_tx);
                }
                Err(poisoned) => {
                    poisoned.into_inner().insert(session_id.clone(), updates_tx);
                }
            }
            StreamSlotGuard {
                map: Arc::clone(&active.inner.session_streams),
                session_id: session_id.clone(),
            }
        };

        active
            .inner
            .call_rpc(
                "session/prompt",
                SessionPromptParams {
                    session_id: session_id.as_str(),
                    prompt,
                },
            )
            .await
    }

    fn cancel_prompt_nonblocking(&self, session_id: &SessionId) {
        let active = self.active_gen();
        let _ = active
            .inner
            .abort_tx
            .try_send(AbortCommand::CancelOnly(session_id.clone()));
    }

    fn cancel_prompt_for_reuse(&self, session_id: &SessionId) -> bool {
        let active = self.active_gen();
        active
            .inner
            .abort_tx
            .try_send(AbortCommand::CancelOnly(session_id.clone()))
            .is_ok()
    }

    fn abort_session_nonblocking(&self, session_id: &SessionId) {
        let active = self.active_gen();
        let _ = active
            .inner
            .abort_tx
            .try_send(AbortCommand::CancelAndClose(session_id.clone()));
    }

    async fn close_session(&self, session_id: &SessionId) -> Result<(), AcpError> {
        self.close_session_inner(session_id).await
    }

    fn recent_stderr_since(&self, since_unix_ms: u64) -> Vec<String> {
        let active = self.active_gen();
        let guard = match active.inner.stderr_log.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        guard
            .iter()
            .filter(|entry| entry.timestamp_unix_ms >= since_unix_ms)
            .map(|entry| entry.line.clone())
            .collect()
    }

    fn process_telemetry(&self, default_model: &str, acp_mode: &str) -> AcpProcessTelemetry {
        (**self).process_telemetry(default_model, acp_mode)
    }
}

impl LiveAcpClient {
    #[must_use]
    pub fn process_telemetry(&self, default_model: &str, acp_mode: &str) -> AcpProcessTelemetry {
        let active = self.active_gen();
        let inner = &active.inner;
        let now_ms = unix_timestamp_ms();
        let uptime_secs = now_ms.saturating_sub(inner.started_at_unix_ms) / 1000;
        let (protocol_version, agent_name, agent_version) = match inner.agent_meta.lock() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        };
        let rpc_pending_in_flight = match inner.pending.lock() {
            Ok(g) => g.len(),
            Err(p) => p.into_inner().len(),
        };
        let active_prompt_streams = match inner.session_streams.lock() {
            Ok(g) => g.len(),
            Err(p) => p.into_inner().len(),
        };
        let recent_stderr = match inner.stderr_log.lock() {
            Ok(g) => g.iter().cloned().collect(),
            Err(p) => p.into_inner().iter().cloned().collect(),
        };
        let auto_meta = match self.auto_update_state.lock() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        };

        AcpProcessTelemetry {
            connected: !inner.stdin_tx.is_closed() && !active.cancel.is_cancelled(),
            pid: inner.child_pid,
            binary_path: inner.binary_path.as_ref().to_owned(),
            session_cwd: inner.session_cwd.as_ref().to_owned(),
            os: Cow::Borrowed(std::env::consts::OS),
            arch: Cow::Borrowed(std::env::consts::ARCH),
            supervision_strategy: Cow::Borrowed(supervision_strategy_name()),
            protocol_version,
            agent_name,
            agent_version,
            started_at_unix_ms: inner.started_at_unix_ms,
            uptime_secs,
            default_model: default_model.to_owned(),
            acp_mode: acp_mode.to_owned(),
            rpc_requests_sent: inner.rpc_stats.requests_sent.load(Ordering::Relaxed),
            rpc_responses_received: inner.rpc_stats.responses_received.load(Ordering::Relaxed),
            rpc_notifications_received: inner
                .rpc_stats
                .notifications_received
                .load(Ordering::Relaxed),
            rpc_pending_in_flight,
            active_prompt_streams,
            recent_stderr,
            agy_proxy: self
                .cfg
                .agy_proxy
                .as_ref()
                .map(|p| p.redacted_display().into_owned()),
            auto_update_enabled: self.is_auto_update_enabled(),
            latest_known_version: auto_meta.latest_known_version,
            last_update_check_unix_ms: auto_meta.last_update_check_unix_ms,
            last_auto_update_unix_ms: auto_meta.last_auto_update_unix_ms,
            last_auto_updated_from: auto_meta.last_auto_updated_from,
            auto_update_note: auto_meta.auto_update_note,
        }
    }
}
