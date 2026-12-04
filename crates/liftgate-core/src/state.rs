use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub use liftgate_auto_update::{
    AutoUpdateLedger, FleetSwitchSnapshot, HarnessAutoUpdateSettings, TargetAutoUpdateRecord,
};
use liftgate_auto_update::{LedgerError, read_ledger_file, write_ledger_file_atomic};
use liftgate_executable_path::{canonicalize_clean, is_executable_file, resolve_agy_binary};
use liftgate_types::config::{
    AutoUpdateIntervalMins, AutoUpdateTarget, CacheHitThresholdBps, ContextCaptureDiskMib,
    ContextCaptureRecordLimit, DEFAULT_CHANNEL_CAPACITY, DEFAULT_MAX_BODY_BYTES,
    DEFAULT_MAX_IDLE_SESSIONS, DEFAULT_MAX_LINE_BYTES, DEFAULT_MAX_STORED_RESPONSES,
    DEFAULT_TURN_TIMEOUT_SECS, GatewayEndpoint, GatewayTargetMode, LowCacheRecordLimit, ProxyUrl,
    is_endpoint_local_keyword, is_proxy_disable_keyword,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::CliError;

const MAX_LOG_ROTATE_BYTES: u64 = 10 * 1024 * 1024;

const fn default_true() -> bool {
    true
}

const fn default_max_line_bytes() -> usize {
    DEFAULT_MAX_LINE_BYTES
}

const fn default_max_body_bytes() -> usize {
    DEFAULT_MAX_BODY_BYTES
}

const fn default_channel_capacity() -> usize {
    DEFAULT_CHANNEL_CAPACITY
}

const fn default_max_idle_sessions() -> usize {
    DEFAULT_MAX_IDLE_SESSIONS
}

const fn default_max_stored_responses() -> usize {
    DEFAULT_MAX_STORED_RESPONSES
}

const fn default_turn_timeout_secs() -> u64 {
    DEFAULT_TURN_TIMEOUT_SECS
}

/// Resolved filesystem locations for Liftgate's global management state (`~/.liftgate` by default).
#[derive(Clone, Debug)]
pub struct StatePaths {
    root: PathBuf,
}

impl StatePaths {
    pub fn resolve(explicit: Option<PathBuf>) -> Result<Self, CliError> {
        let raw_root = if let Some(dir) = explicit {
            dir
        } else {
            user_home_dir()?.join(".liftgate")
        };
        Ok(Self { root: raw_root })
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub fn daemon_file(&self) -> PathBuf {
        self.root.join("daemon.json")
    }

    #[must_use]
    pub fn settings_file(&self) -> PathBuf {
        self.root.join("settings.json")
    }

    #[must_use]
    pub fn cache_telemetry_file(&self) -> PathBuf {
        self.root.join("cache-telemetry.json")
    }

    /// Custom per-model prices set from the dashboard.
    #[must_use]
    pub fn model_pricing_file(&self) -> PathBuf {
        self.root.join("model-pricing.json")
    }

    /// Per-model token usage with its quarter-hour history, for the dashboard's usage view.
    #[must_use]
    pub fn usage_ledger_file(&self) -> PathBuf {
        self.root.join("usage-ledger.json")
    }

    /// Bounded durable ledger of non-`ok` tool invocations (`~/.liftgate/tool-failures.jsonl`).
    #[must_use]
    pub fn tool_failures_file(&self) -> PathBuf {
        self.root.join("tool-failures.jsonl")
    }

    #[must_use]
    pub fn title_model_file(&self) -> PathBuf {
        self.root.join("title-model")
    }

    /// Multi-provider registry configuration (`~/.liftgate/providers.json`).
    #[must_use]
    pub fn providers_file(&self) -> PathBuf {
        self.root.join("providers.json")
    }

    /// Owner-only (`0600`) provider API secret store (`~/.liftgate/credentials.json`).
    #[must_use]
    pub fn credentials_file(&self) -> PathBuf {
        self.root.join("credentials.json")
    }

    /// Reads `~/.liftgate/providers.json`, falling back to normalized built-in defaults when absent.
    #[must_use]
    pub fn read_provider_registry(&self) -> liftgate_types::provider::ProviderRegistryConfig {
        std::fs::read_to_string(self.providers_file())
            .ok()
            .and_then(|raw| {
                serde_json::from_str::<liftgate_types::provider::ProviderRegistryConfig>(&raw).ok()
            })
            .unwrap_or_default()
            .normalized()
    }

    #[must_use]
    pub fn config_sync_ledger_file(&self) -> PathBuf {
        self.root.join("config-sync-ledger.json")
    }

    /// Persistent fleet auto-update check and upgrade history (`~/.liftgate/auto-update-state.json`).
    #[must_use]
    pub fn auto_update_state_file(&self) -> PathBuf {
        self.root.join("auto-update-state.json")
    }

    /// Directory holding PID-tagged active CLI harness session markers (`~/.liftgate/ephemeral/active-clients`).
    #[must_use]
    pub fn active_clients_dir(&self) -> PathBuf {
        self.ephemeral_dir().join("active-clients")
    }

    #[must_use]
    pub fn log_file(&self) -> PathBuf {
        self.root.join("gateway.log")
    }

    #[must_use]
    pub fn rotated_log_file(&self) -> PathBuf {
        self.root.join("gateway.log.1")
    }

    #[must_use]
    pub fn ephemeral_dir(&self) -> PathBuf {
        self.root.join("ephemeral")
    }

    #[must_use]
    pub fn spill_dir(&self) -> PathBuf {
        self.root.join("spills")
    }

    #[must_use]
    pub fn context_capture_dir(&self) -> PathBuf {
        self.root.join("context-captures")
    }

    #[must_use]
    pub fn launchers_dir(&self) -> PathBuf {
        self.root.join("launchers")
    }

    #[must_use]
    pub fn desktop_dir(&self) -> PathBuf {
        self.root.join("desktop")
    }

    #[must_use]
    pub fn desktop_journals_dir(&self) -> PathBuf {
        self.root.join("desktop-journals")
    }

    pub fn ensure_root_dir(&self) -> Result<(), CliError> {
        ensure_private_dir(&self.root)
    }

    pub fn ensure_ephemeral_dir(&self) -> Result<PathBuf, CliError> {
        let dir = self.ephemeral_dir();
        ensure_private_dir(&dir)?;
        Ok(canonicalize_clean(&dir))
    }

    pub fn ensure_active_clients_dir(&self) -> Result<PathBuf, CliError> {
        let _ = self.ensure_ephemeral_dir()?;
        let dir = self.active_clients_dir();
        ensure_private_dir(&dir)?;
        Ok(canonicalize_clean(&dir))
    }

    pub fn ensure_spill_dir(&self) -> Result<PathBuf, CliError> {
        let dir = self.spill_dir();
        ensure_private_dir(&dir)?;
        Ok(canonicalize_clean(&dir))
    }

    pub fn ensure_context_capture_dir(&self) -> Result<PathBuf, CliError> {
        let dir = self.context_capture_dir();
        ensure_private_dir(&dir)?;
        Ok(canonicalize_clean(&dir))
    }

    pub fn ensure_launchers_dir(&self) -> Result<PathBuf, CliError> {
        let dir = self.launchers_dir();
        ensure_private_dir(&dir)?;
        Ok(canonicalize_clean(&dir))
    }

    pub fn ensure_desktop_journals_dir(&self) -> Result<PathBuf, CliError> {
        let dir = self.desktop_journals_dir();
        ensure_private_dir(&dir)?;
        dunce::canonicalize(&dir).map_err(|source| CliError::StateIo { path: dir, source })
    }

    pub fn ensure_desktop_sessions_dir(&self) -> Result<PathBuf, CliError> {
        let dir = self.desktop_dir().join("sessions");
        ensure_private_dir(&dir)?;
        dunce::canonicalize(&dir).map_err(|source| CliError::StateIo { path: dir, source })
    }

    pub fn prepare_log_file_for_spawn(&self) -> Result<File, CliError> {
        self.ensure_root_dir()?;
        let log_path = self.log_file();
        if let Ok(meta) = fs::metadata(&log_path)
            && meta.len() >= MAX_LOG_ROTATE_BYTES
        {
            let _ = fs::rename(&log_path, self.rotated_log_file());
        }

        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        opts.open(&log_path).map_err(|source| CliError::StateIo {
            path: log_path,
            source,
        })
    }

    pub fn read_daemon(&self) -> Result<Option<DaemonState>, CliError> {
        let path = self.daemon_file();
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(CliError::StateIo { path, source }),
        };
        let parsed = serde_json::from_slice(&bytes)
            .map_err(|source| CliError::StateJson { path, source })?;
        Ok(Some(parsed))
    }

    pub fn write_daemon(&self, state: &DaemonState) -> Result<(), CliError> {
        self.ensure_root_dir()?;
        let path = self.daemon_file();
        let mut json = serde_json::to_vec_pretty(state).map_err(|source| CliError::StateJson {
            path: path.clone(),
            source,
        })?;
        json.push(b'\n');
        write_file_atomic(&path, &json, true)
    }

    pub fn remove_daemon(&self) -> Result<(), CliError> {
        let path = self.daemon_file();
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(CliError::StateIo { path, source }),
        }
    }

    pub fn read_settings(&self) -> Result<LiftgateSettings, CliError> {
        let path = self.settings_file();
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(LiftgateSettings::default());
            }
            Err(source) => return Err(CliError::StateIo { path, source }),
        };
        let parsed = serde_json::from_slice(&bytes)
            .map_err(|source| CliError::StateJson { path, source })?;
        Ok(parsed)
    }

    pub fn write_settings(&self, settings: &LiftgateSettings) -> Result<(), CliError> {
        self.ensure_root_dir()?;
        let path = self.settings_file();
        let mut json =
            serde_json::to_vec_pretty(settings).map_err(|source| CliError::StateJson {
                path: path.clone(),
                source,
            })?;
        json.push(b'\n');
        write_file_atomic(&path, &json, true)
    }

    pub fn read_auto_update_ledger(&self) -> Result<AutoUpdateLedger, CliError> {
        read_ledger_file(&self.auto_update_state_file()).map_err(map_ledger_error)
    }

    pub fn write_auto_update_ledger(&self, ledger: &AutoUpdateLedger) -> Result<(), CliError> {
        self.ensure_root_dir()?;
        write_ledger_file_atomic(&self.auto_update_state_file(), ledger).map_err(map_ledger_error)
    }

    /// Registers a live CLI harness wrapper session (`lg cx`, `lg cc`, `lg oc`, `lg omp`)
    /// so background auto-updates defer while the user has an interactive session open.
    pub fn register_active_client_session(&self, tool: &'static str) -> Option<EphemeralFileGuard> {
        let dir = self.ensure_active_clients_dir().ok()?;
        sweep_dead_ephemeral_files(&dir);
        let filename = format!(
            "{tool}-{}-{}.lock",
            std::process::id(),
            Uuid::new_v4().simple()
        );
        let path = dir.join(filename);
        let payload = format!(
            "{{\"tool\":\"{tool}\",\"pid\":{},\"started_unix_ms\":{}}}\n",
            std::process::id(),
            now_unix_ms()
        );
        write_file_atomic(&path, payload.as_bytes(), true).ok()?;
        Some(EphemeralFileGuard { path, armed: true })
    }

    /// Sweeps dead markers and returns the tool names of any currently running CLI harness wrappers.
    #[must_use]
    pub fn active_client_session_tools(&self) -> Vec<String> {
        let dir = self.active_clients_dir();
        sweep_dead_ephemeral_files(&dir);
        let Ok(entries) = fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut tools = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let mut parts = stem.rsplitn(3, '-');
            let _uuid_part = parts.next();
            let Some(pid_part) = parts.next() else {
                continue;
            };
            let Some(tool_part) = parts.next() else {
                continue;
            };
            if let Ok(pid) = pid_part.parse::<u32>()
                && crate::daemon::is_pid_alive(pid)
            {
                tools.push(tool_part.to_owned());
            }
        }
        tools.sort();
        tools.dedup();
        tools
    }

    /// Returns `true` when at least one CLI harness wrapper session is currently running.
    #[must_use]
    pub fn has_active_client_sessions(&self) -> bool {
        !self.active_client_session_tools().is_empty()
    }
}

fn map_ledger_error(err: LedgerError) -> CliError {
    match err {
        LedgerError::Io { path, source } => CliError::StateIo { path, source },
        LedgerError::Json { path, source } => CliError::StateJson { path, source },
    }
}

/// Persistent user-level preferences stored at `~/.liftgate/settings.json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LiftgateSettings {
    /// Forced outbound proxy URL injected into `agy` subprocesses (`None` = no proxy by default).
    #[serde(default)]
    pub agy_proxy: Option<ProxyUrl>,
    /// Automatically check and self-upgrade `lg` & `liftgate` when no sessions are active (`true` by default).
    #[serde(default = "default_true")]
    pub lg_auto_update: bool,
    /// Automatically check and update `agy` CLI when the gateway is idle (`true` by default).
    #[serde(default = "default_true")]
    pub agy_auto_update: bool,
    /// Optional idle auto-update toggles for supported third-party coding harnesses (`false` by default).
    #[serde(default)]
    pub harness_auto_update: HarnessAutoUpdateSettings,
    /// Periodic idle auto-update check interval in minutes (`30` by default).
    #[serde(default)]
    pub auto_update_interval_mins: AutoUpdateIntervalMins,
    /// Offload incoming `Image` blocks on `>=300k`-token warm sessions to an ephemeral sub-session (`false` by default).
    #[serde(default)]
    pub vision_offload: bool,
    /// Expose client tools over a loopback HTTP MCP bridge for native `session/prompt` tool suspension (`true` by default).
    #[serde(default = "default_true")]
    pub mcp_tool_bridge: bool,
    /// Maximum persisted low-cache-hit diagnostic records (`1_000` by default; `0` disables recording).
    #[serde(default)]
    pub max_low_cache_records: LowCacheRecordLimit,
    /// Basis-point threshold (`5_000` = `50.00%` by default) below which a turn is recorded as low cache hit.
    #[serde(default)]
    pub low_cache_threshold_bps: CacheHitThresholdBps,
    /// Persist full request payload details & message breakdown for low-cache turns (`true` by default).
    #[serde(default = "default_true")]
    pub capture_low_cache_request_details: bool,
    /// Capture the complete context of every turn to `context-captures/` (`false` by default).
    #[serde(default)]
    pub capture_full_context: bool,
    /// Capture failed turns (request, error and tool calls) even when full capture is off
    /// (`true` by default).
    #[serde(default = "default_true")]
    pub capture_failed_turns: bool,
    /// Maximum retained full-context captures (`200` by default).
    #[serde(default)]
    pub max_context_captures: ContextCaptureRecordLimit,
    /// Disk quota in MiB for full-context captures (`512` by default).
    #[serde(default)]
    pub max_context_capture_mib: ContextCaptureDiskMib,
    /// Custom `agy` binary path recorded when `lg agy install --dir <path>` installs outside `PATH`.
    #[serde(default)]
    pub agy_bin: Option<PathBuf>,
    /// Default gateway target mode (`local` managed daemon by default, or `remote` endpoint).
    #[serde(default)]
    pub target_mode: GatewayTargetMode,
    /// Saved remote `liftgate` endpoint (`http://host:port`) used when `target_mode == Remote`.
    #[serde(default)]
    pub remote_endpoint: Option<GatewayEndpoint>,
    /// Optional bearer API key paired with `remote_endpoint`.
    #[serde(default)]
    pub remote_api_key: Option<String>,
    /// Forward-compatible unknown keys preserved across versions.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Default for LiftgateSettings {
    fn default() -> Self {
        Self {
            agy_proxy: None,
            lg_auto_update: true,
            agy_auto_update: true,
            harness_auto_update: HarnessAutoUpdateSettings::default(),
            auto_update_interval_mins: AutoUpdateIntervalMins::default(),
            vision_offload: false,
            mcp_tool_bridge: true,
            max_low_cache_records: LowCacheRecordLimit::default(),
            low_cache_threshold_bps: CacheHitThresholdBps::default(),
            capture_low_cache_request_details: true,
            capture_full_context: false,
            capture_failed_turns: true,
            max_context_captures: ContextCaptureRecordLimit::default(),
            max_context_capture_mib: ContextCaptureDiskMib::default(),
            agy_bin: None,
            target_mode: GatewayTargetMode::Local,
            remote_endpoint: None,
            remote_api_key: None,
            extra: serde_json::Map::new(),
        }
    }
}

impl LiftgateSettings {
    /// Returns whether idle auto-update is enabled for `target`.
    #[must_use]
    pub const fn is_auto_update_enabled(&self, target: AutoUpdateTarget) -> bool {
        match target {
            AutoUpdateTarget::Liftgate => self.lg_auto_update,
            AutoUpdateTarget::Agy => self.agy_auto_update,
            AutoUpdateTarget::Codex => self.harness_auto_update.codex,
            AutoUpdateTarget::Claude => self.harness_auto_update.claude,
            AutoUpdateTarget::Opencode => self.harness_auto_update.opencode,
            AutoUpdateTarget::Omp => self.harness_auto_update.omp,
            AutoUpdateTarget::Pi => self.harness_auto_update.pi,
            AutoUpdateTarget::Dsh => self.harness_auto_update.dsh,
        }
    }

    /// Sets the idle auto-update toggle for `target`.
    pub const fn set_auto_update_enabled(&mut self, target: AutoUpdateTarget, enabled: bool) {
        match target {
            AutoUpdateTarget::Liftgate => self.lg_auto_update = enabled,
            AutoUpdateTarget::Agy => self.agy_auto_update = enabled,
            AutoUpdateTarget::Codex => self.harness_auto_update.codex = enabled,
            AutoUpdateTarget::Claude => self.harness_auto_update.claude = enabled,
            AutoUpdateTarget::Opencode => self.harness_auto_update.opencode = enabled,
            AutoUpdateTarget::Omp => self.harness_auto_update.omp = enabled,
            AutoUpdateTarget::Pi => self.harness_auto_update.pi = enabled,
            AutoUpdateTarget::Dsh => self.harness_auto_update.dsh = enabled,
        }
    }

    /// Resets all 8 auto-update switches back to their out-of-the-box defaults
    /// (`lg` & `agy` enabled; third-party harnesses disabled).
    pub const fn reset_auto_update_defaults(&mut self) {
        self.lg_auto_update = true;
        self.agy_auto_update = true;
        self.harness_auto_update = HarnessAutoUpdateSettings {
            codex: false,
            claude: false,
            opencode: false,
            omp: false,
            pi: false,
            dsh: false,
        };
    }

    /// Snapshots all 8 auto-update switches plus the periodic check interval.
    #[must_use]
    pub const fn auto_update_switches(&self) -> FleetSwitchSnapshot {
        FleetSwitchSnapshot {
            lg_auto_update: self.lg_auto_update,
            agy_auto_update: self.agy_auto_update,
            harness_auto_update: self.harness_auto_update,
            interval_mins: self.auto_update_interval_mins,
        }
    }
}

/// Effective gateway routing target after combining CLI flags, environment variables, and `settings.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EffectiveTargetMode {
    Local {
        explicit_listen: Option<SocketAddr>,
    },
    Remote {
        endpoint: GatewayEndpoint,
        api_key: Option<String>,
    },
}

/// Resolves whether a command targets a local gateway (`--listen` / `daemon.json`) or a remote
/// `liftgate` endpoint (`--remote` / `AGY_REMOTE` / `LIFTGATE_REMOTE` / `settings.json`).
pub fn resolve_effective_target_mode(
    explicit_listen: Option<SocketAddr>,
    explicit_remote: Option<&str>,
    explicit_api_key: Option<&str>,
    settings: &LiftgateSettings,
) -> Result<EffectiveTargetMode, CliError> {
    if let Some(addr) = explicit_listen {
        return Ok(EffectiveTargetMode::Local {
            explicit_listen: Some(addr),
        });
    }

    let env_remote = std::env::var("AGY_REMOTE")
        .ok()
        .or_else(|| std::env::var("LIFTGATE_REMOTE").ok());
    let raw_override = explicit_remote
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            env_remote
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });

    let clean_cli_key = crate::cli::normalize_optional_api_key(explicit_api_key);
    let clean_saved_remote_key =
        crate::cli::normalize_optional_api_key(settings.remote_api_key.as_deref());
    let env_key = ambient_gateway_api_key();

    if let Some(raw) = raw_override {
        if is_endpoint_local_keyword(raw) {
            return Ok(EffectiveTargetMode::Local {
                explicit_listen: None,
            });
        }
        let endpoint = GatewayEndpoint::try_new(raw)?;
        let matching_saved_key = settings
            .remote_endpoint
            .as_ref()
            .filter(|saved| *saved == &endpoint)
            .and_then(|_| clean_saved_remote_key.clone());
        let api_key = clean_cli_key.or(matching_saved_key).or(env_key);
        return Ok(EffectiveTargetMode::Remote { endpoint, api_key });
    }

    if settings.target_mode == GatewayTargetMode::Remote
        && let Some(ref endpoint) = settings.remote_endpoint
    {
        let api_key = clean_cli_key.or(clean_saved_remote_key).or(env_key);
        return Ok(EffectiveTargetMode::Remote {
            endpoint: endpoint.clone(),
            api_key,
        });
    }

    Ok(EffectiveTargetMode::Local {
        explicit_listen: None,
    })
}

/// Reads an ambient gateway API key from `AGY_GATEWAY_API_KEY` or `LIFTGATE_API_KEY`, if non-empty.
#[must_use]
pub fn ambient_gateway_api_key() -> Option<String> {
    crate::cli::normalize_optional_api_key(
        std::env::var("AGY_GATEWAY_API_KEY")
            .ok()
            .or_else(|| std::env::var("LIFTGATE_API_KEY").ok())
            .as_deref(),
    )
}

/// Resolves the effective outbound `agy` proxy (`CLI/env override` -> `settings.json` -> `None`).
pub fn resolve_effective_agy_proxy(
    cli_override: Option<&str>,
    settings: &LiftgateSettings,
) -> Result<Option<ProxyUrl>, CliError> {
    if let Some(raw) = cli_override.map(str::trim).filter(|s| !s.is_empty()) {
        if is_proxy_disable_keyword(raw) {
            return Ok(None);
        }
        return Ok(Some(ProxyUrl::try_new(raw)?));
    }
    Ok(settings.agy_proxy.clone())
}

/// Resolves the effective background idle `agy` auto-update toggle (`true` by default).
#[must_use]
pub const fn resolve_effective_agy_auto_update(
    cli_override: Option<bool>,
    cli_disable_flag: bool,
    settings: &LiftgateSettings,
) -> bool {
    if cli_disable_flag {
        false
    } else if let Some(explicit) = cli_override {
        explicit
    } else {
        settings.agy_auto_update
    }
}

/// Resolves the effective `lg` idle self-update toggle (`true` by default).
#[must_use]
pub const fn resolve_effective_lg_auto_update(
    cli_override: Option<bool>,
    cli_disable_flag: bool,
    settings: &LiftgateSettings,
) -> bool {
    if cli_disable_flag {
        false
    } else if let Some(explicit) = cli_override {
        explicit
    } else {
        settings.lg_auto_update
    }
}

/// Resolves the effective `>=300k`-token ephemeral vision sub-session offload toggle (`false` by default).
#[must_use]
pub const fn resolve_effective_vision_offload(
    cli_override: Option<bool>,
    cli_disable_flag: bool,
    settings: &LiftgateSettings,
) -> bool {
    if cli_disable_flag {
        false
    } else if let Some(explicit) = cli_override {
        explicit
    } else {
        settings.vision_offload
    }
}

/// Resolves the effective Hybrid Loopback MCP Tool Bridge toggle (`true` by default).
#[must_use]
pub const fn resolve_effective_mcp_tool_bridge(
    cli_override: Option<bool>,
    cli_disable_flag: bool,
    settings: &LiftgateSettings,
) -> bool {
    if cli_disable_flag {
        false
    } else if let Some(explicit) = cli_override {
        explicit
    } else {
        settings.mcp_tool_bridge
    }
}

/// Resolves the effective maximum retained low-cache-hit records (`CLI/env` -> `settings.json` -> `1_000`).
pub fn resolve_effective_max_low_cache_records(
    cli_override: Option<usize>,
    settings: &LiftgateSettings,
) -> Result<LowCacheRecordLimit, CliError> {
    match cli_override {
        Some(raw) => Ok(LowCacheRecordLimit::try_new(raw)?),
        None => Ok(settings.max_low_cache_records),
    }
}

/// Resolves the effective low-cache-hit basis-point threshold (`CLI/env` -> `settings.json` -> `5_000` / `50%`).
pub fn resolve_effective_low_cache_threshold_bps(
    cli_pct_override: Option<u8>,
    settings: &LiftgateSettings,
) -> Result<CacheHitThresholdBps, CliError> {
    match cli_pct_override {
        Some(pct) => Ok(CacheHitThresholdBps::try_from_percent(pct)?),
        None => Ok(settings.low_cache_threshold_bps),
    }
}

/// Resolves whether full request payload capture on low-cache turns is enabled (`CLI/env` -> `settings.json` -> `true`).
#[must_use]
pub const fn resolve_effective_low_cache_capture_payload(
    cli_override: Option<bool>,
    cli_disable_flag: bool,
    settings: &LiftgateSettings,
) -> bool {
    if cli_disable_flag {
        false
    } else if let Some(explicit) = cli_override {
        explicit
    } else {
        settings.capture_low_cache_request_details
    }
}

/// Resolves whether every turn's complete context is captured (`CLI/env` -> `settings.json` -> `false`).
#[must_use]
pub const fn resolve_effective_capture_full_context(
    cli_override: Option<bool>,
    cli_disable_flag: bool,
    settings: &LiftgateSettings,
) -> bool {
    if cli_disable_flag {
        false
    } else if let Some(explicit) = cli_override {
        explicit
    } else {
        settings.capture_full_context
    }
}

/// Resolves the retained full-context capture count (`CLI/env` -> `settings.json` -> `200`).
pub fn resolve_effective_max_context_captures(
    cli_override: Option<usize>,
    settings: &LiftgateSettings,
) -> Result<ContextCaptureRecordLimit, CliError> {
    match cli_override {
        Some(raw) => Ok(ContextCaptureRecordLimit::try_new(raw)?),
        None => Ok(settings.max_context_captures),
    }
}

/// Resolves the full-context capture disk quota in MiB (`CLI/env` -> `settings.json` -> `512`).
pub fn resolve_effective_max_context_capture_mib(
    cli_override: Option<usize>,
    settings: &LiftgateSettings,
) -> Result<ContextCaptureDiskMib, CliError> {
    match cli_override {
        Some(raw) => Ok(ContextCaptureDiskMib::try_new(raw)?),
        None => Ok(settings.max_context_capture_mib),
    }
}

/// Resolves the `agy` executable path, consulting saved `settings.agy_bin` when not yet on `PATH`.
#[must_use]
pub fn resolve_effective_agy_bin(
    explicit: Option<PathBuf>,
    settings: &LiftgateSettings,
) -> Option<PathBuf> {
    if explicit.is_some() {
        return resolve_agy_binary(explicit);
    }
    resolve_agy_binary(None).or_else(|| {
        settings
            .agy_bin
            .as_ref()
            .filter(|p| is_executable_file(p))
            .map(|p| canonicalize_clean(p))
    })
}

/// Records whether the child has claimed the launch and finished initialization.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonPhase {
    /// Older releases recorded only fully initialized daemons.
    #[default]
    Legacy,
    Launching,
    Starting,
    Ready,
}

impl DaemonPhase {
    pub(crate) fn is_starting(self) -> bool {
        matches!(self, Self::Launching | Self::Starting)
    }
}

/// Persisted metadata describing a background `liftgate` daemon managed via `~/.liftgate/daemon.json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DaemonState {
    #[serde(default)]
    pub phase: DaemonPhase,
    pub pid: u32,
    pub listen: SocketAddr,
    #[serde(default)]
    pub ui_listen: Option<SocketAddr>,
    #[serde(default)]
    pub default_model: String,
    #[serde(default)]
    pub acp_mode: String,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub agy_bin: Option<PathBuf>,
    #[serde(default)]
    pub acp_cwd: Option<PathBuf>,
    #[serde(default)]
    pub ui_dir: Option<PathBuf>,
    #[serde(default)]
    pub agy_proxy: Option<String>,
    #[serde(default = "default_true")]
    pub lg_auto_update: bool,
    #[serde(default = "default_true")]
    pub agy_auto_update: bool,
    #[serde(default)]
    pub vision_offload: bool,
    #[serde(default = "default_true")]
    pub mcp_tool_bridge: bool,
    #[serde(default)]
    pub max_low_cache_records: LowCacheRecordLimit,
    #[serde(default)]
    pub low_cache_threshold_bps: CacheHitThresholdBps,
    #[serde(default = "default_true")]
    pub capture_low_cache_request_details: bool,
    #[serde(default)]
    pub capture_full_context: bool,
    #[serde(default)]
    pub max_context_captures: ContextCaptureRecordLimit,
    #[serde(default)]
    pub max_context_capture_mib: ContextCaptureDiskMib,
    #[serde(default = "default_max_line_bytes")]
    pub max_line_bytes: usize,
    #[serde(default = "default_max_body_bytes")]
    pub max_body_bytes: usize,
    #[serde(default = "default_channel_capacity")]
    pub channel_capacity: usize,
    #[serde(default = "default_max_idle_sessions")]
    pub max_idle_sessions: usize,
    #[serde(default = "default_max_stored_responses")]
    pub max_stored_responses: usize,
    #[serde(default = "default_turn_timeout_secs")]
    pub turn_timeout_secs: u64,
    #[serde(default)]
    pub shutdown_token: String,
    #[serde(default)]
    pub started_at_unix_ms: u64,
    #[serde(default)]
    pub log_file: PathBuf,
}

impl DaemonState {
    #[must_use]
    pub fn connect_base_url(&self) -> String {
        format_connect_url(self.listen)
    }

    #[must_use]
    pub fn dashboard_base_url(&self) -> String {
        self.ui_listen
            .map_or_else(|| self.connect_base_url(), format_connect_url)
    }
}

/// Formats a local `http://host:port` connection URL, rewriting wildcard bind addresses
/// (`0.0.0.0`, `[::]`) to loopback so local clients and browsers can connect directly.
#[must_use]
pub fn format_connect_url(addr: SocketAddr) -> String {
    match addr {
        SocketAddr::V4(v4) if v4.ip().is_unspecified() => {
            format!("http://127.0.0.1:{}", v4.port())
        }
        SocketAddr::V6(v6) if v6.ip().is_unspecified() => {
            format!("http://[::1]:{}", v6.port())
        }
        other => format!("http://{other}"),
    }
}

/// Returns the current user's home directory across Windows, macOS, and Linux.
pub fn user_home_dir() -> Result<PathBuf, CliError> {
    #[cfg(windows)]
    {
        if let Some(profile) = std::env::var_os("USERPROFILE").filter(|s| !s.is_empty()) {
            return Ok(PathBuf::from(profile));
        }
    }
    if let Some(home) = std::env::var_os("HOME").filter(|s| !s.is_empty()) {
        return Ok(PathBuf::from(home));
    }
    Err(CliError::NoHomeDirectory)
}

#[cfg(test)]
mod tests;

mod private_files;
pub use private_files::*;
