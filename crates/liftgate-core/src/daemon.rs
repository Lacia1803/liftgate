use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use liftgate_executable_path::{canonicalize_clean, split_expanded_path_var};
use liftgate_types::config::{
    AcpModeId, GatewayEndpoint, GatewayLimits, GatewayTargetMode, ModelId, ProxyUrl,
    is_endpoint_local_keyword,
};
use liftgate_types::provider::{OptimizationPolicy, ProviderId, ProviderRouteSpec};
use liftgate_types::telemetry::GatewayTelemetrySnapshot;
use serde::Serialize;
use uuid::Uuid;

use crate::ReportTone;
use crate::agy_manager::{
    AgyAuthStatus, probe_agy_auth, probe_agy_version, quick_local_agy_summary,
};
use crate::cli::{
    AliasArgs, DoctorArgs, ModelsArgs, RemoteArgs, RestartArgs, ServeArgs, StatusArgs, UiArgs,
    normalize_optional_api_key,
};
use crate::client::{DiscoveredModel, GatewayClient, percent_encode_query_component};
use crate::config_sync::resolve_fast_model;
use crate::error::{CliError, DaemonStopError, GatewayTransportError};
use crate::harness::{
    resolve_claude_command, resolve_codex_command, resolve_dsh_command, resolve_omp_command,
    resolve_opencode_command, resolve_pi_command,
};
use crate::serve::{ENV_ALLOW_NO_AGY, ENV_SHUTDOWN_TOKEN, active_embedded_ui};
use crate::state::{
    DaemonPhase, DaemonState, EffectiveTargetMode, StatePaths, format_connect_url, now_unix_ms,
    resolve_effective_agy_auto_update, resolve_effective_agy_bin, resolve_effective_agy_proxy,
    resolve_effective_capture_full_context, resolve_effective_lg_auto_update,
    resolve_effective_low_cache_capture_payload, resolve_effective_low_cache_threshold_bps,
    resolve_effective_max_context_capture_mib, resolve_effective_max_context_captures,
    resolve_effective_max_low_cache_records, resolve_effective_mcp_tool_bridge,
    resolve_effective_target_mode, resolve_effective_vision_offload, write_file_atomic,
};

const MAX_LOG_TAIL_READ_BYTES: u64 = 256 * 1024;

#[derive(Clone, Debug)]
pub struct ActiveGatewayTarget {
    pub client: GatewayClient,
    pub dashboard_url: String,
    pub default_model: String,
    pub api_key: Option<String>,
    pub is_remote: bool,
    /// Optional `/p/<spec>` route selector (`<provider_id>` or `<provider_id>@<opt_mode>`).
    pub route_spec: Option<String>,
}

impl ActiveGatewayTarget {
    /// Effective base URL passed to downstream child harnesses (`http://host:port` or `http://host:port/p/<spec>`).
    #[must_use]
    pub fn scoped_base_url(&self) -> String {
        self.client.scoped_base_url(self.route_spec.as_deref())
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct DaemonStartOutcome {
    pub daemon: DaemonState,
    pub already_running: bool,
    pub config_matches: bool,
    pub live_model_count: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct StopOutcome {
    pub stopped_pid: Option<u32>,
}

pub async fn start_daemon(
    state_paths: &StatePaths,
    serve: ServeArgs,
    force_restart: bool,
) -> Result<DaemonStartOutcome, CliError> {
    start_daemon_with_options(state_paths, None, serve, force_restart, false).await
}

pub async fn start_daemon_with_exe(
    state_paths: &StatePaths,
    explicit_exe: Option<&Path>,
    serve: ServeArgs,
    force_restart: bool,
) -> Result<DaemonStartOutcome, CliError> {
    start_daemon_with_options(state_paths, explicit_exe, serve, force_restart, false).await
}

pub async fn start_daemon_with_options(
    state_paths: &StatePaths,
    explicit_exe: Option<&Path>,
    serve: ServeArgs,
    force_restart: bool,
    allow_missing_agy: bool,
) -> Result<DaemonStartOutcome, CliError> {
    let control = registration::control_lock(state_paths).await?;
    start_locked(
        state_paths,
        explicit_exe,
        serve,
        force_restart,
        allow_missing_agy,
        control,
    )
    .await
}

pub(crate) async fn start_locked(
    state_paths: &StatePaths,
    explicit_exe: Option<&Path>,
    serve: ServeArgs,
    force_restart: bool,
    allow_missing_agy: bool,
    control: File,
) -> Result<DaemonStartOutcome, CliError> {
    let settings = state_paths.read_settings()?;
    let effective_proxy = resolve_effective_agy_proxy(serve.agy_proxy.as_deref(), &settings)?;
    let effective_auto_update = resolve_effective_agy_auto_update(
        serve.agy_auto_update,
        serve.no_agy_auto_update,
        &settings,
    );
    let effective_lg_auto_update =
        resolve_effective_lg_auto_update(serve.lg_auto_update, serve.no_lg_auto_update, &settings);
    let effective_vision_offload =
        resolve_effective_vision_offload(serve.vision_offload, serve.no_vision_offload, &settings);
    let effective_mcp_tool_bridge = resolve_effective_mcp_tool_bridge(
        serve.mcp_tool_bridge,
        serve.no_mcp_tool_bridge,
        &settings,
    );
    let effective_max_low_cache_records =
        resolve_effective_max_low_cache_records(serve.max_low_cache_records, &settings)?;
    let effective_low_cache_threshold_bps =
        resolve_effective_low_cache_threshold_bps(serve.low_cache_threshold_pct, &settings)?;
    let effective_low_cache_capture_payload = resolve_effective_low_cache_capture_payload(
        serve.low_cache_capture_payload,
        serve.no_low_cache_capture_payload,
        &settings,
    );
    let effective_capture_full_context = resolve_effective_capture_full_context(
        serve.capture_full_context,
        serve.no_capture_full_context,
        &settings,
    );
    let effective_max_context_captures =
        resolve_effective_max_context_captures(serve.max_context_captures, &settings)?;
    let effective_max_context_capture_mib =
        resolve_effective_max_context_capture_mib(serve.max_context_capture_mib, &settings)?;
    let _ = ModelId::try_new(&serve.default_model)?;
    let _ = AcpModeId::try_new(&serve.acp_mode)?;
    let _ = GatewayLimits::try_new(
        serve.max_line_bytes,
        serve.max_body_bytes,
        serve.channel_capacity,
        serve.max_idle_sessions,
        serve.max_stored_responses,
        serve.turn_timeout_secs,
    )?;

    let existing_daemon = state_paths.read_daemon()?;
    let live = match &existing_daemon {
        Some(d) if registration::active_or_launching(state_paths, d)? => Some(d),
        _ => None,
    };
    if !force_restart && let Some(existing) = live {
        let existing_client = GatewayClient::new(existing.listen, existing.api_key.clone());
        if existing.phase != DaemonPhase::Legacy
            || existing_client
                .check_health(Duration::from_millis(800))
                .await
        {
            let requested_key = normalize_optional_api_key(serve.api_key.as_deref());
            let config_matches = existing.listen == serve.listen
                && existing.ui_listen == serve.ui_listen
                && existing.default_model == serve.default_model
                && existing.acp_mode == serve.acp_mode
                && existing.api_key == requested_key
                && existing.agy_proxy.as_deref() == effective_proxy.as_ref().map(ProxyUrl::as_str)
                && existing.lg_auto_update == effective_lg_auto_update
                && existing.agy_auto_update == effective_auto_update
                && existing.vision_offload == effective_vision_offload
                && existing.mcp_tool_bridge == effective_mcp_tool_bridge
                && existing.max_low_cache_records == effective_max_low_cache_records
                && existing.low_cache_threshold_bps == effective_low_cache_threshold_bps
                && existing.capture_low_cache_request_details
                    == effective_low_cache_capture_payload
                && existing.capture_full_context == effective_capture_full_context
                && existing.max_context_captures == effective_max_context_captures
                && existing.max_context_capture_mib == effective_max_context_capture_mib
                && existing.max_line_bytes == serve.max_line_bytes
                && existing.max_body_bytes == serve.max_body_bytes
                && existing.channel_capacity == serve.channel_capacity
                && existing.max_idle_sessions == serve.max_idle_sessions
                && existing.max_stored_responses == serve.max_stored_responses
                && existing.turn_timeout_secs == serve.turn_timeout_secs;
            drop(control);
            return wait_for_daemon(state_paths, existing, None, config_matches).await;
        }
    }

    let active_non_agy = state_paths
        .read_provider_registry()
        .active_provider
        .as_str()
        != "agy";
    let can_skip_agy = allow_missing_agy || active_non_agy;
    let maybe_resolved_agy = resolve_effective_agy_bin(
        serve
            .agy_bin
            .clone()
            .or_else(|| existing_daemon.as_ref().and_then(|d| d.agy_bin.clone())),
        &settings,
    );
    if maybe_resolved_agy.is_none() && !can_skip_agy {
        return Err(CliError::AgyBinaryNotFound);
    }

    // Check all requested sockets before stopping a managed gateway on another address.
    // Binding again in the child is authoritative if another process wins the race.
    for addr in std::iter::once(serve.listen).chain(serve.ui_listen.filter(|&a| a != serve.listen))
    {
        if !live.is_some_and(|d| d.listen == addr || d.ui_listen == Some(addr)) {
            std::net::TcpListener::bind(addr).map_err(|source| {
                if source.kind() == io::ErrorKind::AddrInUse {
                    CliError::PortOccupiedUnmanaged { addr }
                } else {
                    CliError::BindListener { addr, source }
                }
            })?;
        }
    }
    if let Some(existing) = existing_daemon {
        stop_instance(state_paths, &existing).await?;
    }

    let log_out = state_paths.prepare_log_file_for_spawn()?;
    let log_err = log_out.try_clone().map_err(|source| CliError::StateIo {
        path: state_paths.log_file(),
        source,
    })?;

    let exe_path = match explicit_exe {
        Some(path) => path.to_path_buf(),
        None => std::env::current_exe().map_err(|source| CliError::DaemonSpawn { source })?,
    };
    let shutdown_token = Uuid::new_v4().to_string();
    let clean_api_key = normalize_optional_api_key(serve.api_key.as_deref());

    let mut cmd = Command::new(&exe_path);
    cmd.arg("--state-dir")
        .arg(state_paths.root())
        .arg("__daemon-serve");
    if can_skip_agy {
        cmd.env(ENV_ALLOW_NO_AGY, "1");
    }
    if let Some(value) = serve
        .no_agy_auto_update
        .then_some(false)
        .or(serve.agy_auto_update)
    {
        cmd.env("AGY_AUTO_UPDATE", value.to_string());
    }
    if let Some(value) = serve
        .no_lg_auto_update
        .then_some(false)
        .or(serve.lg_auto_update)
    {
        cmd.env("LG_AUTO_UPDATE", value.to_string());
    }
    cmd.env(ENV_SHUTDOWN_TOKEN, &shutdown_token)
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_out))
        .stderr(Stdio::from(log_err));

    configure_detached_command(&mut cmd);

    let mut child = {
        #[cfg(windows)]
        let _stdio_guard = StdioInheritGuard::suspend_current();
        tokio::process::Command::from(cmd)
            .spawn()
            .map_err(|source| CliError::DaemonSpawn { source })?
    };
    let pid = child.id().ok_or(CliError::DaemonLaunchCancelled)?;

    let state = DaemonState {
        phase: DaemonPhase::Launching,
        pid,
        listen: serve.listen,
        ui_listen: serve.ui_listen,
        default_model: serve.default_model,
        acp_mode: serve.acp_mode,
        api_key: clean_api_key,
        agy_bin: maybe_resolved_agy,
        acp_cwd: serve.acp_cwd,
        ui_dir: serve.ui_dir,
        agy_proxy: effective_proxy.as_ref().map(|p| p.as_str().to_owned()),
        lg_auto_update: effective_lg_auto_update,
        agy_auto_update: effective_auto_update,
        vision_offload: effective_vision_offload,
        mcp_tool_bridge: effective_mcp_tool_bridge,
        max_low_cache_records: effective_max_low_cache_records,
        low_cache_threshold_bps: effective_low_cache_threshold_bps,
        capture_low_cache_request_details: effective_low_cache_capture_payload,
        capture_full_context: effective_capture_full_context,
        max_context_captures: effective_max_context_captures,
        max_context_capture_mib: effective_max_context_capture_mib,
        max_line_bytes: serve.max_line_bytes,
        max_body_bytes: serve.max_body_bytes,
        channel_capacity: serve.channel_capacity,
        max_idle_sessions: serve.max_idle_sessions,
        max_stored_responses: serve.max_stored_responses,
        turn_timeout_secs: serve.turn_timeout_secs,
        shutdown_token,
        started_at_unix_ms: now_unix_ms(),
        log_file: state_paths.log_file(),
    };
    // The child takes the same control lock before binding. An interrupted or failed
    // reservation can never result in an unregistered listener.
    if let Err(err) = state_paths.write_daemon(&state) {
        let _ = child.kill().await;
        return Err(err);
    }
    drop(control);
    wait_for_daemon(state_paths, &state, Some(child), true).await
}

async fn wait_for_daemon(
    paths: &StatePaths,
    expected: &DaemonState,
    mut child: Option<tokio::process::Child>,
    config_matches: bool,
) -> Result<DaemonStartOutcome, CliError> {
    let client = GatewayClient::new(expected.listen, expected.api_key.clone());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let exit = child.as_mut().and_then(|c| c.try_wait().ok().flatten());
        if exit.is_some() || !is_pid_alive(expected.pid) {
            return Err(CliError::DaemonExitedEarly {
                code: exit.and_then(|s| s.code()),
                log_tail: tail_file_lines(&paths.log_file(), 25).unwrap_or_default(),
            });
        }
        let current = paths
            .read_daemon()?
            .filter(|d| d.pid == expected.pid && d.shutdown_token == expected.shutdown_token)
            .ok_or(CliError::DaemonLaunchCancelled)?;
        let ready = match current.phase {
            // Legacy reuse already verified health before releasing the control lock.
            DaemonPhase::Legacy => true,
            DaemonPhase::Ready => client.check_health(Duration::from_millis(500)).await,
            DaemonPhase::Launching | DaemonPhase::Starting => false,
        };
        if ready {
            return Ok(DaemonStartOutcome {
                live_model_count: client.fetch_models().await.map_or(0, |m| m.len()),
                daemon: current,
                already_running: child.is_none(),
                config_matches,
            });
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(CliError::DaemonHealthTimeout {
                pid: expected.pid,
                url: format!("{}/healthz", client.base_url()),
                log_path: paths.log_file(),
            });
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

pub async fn stop_daemon(state_paths: &StatePaths) -> Result<StopOutcome, CliError> {
    Ok(StopOutcome {
        stopped_pid: stop_registered_daemon(state_paths).await?.map(|d| d.pid),
    })
}

/// Return the configuration of the instance actually stopped, so an upgrade restores
/// that instance even when another controller was active before we acquired the lock.
pub(crate) async fn stop_registered_daemon(
    state_paths: &StatePaths,
) -> Result<Option<DaemonState>, CliError> {
    let _control = registration::control_lock(state_paths).await?;
    let Some(daemon) = state_paths.read_daemon()? else {
        return Ok(None);
    };
    let active = registration::active_or_launching(state_paths, &daemon)?;
    stop_instance(state_paths, &daemon).await?;
    Ok(active.then_some(daemon))
}

async fn stop_instance(state_paths: &StatePaths, daemon: &DaemonState) -> Result<(), CliError> {
    let pid = daemon.pid;
    if registration::owns_process(state_paths, daemon)? {
        let client = GatewayClient::new(daemon.listen, daemon.api_key.clone());
        let graceful = !daemon.phase.is_starting()
            && !daemon.shutdown_token.is_empty()
            && client
                .request_shutdown(&daemon.shutdown_token)
                .await
                .is_ok();
        if graceful {
            wait_for_exit(state_paths, daemon, Duration::from_secs(5)).await?;
        }
        if registration::owns_process(state_paths, daemon)?
            && (daemon.phase != DaemonPhase::Legacy || is_liftgate_process(pid))
        {
            terminate_pid_fallback(pid)?;
            if !wait_for_exit(state_paths, daemon, Duration::from_secs(2)).await? {
                force_kill_pid_if_needed(pid)?;
                if !wait_for_exit(state_paths, daemon, Duration::from_secs(1)).await? {
                    return Err(CliError::DaemonStopFailed {
                        pid,
                        source: DaemonStopError::StillAliveAfterSignal,
                    });
                }
            }
        }
    }

    state_paths.remove_daemon()
}

async fn wait_for_exit(
    paths: &StatePaths,
    daemon: &DaemonState,
    grace: Duration,
) -> Result<bool, CliError> {
    let deadline = tokio::time::Instant::now() + grace;
    while registration::owns_process(paths, daemon)? {
        if tokio::time::Instant::now() >= deadline {
            return Ok(false);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(true)
}

pub fn serve_args_from_daemon_state(old: &DaemonState) -> ServeArgs {
    let defaults = ServeArgs::default();
    // A daemon started with the previous built-in limits picks up the new defaults on restart
    // or upgrade; limits a user chose explicitly are kept.
    let legacy_limits = old.phase == DaemonPhase::Legacy
        && old.max_body_bytes == liftgate_types::config::LEGACY_DEFAULT_MAX_BODY_BYTES
        && old.max_line_bytes == liftgate_types::config::LEGACY_DEFAULT_MAX_LINE_BYTES;
    let (max_line_bytes, max_body_bytes) = if legacy_limits {
        (defaults.max_line_bytes, defaults.max_body_bytes)
    } else {
        (old.max_line_bytes, old.max_body_bytes)
    };
    ServeArgs {
        listen: old.listen,
        ui_listen: old.ui_listen,
        default_model: if old.default_model.is_empty() {
            defaults.default_model
        } else {
            old.default_model.clone()
        },
        acp_mode: if old.acp_mode.is_empty() {
            defaults.acp_mode
        } else {
            old.acp_mode.clone()
        },
        api_key: old.api_key.clone(),
        agy_bin: old.agy_bin.clone(),
        acp_cwd: old.acp_cwd.clone(),
        ui_dir: old.ui_dir.clone(),
        vision_offload: Some(old.vision_offload),
        mcp_tool_bridge: Some(old.mcp_tool_bridge),
        max_low_cache_records: Some(old.max_low_cache_records.get()),
        low_cache_threshold_pct: Some(
            u8::try_from(old.low_cache_threshold_bps.get() / 100).unwrap_or(50),
        ),
        low_cache_capture_payload: Some(old.capture_low_cache_request_details),
        capture_full_context: Some(old.capture_full_context),
        max_context_captures: Some(old.max_context_captures.get()),
        max_context_capture_mib: Some(old.max_context_capture_mib.get()),
        max_line_bytes,
        max_body_bytes,
        channel_capacity: old.channel_capacity,
        max_idle_sessions: old.max_idle_sessions,
        max_stored_responses: old.max_stored_responses,
        turn_timeout_secs: old.turn_timeout_secs,
        ..defaults
    }
}

pub async fn restart_daemon(
    state_paths: &StatePaths,
    args: RestartArgs,
) -> Result<DaemonStartOutcome, CliError> {
    let control = registration::control_lock(state_paths).await?;
    let prev = state_paths.read_daemon()?;
    let mut serve = prev
        .as_ref()
        .map_or_else(ServeArgs::default, serve_args_from_daemon_state);

    if let Some(listen) = args.listen {
        serve.listen = listen;
    }
    if let Some(ui_listen) = args.ui_listen {
        serve.ui_listen = Some(ui_listen);
    }
    if let Some(model) = args.default_model {
        serve.default_model = model;
    }
    if let Some(mode) = args.acp_mode {
        serve.acp_mode = mode;
    }
    if let Some(key) = args.api_key {
        serve.api_key = Some(key);
    }
    if let Some(bin) = args.agy_bin {
        serve.agy_bin = Some(bin);
    }
    if let Some(px) = args.agy_proxy {
        serve.agy_proxy = Some(px);
    }
    if let Some(au) = args.agy_auto_update {
        serve.agy_auto_update = Some(au);
    }
    if args.no_agy_auto_update {
        serve.no_agy_auto_update = true;
    }
    if let Some(lg_au) = args.lg_auto_update {
        serve.lg_auto_update = Some(lg_au);
        serve.no_lg_auto_update = false;
    }
    if args.no_lg_auto_update {
        serve.lg_auto_update = None;
        serve.no_lg_auto_update = true;
    }
    if let Some(vo) = args.vision_offload {
        serve.vision_offload = Some(vo);
        serve.no_vision_offload = false;
    }
    if args.no_vision_offload {
        serve.vision_offload = None;
        serve.no_vision_offload = true;
    }
    if let Some(mb) = args.mcp_tool_bridge {
        serve.mcp_tool_bridge = Some(mb);
        serve.no_mcp_tool_bridge = false;
    }
    if args.no_mcp_tool_bridge {
        serve.mcp_tool_bridge = None;
        serve.no_mcp_tool_bridge = true;
    }
    if let Some(cap) = args.max_low_cache_records {
        serve.max_low_cache_records = Some(cap);
    }
    if let Some(pct) = args.low_cache_threshold_pct {
        serve.low_cache_threshold_pct = Some(pct);
    }
    if let Some(cp) = args.low_cache_capture_payload {
        serve.low_cache_capture_payload = Some(cp);
        serve.no_low_cache_capture_payload = false;
    }
    if args.no_low_cache_capture_payload {
        serve.low_cache_capture_payload = None;
        serve.no_low_cache_capture_payload = true;
    }
    if let Some(cf) = args.capture_full_context {
        serve.capture_full_context = Some(cf);
        serve.no_capture_full_context = false;
    }
    if args.no_capture_full_context {
        serve.capture_full_context = None;
        serve.no_capture_full_context = true;
    }
    if let Some(cap) = args.max_context_captures {
        serve.max_context_captures = Some(cap);
    }
    if let Some(mib) = args.max_context_capture_mib {
        serve.max_context_capture_mib = Some(mib);
    }

    let outcome = start_locked(state_paths, None, serve, true, false, control).await?;
    if args.open {
        let url = build_authenticated_dashboard_url(
            &outcome.daemon.dashboard_base_url(),
            &outcome.daemon.connect_base_url(),
            outcome.daemon.api_key.as_deref(),
        );
        open_browser(&url)?;
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests;

mod gateway_target;
pub use gateway_target::*;

mod status;
pub use status::*;

mod remote;
pub use remote::*;

mod doctor;
pub use doctor::*;

mod aliases;
pub use crate::cli::render_completions;
pub use aliases::*;

mod platform;
pub use platform::*;

pub(crate) mod registration;
