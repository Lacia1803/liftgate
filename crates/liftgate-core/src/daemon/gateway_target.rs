use super::*;

pub fn resolve_client_api_key(
    explicit_cli_key: Option<&str>,
    managed_daemon: Option<&DaemonState>,
    target_listen: SocketAddr,
) -> Option<String> {
    if let Some(explicit) = normalize_optional_api_key(explicit_cli_key) {
        return Some(explicit);
    }
    if let Some(d) = managed_daemon
        && d.listen == target_listen
        && is_pid_alive(d.pid)
    {
        return normalize_optional_api_key(d.api_key.as_deref());
    }
    normalize_optional_api_key(std::env::var("AGY_GATEWAY_API_KEY").ok().as_deref())
}

pub async fn ensure_gateway_ready(
    state_paths: &StatePaths,
    explicit_listen: Option<SocketAddr>,
    explicit_api_key: Option<String>,
    preferred_model: Option<&str>,
    auto_start: bool,
) -> Result<ActiveGatewayTarget, CliError> {
    ensure_gateway_ready_for_target(
        state_paths,
        explicit_listen,
        None,
        explicit_api_key,
        preferred_model,
        auto_start,
    )
    .await
}

pub async fn ensure_gateway_ready_for_target(
    state_paths: &StatePaths,
    explicit_listen: Option<SocketAddr>,
    explicit_remote: Option<&str>,
    explicit_api_key: Option<String>,
    preferred_model: Option<&str>,
    auto_start: bool,
) -> Result<ActiveGatewayTarget, CliError> {
    ensure_gateway_ready_for_provider_target(
        state_paths,
        explicit_listen,
        explicit_remote,
        explicit_api_key,
        preferred_model,
        None,
        None,
        auto_start,
    )
    .await
}

/// Parses per-session `--provider` (`<id>` or `<id>@<mode>`) and `--opt` flags into an optional
/// `/p/<route_spec>` segment and the explicitly chosen provider.
///
/// `--opt` alone yields `@<mode>`: the gateway keeps the session's pinned (or active) provider
/// and only overrides the optimization preset, which also holds for remote gateways whose
/// providers this machine cannot see.
pub fn resolve_session_route_spec(
    raw_provider: Option<&str>,
    raw_opt: Option<&str>,
) -> Result<(Option<String>, Option<ProviderId>), CliError> {
    let explicit_opt = match raw_opt.map(str::trim).filter(|s| !s.is_empty()) {
        Some(slug) => Some(OptimizationPolicy::from_slug(slug).ok_or_else(|| {
            CliError::InvalidOptimizationMode {
                raw: slug.to_owned(),
            }
        })?),
        None => None,
    };
    let parsed =
        match raw_provider.map(str::trim).filter(|s| !s.is_empty()) {
            Some(spec) => Some(ProviderRouteSpec::parse(spec).ok_or_else(|| {
                CliError::InvalidProviderRoute {
                    spec: spec.to_owned(),
                }
            })?),
            None => None,
        };
    let route = match (parsed, explicit_opt) {
        (Some(mut spec), opt) => {
            if opt.is_some() {
                spec.optimization = opt;
            }
            Some(spec)
        }
        (None, Some(opt)) => Some(ProviderRouteSpec {
            provider: None,
            route: None,
            optimization: Some(opt),
        }),
        (None, None) => None,
    };
    let explicit_provider = route.as_ref().and_then(|r| r.provider.clone());
    Ok((route.map(|r| r.to_route_segment()), explicit_provider))
}

#[expect(
    clippy::too_many_arguments,
    reason = "launcher readiness resolver accepts optional listen, remote, api_key, model, provider, optimization, and auto_start"
)]
pub async fn ensure_gateway_ready_for_provider_target(
    state_paths: &StatePaths,
    explicit_listen: Option<SocketAddr>,
    explicit_remote: Option<&str>,
    explicit_api_key: Option<String>,
    preferred_model: Option<&str>,
    raw_provider: Option<&str>,
    raw_opt: Option<&str>,
    auto_start: bool,
) -> Result<ActiveGatewayTarget, CliError> {
    let (route_spec, explicit_prov) = resolve_session_route_spec(raw_provider, raw_opt)?;
    let reg_snapshot = state_paths.read_provider_registry();
    let target_prov_id = explicit_prov
        .clone()
        .unwrap_or_else(|| reg_snapshot.active_provider.clone());
    let allow_missing_agy = target_prov_id.as_str() != "agy";
    let registry_model_fallback = reg_snapshot
        .get(&target_prov_id)
        .map(|p| p.default_model.as_str().to_owned());

    let mut target = ensure_gateway_base_target(
        state_paths,
        explicit_listen,
        explicit_remote,
        explicit_api_key,
        preferred_model,
        route_spec,
        allow_missing_agy,
        auto_start,
    )
    .await?;

    if preferred_model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_none()
        && (target.route_spec.is_some() || allow_missing_agy)
    {
        let server_provider_default = target
            .client
            .fetch_telemetry()
            .await
            .ok()
            .and_then(|snap| {
                snap.providers
                    .into_iter()
                    .find(|p| p.id.eq_ignore_ascii_case(target_prov_id.as_str()))
            })
            .map(|p| p.default_model)
            .filter(|s| !s.trim().is_empty());

        if let Some(srv_default) = server_provider_default {
            target.default_model = srv_default;
        } else if let Some(fallback_m) = registry_model_fallback.filter(|s| !s.trim().is_empty()) {
            target.default_model = fallback_m;
        } else if let Ok(models) = target
            .client
            .fetch_models_for_route(target.route_spec.as_deref())
            .await
            && let Some(first) = models.first()
        {
            target.default_model = first.id.clone();
        }
    }
    if let Some(pref) = preferred_model.map(str::trim).filter(|s| !s.is_empty()) {
        target.default_model = pref.to_owned();
    }

    Ok(target)
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper resolving local or remote gateway endpoint before provider model resolution"
)]
async fn ensure_gateway_base_target(
    state_paths: &StatePaths,
    explicit_listen: Option<SocketAddr>,
    explicit_remote: Option<&str>,
    explicit_api_key: Option<String>,
    preferred_model: Option<&str>,
    route_spec: Option<String>,
    allow_missing_agy: bool,
    auto_start: bool,
) -> Result<ActiveGatewayTarget, CliError> {
    let settings = state_paths.read_settings()?;
    match resolve_effective_target_mode(
        explicit_listen,
        explicit_remote,
        explicit_api_key.as_deref(),
        &settings,
    )? {
        EffectiveTargetMode::Remote { endpoint, api_key } => {
            let client = GatewayClient::from_endpoint(endpoint, api_key.clone());
            if !client.check_health(Duration::from_secs(3)).await {
                return Err(CliError::GatewayUnreachable {
                    url: format!("{}/healthz", client.base_url()),
                    source: GatewayTransportError::NotRunning,
                });
            }
            let default_model = if let Some(pref) =
                preferred_model.map(str::trim).filter(|s| !s.is_empty())
            {
                pref.to_owned()
            } else if let Ok(snap) = client.fetch_telemetry().await
                && !snap.acp_process.default_model.trim().is_empty()
            {
                snap.acp_process.default_model
            } else if let Ok(models) = client.fetch_models_for_route(route_spec.as_deref()).await
                && let Some(first) = models.first()
            {
                first.id.clone()
            } else {
                "gemini-4-carbon-high".to_owned()
            };
            let dashboard_url = format!("{}/", client.base_url());
            Ok(ActiveGatewayTarget {
                client,
                dashboard_url,
                default_model,
                api_key,
                is_remote: true,
                route_spec,
            })
        }
        EffectiveTargetMode::Local {
            explicit_listen: resolved_explicit_listen,
        } => {
            let daemon = state_paths.read_daemon()?;
            if let Some(addr) = resolved_explicit_listen {
                let key =
                    resolve_client_api_key(explicit_api_key.as_deref(), daemon.as_ref(), addr);
                let client = GatewayClient::new(addr, key.clone());
                if client.check_health(Duration::from_millis(800)).await {
                    let matching_daemon = daemon
                        .as_ref()
                        .filter(|d| d.listen == addr && is_pid_alive(d.pid));
                    let dash_url = matching_daemon.map_or_else(
                        || format!("{}/", client.base_url()),
                        |d| format!("{}/", d.dashboard_base_url()),
                    );
                    let model_fallback = matching_daemon
                        .map(|d| d.default_model.as_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or("gemini-4-carbon-high");
                    return Ok(ActiveGatewayTarget {
                        dashboard_url: dash_url,
                        default_model: preferred_model.unwrap_or(model_fallback).to_owned(),
                        api_key: key,
                        client,
                        is_remote: false,
                        route_spec,
                    });
                }
                let conflicting_managed_daemon = daemon
                    .as_ref()
                    .is_some_and(|d| d.listen != addr && is_pid_alive(d.pid));
                if !auto_start || conflicting_managed_daemon {
                    return Err(CliError::GatewayUnreachable {
                        url: format!("{}/healthz", client.base_url()),
                        source: GatewayTransportError::NotRunning,
                    });
                }
                let mut serve = ServeArgs {
                    listen: addr,
                    api_key: key,
                    ..ServeArgs::default()
                };
                if let Some(m) = preferred_model.filter(|s| !s.trim().is_empty()) {
                    serve.default_model = m.to_owned();
                }
                let daemon =
                    start_daemon_with_options(state_paths, None, serve, false, allow_missing_agy)
                        .await?
                        .daemon;
                let client = GatewayClient::new(daemon.listen, daemon.api_key.clone());
                return Ok(ActiveGatewayTarget {
                    dashboard_url: format!("{}/", daemon.dashboard_base_url()),
                    default_model: daemon.default_model,
                    api_key: daemon.api_key,
                    client,
                    is_remote: false,
                    route_spec,
                });
            }

            if let Some(mut daemon) = daemon {
                if auto_start && daemon.phase.is_starting() && is_pid_alive(daemon.pid) {
                    daemon = wait_for_daemon(state_paths, &daemon, None, true)
                        .await?
                        .daemon;
                }
                let key = resolve_client_api_key(
                    explicit_api_key.as_deref(),
                    Some(&daemon),
                    daemon.listen,
                );
                let client = GatewayClient::new(daemon.listen, key.clone());
                if is_pid_alive(daemon.pid) && client.check_health(Duration::from_millis(800)).await
                {
                    return Ok(ActiveGatewayTarget {
                        dashboard_url: format!("{}/", daemon.dashboard_base_url()),
                        default_model: if daemon.default_model.is_empty() {
                            "gemini-4-carbon-high".to_owned()
                        } else {
                            daemon.default_model
                        },
                        api_key: key,
                        client,
                        is_remote: false,
                        route_spec,
                    });
                }
            }

            let default_serve = ServeArgs::default();
            let fallback_key = normalize_optional_api_key(explicit_api_key.as_deref())
                .or_else(|| default_serve.api_key.clone());
            let fallback_client = GatewayClient::new(default_serve.listen, fallback_key.clone());
            if fallback_client
                .check_health(Duration::from_millis(500))
                .await
            {
                return Ok(ActiveGatewayTarget {
                    dashboard_url: format!("{}/", fallback_client.base_url()),
                    default_model: preferred_model
                        .unwrap_or(&default_serve.default_model)
                        .to_owned(),
                    api_key: fallback_key,
                    client: fallback_client,
                    is_remote: false,
                    route_spec,
                });
            }

            if !auto_start {
                return Err(CliError::GatewayUnreachable {
                    url: format!("{}/healthz", fallback_client.base_url()),
                    source: GatewayTransportError::NotRunning,
                });
            }

            let mut serve = default_serve;
            if let Some(key) = explicit_api_key {
                serve.api_key = Some(key);
            }
            if let Some(m) = preferred_model.filter(|s| !s.trim().is_empty()) {
                serve.default_model = m.to_owned();
            }
            let daemon =
                start_daemon_with_options(state_paths, None, serve, false, allow_missing_agy)
                    .await?
                    .daemon;
            let client = GatewayClient::new(daemon.listen, daemon.api_key.clone());
            Ok(ActiveGatewayTarget {
                dashboard_url: format!("{}/", daemon.dashboard_base_url()),
                default_model: daemon.default_model,
                api_key: daemon.api_key,
                client,
                is_remote: false,
                route_spec,
            })
        }
    }
}
