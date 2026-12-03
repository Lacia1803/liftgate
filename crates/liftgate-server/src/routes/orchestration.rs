use liftgate_types::{
    config::ModelId,
    provider::ProviderId,
    route::{RouteConfig, RouteId},
};

use super::*;

#[derive(Deserialize)]
struct RemoveRoutePayload {
    route_id: String,
}

#[derive(Deserialize)]
struct SetRouteEnabledPayload {
    route_id: String,
    enabled: bool,
}

#[derive(Deserialize)]
struct ClearRouteCooldownPayload {
    provider_id: String,
    #[serde(default)]
    model: Option<String>,
}

fn invalid_route_id_response() -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "error": {
                "type": "invalid_request_error",
                "code": "invalid_route_id",
                "message": "invalid route_id",
            }
        })),
    )
        .into_response()
}

fn invalid_model_id_response() -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "error": {
                "type": "invalid_request_error",
                "code": "invalid_model_id",
                "message": "invalid model",
            }
        })),
    )
        .into_response()
}

pub(super) async fn handle_get_routes<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
) -> Response {
    if let Err(err) = check_auth(&headers, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }
    let registry = state.telemetry.provider_registry();
    Json(json!({
        "routes": registry.routes(),
        "cooldowns": registry.active_route_cooldowns(),
        "recent_fallbacks": registry.recent_route_fallbacks(),
    }))
    .into_response()
}

pub(super) async fn handle_get_route_detail<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    Path(route_id): Path<String>,
) -> Response {
    if let Err(err) = check_auth(&headers, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }
    let Ok(id) = RouteId::try_new(&route_id) else {
        return invalid_route_id_response();
    };
    let registry = state.telemetry.provider_registry();
    let Some(route) = registry.route(&id) else {
        return GatewayError::NotFound {
            resource: format!("route:{id}"),
        }
        .into_openai_response();
    };
    let cooldowns: Vec<_> = registry
        .active_route_cooldowns()
        .into_iter()
        .filter(|cd| {
            route
                .members
                .iter()
                .any(|m| m.provider == cd.provider && (cd.model.is_none() || m.model == cd.model))
        })
        .collect();
    let recent_fallbacks: Vec<_> = registry
        .recent_route_fallbacks()
        .into_iter()
        .filter(|ev| ev.route_id == id)
        .collect();
    Json(json!({
        "route": route,
        "cooldowns": cooldowns,
        "recent_fallbacks": recent_fallbacks,
    }))
    .into_response()
}

pub(super) async fn handle_upsert_route<B: AcpBackend>(
    State(state): State<AppState<B>>,
    http_req: Request,
) -> Response {
    if !dashboard_origin_ok(http_req.headers(), state.config.api_key.is_some()) {
        return forbidden_origin_response();
    }
    let route: RouteConfig = match read_authenticated_json_body(&state, http_req).await {
        Ok(r) => r,
        Err(err) => return err.into_openai_response(),
    };
    match state
        .telemetry
        .provider_registry()
        .upsert_route(route.clone())
    {
        Ok(()) => {
            state.telemetry.notify_change();
            Json(json!({ "ok": true, "route": route })).into_response()
        }
        Err(err) => registry_error_response(err),
    }
}

pub(super) async fn handle_remove_route<B: AcpBackend>(
    State(state): State<AppState<B>>,
    http_req: Request,
) -> Response {
    if !dashboard_origin_ok(http_req.headers(), state.config.api_key.is_some()) {
        return forbidden_origin_response();
    }
    let payload: RemoveRoutePayload = match read_authenticated_json_body(&state, http_req).await {
        Ok(p) => p,
        Err(err) => return err.into_openai_response(),
    };
    let Ok(id) = RouteId::try_new(&payload.route_id) else {
        return invalid_route_id_response();
    };
    match state.telemetry.provider_registry().remove_route(&id) {
        Ok(removed) => {
            state.telemetry.notify_change();
            Json(json!({ "ok": true, "removed": removed })).into_response()
        }
        Err(err) => registry_error_response(err),
    }
}

pub(super) async fn handle_set_route_enabled<B: AcpBackend>(
    State(state): State<AppState<B>>,
    http_req: Request,
) -> Response {
    if !dashboard_origin_ok(http_req.headers(), state.config.api_key.is_some()) {
        return forbidden_origin_response();
    }
    let payload: SetRouteEnabledPayload = match read_authenticated_json_body(&state, http_req).await
    {
        Ok(p) => p,
        Err(err) => return err.into_openai_response(),
    };
    let Ok(id) = RouteId::try_new(&payload.route_id) else {
        return invalid_route_id_response();
    };
    match state
        .telemetry
        .provider_registry()
        .set_route_enabled(&id, payload.enabled)
    {
        Ok(()) => {
            state.telemetry.notify_change();
            Json(json!({
                "ok": true,
                "route_id": id.as_str(),
                "enabled": payload.enabled,
            }))
            .into_response()
        }
        Err(err) => registry_error_response(err),
    }
}

pub(super) async fn handle_clear_route_cooldown<B: AcpBackend>(
    State(state): State<AppState<B>>,
    http_req: Request,
) -> Response {
    if !dashboard_origin_ok(http_req.headers(), state.config.api_key.is_some()) {
        return forbidden_origin_response();
    }
    let payload: ClearRouteCooldownPayload =
        match read_authenticated_json_body(&state, http_req).await {
            Ok(p) => p,
            Err(err) => return err.into_openai_response(),
        };
    let Ok(provider_id) = ProviderId::try_new(&payload.provider_id) else {
        return invalid_provider_id_response();
    };
    let model = match payload.model.as_deref().map(str::trim) {
        Some(raw) if !raw.is_empty() => match ModelId::try_new(raw) {
            Ok(m) => Some(m),
            Err(_) => return invalid_model_id_response(),
        },
        _ => None,
    };
    state
        .telemetry
        .provider_registry()
        .clear_route_cooldown(&provider_id, model.as_ref());
    state.telemetry.notify_change();
    Json(json!({ "ok": true })).into_response()
}
