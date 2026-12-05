//! Dashboard actions scoped to a driver or a single managed native login.
use super::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddDriverInstance {
    driver: ProviderDriverKind,
}

pub(super) async fn handle_add_driver_instance<B: AcpBackend>(
    State(state): State<AppState<B>>,
    req: Request,
) -> Response {
    if !dashboard_origin_ok(req.headers(), state.config.api_key.is_some()) {
        return forbidden_origin_response();
    }
    let payload: AddDriverInstance = match read_authenticated_json_body(&state, req).await {
        Ok(p) => p,
        Err(e) => return e.into_openai_response(),
    };
    let registry = state.telemetry.provider_registry();
    match tokio::task::spawn_blocking(move || registry.add_driver_instance(payload.driver)).await {
        Ok(Ok(id)) => {
            state.telemetry.notify_change();
            (StatusCode::CREATED, Json(json!({"provider_id": id}))).into_response()
        }
        Ok(Err(e)) => GatewayError::from(e).into_openai_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

type LoginLauncher =
    dyn Fn(Option<PathBuf>, Option<liftgate_types::config::ProxyUrl>) -> bool + Send + Sync;

/// Installation-owned launcher. The HTTP request supplies only an instance identifier.
#[derive(Clone)]
pub struct DashboardLogin {
    launch: Arc<LoginLauncher>,
    gate: Arc<std::sync::Mutex<Option<std::time::Instant>>>,
}
impl DashboardLogin {
    /// Installs a launcher with a gateway-owned executable and working directory.
    pub fn install(
        router: Router,
        launch: impl Fn(Option<PathBuf>, Option<liftgate_types::config::ProxyUrl>) -> bool
        + Send
        + Sync
        + 'static,
    ) -> Router {
        router.layer(axum::Extension(Self {
            launch: Arc::new(launch),
            gate: Arc::default(),
        }))
    }
}

fn local_login_origin(headers: &HeaderMap) -> bool {
    let get = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let Some(host) = get("host") else {
        return false;
    };
    host.parse::<axum::http::uri::Authority>().is_ok()
        && is_loopback_host(&authority_host(host))
        && get("x-liftgate-client") == Some("dashboard")
        && get("origin")
            .and_then(|s| s.strip_prefix("http://"))
            .is_some_and(|a| a.eq_ignore_ascii_case(host))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Login {
    provider_id: String,
}

pub(super) async fn handle_native_login<B: AcpBackend>(
    State(state): State<AppState<B>>,
    local: Option<axum::Extension<LocalDashboard>>,
    login: Option<axum::Extension<DashboardLogin>>,
    req: Request,
) -> Response {
    if !local_login_origin(req.headers()) {
        return forbidden_origin_response();
    }
    // The page is the dashboard's own, but only a loopback listener opens a terminal.
    let loopback = local.is_some_and(|axum::Extension(LocalDashboard(local))| local);
    let payload: Login = match read_authenticated_json_body(&state, req).await {
        Ok(p) => p,
        Err(e) => return e.into_openai_response(),
    };
    let Ok(id) = liftgate_types::provider::ProviderId::try_new(payload.provider_id) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let registry = state.telemetry.provider_registry();
    let Some(profile) = registry.profile(&id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let fallback = || {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(
                json!({"error":{"message":"Run the instance login command on the gateway host."}}),
            ),
        )
            .into_response()
    };
    let Some(axum::Extension(login)) = login.filter(|_| loopback) else {
        return fallback();
    };
    if !liftgate_provider_instances::supports_native_login(&profile) {
        return fallback();
    }
    let dir = registry.resolved_data_dir(&profile);
    if profile.uses_default_isolated_dir() && dir.is_none() {
        return fallback();
    }
    let proxy = registry.effective_proxy_for(&profile);
    {
        let Ok(mut last) = login.gate.lock() else {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        };
        if last.is_some_and(|t| t.elapsed() < Duration::from_secs(5)) {
            return StatusCode::TOO_MANY_REQUESTS.into_response();
        }
        *last = Some(std::time::Instant::now());
    }
    match tokio::task::spawn_blocking(move || (login.launch)(dir, proxy)).await {
        Ok(true) => Json(json!({"opened": true})).into_response(),
        _ => fallback(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_login_rejects_missing_intent_and_non_loopback_origins() {
        let mut headers = HeaderMap::new();
        for (host, origin, expected) in [
            ("example.com:8787", "http://example.com:8787", false),
            ("192.168.1.4:8787", "http://192.168.1.4:8787", false),
            ("127.0.0.1:8787", "https://127.0.0.1:8787", false),
            ("[::1]:8787", "http://[::1]:8787", true),
        ] {
            headers.insert("host", HeaderValue::from_static(host));
            headers.insert("origin", HeaderValue::from_static(origin));
            headers.remove("x-liftgate-client");
            assert!(!local_login_origin(&headers));
            headers.insert("x-liftgate-client", HeaderValue::from_static("dashboard"));
            assert_eq!(local_login_origin(&headers), expected);
            headers.remove("origin");
            assert!(!local_login_origin(&headers));
        }
    }
}
