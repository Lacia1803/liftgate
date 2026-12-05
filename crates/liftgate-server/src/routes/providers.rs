use super::*;

#[derive(Deserialize)]
struct SetActiveProviderPayload {
    pub(super) provider_id: String,
}

#[derive(Deserialize)]
struct TestProviderPayload {
    pub(super) provider_id: String,
}

#[derive(Deserialize)]
struct SetOptimizationPayload {
    #[serde(default)]
    pub(super) mode: Option<String>,
    #[serde(default)]
    pub(super) policy: Option<liftgate_types::provider::OptimizationPolicy>,
}

pub(super) async fn handle_get_providers<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(err) = check_auth_with_query(&headers, &uri, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }
    Json(state.telemetry.provider_registry().snapshot()).into_response()
}

pub(super) async fn handle_set_active_provider<B: AcpBackend>(
    State(state): State<AppState<B>>,
    http_req: Request,
) -> Response {
    if !dashboard_origin_ok(http_req.headers(), state.config.api_key.is_some()) {
        return forbidden_origin_response();
    }
    let payload: SetActiveProviderPayload =
        match read_authenticated_json_body(&state, http_req).await {
            Ok(p) => p,
            Err(err) => return err.into_openai_response(),
        };
    let Ok(id) = liftgate_types::provider::ProviderId::try_new(&payload.provider_id) else {
        return invalid_provider_id_response();
    };
    let chosen = id.clone();
    let registry = state.telemetry.provider_registry();
    if let Err(response) =
        write_off_workers(registry, move |r| r.set_active_provider(&chosen)).await
    {
        return response;
    }
    state.telemetry.notify_change();
    Json(json!({ "ok": true, "active_provider": id.as_str() })).into_response()
}

pub(super) async fn handle_set_optimization_policy<B: AcpBackend>(
    State(state): State<AppState<B>>,
    http_req: Request,
) -> Response {
    if !dashboard_origin_ok(http_req.headers(), state.config.api_key.is_some()) {
        return forbidden_origin_response();
    }
    let payload: SetOptimizationPayload = match read_authenticated_json_body(&state, http_req).await
    {
        Ok(p) => p,
        Err(err) => return err.into_openai_response(),
    };
    let next_policy = if let Some(pol) = payload.policy {
        pol
    } else if let Some(ref slug) = payload.mode
        && let Some(pol) = liftgate_types::provider::OptimizationPolicy::from_slug(slug)
    {
        pol
    } else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": { "message": "expected `mode` (`optimized` | `passthrough`) or `policy`" } })),
        )
            .into_response();
    };
    let mode = next_policy.mode();
    let policy = next_policy.clone();
    let registry = state.telemetry.provider_registry();
    if let Err(response) =
        write_off_workers(registry, move |r| r.set_optimization_policy(policy)).await
    {
        return response;
    }
    state.telemetry.notify_change();
    Json(json!({
        "ok": true,
        "optimization_mode": mode,
        "optimization_policy": next_policy,
    }))
    .into_response()
}

pub(super) async fn handle_test_provider<B: AcpBackend>(
    State(state): State<AppState<B>>,
    http_req: Request,
) -> Response {
    let payload: TestProviderPayload = match read_authenticated_json_body(&state, http_req).await {
        Ok(p) => p,
        Err(err) => return err.into_openai_response(),
    };
    let Ok(id) = liftgate_types::provider::ProviderId::try_new(&payload.provider_id) else {
        return invalid_provider_id_response();
    };
    let registry = state.telemetry.provider_registry();
    let probe_res = if let Some(profile) = registry.profile(&id)
        && profile.driver == ProviderDriverKind::AgyAcp
    {
        match state.resolve_agy_backend(&profile).await {
            Ok(agy_backend) => registry.probe_provider(&id, agy_backend.as_ref()).await,
            Err(err) => {
                tracing::warn!(provider = %id, error = ?err, "failed to start agy instance for probe");
                return (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({
                        "ok": false,
                        "provider_id": id.as_str(),
                        "kind": "spawn_failed",
                        "error": liftgate_types::error::format_error_chain(&err),
                    })),
                )
                    .into_response();
            }
        }
    } else {
        registry.probe_provider(&id, state.backend.as_ref()).await
    };
    match probe_res {
        Ok(report) => Json(report).into_response(),
        Err(err) => {
            tracing::warn!(provider = %id, error = ?err, "provider connectivity probe failed");
            (
                StatusCode::BAD_GATEWAY,
                Json(json!({
                    "ok": false,
                    "provider_id": id.as_str(),
                    "kind": err.kind(),
                    "error": liftgate_types::error::format_error_chain(&err),
                })),
            )
                .into_response()
        }
    }
}

pub(super) async fn handle_reload_providers<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
) -> Response {
    if let Err(err) = check_auth(&headers, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }
    let prev_agy_rev = builtin_agy_revision(&state.telemetry.provider_registry());
    match state.telemetry.provider_registry().reload_from_disk() {
        Ok(reloaded) => {
            let registry = state.telemetry.provider_registry();
            let profiles = registry.profiles_with_effective_proxy();
            evict_stale_provider_runtimes(&state, &registry, &profiles);
            if builtin_agy_revision(&registry) != prev_agy_rev {
                state.pool.evict_provider_sessions(
                    liftgate_types::provider::ProviderId::AGY,
                    &*state.backend,
                );
            }
            registry.evict_all_stateful_providers();
            registry.forget_removed_quota(&profiles);
            tokio::spawn(async move { registry.refresh_http_catalogs(None).await });
            state.telemetry.notify_change();
            Json(json!({ "ok": true, "reloaded": reloaded })).into_response()
        }
        Err(err) => registry_error_response(err),
    }
}

/// Browser requests to provider endpoints (state changes, and quota reads that start provider
/// CLIs) must come from the dashboard: loopback pages may talk to a loopback gateway on any port
/// (the dashboard can run on its own `--ui-listen` port or the Vite dev server), other pages
/// only to their own authority. Without a gateway API key the host must also be loopback or an
/// IP literal, which defeats DNS rebinding. Browsers omit `Origin` on same-origin `GET`s,
/// navigations and no-CORS subresources; then `Sec-Fetch-Site` tells them apart, `cross-site`
/// is rejected and the host rule still applies. Clients that send neither header (`curl`,
/// `lg`) are not browsers and pass.
pub(super) fn dashboard_origin_ok(headers: &HeaderMap, api_key_configured: bool) -> bool {
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let host = header("host").unwrap_or_default();
    let host_name = authority_host(host);
    let host_trusted = api_key_configured || rebinding_safe_host(host);
    let Some(origin) = header("origin") else {
        return match header("sec-fetch-site") {
            None => true,
            Some(site) if site.eq_ignore_ascii_case("cross-site") => false,
            Some(_) => host_trusted,
        };
    };
    let (scheme, origin_authority) = origin.split_once("://").unwrap_or(("", ""));
    // Loopback pages may use a loopback gateway on any port and scheme.
    if is_loopback_host(&authority_host(origin_authority)) && is_loopback_host(&host_name) {
        return true;
    }
    if !origin_authority.eq_ignore_ascii_case(host) {
        return false;
    }
    if api_key_configured {
        return true;
    }
    // Keyless, only the gateway's own origin is the dashboard. The gateway serves plain HTTP,
    // and an explicit port pins the listener: without one, `http://ip` (port 80) and
    // `https://ip` (port 443, a TLS proxy in front) share an authority but are two origins.
    scheme.eq_ignore_ascii_case("http") && has_explicit_port(host) && host_trusted
}

/// Whether `authority` (`host:port`, `[v6]:port`) names its port.
fn has_explicit_port(authority: &str) -> bool {
    authority.rsplit_once(':').is_some_and(|(host, port)| {
        !port.is_empty()
            && port.bytes().all(|b| b.is_ascii_digit())
            && (!host.starts_with('[') || host.ends_with(']'))
    })
}

/// The lowercase host of an `authority` (`host[:port]`, IPv6 without brackets).
pub(super) fn authority_host(authority: &str) -> String {
    let without_port = match authority.rsplit_once(':') {
        Some((h, port)) if port.bytes().all(|b| b.is_ascii_digit()) => h,
        _ => authority,
    };
    without_port.trim_matches(['[', ']']).to_ascii_lowercase()
}

pub(super) fn is_loopback_host(host: &str) -> bool {
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// A loopback or IP-literal `authority`: a page served under another name cannot rebind to it.
pub(super) fn rebinding_safe_host(authority: &str) -> bool {
    let host = authority_host(authority);
    is_loopback_host(&host) || host.parse::<std::net::IpAddr>().is_ok()
}

pub(super) fn forbidden_origin_response() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({ "error": { "type": "permission_error", "code": "cross_origin_rejected", "message": "this request must come from the dashboard origin" } })),
    )
        .into_response()
}

#[derive(Deserialize)]
struct UpsertProviderPayload {
    pub(super) profile: liftgate_types::provider::ProviderProfileConfig,
    /// `None` keeps the stored key, `""` removes it, anything else stores it (write-only).
    #[serde(default)]
    pub(super) api_key: Option<String>,
    /// Reject when a provider with this id already exists.
    #[serde(default)]
    create: bool,
}

#[derive(Deserialize)]
struct SetProviderEnabledPayload {
    pub(super) provider_id: String,
    pub(super) enabled: bool,
}

pub(super) async fn handle_get_provider_templates<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(err) = check_auth_with_query(&headers, &uri, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }
    let registry = state.telemetry.provider_registry();
    match tokio::task::spawn_blocking(move || {
        liftgate_types::provider::ProviderDriverKind::ALL
            .iter()
            .map(|driver| {
                let suggested_id = registry.fresh_instance_id(*driver)?;
                let suggested_display_name = driver.default_instance_display_name(&suggested_id);
                let default_data_dir = registry
                    .default_instance_data_dir(*driver, &suggested_id)
                    .map(|p| p.display().to_string());
                let mut profile = liftgate_types::provider::ProviderProfileConfig::builtin(
                    suggested_id.clone(),
                    *driver,
                );
                profile.display_name = suggested_display_name.clone();
                Ok(json!({
                    "driver": driver,
                    "display_name": driver.display_name(),
                    "family": driver.family(),
                    "suggested_id": suggested_id.as_str(),
                    "suggested_display_name": suggested_display_name,
                    "default_data_dir": default_data_dir,
                    "uses_isolated_state_dir": driver.uses_isolated_state_dir(),
                    "profile": profile,
                }))
            })
            .collect::<Result<Vec<_>, liftgate_provider_registry::ProviderRegistryError>>()
    })
    .await
    {
        Ok(Ok(templates)) => Json(json!({ "templates": templates })).into_response(),
        Ok(Err(err)) => registry_error_response(err),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

pub(super) async fn handle_get_provider_detail<B: AcpBackend>(
    State(state): State<AppState<B>>,
    Path(provider_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(err) = check_auth_with_query(&headers, &uri, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }
    let Ok(id) = liftgate_types::provider::ProviderId::try_new(&provider_id) else {
        return invalid_provider_id_response();
    };
    let registry = state.telemetry.provider_registry();
    let Some(profile) = registry.profile(&id) else {
        return GatewayError::NotFound {
            resource: format!("provider:{id}"),
        }
        .into_openai_response();
    };
    let resolved_data_dir = registry.resolved_data_dir(&profile);
    Json(json!({
        "profile": profile,
        "builtin": liftgate_types::provider::ProviderId::is_builtin_id_or_alias(id.as_str()),
        "has_stored_key": registry.has_stored_key(&id),
        "status": registry.readiness(&id),
        "resolved_data_dir": resolved_data_dir.as_ref().map(|p| p.display().to_string()),
        "isolated_state": resolved_data_dir.is_some(),
        "catalog": registry.catalog_for(&id).unwrap_or_default(),
        "default_catalog": registry.default_catalog_for(&id).unwrap_or_default(),
    }))
    .into_response()
}

pub(super) async fn handle_upsert_provider<B: AcpBackend>(
    State(state): State<AppState<B>>,
    http_req: Request,
) -> Response {
    if !dashboard_origin_ok(http_req.headers(), state.config.api_key.is_some()) {
        return forbidden_origin_response();
    }
    let payload: UpsertProviderPayload = match read_authenticated_json_body(&state, http_req).await
    {
        Ok(p) => p,
        Err(err) => return err.into_openai_response(),
    };
    let registry = state.telemetry.provider_registry();
    let id = payload.profile.id.clone();
    let prev_agy_rev = (id == liftgate_types::provider::ProviderId::agy())
        .then(|| builtin_agy_revision(&registry))
        .flatten();
    let writer = registry.clone();
    let written = tokio::task::spawn_blocking(move || {
        if payload.create {
            writer.create_provider(payload.profile, payload.api_key)
        } else {
            writer
                .upsert_provider(payload.profile, payload.api_key)
                .map(|()| true)
        }
    })
    .await;
    match written {
        Ok(Ok(true)) => {}
        Ok(Ok(false)) => {
            let message = format!("provider ID `{id}` is already in use or has retained state");
            let error = json!({ "type": "invalid_request_error", "code": "provider_exists", "message": message });
            return (StatusCode::CONFLICT, Json(json!({ "error": error }))).into_response();
        }
        Ok(Err(err)) => return registry_error_response(err),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
    let profiles = registry.profiles_with_effective_proxy();
    evict_stale_provider_runtimes(&state, &registry, &profiles);
    registry.evict_stateful_provider(id.as_str());
    if id == liftgate_types::provider::ProviderId::agy()
        && builtin_agy_revision(&registry) != prev_agy_rev
    {
        state
            .pool
            .evict_provider_sessions(id.as_str(), &*state.backend);
    }
    let refresh = state.telemetry.provider_registry();
    let refresh_id = id.clone();
    tokio::spawn(async move { refresh.refresh_http_catalogs(Some(&refresh_id)).await });
    state.telemetry.notify_change();
    Json(json!({ "ok": true, "provider_id": id.as_str(), "status": registry.readiness(&id) }))
        .into_response()
}

pub(super) async fn handle_remove_provider<B: AcpBackend>(
    State(state): State<AppState<B>>,
    http_req: Request,
) -> Response {
    if !dashboard_origin_ok(http_req.headers(), state.config.api_key.is_some()) {
        return forbidden_origin_response();
    }
    let payload: TestProviderPayload = match read_authenticated_json_body(&state, http_req).await {
        Ok(p) => p,
        Err(err) => return err.into_openai_response(),
    };
    let Ok(id) = liftgate_types::provider::ProviderId::try_new(&payload.provider_id) else {
        return invalid_provider_id_response();
    };
    let registry = state.telemetry.provider_registry();
    let target = id.clone();
    match write_off_workers(std::sync::Arc::clone(&registry), move |r| {
        r.remove_provider(&target)
    })
    .await
    {
        Ok(removed) => {
            registry.set_discovered_models(&id, Vec::new());
            let profiles = registry.profiles_with_effective_proxy();
            evict_stale_provider_runtimes(&state, &registry, &profiles);
            if let Some(evicted) = state.agy_backends.evict(id.as_str()) {
                state.pool.evict_provider_sessions(id.as_str(), &*evicted);
                tokio::spawn(async move {
                    evicted.shutdown().await;
                });
            } else {
                state
                    .pool
                    .evict_provider_sessions(id.as_str(), &*state.backend);
            }
            registry.evict_stateful_provider(id.as_str());
            registry.forget_removed_quota(&profiles);
            state.telemetry.notify_change();
            Json(json!({
                "ok": true,
                "removed": removed,
                "reset": liftgate_types::provider::ProviderId::is_builtin_id_or_alias(id.as_str()),
                "active_provider": registry.active_provider().as_str(),
            }))
            .into_response()
        }
        Err(response) => response,
    }
}

pub(super) async fn handle_set_provider_enabled<B: AcpBackend>(
    State(state): State<AppState<B>>,
    http_req: Request,
) -> Response {
    if !dashboard_origin_ok(http_req.headers(), state.config.api_key.is_some()) {
        return forbidden_origin_response();
    }
    let payload: SetProviderEnabledPayload =
        match read_authenticated_json_body(&state, http_req).await {
            Ok(p) => p,
            Err(err) => return err.into_openai_response(),
        };
    let Ok(id) = liftgate_types::provider::ProviderId::try_new(&payload.provider_id) else {
        return invalid_provider_id_response();
    };
    let (target, enabled) = (id.clone(), payload.enabled);
    let registry = state.telemetry.provider_registry();
    match write_off_workers(registry, move |r| r.set_provider_enabled(&target, enabled)).await {
        Ok(()) => {
            state.telemetry.notify_change();
            Json(json!({ "ok": true, "provider_id": id.as_str(), "enabled": payload.enabled }))
                .into_response()
        }
        Err(response) => response,
    }
}

pub(super) fn invalid_provider_id_response() -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": { "type": "invalid_request_error", "code": "invalid_provider_id", "message": "invalid provider_id" } })),
    )
        .into_response()
}

/// Runs a registry write on the blocking pool: it re-reads and fsyncs the state files.
#[expect(
    clippy::result_large_err,
    reason = "the error is the finished HTTP response, returned unchanged"
)]
async fn write_off_workers<R, T>(
    registry: std::sync::Arc<R>,
    write: impl FnOnce(&R) -> Result<T, liftgate_provider_registry::ProviderRegistryError>
    + Send
    + 'static,
) -> Result<T, Response>
where
    R: Send + Sync + 'static,
    T: Send + 'static,
{
    match tokio::task::spawn_blocking(move || write(&registry)).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(err)) => Err(registry_error_response(err)),
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR.into_response()),
    }
}

/// Maps a registry failure to a stable JSON error envelope; the cause chain goes to the log.
pub(super) fn registry_error_response(
    err: liftgate_provider_registry::ProviderRegistryError,
) -> Response {
    tracing::warn!(error = ?err, "provider registry update failed");
    GatewayError::from(err).into_openai_response()
}

fn builtin_agy_revision(
    registry: &crate::provider_runtime::ProviderRuntimeRegistry,
) -> Option<String> {
    let agy_id = liftgate_types::provider::ProviderId::agy();
    let profile = registry.profile(&agy_id)?;
    let proxy = registry.effective_proxy_for(&profile);
    Some(liftgate_provider_registry::launch_revision(
        &profile,
        proxy.as_ref(),
    ))
}

fn evict_stale_provider_runtimes<B: AcpBackend>(
    state: &AppState<B>,
    registry: &crate::provider_runtime::ProviderRuntimeRegistry,
    profiles: &[(
        ProviderProfileConfig,
        Option<liftgate_types::config::ProxyUrl>,
    )],
) {
    let live_revisions: HashMap<String, String> = profiles
        .iter()
        .map(|(profile, proxy)| {
            (
                profile.id.as_str().to_owned(),
                liftgate_provider_registry::launch_revision(profile, proxy.as_ref()),
            )
        })
        .collect();
    for (stale_id, stale_backend) in state.agy_backends.retain_matching(&live_revisions) {
        state
            .pool
            .evict_provider_sessions(&stale_id, &*stale_backend);
        registry.evict_stateful_provider(&stale_id);
        tokio::spawn(async move {
            stale_backend.shutdown().await;
        });
    }
}
