use super::*;

pub(super) async fn handle_admin_shutdown<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
) -> Response {
    let Some(handle) = &state.admin_shutdown else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let provided = headers
        .get(ADMIN_SHUTDOWN_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or_default();
    if !handle.verify_and_trigger(provided) {
        return GatewayError::Unauthorized.into_openai_response();
    }
    state.telemetry.signal_shutdown();
    Json(json!({ "status": "shutting_down" })).into_response()
}

pub(super) async fn handle_ui_static<B: AcpBackend>(
    State(state): State<AppState<B>>,
    method: Method,
    uri: Uri,
) -> Response {
    if method != Method::GET && method != Method::HEAD {
        return StatusCode::NOT_FOUND.into_response();
    }

    let req_path = uri.path().trim_start_matches('/');
    let is_api_prefix = req_path.starts_with("v1/")
        || req_path == "v1"
        || req_path.starts_with("api/")
        || req_path == "api"
        || req_path.starts_with("claude-desktop/")
        || req_path == "claude-desktop";

    let (relative, relative_slash) = if req_path.is_empty() {
        (PathBuf::from("index.html"), "index.html".to_owned())
    } else {
        let candidate = StdPath::new(req_path);
        let mut clean = PathBuf::new();
        let mut slash_parts: Vec<&str> = Vec::new();
        for comp in candidate.components() {
            match comp {
                Component::Normal(part) => {
                    let Some(s) = part.to_str() else {
                        return StatusCode::BAD_REQUEST.into_response();
                    };
                    clean.push(part);
                    slash_parts.push(s);
                }
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return StatusCode::BAD_REQUEST.into_response();
                }
            }
        }
        if slash_parts.is_empty() {
            (PathBuf::from("index.html"), "index.html".to_owned())
        } else {
            (clean, slash_parts.join("/"))
        }
    };

    if let Some(base_dir) = &state.ui_dist_dir {
        let full_path = base_dir.join(&relative);
        let target_file = if tokio::fs::metadata(&full_path)
            .await
            .is_ok_and(|m| m.is_file())
        {
            full_path
        } else if !is_api_prefix {
            base_dir.join("index.html")
        } else {
            return StatusCode::NOT_FOUND.into_response();
        };

        let Ok(bytes) = tokio::fs::read(&target_file).await else {
            return StatusCode::NOT_FOUND.into_response();
        };

        return ui_file(guess_mime_type(&target_file), Bytes::from(bytes));
    }

    if !state.embedded_ui.is_empty() {
        let found = state
            .embedded_ui
            .iter()
            .find(|(path, _)| *path == relative_slash)
            .or_else(|| {
                (!is_api_prefix).then(|| {
                    state
                        .embedded_ui
                        .iter()
                        .find(|(path, _)| *path == "index.html")
                })?
            });
        if let Some((matched_path, bytes)) = found {
            return ui_file(
                guess_mime_type(StdPath::new(matched_path)),
                Bytes::from_static(bytes),
            );
        }
        return StatusCode::NOT_FOUND.into_response();
    }

    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "error": {
                "message": "UI static bundle not built yet. Run `bun run dev` inside `web/` for development or `bun run build` inside `web/` to serve the dashboard here.",
                "type": "not_found"
            }
        })),
    )
        .into_response()
}

fn guess_mime_type(path: &StdPath) -> &'static str {
    match path.extension().and_then(|e| e.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json" | "map") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        _ => "application/octet-stream",
    }
}

/// A dashboard file. Only the dashboard's own origin may frame it: a framed dashboard would
/// make its (legitimate) requests on behalf of the framing page, starting quota CLIs or
/// clicking provider changes.
fn ui_file(mime: &'static str, body: Bytes) -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, mime),
            (header::CONTENT_SECURITY_POLICY, "frame-ancestors 'self'"),
            (header::X_FRAME_OPTIONS, "SAMEORIGIN"),
        ],
        body,
    )
        .into_response()
}

pub(super) const LAUNCHERS_PATH: &str = "/api/telemetry/launchers";

/// Path of the plan-quota endpoint.
pub(super) const QUOTA_PATH: &str = "/api/telemetry/quota";

/// Every response on the quota, launcher and scheduler paths (answers, refusals, `405`s and CORS preflights alike) is
/// `Cache-Control: no-store`: account data and the guards' verdicts must never come from an
/// HTTP cache. Outermost, so nothing answers around it.
pub(super) async fn no_store_for_private_dashboard_reads(req: Request, next: Next) -> Response {
    let private = matches!(
        req.uri().path(),
        QUOTA_PATH | LAUNCHERS_PATH | SCHEDULER_PATH
    );
    let mut resp = next.run(req).await;
    if private {
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    resp
}

pub(super) async fn cors_middleware(req: Request, next: Next) -> Response {
    let requested_headers = req
        .headers()
        .get(header::ACCESS_CONTROL_REQUEST_HEADERS)
        .cloned();
    if req.method() == Method::OPTIONS {
        let mut preflight = StatusCode::NO_CONTENT.into_response();
        append_cors_headers(preflight.headers_mut(), requested_headers);
        return preflight;
    }
    let mut resp = next.run(req).await;
    append_cors_headers(resp.headers_mut(), requested_headers);
    resp
}

fn append_cors_headers(headers: &mut HeaderMap, requested_headers: Option<HeaderValue>) {
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, DELETE, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        requested_headers.unwrap_or_else(|| {
            HeaderValue::from_static(
                "Content-Type, Authorization, X-Api-Key, X-Liftgate-Provider, X-Liftgate-Optimization, Anthropic-Version, Anthropic-Beta, Anthropic-Dangerous-Direct-Browser-Access, Accept, Cache-Control",
            )
        }),
    );
}
pub(super) const SCHEDULER_PATH: &str = "/api/telemetry/scheduler";
