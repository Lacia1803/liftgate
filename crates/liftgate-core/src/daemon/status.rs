use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GatewayStatusMode {
    Managed,
    Starting,
    External,
    Remote,
    Offline,
}

impl GatewayStatusMode {
    #[must_use]
    pub const fn status_label(self) -> &'static str {
        match self {
            Self::Managed => "running (managed)",
            Self::Starting => "starting (managed)",
            Self::External => "running (external)",
            Self::Remote => "running (remote)",
            Self::Offline => "stopped",
        }
    }

    #[must_use]
    pub const fn pill_text(self) -> &'static str {
        match self {
            Self::Managed => "ONLINE · MANAGED",
            Self::Starting => "STARTING · MANAGED",
            Self::External => "ONLINE · EXTERNAL",
            Self::Remote => "ONLINE · REMOTE",
            Self::Offline => "OFFLINE",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct GatewayStatusReport {
    pub mode: GatewayStatusMode,
    pub healthy: bool,
    pub is_remote: bool,
    pub managed_daemon: Option<DaemonState>,
    pub pid: Option<u32>,
    pub listen: Option<SocketAddr>,
    pub gateway_url: String,
    pub dashboard_url: String,
    pub authenticated_dashboard_url: String,
    pub auth_enabled: bool,
    pub state_dir: PathBuf,
    pub log_file: PathBuf,
    pub models: Option<Vec<DiscoveredModel>>,
    pub agy_binary_path: Option<PathBuf>,
    pub agy_version: Option<String>,
    pub agy_proxy_display: Option<String>,
    pub agy_auto_update_enabled: bool,
    pub vision_offload_enabled: bool,
    pub mcp_tool_bridge_enabled: bool,
    pub telemetry: Option<GatewayTelemetrySnapshot>,
}

pub async fn inspect_gateway_status(
    state_paths: &StatePaths,
    args: &StatusArgs,
) -> Result<GatewayStatusReport, CliError> {
    let settings = state_paths.read_settings()?;
    match resolve_effective_target_mode(
        args.listen,
        args.remote.as_deref(),
        args.api_key.as_deref(),
        &settings,
    )? {
        EffectiveTargetMode::Remote { endpoint, api_key } => {
            let listen = endpoint.socket_addr();
            let client = GatewayClient::from_endpoint(endpoint, api_key.clone());
            let healthy = client.check_health(Duration::from_secs(2)).await;
            let telemetry = if healthy {
                client.fetch_telemetry().await.ok()
            } else {
                None
            };
            let models = if healthy {
                client.fetch_models().await.ok()
            } else {
                None
            };
            let mode = if healthy {
                GatewayStatusMode::Remote
            } else {
                GatewayStatusMode::Offline
            };
            let dashboard_url = format!("{}/", client.base_url());
            let authenticated_dashboard_url = build_authenticated_dashboard_url(
                dashboard_url.trim_end_matches('/'),
                client.base_url(),
                api_key.as_deref(),
            );
            let pid = telemetry.as_ref().and_then(|t| t.acp_process.pid);
            let agy_version = telemetry
                .as_ref()
                .and_then(|t| t.acp_process.agent_version.clone());
            let agy_proxy_display = telemetry
                .as_ref()
                .and_then(|t| t.acp_process.agy_proxy.clone());
            let agy_auto_update_enabled = telemetry
                .as_ref()
                .is_some_and(|t| t.acp_process.auto_update_enabled);
            let vision_offload_enabled =
                telemetry.as_ref().is_some_and(|t| t.vision_offload_enabled);
            let mcp_tool_bridge_enabled =
                telemetry.as_ref().is_none_or(|t| t.mcp_tool_bridge_enabled);

            Ok(GatewayStatusReport {
                mode,
                healthy,
                is_remote: true,
                managed_daemon: None,
                pid,
                listen,
                gateway_url: client.base_url().to_owned(),
                dashboard_url,
                authenticated_dashboard_url,
                auth_enabled: api_key.is_some(),
                state_dir: state_paths.root().to_path_buf(),
                log_file: state_paths.log_file(),
                models,
                agy_binary_path: None,
                agy_version,
                agy_proxy_display,
                agy_auto_update_enabled,
                vision_offload_enabled,
                mcp_tool_bridge_enabled,
                telemetry,
            })
        }
        EffectiveTargetMode::Local { explicit_listen } => {
            let daemon = state_paths.read_daemon()?;
            let listen = explicit_listen
                .or_else(|| daemon.as_ref().map(|d| d.listen))
                .unwrap_or_else(|| ServeArgs::default().listen);
            let api_key = resolve_client_api_key(args.api_key.as_deref(), daemon.as_ref(), listen);

            let client = GatewayClient::new(listen, api_key.clone());
            let managed_alive = daemon
                .as_ref()
                .is_some_and(|d| d.listen == listen && is_pid_alive(d.pid));
            let starting = managed_alive && daemon.as_ref().is_some_and(|d| d.phase.is_starting());
            let healthy = !starting && client.check_health(Duration::from_millis(800)).await;
            let telemetry = if healthy {
                client.fetch_telemetry().await.ok()
            } else {
                None
            };
            let models = if healthy {
                client.fetch_models().await.ok()
            } else {
                None
            };

            let mode = if starting {
                GatewayStatusMode::Starting
            } else if healthy && managed_alive {
                GatewayStatusMode::Managed
            } else if healthy {
                GatewayStatusMode::External
            } else {
                GatewayStatusMode::Offline
            };

            let dashboard_url = daemon.as_ref().filter(|d| d.listen == listen).map_or_else(
                || format!("{}/", client.base_url()),
                |d| format!("{}/", d.dashboard_base_url()),
            );
            let authenticated_dashboard_url = build_authenticated_dashboard_url(
                dashboard_url.trim_end_matches('/'),
                client.base_url(),
                api_key.as_deref(),
            );
            let local_agy = quick_local_agy_summary(state_paths, None).await;
            let effective_version = telemetry
                .as_ref()
                .and_then(|t| t.acp_process.agent_version.clone())
                .or_else(|| local_agy.version.clone());
            let effective_proxy_display = telemetry
                .as_ref()
                .and_then(|t| t.acp_process.agy_proxy.clone())
                .or_else(|| {
                    local_agy
                        .proxy
                        .as_ref()
                        .map(|p| p.redacted_display().into_owned())
                });
            let effective_auto_update = telemetry
                .as_ref()
                .map_or(local_agy.auto_update_enabled, |t| {
                    t.acp_process.auto_update_enabled
                });
            let effective_vision_offload = telemetry.as_ref().map_or(
                daemon
                    .as_ref()
                    .filter(|_| managed_alive)
                    .map_or(settings.vision_offload, |d| d.vision_offload),
                |t| t.vision_offload_enabled,
            );
            let effective_mcp_tool_bridge = telemetry.as_ref().map_or(
                daemon
                    .as_ref()
                    .filter(|_| managed_alive)
                    .map_or(settings.mcp_tool_bridge, |d| d.mcp_tool_bridge),
                |t| t.mcp_tool_bridge_enabled,
            );

            let active_daemon = daemon.filter(|_| managed_alive);
            let pid = active_daemon.as_ref().map(|d| d.pid);
            Ok(GatewayStatusReport {
                mode,
                healthy,
                is_remote: false,
                managed_daemon: active_daemon,
                pid,
                listen: Some(listen),
                gateway_url: client.base_url().to_owned(),
                dashboard_url,
                authenticated_dashboard_url,
                auth_enabled: api_key.is_some(),
                state_dir: state_paths.root().to_path_buf(),
                log_file: state_paths.log_file(),
                models,
                agy_binary_path: local_agy.binary_path,
                agy_version: effective_version,
                agy_proxy_display: effective_proxy_display,
                agy_auto_update_enabled: effective_auto_update,
                vision_offload_enabled: effective_vision_offload,
                mcp_tool_bridge_enabled: effective_mcp_tool_bridge,
                telemetry,
            })
        }
    }
}

pub fn clear_gateway_log(state_paths: &StatePaths) -> Result<PathBuf, CliError> {
    let log_path = state_paths.log_file();
    if log_path.exists() {
        OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&log_path)
            .map_err(|source| CliError::StateIo {
                path: log_path.clone(),
                source,
            })?;
    }
    Ok(log_path)
}

pub fn read_log_tail(path: &Path, max_lines: usize) -> Result<String, CliError> {
    if !path.is_file() {
        return Ok(String::new());
    }
    tail_file_lines(path, max_lines)
}
