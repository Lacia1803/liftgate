use super::*;

// ============================================================================
// Full-screen Real-Time Terminal Observability Dashboard (`lg top` / `lg tui`)
// ============================================================================

#[derive(Clone, Debug)]
pub(super) struct PolledData {
    pub(super) healthy: bool,
    pub(super) managed: bool,
    pub(super) is_remote: bool,
    pub(super) daemon_pid: Option<u32>,
    pub(super) gateway_url: String,
    dashboard_url: String,
    pub(super) default_model: String,
    pub(super) fast_model: String,
    pub(super) title_model: Option<ModelId>,
    pub(super) telemetry: Option<GatewayTelemetrySnapshot>,
    pub(super) models: Vec<DiscoveredModel>,
    pub(super) service_log_lines: Vec<String>,
    pub(super) polled_at_ms: u64,
}

enum TuiCommand {
    CloseSession(String),
    ToggleVisionOffload,
    ToggleMcpToolBridge,
    ToggleOptimizationMode(String),
    SwitchActiveProvider(String),
    SwitchDefaultModel(String),
    SetTitleModel(String),
    StartOrRestartDaemon,
    StopDaemon,
    OpenBrowser,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LogSourceTab {
    AcpStderr,
    ServiceLog,
}

pub(super) struct TopApp {
    pub(super) tab_idx: usize,
    pub(super) turn_idx: usize,
    pub(super) session_idx: usize,
    pub(super) model_idx: usize,
    pub(super) log_scroll: u16,
    pub(super) log_source: LogSourceTab,
    pub(super) show_help: bool,
    open_auto_update: bool,
    pub(super) anim_tick: usize,
    pub(super) toast: Option<(String, bool, u64)>,
    pub(super) data: PolledData,
}

impl TopApp {
    pub(super) fn new(initial: PolledData) -> Self {
        Self {
            tab_idx: 0,
            turn_idx: 0,
            session_idx: 0,
            model_idx: 0,
            log_scroll: 0,
            log_source: LogSourceTab::AcpStderr,
            show_help: false,
            open_auto_update: false,
            anim_tick: 0,
            toast: None,
            data: initial,
        }
    }

    fn set_toast(&mut self, msg: impl Into<String>, ok: bool) {
        self.toast = Some((msg.into(), ok, now_unix_ms()));
    }

    pub(super) fn combined_turns(&self) -> Vec<&TaskSnapshot> {
        let Some(snap) = &self.data.telemetry else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(snap.active_tasks.len() + snap.recent_tasks.len());
        for t in &snap.active_tasks {
            out.push(t);
        }
        for t in &snap.recent_tasks {
            out.push(t);
        }
        out
    }

    fn clamp_selections(&mut self) {
        let turn_len = self.combined_turns().len();
        if turn_len == 0 {
            self.turn_idx = 0;
        } else {
            self.turn_idx = self.turn_idx.min(turn_len.saturating_sub(1));
        }

        let sess_len = self
            .data
            .telemetry
            .as_ref()
            .map_or(0, |s| s.session_pool.sessions.len());
        if sess_len == 0 {
            self.session_idx = 0;
        } else {
            self.session_idx = self.session_idx.min(sess_len.saturating_sub(1));
        }

        let model_len = self.data.models.len();
        if model_len == 0 {
            self.model_idx = 0;
        } else {
            self.model_idx = self.model_idx.min(model_len.saturating_sub(1));
        }
    }
}

struct ResolvedTuiClient {
    pub(super) client: GatewayClient,
    pub(super) daemon: Option<liftgate_core::state::DaemonState>,
    listen_opt: Option<SocketAddr>,
    pub(super) api_key: Option<String>,
    pub(super) is_remote: bool,
}

fn resolve_tui_gateway_client(
    state_paths: &StatePaths,
    explicit_listen: Option<SocketAddr>,
    explicit_remote: Option<&str>,
    explicit_key: Option<&str>,
) -> Result<ResolvedTuiClient, CliError> {
    let settings = state_paths.read_settings().unwrap_or_default();
    match resolve_effective_target_mode(explicit_listen, explicit_remote, explicit_key, &settings)?
    {
        EffectiveTargetMode::Remote { endpoint, api_key } => {
            let listen_opt = endpoint.socket_addr();
            let client = GatewayClient::from_endpoint(endpoint, api_key.clone());
            Ok(ResolvedTuiClient {
                client,
                daemon: None,
                listen_opt,
                api_key,
                is_remote: true,
            })
        }
        EffectiveTargetMode::Local {
            explicit_listen: local_listen,
        } => {
            let daemon = state_paths.read_daemon().ok().flatten();
            let default_serve = ServeArgs::default();
            let listen = local_listen
                .or_else(|| daemon.as_ref().map(|d| d.listen))
                .unwrap_or(default_serve.listen);
            let api_key = resolve_client_api_key(explicit_key, daemon.as_ref(), listen);
            let client = GatewayClient::new(listen, api_key.clone());
            Ok(ResolvedTuiClient {
                client,
                daemon,
                listen_opt: Some(listen),
                api_key,
                is_remote: false,
            })
        }
    }
}

async fn poll_gateway_snapshot(
    state_paths: &StatePaths,
    explicit_listen: Option<SocketAddr>,
    explicit_remote: Option<&str>,
    explicit_key: Option<&str>,
) -> PolledData {
    let default_serve = ServeArgs::default();
    let ResolvedTuiClient {
        client,
        daemon,
        listen_opt,
        api_key,
        is_remote,
    } = match resolve_tui_gateway_client(
        state_paths,
        explicit_listen,
        explicit_remote,
        explicit_key,
    ) {
        Ok(res) => res,
        Err(_) => {
            let addr = explicit_listen.unwrap_or(default_serve.listen);
            ResolvedTuiClient {
                client: GatewayClient::new(addr, None),
                daemon: None,
                listen_opt: Some(addr),
                api_key: None,
                is_remote: false,
            }
        }
    };
    let managed_alive = !is_remote
        && listen_opt.is_some_and(|l| {
            daemon
                .as_ref()
                .is_some_and(|d| d.listen == l && is_pid_alive(d.pid))
        });
    let timeout_dur = if is_remote {
        Duration::from_millis(1200)
    } else {
        Duration::from_millis(600)
    };
    let healthy = client.check_health(timeout_dur).await;

    let telemetry = if healthy {
        client.fetch_telemetry().await.ok()
    } else {
        None
    };
    let models = if healthy {
        client.fetch_models().await.unwrap_or_default()
    } else {
        Vec::new()
    };

    let default_model = telemetry
        .as_ref()
        .map(|s| s.acp_process.default_model.clone())
        .or_else(|| {
            daemon
                .as_ref()
                .map(|d| d.default_model.clone())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or(default_serve.default_model);
    let fast_model = resolve_fast_model(None, &default_model, &models);
    let title_model = if healthy && managed_alive {
        Some(title_model(Some(&state_paths.title_model_file())).await)
    } else {
        None
    };

    let dashboard_base = daemon
        .as_ref()
        .filter(|_| managed_alive)
        .map_or_else(|| client.base_url().to_owned(), |d| d.dashboard_base_url());
    let dashboard_url =
        build_authenticated_dashboard_url(&dashboard_base, client.base_url(), api_key.as_deref());

    let log_file = state_paths.log_file();
    let service_log_lines = if !is_remote && log_file.is_file() {
        read_log_tail(&log_file, 120)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    } else {
        Vec::new()
    };

    PolledData {
        healthy,
        managed: healthy && managed_alive,
        is_remote,
        daemon_pid: daemon.as_ref().filter(|_| managed_alive).map(|d| d.pid),
        gateway_url: format!("{}/", client.base_url()),
        dashboard_url,
        default_model,
        fast_model,
        title_model,
        telemetry,
        models,
        service_log_lines,
        polled_at_ms: now_unix_ms(),
    }
}

/// Runs the full-screen real-time observability dashboard (`lg top` / `lg tui`).
pub async fn run_top(state_paths: &StatePaths, args: TopArgs) -> Result<(), CliError> {
    if args.auto_start {
        let _ = ensure_gateway_ready_for_target(
            state_paths,
            args.listen,
            args.remote.as_deref(),
            args.api_key.clone(),
            None,
            true,
        )
        .await?;
    }

    let initial = poll_gateway_snapshot(
        state_paths,
        args.listen,
        args.remote.as_deref(),
        args.api_key.as_deref(),
    )
    .await;
    let mut session = TerminalSession::enter("live terminal dashboard (`lg top`)")?;
    let mut app = TopApp::new(initial);

    let (refresh_tx, mut refresh_rx) = watch::channel(0u64);
    let (data_tx, mut data_rx) = mpsc::channel::<PolledData>(4);
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<TuiCommand>(8);
    let (toast_tx, mut toast_rx) = mpsc::channel::<(String, bool)>(8);

    let mut tasks = JoinSet::new();
    let poll_paths = state_paths.clone();
    let poll_listen = args.listen;
    let poll_remote = args.remote.clone();
    let poll_key = args.api_key.clone();
    let poll_interval = Duration::from_millis(args.interval_ms.max(250));
    tasks.spawn(async move {
        loop {
            tokio::select! {
                biased;
                res = refresh_rx.changed() => {
                    if res.is_err() {
                        break;
                    }
                }
                () = tokio::time::sleep(poll_interval) => {}
            }
            let snap = poll_gateway_snapshot(
                &poll_paths,
                poll_listen,
                poll_remote.as_deref(),
                poll_key.as_deref(),
            )
            .await;
            if data_tx.send(snap).await.is_err() {
                break;
            }
        }
    });

    let worker_paths = state_paths.clone();
    let worker_listen = args.listen;
    let worker_remote = args.remote.clone();
    let worker_key = args.api_key.clone();
    let worker_refresh = refresh_tx.clone();
    tasks.spawn(async move {
        while let Some(cmd) = cmd_rx.recv().await {
            let outcome: Result<String, TuiActionError> = match cmd {
                TuiCommand::CloseSession(sess_id) => {
                    match resolve_tui_gateway_client(
                        &worker_paths,
                        worker_listen,
                        worker_remote.as_deref(),
                        worker_key.as_deref(),
                    ) {
                        Ok(resolved) => match resolved.client.close_idle_session(&sess_id).await {
                            Ok(true) => Ok(format!("Closed session {sess_id}")),
                            Ok(false) => Err(TuiActionError::SessionInactiveOrClosed {
                                session_id: sess_id,
                            }),
                            Err(err) => Err(TuiActionError::Cli(err)),
                        },
                        Err(err) => Err(TuiActionError::Cli(err)),
                    }
                }
                TuiCommand::ToggleVisionOffload => {
                    match resolve_tui_gateway_client(
                        &worker_paths,
                        worker_listen,
                        worker_remote.as_deref(),
                        worker_key.as_deref(),
                    ) {
                        Ok(resolved) => match resolved.client.set_vision_offload(None).await {
                            Ok(enabled) => Ok(format!(
                                "Vision offload (>=300k ephemeral sub-session): {}",
                                if enabled { "ON" } else { "OFF" }
                            )),
                            Err(err) => Err(TuiActionError::Cli(err)),
                        },
                        Err(err) => Err(TuiActionError::Cli(err)),
                    }
                }
                TuiCommand::ToggleMcpToolBridge => {
                    match resolve_tui_gateway_client(
                        &worker_paths,
                        worker_listen,
                        worker_remote.as_deref(),
                        worker_key.as_deref(),
                    ) {
                        Ok(resolved) => match resolved.client.set_mcp_tool_bridge(None).await {
                            Ok(enabled) => Ok(format!(
                                "MCP Tool Bridge (loopback suspension): {}",
                                if enabled { "ON" } else { "OFF" }
                            )),
                            Err(err) => Err(TuiActionError::Cli(err)),
                        },
                        Err(err) => Err(TuiActionError::Cli(err)),
                    }
                }
                TuiCommand::ToggleOptimizationMode(next_mode) => {
                    match resolve_tui_gateway_client(
                        &worker_paths,
                        worker_listen,
                        worker_remote.as_deref(),
                        worker_key.as_deref(),
                    ) {
                        Ok(resolved) => match resolved
                            .client
                            .set_optimization_policy(&serde_json::json!({ "mode": next_mode }))
                            .await
                        {
                            Ok(_) => Ok(format!(
                                "Gateway optimization mode switched to `{next_mode}`"
                            )),
                            Err(err) => Err(TuiActionError::Cli(err)),
                        },
                        Err(err) => Err(TuiActionError::Cli(err)),
                    }
                }
                TuiCommand::SwitchActiveProvider(next_provider) => {
                    match resolve_tui_gateway_client(
                        &worker_paths,
                        worker_listen,
                        worker_remote.as_deref(),
                        worker_key.as_deref(),
                    ) {
                        Ok(resolved) => {
                            match resolved.client.set_active_provider(&next_provider).await {
                                Ok(_) => Ok(format!(
                                    "Active default provider switched to `{next_provider}`"
                                )),
                                Err(err) => Err(TuiActionError::Cli(err)),
                            }
                        }
                        Err(err) => Err(TuiActionError::Cli(err)),
                    }
                }
                TuiCommand::SwitchDefaultModel(model_id) => {
                    match resolve_tui_gateway_client(
                        &worker_paths,
                        worker_listen,
                        worker_remote.as_deref(),
                        worker_key.as_deref(),
                    ) {
                        Ok(resolved) if resolved.is_remote => {
                            Err(TuiActionError::Cli(CliError::UnsupportedInRemoteMode {
                                operation: "daemon restart / default model switch",
                                endpoint: resolved.client.base_url().to_owned(),
                            }))
                        }
                        Ok(_) => {
                            let restart_args = RestartArgs {
                                listen: worker_listen,
                                default_model: Some(model_id.clone()),
                                api_key: worker_key.clone(),
                                ..RestartArgs::default()
                            };
                            restart_daemon(&worker_paths, restart_args)
                                .await
                                .map(|_| format!("Switched default model to {model_id}"))
                                .map_err(TuiActionError::Cli)
                        }
                        Err(err) => Err(TuiActionError::Cli(err)),
                    }
                }
                TuiCommand::SetTitleModel(model_id) => {
                    write_file_atomic(&worker_paths.title_model_file(), model_id.as_bytes(), false)
                        .map(|()| format!("Title model set to {model_id}"))
                        .map_err(TuiActionError::Cli)
                }
                TuiCommand::StartOrRestartDaemon => {
                    match resolve_tui_gateway_client(
                        &worker_paths,
                        worker_listen,
                        worker_remote.as_deref(),
                        worker_key.as_deref(),
                    ) {
                        Ok(resolved) if resolved.is_remote => {
                            Err(TuiActionError::Cli(CliError::UnsupportedInRemoteMode {
                                operation: "start / restart local daemon",
                                endpoint: resolved.client.base_url().to_owned(),
                            }))
                        }
                        Ok(_) => {
                            let daemon = worker_paths.read_daemon().ok().flatten();
                            let running = daemon.as_ref().is_some_and(|d| is_pid_alive(d.pid));
                            let res = if running {
                                restart_daemon(
                                    &worker_paths,
                                    RestartArgs {
                                        listen: worker_listen,
                                        api_key: worker_key.clone(),
                                        ..RestartArgs::default()
                                    },
                                )
                                .await
                                .map(|_| "Restarted background gateway".to_owned())
                            } else {
                                let mut serve = ServeArgs::default();
                                if let Some(addr) = worker_listen {
                                    serve.listen = addr;
                                }
                                if let Some(k) = worker_key.clone() {
                                    serve.api_key = Some(k);
                                }
                                start_daemon(&worker_paths, serve, false).await.map(|out| {
                                    format!(
                                        "Started gateway (PID {}) on {}",
                                        out.daemon.pid,
                                        format_connect_url(out.daemon.listen)
                                    )
                                })
                            };
                            res.map_err(TuiActionError::Cli)
                        }
                        Err(err) => Err(TuiActionError::Cli(err)),
                    }
                }
                TuiCommand::StopDaemon => match resolve_tui_gateway_client(
                    &worker_paths,
                    worker_listen,
                    worker_remote.as_deref(),
                    worker_key.as_deref(),
                ) {
                    Ok(resolved) if resolved.is_remote => {
                        Err(TuiActionError::Cli(CliError::UnsupportedInRemoteMode {
                            operation: "stop local daemon",
                            endpoint: resolved.client.base_url().to_owned(),
                        }))
                    }
                    Ok(_) => match stop_daemon(&worker_paths).await {
                        Ok(out) if out.stopped_pid.is_some() => {
                            Ok("Stopped background gateway".to_owned())
                        }
                        Ok(_) => Err(TuiActionError::NoManagedDaemon),
                        Err(err) => Err(TuiActionError::Cli(err)),
                    },
                    Err(err) => Err(TuiActionError::Cli(err)),
                },
                TuiCommand::OpenBrowser => {
                    let snap = poll_gateway_snapshot(
                        &worker_paths,
                        worker_listen,
                        worker_remote.as_deref(),
                        worker_key.as_deref(),
                    )
                    .await;
                    open_browser(&snap.dashboard_url)
                        .map(|()| format!("Opened Web UI ({})", snap.gateway_url))
                        .map_err(TuiActionError::Cli)
                }
            };

            match outcome {
                Ok(msg) => {
                    let _ = toast_tx.send((msg, true)).await;
                }
                Err(err) => {
                    let _ = toast_tx.send((format_error_chain(&err), false)).await;
                }
            }
            let next = worker_refresh.borrow().wrapping_add(1);
            let _ = worker_refresh.send_replace(next);
        }
    });

    loop {
        while let Ok(fresh) = data_rx.try_recv() {
            app.data = fresh;
            app.clamp_selections();
        }
        while let Ok((msg, ok)) = toast_rx.try_recv() {
            app.set_toast(msg, ok);
        }
        if let Some((_, _, ts)) = &app.toast
            && now_unix_ms().saturating_sub(*ts) > 5_000
        {
            app.toast = None;
        }

        app.anim_tick = app.anim_tick.wrapping_add(1);
        session
            .terminal
            .draw(|frame| draw_top_dashboard(frame, &app))
            .map_err(|source| CliError::TuiIo { source })?;

        if handle_top_events(&mut app, &refresh_tx, &cmd_tx)? {
            break;
        }
        if app.open_auto_update {
            app.open_auto_update = false;
            run_auto_update_loop(&mut session, state_paths).await?;
            let next = refresh_tx.borrow().wrapping_add(1);
            let _ = refresh_tx.send_replace(next);
            continue;
        }

        tokio::time::sleep(Duration::from_millis(45)).await;
    }

    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    drop(session);
    Ok(())
}

fn handle_top_events(
    app: &mut TopApp,
    refresh_tx: &watch::Sender<u64>,
    cmd_tx: &mpsc::Sender<TuiCommand>,
) -> Result<bool, CliError> {
    while event::poll(Duration::ZERO).map_err(|source| CliError::TuiIo { source })? {
        let Event::Key(key) = event::read().map_err(|source| CliError::TuiIo { source })? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Ok(true);
        }
        if app.show_help {
            if matches!(
                key.code,
                KeyCode::Esc | KeyCode::Char('?') | KeyCode::Char('q') | KeyCode::Enter
            ) {
                app.show_help = false;
            }
            continue;
        }

        if handle_top_key(app, key, refresh_tx, cmd_tx) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn handle_top_key(
    app: &mut TopApp,
    key: KeyEvent,
    refresh_tx: &watch::Sender<u64>,
    cmd_tx: &mpsc::Sender<TuiCommand>,
) -> bool {
    match key.code {
        KeyCode::Char('q') | KeyCode::Esc => return true,
        KeyCode::Char('?') => app.show_help = true,
        KeyCode::Tab | KeyCode::Right | KeyCode::Char(']') => {
            app.tab_idx = (app.tab_idx + 1) % 4;
        }
        KeyCode::BackTab | KeyCode::Left | KeyCode::Char('[') => {
            app.tab_idx = if app.tab_idx == 0 { 3 } else { app.tab_idx - 1 };
        }
        KeyCode::Char('1') => app.tab_idx = 0,
        KeyCode::Char('2') => app.tab_idx = 1,
        KeyCode::Char('3') => app.tab_idx = 2,
        KeyCode::Char('4') => app.tab_idx = 3,
        KeyCode::Char('r') => {
            let next = refresh_tx.borrow().wrapping_add(1);
            let _ = refresh_tx.send_replace(next);
            app.set_toast("Refreshing telemetry...", true);
        }
        KeyCode::Char('s') => {
            app.set_toast("Starting / restarting background gateway...", true);
            let _ = cmd_tx.try_send(TuiCommand::StartOrRestartDaemon);
        }
        KeyCode::Char('S') => {
            app.set_toast("Stopping background gateway...", true);
            let _ = cmd_tx.try_send(TuiCommand::StopDaemon);
        }
        KeyCode::Char('v') => {
            let _ = cmd_tx.try_send(TuiCommand::ToggleVisionOffload);
        }
        KeyCode::Char('b') => {
            let _ = cmd_tx.try_send(TuiCommand::ToggleMcpToolBridge);
        }
        KeyCode::Char('O') => {
            let next_mode = app
                .data
                .telemetry
                .as_ref()
                .map_or("passthrough", |t| {
                    if t.optimization_mode
                        == liftgate_types::provider::OptimizationMode::Passthrough
                    {
                        "optimized"
                    } else {
                        "passthrough"
                    }
                })
                .to_owned();
            let _ = cmd_tx.try_send(TuiCommand::ToggleOptimizationMode(next_mode));
        }
        KeyCode::Char('p') => {
            if let Some(snap) = &app.data.telemetry
                && !snap.providers.is_empty()
            {
                // Only cycle through providers that can serve a request right now (enabled and
                // holding credentials), so a keypress never routes new sessions into a 401.
                let enabled: Vec<&str> = snap
                    .providers
                    .iter()
                    .filter(|p| p.status.is_ready() || p.active)
                    .map(|p| p.id.as_str())
                    .collect();
                if !enabled.is_empty() {
                    let cur_pos = enabled
                        .iter()
                        .position(|&id| id == snap.active_provider)
                        .unwrap_or(0);
                    if let Some(&next_id) = enabled.get((cur_pos + 1) % enabled.len()) {
                        let _ =
                            cmd_tx.try_send(TuiCommand::SwitchActiveProvider(next_id.to_owned()));
                    }
                }
            }
        }
        KeyCode::Char('o') => {
            let _ = cmd_tx.try_send(TuiCommand::OpenBrowser);
        }
        KeyCode::Char('u') => {
            app.open_auto_update = true;
        }
        KeyCode::Char('l') if app.tab_idx == 3 => {
            app.log_source = match app.log_source {
                LogSourceTab::AcpStderr => LogSourceTab::ServiceLog,
                LogSourceTab::ServiceLog => LogSourceTab::AcpStderr,
            };
            app.log_scroll = 0;
        }
        KeyCode::Up | KeyCode::Char('k') => match app.tab_idx {
            0 => app.turn_idx = app.turn_idx.saturating_sub(1),
            1 => app.session_idx = app.session_idx.saturating_sub(1),
            2 => app.model_idx = app.model_idx.saturating_sub(1),
            _ => app.log_scroll = app.log_scroll.saturating_sub(1),
        },
        KeyCode::Down | KeyCode::Char('j') => match app.tab_idx {
            0 => {
                let max = app.combined_turns().len().saturating_sub(1);
                app.turn_idx = (app.turn_idx + 1).min(max);
            }
            1 => {
                let max = app
                    .data
                    .telemetry
                    .as_ref()
                    .map_or(0, |s| s.session_pool.sessions.len().saturating_sub(1));
                app.session_idx = (app.session_idx + 1).min(max);
            }
            2 => {
                let max = app.data.models.len().saturating_sub(1);
                app.model_idx = (app.model_idx + 1).min(max);
            }
            _ => app.log_scroll = app.log_scroll.saturating_add(1),
        },
        KeyCode::PageUp => {
            if app.tab_idx == 3 {
                app.log_scroll = app.log_scroll.saturating_sub(12);
            }
        }
        KeyCode::PageDown => {
            if app.tab_idx == 3 {
                app.log_scroll = app.log_scroll.saturating_add(12);
            }
        }
        KeyCode::Char('x') | KeyCode::Delete if app.tab_idx == 1 => {
            if let Some(snap) = &app.data.telemetry
                && let Some(sess) = snap.session_pool.sessions.get(app.session_idx)
            {
                if matches!(
                    sess.state,
                    SessionSlotState::Idle | SessionSlotState::Suspended
                ) {
                    let _ = cmd_tx.try_send(TuiCommand::CloseSession(sess.session_id.clone()));
                } else {
                    app.set_toast("Cannot evict an actively leased session", false);
                }
            }
        }
        KeyCode::Char('t') if app.tab_idx == 2 => {
            if !app.data.managed {
                app.set_toast(
                    "Select the local managed gateway to change its title model",
                    false,
                );
            } else if let Some(model) = app.data.models.get(app.model_idx)
                && cmd_tx
                    .try_send(TuiCommand::SetTitleModel(model.id.clone()))
                    .is_err()
            {
                app.set_toast("Gateway controls are busy; try again", false);
            }
        }
        KeyCode::Enter if app.tab_idx == 2 => {
            if let Some(model_id) = app.data.models.get(app.model_idx).map(|m| m.id.clone()) {
                app.set_toast(format!("Switching default model to {model_id} ..."), true);
                let _ = cmd_tx.try_send(TuiCommand::SwitchDefaultModel(model_id));
            }
        }
        _ => {}
    }
    false
}
