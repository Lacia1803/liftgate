//! Headless engine behind `lg provider`: list, show, add, login, logout, use, enable, disable,
//! test, models, opt and remove.
//!
//! Provider profiles and keys live with the gateway. Against a local gateway the CLI edits
//! `~/.liftgate/providers.json` / `credentials.json` and hot-reloads a running daemon; against a
//! remote gateway (`lg remote`) it reads through the gateway API and only `use` / `opt` mutate.

use std::io::Read as _;
use std::sync::Arc;
use std::time::Duration;

use liftgate_server::acp_client::LiveAcpClient;
use liftgate_server::provider_runtime::{
    ProviderProbeReport, ProviderRegistryError, ProviderRuntimeRegistry, ProviderSnapshot,
};
use liftgate_types::config::{ModelId, ProxyUrl};
use liftgate_types::provider::{
    ApiKeySource, OptimizationMode, OptimizationPolicy, ProviderCapabilities, ProviderDriverKind,
    ProviderId, ProviderProfileConfig, context_limits_for_driver,
};
use liftgate_types::telemetry::{
    GatewayTelemetrySnapshot, ProviderReadiness, ProviderTelemetrySummary,
};
use serde::Serialize;

use crate::cli::{
    ProviderAddArgs, ProviderCommand, ProviderLoginArgs, ProviderOptArgs, ProviderRemoveArgs,
};
use crate::client::GatewayClient;
use crate::daemon::{is_pid_alive, resolve_client_api_key};
use crate::error::{CliError, GatewayTransportError};
use crate::state::{
    EffectiveTargetMode, StatePaths, resolve_effective_agy_bin, resolve_effective_agy_proxy,
    resolve_effective_target_mode,
};

const MAX_STDIN_SECRET_BYTES: u64 = 16 * 1024;
const DEFAULT_GATEWAY_BASE_URL: &str = "http://127.0.0.1:8787";

/// Where a report's provider data came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RegistrySource {
    /// The running local gateway.
    Gateway,
    /// A remote gateway selected with `lg remote`.
    RemoteGateway,
    /// `~/.liftgate/providers.json` (no gateway running).
    LocalFile,
}

/// How a change reached the gateway.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GatewaySync {
    /// Saved locally and hot-reloaded into the running gateway.
    Reloaded,
    /// Saved locally; the running gateway could not reload it (restart it to apply).
    ReloadFailed,
    /// Saved locally; applies when the gateway next starts.
    Offline,
    /// Applied on the remote gateway.
    Remote,
}

#[derive(Clone, Debug, Serialize)]
pub struct ProviderListReport {
    pub source: RegistrySource,
    #[serde(flatten)]
    pub snapshot: ProviderSnapshot,
}

/// Ready-to-paste ways to route traffic to one provider.
#[derive(Clone, Debug, Serialize)]
pub struct ProviderUsageHints {
    pub launch: String,
    pub openai_base_url: String,
    pub anthropic_base_url: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct ProviderDetailReport {
    pub source: RegistrySource,
    pub provider: ProviderTelemetrySummary,
    pub capabilities: ProviderCapabilities,
    pub optimization_mode: OptimizationMode,
    pub optimization: OptimizationPolicy,
    /// `true` when the provider follows the global policy instead of its own override.
    pub optimization_inherited: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    pub models: Vec<ProviderModelRow>,
    pub usage: ProviderUsageHints,
}

#[derive(Clone, Debug, Serialize)]
pub struct ProviderMutationReport {
    pub headline: String,
    pub provider_id: String,
    pub active_provider: String,
    pub sync: GatewaySync,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ProviderTestRow {
    pub provider_id: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<ProviderProbeReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ProviderTestReport {
    pub results: Vec<ProviderTestRow>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ProviderLoginReport {
    pub provider_id: String,
    pub auth_source: String,
    pub sync: GatewaySync,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub test: Option<ProviderTestRow>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ProviderModelsReport {
    pub provider_id: String,
    pub driver: ProviderDriverKind,
    pub default_model: String,
    pub fast_model: Option<String>,
    pub title_model: Option<String>,
    pub models: Vec<ProviderModelRow>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ProviderModelRow {
    pub id: String,
    pub display_name: String,
    pub context_window_tokens: u64,
    pub auto_compact_token_limit: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct ProviderOptReport {
    pub updated: bool,
    pub mode: OptimizationMode,
    pub policy: OptimizationPolicy,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync: Option<GatewaySync>,
}

#[derive(Clone, Debug)]
pub enum ProviderCommandOutcome {
    List(ProviderListReport),
    Show(Box<ProviderDetailReport>),
    Mutated(ProviderMutationReport),
    Login(ProviderLoginReport),
    Test(ProviderTestReport),
    Models(ProviderModelsReport),
    Opt(ProviderOptReport),
}

/// How `login` / `add --api-key-stdin` obtain the secret: the binary prompts with hidden input
/// on a terminal and passes it in; otherwise it is read from (piped) standard input.
#[derive(Debug)]
pub enum SecretInput {
    Provided(String),
    Stdin,
}

/// The gateway the CLI talks to, if any.
pub(crate) enum GatewayLink {
    Local(GatewayClient),
    Remote(GatewayClient),
    Offline,
}

impl GatewayLink {
    pub(crate) fn client(&self) -> Option<&GatewayClient> {
        match self {
            Self::Local(c) | Self::Remote(c) => Some(c),
            Self::Offline => None,
        }
    }

    pub(crate) const fn source(&self) -> RegistrySource {
        match self {
            Self::Local(_) => RegistrySource::Gateway,
            Self::Remote(_) => RegistrySource::RemoteGateway,
            Self::Offline => RegistrySource::LocalFile,
        }
    }

    pub(crate) fn base_url(&self) -> String {
        self.client().map_or_else(
            || DEFAULT_GATEWAY_BASE_URL.to_owned(),
            |c| c.base_url().to_owned(),
        )
    }

    /// Refuses local-file mutations while a remote gateway is selected.
    pub(crate) fn require_local(&self) -> Result<(), CliError> {
        match self {
            Self::Remote(c) => Err(CliError::RemoteProviderConfig {
                url: c.base_url().to_owned(),
            }),
            Self::Local(_) | Self::Offline => Ok(()),
        }
    }

    /// Hot-reloads `providers.json` / `credentials.json` into a running local gateway.
    pub(crate) async fn sync_local_change(&self) -> GatewaySync {
        match self {
            Self::Local(c) => {
                if c.reload_providers().await.is_ok() {
                    GatewaySync::Reloaded
                } else {
                    GatewaySync::ReloadFailed
                }
            }
            Self::Remote(_) => GatewaySync::Remote,
            Self::Offline => GatewaySync::Offline,
        }
    }
}

pub async fn execute_provider_command(
    state_paths: &StatePaths,
    action: Option<ProviderCommand>,
    secret: SecretInput,
) -> Result<ProviderCommandOutcome, CliError> {
    let link = gateway_link(state_paths).await?;
    match action {
        None | Some(ProviderCommand::List) => Ok(ProviderCommandOutcome::List(
            inspect_providers(state_paths, &link).await?,
        )),
        Some(ProviderCommand::Show(arg)) => Ok(ProviderCommandOutcome::Show(Box::new(
            show_provider(state_paths, &link, &arg.id).await?,
        ))),
        Some(ProviderCommand::Add(args)) => Ok(ProviderCommandOutcome::Mutated(
            add_provider(state_paths, &link, *args, secret).await?,
        )),
        Some(ProviderCommand::Login(args)) => Ok(ProviderCommandOutcome::Login(
            login_provider(state_paths, &link, args, secret).await?,
        )),
        Some(ProviderCommand::Logout(arg)) => Ok(ProviderCommandOutcome::Mutated(
            logout_provider(state_paths, &link, &arg.id).await?,
        )),
        Some(ProviderCommand::Use(arg)) => Ok(ProviderCommandOutcome::Mutated(
            use_provider(state_paths, &link, &arg.id).await?,
        )),
        Some(ProviderCommand::Enable(arg)) => Ok(ProviderCommandOutcome::Mutated(
            set_enabled(state_paths, &link, &arg.id, true).await?,
        )),
        Some(ProviderCommand::Disable(arg)) => Ok(ProviderCommandOutcome::Mutated(
            set_enabled(state_paths, &link, &arg.id, false).await?,
        )),
        Some(ProviderCommand::Test(args)) => Ok(ProviderCommandOutcome::Test(
            test_providers(state_paths, &link, args.id.as_deref(), args.all).await?,
        )),
        Some(ProviderCommand::Models(arg)) => Ok(ProviderCommandOutcome::Models(
            list_models(state_paths, &link, arg.id.as_deref()).await?,
        )),
        Some(ProviderCommand::Opt(args)) => Ok(ProviderCommandOutcome::Opt(
            set_optimization(state_paths, &link, args).await?,
        )),
        Some(ProviderCommand::Remove(args)) => Ok(ProviderCommandOutcome::Mutated(
            remove_provider(state_paths, &link, args).await?,
        )),
    }
}

pub(crate) async fn gateway_link(state_paths: &StatePaths) -> Result<GatewayLink, CliError> {
    let settings = state_paths.read_settings()?;
    match resolve_effective_target_mode(None, None, None, &settings)? {
        EffectiveTargetMode::Remote { endpoint, api_key } => {
            let client = GatewayClient::from_endpoint(endpoint, api_key);
            if client.check_health(Duration::from_secs(3)).await {
                Ok(GatewayLink::Remote(client))
            } else {
                Err(CliError::GatewayUnreachable {
                    url: format!("{}/healthz", client.base_url()),
                    source: GatewayTransportError::NotRunning,
                })
            }
        }
        EffectiveTargetMode::Local { explicit_listen } => {
            let daemon = state_paths.read_daemon().ok().flatten();
            let candidate = match (explicit_listen, daemon) {
                (Some(addr), daemon) => {
                    let key = resolve_client_api_key(None, daemon.as_ref(), addr);
                    Some(GatewayClient::new(addr, key))
                }
                (None, Some(d)) if is_pid_alive(d.pid) => {
                    let key = resolve_client_api_key(None, Some(&d), d.listen);
                    Some(GatewayClient::new(d.listen, key))
                }
                (None, _) => None,
            };
            match candidate {
                Some(client) if client.check_health(Duration::from_millis(800)).await => {
                    Ok(GatewayLink::Local(client))
                }
                _ => Ok(GatewayLink::Offline),
            }
        }
    }
}

pub(crate) fn load_local_registry(
    state_paths: &StatePaths,
) -> Result<ProviderRuntimeRegistry, CliError> {
    let settings = state_paths.read_settings()?;
    let default_proxy = resolve_effective_agy_proxy(None, &settings)?;
    ProviderRuntimeRegistry::load_from_dir(
        state_paths.root(),
        &ModelId::fallback_primary(),
        default_proxy,
    )
    .map_err(registry_error)
}

pub(crate) const fn registry_error(source: ProviderRegistryError) -> CliError {
    CliError::ProviderRegistry { source }
}

pub(crate) fn parse_provider_id(raw: &str) -> Result<ProviderId, CliError> {
    ProviderId::try_new(raw).map_err(|source| CliError::InvalidProviderId {
        raw: raw.to_owned(),
        source,
    })
}

fn unknown_provider(id: &ProviderId) -> CliError {
    registry_error(ProviderRegistryError::UnknownProvider {
        provider_id: id.as_str().to_owned(),
    })
}

fn snapshot_from_telemetry(snap: GatewayTelemetrySnapshot) -> ProviderSnapshot {
    ProviderSnapshot {
        active_provider: snap.active_provider,
        optimization_mode: snap.optimization_mode,
        optimization_policy: snap.optimization_policy,
        providers: snap.providers,
    }
}

async fn current_snapshot(
    state_paths: &StatePaths,
    link: &GatewayLink,
) -> Result<ProviderSnapshot, CliError> {
    if let Some(client) = link.client() {
        let snap = client.fetch_telemetry().await?;
        if !snap.providers.is_empty() {
            return Ok(snapshot_from_telemetry(snap));
        }
    }
    Ok(load_local_registry(state_paths)?.snapshot())
}

async fn inspect_providers(
    state_paths: &StatePaths,
    link: &GatewayLink,
) -> Result<ProviderListReport, CliError> {
    Ok(ProviderListReport {
        source: link.source(),
        snapshot: current_snapshot(state_paths, link).await?,
    })
}

fn usage_hints(base_url: &str, id: &ProviderId) -> ProviderUsageHints {
    ProviderUsageHints {
        launch: format!("lg cx -P {id}"),
        openai_base_url: format!("{base_url}/p/{id}/v1"),
        anthropic_base_url: format!("{base_url}/p/{id}"),
    }
}

async fn show_provider(
    state_paths: &StatePaths,
    link: &GatewayLink,
    raw_id: &str,
) -> Result<ProviderDetailReport, CliError> {
    let id = parse_provider_id(raw_id)?;
    let usage = usage_hints(&link.base_url(), &id);
    if let GatewayLink::Remote(client) = link {
        let snap = snapshot_from_telemetry(client.fetch_telemetry().await?);
        let provider = snap
            .providers
            .into_iter()
            .find(|p| p.id == id.as_str())
            .ok_or_else(|| unknown_provider(&id))?;
        let models = client
            .fetch_models_for_route(Some(id.as_str()))
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|m| {
                let (ctx, compact) = if m.context_window > 0 {
                    (m.context_window, m.auto_compact_token_limit)
                } else {
                    context_limits_for_driver(&m.id, provider.driver)
                };
                ProviderModelRow {
                    id: m.id,
                    display_name: m.display_name,
                    context_window_tokens: ctx,
                    auto_compact_token_limit: compact,
                }
            })
            .collect();
        return Ok(ProviderDetailReport {
            source: RegistrySource::RemoteGateway,
            capabilities: ProviderCapabilities::for_driver(provider.driver),
            provider,
            optimization_mode: snap.optimization_mode,
            optimization: snap.optimization_policy,
            optimization_inherited: true,
            command: None,
            models,
            usage,
        });
    }
    let reg = load_local_registry(state_paths)?;
    let cfg = reg.config_snapshot();
    let profile = cfg.get(&id).cloned().ok_or_else(|| unknown_provider(&id))?;
    let provider = reg
        .snapshot()
        .providers
        .into_iter()
        .find(|p| p.id == id.as_str())
        .ok_or_else(|| unknown_provider(&id))?;
    let optimization = profile
        .optimization
        .clone()
        .unwrap_or_else(|| cfg.optimization.clone());
    Ok(ProviderDetailReport {
        source: link.source(),
        capabilities: profile.capabilities(),
        provider,
        optimization_mode: optimization.mode(),
        optimization,
        optimization_inherited: profile.optimization.is_none(),
        command: profile
            .command
            .as_ref()
            .map(|p| p.display().to_string())
            .or_else(|| profile.driver.default_binary_name().map(str::to_owned)),
        models: profile
            .effective_models()
            .into_iter()
            .map(|m| ProviderModelRow {
                id: m.id,
                display_name: m.display_name,
                context_window_tokens: m.context_window_tokens,
                auto_compact_token_limit: m.auto_compact_token_limit,
            })
            .collect(),
        usage,
    })
}

mod mutations;
use mutations::*;

mod diagnostics;
use diagnostics::*;
