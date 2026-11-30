use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::convert::Infallible;
use std::path::{Component, Path as StdPath, PathBuf};
use std::sync::{Arc, atomic::Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use liftgate_types::{
    acp::AcpUsage,
    anthropic::{
        ANTHROPIC_THOUGHT_SIGNATURE, AnthropicCountTokensResponse, AnthropicMessagesRequest,
        AnthropicMessagesResponse, AnthropicOutputBlock, AnthropicServerToolUsage, AnthropicUsage,
        AnthropicWebSearchResultItem, estimate_anthropic_tokens,
        extract_anthropic_body_session_keys, normalize_anthropic_request_with_options,
    },
    canonical::{NormalizedTurnRequest, extract_markdown_links, extract_search_query_hint},
    config::{
        CacheHitThresholdBps, ContextCaptureDiskMib, ContextCaptureRecordLimit, LowCacheRecordLimit,
    },
    error::ProtocolError,
    openai::{
        CodexCatalogLimits, CreateResponseRequest, LocalShellAction, ModelCard, ModelChatMetadata,
        ModelListResponse, ModelModalities, OutputMessageContentPart, ReasoningSummaryPart,
        ResponseInlineError, ResponseObject, ResponseOutputItem, ResponseTextFormatConfig,
        ResponsesUsage, WebSearchAction, WebSearchSource, build_codex_model_catalog_with_limits,
        extract_openai_body_session_keys, normalize_responses_request_with_options,
        split_namespaced_tool_name,
    },
    pricing::{MAX_PRICING_KEY_BYTES, ModelPrice},
    provider::{ModelContextLimits, ProviderDriverKind, ProviderModelEntry, ProviderProfileConfig},
    session_key::{INTERNAL_CODEX_LOCAL_SHELL_TOOL, INTERNAL_CODEX_TOOL_SEARCH_TOOL},
    telemetry::{GatewayTelemetrySnapshot, TaskProtocol},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use crate::{
    acp_client::AcpBackend,
    context_capture::{ContextCaptureIoError, ContextCaptureUpdate},
    error::{AcpError, GatewayError, RequestBodyError},
    provider_runtime::{
        compute_conversation_anchor_key, execute_provider_aware_turn_with_affinity,
    },
    session_pool::SessionPool,
    telemetry::{TelemetryHub, unix_timestamp_ms},
    tool_catalog::build_session_tool_catalog,
    turn_runner::{ActiveTurnStream, GatewayRuntimeConfig, TurnEvent, generate_short_nonce},
    usage_ledger::{MAX_SERIES_BOUNDS, PriceUpdate},
    web_fetch::WebFetchOutcome,
};

/// Header name required by `POST /api/admin/shutdown` for managed daemon lifecycle control.
pub const ADMIN_SHUTDOWN_HEADER: &str = "x-liftgate-shutdown-token";

const CONTROL_ROUTE_BODY_LIMIT_BYTES: usize = 256 * 1024;
const INITIAL_BODY_ALLOC_CAP_BYTES: usize = 4 * 1024 * 1024;
const MAX_BODY_READ_TIMEOUT: Duration = Duration::from_secs(60);

/// Compile-time `(relative_slash_path, bytes)` entry for embedded companion web assets.
pub type EmbeddedUiAsset = (&'static str, &'static [u8]);

/// Token-authenticated graceful shutdown trigger exposed to the local `liftgate` CLI.
#[derive(Clone, Debug)]
pub struct AdminShutdownHandle {
    token: Arc<str>,
    trigger: tokio::sync::watch::Sender<bool>,
}

impl AdminShutdownHandle {
    /// Creates a new shutdown handle paired with a `watch::Receiver<bool>` that resolves to `true`
    /// once an authenticated `POST /api/admin/shutdown` request arrives.
    #[must_use]
    pub fn new(token: Arc<str>) -> (Self, tokio::sync::watch::Receiver<bool>) {
        let (trigger, rx) = tokio::sync::watch::channel(false);
        (Self { token, trigger }, rx)
    }

    fn verify_and_trigger(&self, provided: &str) -> bool {
        if self.token.is_empty() || !constant_time_eq(self.token.as_bytes(), provided.as_bytes()) {
            return false;
        }
        let _ = self.trigger.send_replace(true);
        true
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&lhs, &rhs) in a.iter().zip(b.iter()) {
        diff |= lhs ^ rhs;
    }
    diff == 0
}

/// Shared application state parameterized statically over `B: AcpBackend`.
pub struct AppState<B: AcpBackend> {
    pub backend: Arc<B>,
    pub pool: Arc<SessionPool>,
    pub telemetry: Arc<TelemetryHub>,
    pub config: GatewayRuntimeConfig,
    pub ui_dist_dir: Option<PathBuf>,
    pub embedded_ui: &'static [EmbeddedUiAsset],
    pub admin_shutdown: Option<AdminShutdownHandle>,
}

impl<B: AcpBackend> Clone for AppState<B> {
    fn clone(&self) -> Self {
        Self {
            backend: Arc::clone(&self.backend),
            pool: Arc::clone(&self.pool),
            telemetry: Arc::clone(&self.telemetry),
            config: self.config.clone(),
            ui_dist_dir: self.ui_dist_dir.clone(),
            embedded_ui: self.embedded_ui,
            admin_shutdown: self.admin_shutdown.clone(),
        }
    }
}

/// Builds the complete HTTP gateway `Router` exposing OpenAI `/v1/responses`,
/// Anthropic `/v1/messages`, `/v1/models`, `/healthz`, real-time `/api/telemetry/*`,
/// and optional companion web UI static hosting.
pub fn build_router<B: AcpBackend>(state: AppState<B>) -> Router {
    let turn_routes = Router::new()
        .route("/v1/responses", post(handle_create_response::<B>))
        .route("/responses", post(handle_create_response::<B>))
        .route(
            "/p/{provider_spec}/v1/responses",
            post(handle_create_response::<B>),
        )
        .route(
            "/p/{provider_spec}/responses",
            post(handle_create_response::<B>),
        )
        .route("/v1/messages", post(handle_anthropic_messages::<B>))
        .route("/messages", post(handle_anthropic_messages::<B>))
        .route(
            "/p/{provider_spec}/v1/messages",
            post(handle_anthropic_messages::<B>),
        )
        .route(
            "/p/{provider_spec}/messages",
            post(handle_anthropic_messages::<B>),
        )
        .route(
            "/v1/messages/count_tokens",
            post(handle_anthropic_count_tokens::<B>),
        )
        .route(
            "/messages/count_tokens",
            post(handle_anthropic_count_tokens::<B>),
        )
        .route(
            "/p/{provider_spec}/v1/messages/count_tokens",
            post(handle_anthropic_count_tokens::<B>),
        )
        .route(
            "/p/{provider_spec}/messages/count_tokens",
            post(handle_anthropic_count_tokens::<B>),
        )
        .route(
            "/claude-desktop/v1/messages",
            post(handle_anthropic_messages::<B>),
        )
        .route(
            "/claude-desktop/messages",
            post(handle_anthropic_messages::<B>),
        )
        .route(
            "/p/{provider_spec}/claude-desktop/v1/messages",
            post(handle_anthropic_messages::<B>),
        )
        .route(
            "/p/{provider_spec}/claude-desktop/messages",
            post(handle_anthropic_messages::<B>),
        )
        .route(
            "/claude-desktop/v1/messages/count_tokens",
            post(handle_anthropic_count_tokens::<B>),
        )
        .route(
            "/claude-desktop/messages/count_tokens",
            post(handle_anthropic_count_tokens::<B>),
        )
        .route(
            "/p/{provider_spec}/claude-desktop/v1/messages/count_tokens",
            post(handle_anthropic_count_tokens::<B>),
        )
        .route(
            "/p/{provider_spec}/claude-desktop/messages/count_tokens",
            post(handle_anthropic_count_tokens::<B>),
        )
        .layer(DefaultBodyLimit::disable());

    let control_routes = Router::new()
        .route("/healthz", get(handle_healthz))
        .route("/p/{provider_spec}/healthz", get(handle_healthz))
        .route("/v1/models", get(handle_list_models::<B>))
        .route("/models", get(handle_list_models::<B>))
        .route("/p/{provider_spec}/v1/models", get(handle_list_models::<B>))
        .route("/p/{provider_spec}/models", get(handle_list_models::<B>))
        .route("/v1/codex-models", get(handle_codex_model_catalog::<B>))
        .route("/codex-models", get(handle_codex_model_catalog::<B>))
        .route(
            "/p/{provider_spec}/v1/codex-models",
            get(handle_codex_model_catalog::<B>),
        )
        .route(
            "/p/{provider_spec}/codex-models",
            get(handle_codex_model_catalog::<B>),
        )
        .route("/v1/models/{model_id}", get(handle_get_model::<B>))
        .route("/models/{model_id}", get(handle_get_model::<B>))
        .route(
            "/p/{provider_spec}/v1/models/{model_id}",
            get(handle_get_provider_model::<B>),
        )
        .route(
            "/p/{provider_spec}/models/{model_id}",
            get(handle_get_provider_model::<B>),
        )
        .route("/v1/responses/{response_id}", get(handle_get_response::<B>))
        .route("/responses/{response_id}", get(handle_get_response::<B>))
        .route(
            "/p/{provider_spec}/v1/responses/{response_id}",
            get(handle_get_provider_response::<B>),
        )
        .route(
            "/p/{provider_spec}/responses/{response_id}",
            get(handle_get_provider_response::<B>),
        )
        .route(
            "/claude-desktop/v1/models",
            get(handle_claude_desktop_models::<B>),
        )
        .route(
            "/claude-desktop/models",
            get(handle_claude_desktop_models::<B>),
        )
        .route(
            "/p/{provider_spec}/claude-desktop/v1/models",
            get(handle_claude_desktop_models::<B>),
        )
        .route(
            "/p/{provider_spec}/claude-desktop/models",
            get(handle_claude_desktop_models::<B>),
        )
        .route(
            "/claude-desktop/v1/models/{model_id}",
            get(handle_get_model::<B>),
        )
        .route(
            "/claude-desktop/models/{model_id}",
            get(handle_get_model::<B>),
        )
        .route(
            "/p/{provider_spec}/claude-desktop/v1/models/{model_id}",
            get(handle_get_provider_model::<B>),
        )
        .route(
            "/p/{provider_spec}/claude-desktop/models/{model_id}",
            get(handle_get_provider_model::<B>),
        )
        .route(
            "/claude-desktop/api/event_logging/batch",
            post(handle_event_logging_noop),
        )
        .route(
            "/p/{provider_spec}/claude-desktop/api/event_logging/batch",
            post(handle_event_logging_noop),
        )
        .route(
            "/claude-desktop/user/bootstrap",
            get(handle_claude_desktop_bootstrap::<B>),
        )
        .route(
            "/p/{provider_spec}/claude-desktop/user/bootstrap",
            get(handle_claude_desktop_bootstrap::<B>),
        )
        .route("/user/bootstrap", get(handle_claude_desktop_bootstrap::<B>))
        .route(
            "/p/{provider_spec}/user/bootstrap",
            get(handle_claude_desktop_bootstrap::<B>),
        )
        .route("/api/event_logging/batch", post(handle_event_logging_noop))
        .route(
            "/p/{provider_spec}/api/event_logging/batch",
            post(handle_event_logging_noop),
        )
        .route(
            "/api/telemetry/snapshot",
            get(handle_telemetry_snapshot::<B>),
        )
        .route("/api/telemetry/events", get(handle_telemetry_events::<B>))
        .route(
            "/api/telemetry/sessions/{session_id}/close",
            post(handle_close_idle_session::<B>),
        )
        .route(
            "/api/telemetry/vision-offload",
            post(handle_set_vision_offload::<B>),
        )
        .route(
            "/api/telemetry/mcp-tool-bridge",
            post(handle_set_mcp_tool_bridge::<B>),
        )
        .route(
            "/api/telemetry/low-cache-hits",
            get(handle_get_low_cache_hits::<B>),
        )
        .route(
            "/api/telemetry/low-cache-hits/{task_id}",
            get(handle_get_low_cache_hit_detail::<B>),
        )
        .route(
            "/api/telemetry/low-cache-hits/clear",
            post(handle_clear_low_cache_hits::<B>),
        )
        .route(
            "/api/telemetry/cache-config",
            post(handle_set_cache_config::<B>),
        )
        .route("/api/telemetry/tool-calls", get(handle_get_tool_calls::<B>))
        .route(
            "/api/telemetry/tool-calls/{call_id}",
            get(handle_get_tool_call_detail::<B>),
        )
        .route(
            "/api/telemetry/sessions/{session_id}/tool-catalog",
            get(handle_get_session_tool_catalog::<B>),
        )
        .route(
            "/api/telemetry/context-captures",
            get(handle_get_context_captures::<B>),
        )
        .route(
            "/api/telemetry/context-captures/clear",
            post(handle_clear_context_captures::<B>),
        )
        .route(
            "/api/telemetry/context-captures/{task_id}",
            get(handle_get_context_capture_detail::<B>),
        )
        .route(
            "/api/telemetry/context-capture",
            post(handle_set_context_capture::<B>),
        )
        .route("/api/telemetry/usage", get(handle_get_usage::<B>))
        .route(QUOTA_PATH, get(handle_get_quota::<B>))
        .route(
            "/api/telemetry/usage/series",
            get(handle_get_usage_series::<B>),
        )
        .route("/api/telemetry/usage/reset", post(handle_reset_usage::<B>))
        .route(
            "/api/telemetry/pricing",
            get(handle_get_pricing::<B>).post(handle_set_model_price::<B>),
        )
        .route("/api/telemetry/providers", get(handle_get_providers::<B>))
        .route(
            "/api/telemetry/providers/active",
            post(handle_set_active_provider::<B>),
        )
        .route(
            "/api/telemetry/providers/test",
            post(handle_test_provider::<B>),
        )
        .route(
            "/api/telemetry/optimization",
            post(handle_set_optimization_policy::<B>),
        )
        .route(
            "/api/telemetry/provider-templates",
            get(handle_get_provider_templates::<B>),
        )
        .route(
            "/api/telemetry/providers/upsert",
            post(handle_upsert_provider::<B>),
        )
        .route(
            "/api/telemetry/providers/remove",
            post(handle_remove_provider::<B>),
        )
        .route(
            "/api/telemetry/providers/enabled",
            post(handle_set_provider_enabled::<B>),
        )
        .route(
            "/api/telemetry/providers/{provider_id}",
            get(handle_get_provider_detail::<B>),
        )
        .route(
            "/api/admin/providers/reload",
            post(handle_reload_providers::<B>),
        )
        .route("/api/admin/shutdown", post(handle_admin_shutdown::<B>))
        .fallback(handle_ui_static::<B>)
        .layer(DefaultBodyLimit::max(CONTROL_ROUTE_BODY_LIMIT_BYTES));

    control_routes
        .merge(turn_routes)
        .layer(middleware::from_fn(cors_middleware))
        .layer(middleware::from_fn(no_store_for_quota))
        .with_state(state)
}

/// Serves `router` over `listener` with graceful shutdown without exposing `axum`
/// directly to the thin binary crate.
pub async fn serve_router(
    listener: tokio::net::TcpListener,
    router: Router,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown)
        .await
}

async fn handle_healthz() -> impl IntoResponse {
    Json(json!({ "status": "ok" }))
}

async fn handle_event_logging_noop() -> impl IntoResponse {
    Json(json!({ "status": "ok" }))
}

async fn handle_claude_desktop_bootstrap<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
) -> Response {
    if let Err(err) = check_auth(&headers, state.config.api_key.as_deref()) {
        return err.into_anthropic_response();
    }
    Json(json!({
        "builtinBrowserEnabled": true,
    }))
    .into_response()
}

async fn handle_claude_desktop_models<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    const MAX_DESKTOP_MODELS: usize = 200;
    const MAX_DESCRIPTION_CHARS: usize = 100;

    if let Err(err) = check_auth(&headers, state.config.api_key.as_deref()) {
        return err.into_anthropic_response();
    }
    let resolved_prov = match state
        .telemetry
        .provider_registry()
        .resolve_for_request(uri.path(), &headers)
    {
        Ok(r) => r,
        Err(err) => return err.into_anthropic_response(),
    };
    let agy_models = if matches!(
        resolved_prov.profile.driver,
        liftgate_types::provider::ProviderDriverKind::AgyAcp
    ) {
        state.backend.refresh_models_if_empty().await
    } else {
        Vec::new()
    };
    let (default_model_id, available) = state.telemetry.provider_registry().models_for_provider(
        &resolved_prov.profile.id,
        &agy_models,
        &state.config.default_model,
    );
    let default_id = default_model_id.as_str();

    let mut ordered: Vec<(String, String)> = Vec::with_capacity(available.len().max(1));
    if let Some(primary) = available
        .iter()
        .find(|m| m.model_id.eq_ignore_ascii_case(default_id))
    {
        let label = if primary.name.is_empty() {
            primary.model_id.clone()
        } else {
            primary.name.clone()
        };
        ordered.push((primary.model_id.clone(), label));
    } else if available.is_empty() {
        ordered.push((default_id.to_owned(), default_id.to_owned()));
    }

    for m in available {
        if ordered
            .iter()
            .any(|(existing_id, _)| existing_id.eq_ignore_ascii_case(&m.model_id))
        {
            continue;
        }
        let label = if m.name.is_empty() {
            m.model_id.clone()
        } else {
            m.name
        };
        ordered.push((m.model_id, label));
        if ordered.len() >= MAX_DESKTOP_MODELS {
            break;
        }
    }

    let meta = ProviderModelMeta::new(&state, &resolved_prov.profile);
    let data: Vec<Value> = ordered
        .into_iter()
        .map(|(model_id, display_name)| {
            let route_id = liftgate_types::model::encode_claude_desktop_route_id(&model_id);
            // Claude Desktop is a harness: advertise the harness window (1M+ -> 500K).
            let window = meta.limits(&model_id).harness_context_window;
            let supports_extended = window > liftgate_types::model::CLAUDE_DEFAULT_WINDOW;
            let raw_desc = format!(
                "{}k ctx \u{00b7} {} ({model_id})",
                window / 1_000,
                meta.label
            );
            let description: String = raw_desc.chars().take(MAX_DESCRIPTION_CHARS).collect();
            let mut item = json!({
                "type": "model",
                "id": route_id,
                "display_name": display_name,
                "created_at": "2026-01-01T00:00:00Z",
                "description": description,
            });
            if supports_extended && let Some(obj) = item.as_object_mut() {
                obj.insert("supports1m".to_owned(), json!(true));
                obj.insert("prefer1m".to_owned(), json!(true));
            }
            item
        })
        .collect();

    let first_id = data
        .first()
        .and_then(|v| v.get("id"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let last_id = data
        .last()
        .and_then(|v| v.get("id"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    Json(json!({
        "data": data,
        "has_more": false,
        "first_id": first_id,
        "last_id": last_id,
    }))
    .into_response()
}

/// Per-provider model metadata source for `/v1/models`-style listings: the provider's merged
/// catalog (curated + discovered + user overrides) with a curated per-driver fallback.
struct ProviderModelMeta {
    driver: ProviderDriverKind,
    catalog: Vec<ProviderModelEntry>,
    label: String,
}

impl ProviderModelMeta {
    fn new<B: AcpBackend>(state: &AppState<B>, profile: &ProviderProfileConfig) -> Self {
        let catalog = state
            .telemetry
            .provider_registry()
            .catalog_for(&profile.id)
            .unwrap_or_default();
        let label = match profile.driver {
            // Managed Claude settings detect Liftgate options by this marker.
            ProviderDriverKind::AgyAcp => "Antigravity ACP".to_owned(),
            driver if profile.display_name.trim().is_empty() => driver.display_name().to_owned(),
            _ => profile.display_name.trim().to_owned(),
        };
        Self {
            driver: profile.driver,
            catalog,
            label,
        }
    }

    fn limits(&self, model_id: &str) -> ModelContextLimits {
        ModelContextLimits::for_model(model_id, self.driver, &self.catalog)
    }

    const fn owned_by(&self) -> &'static str {
        match self.driver {
            ProviderDriverKind::AgyAcp => "antigravity",
            driver => driver.as_str(),
        }
    }
}

fn build_model_card(
    id: String,
    display_name: String,
    created: u64,
    meta: &ProviderModelMeta,
) -> ModelCard {
    let limits = meta.limits(&id);
    let description = format!(
        "{}k ctx \u{00b7} {} ({id})",
        limits.context_window / 1_000,
        meta.label
    );
    ModelCard {
        id,
        object: "model",
        item_type: "model",
        display_name,
        description,
        created,
        created_at: "2026-01-01T00:00:00Z",
        owned_by: meta.owned_by(),
        context_window: limits.context_window,
        auto_compact_token_limit: limits.auto_compact_token_limit,
        max_input_tokens: limits.context_window,
        max_output_tokens: limits.max_output_tokens,
        harness_context_window: limits.harness_context_window,
        harness_auto_compact_token_limit: limits.harness_auto_compact_token_limit,
        chat: ModelChatMetadata {
            modalities: ModelModalities {
                input: vec!["text", "image"],
                output: vec!["text"],
            },
        },
    }
}

async fn handle_list_models<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(err) = check_auth(&headers, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }
    let resolved_prov = match state
        .telemetry
        .provider_registry()
        .resolve_for_request(uri.path(), &headers)
    {
        Ok(r) => r,
        Err(err) => return err.into_openai_response(),
    };
    let now = unix_timestamp_secs();
    let agy_models = if matches!(
        resolved_prov.profile.driver,
        liftgate_types::provider::ProviderDriverKind::AgyAcp
    ) {
        state.backend.refresh_models_if_empty().await
    } else {
        Vec::new()
    };
    let (default_model_id, models) = state.telemetry.provider_registry().models_for_provider(
        &resolved_prov.profile.id,
        &agy_models,
        &state.config.default_model,
    );
    let meta = ProviderModelMeta::new(&state, &resolved_prov.profile);
    let mut data: Vec<ModelCard> = models
        .into_iter()
        .map(|m| {
            let display = if m.name.is_empty() {
                m.model_id.clone()
            } else {
                m.name
            };
            build_model_card(m.model_id, display, now, &meta)
        })
        .collect();

    if data.is_empty() {
        let fallback_id = default_model_id.as_str().to_owned();
        data.push(build_model_card(
            fallback_id.clone(),
            fallback_id,
            now,
            &meta,
        ));
    }

    let first_id = data.first().map(|m| m.id.clone());
    let last_id = data.last().map(|m| m.id.clone());

    Json(ModelListResponse {
        object: "list",
        data,
        has_more: false,
        first_id,
        last_id,
    })
    .into_response()
}

fn query_param<'a>(uri: &'a Uri, key: &str) -> Option<&'a str> {
    uri.query()?.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        let trimmed = v.trim();
        (k == key && !trimmed.is_empty()).then_some(trimmed)
    })
}

async fn handle_codex_model_catalog<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(err) = check_auth(&headers, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }
    let resolved_prov = match state
        .telemetry
        .provider_registry()
        .resolve_for_request(uri.path(), &headers)
    {
        Ok(r) => r,
        Err(err) => return err.into_openai_response(),
    };
    let agy_models = if matches!(
        resolved_prov.profile.driver,
        liftgate_types::provider::ProviderDriverKind::AgyAcp
    ) {
        state.backend.refresh_models_if_empty().await
    } else {
        Vec::new()
    };
    let (prov_default, available) = state.telemetry.provider_registry().models_for_provider(
        &resolved_prov.profile.id,
        &agy_models,
        &state.config.default_model,
    );
    let preferred_default =
        query_param(&uri, "default_model").unwrap_or_else(|| prov_default.as_str());
    let tool_mode = query_param(&uri, "tool_mode");
    let meta = ProviderModelMeta::new(&state, &resolved_prov.profile);
    let catalog = build_codex_model_catalog_with_limits(
        &available,
        preferred_default,
        tool_mode,
        &meta.label,
        |id| {
            let limits = meta.limits(id);
            CodexCatalogLimits {
                context_window: limits.harness_context_window,
                max_context_window: limits.context_window,
                auto_compact_token_limit: limits.harness_auto_compact_token_limit,
            }
        },
    );
    Json(catalog).into_response()
}

async fn handle_get_provider_model<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    uri: Uri,
    Path((_provider_spec, model_id)): Path<(String, String)>,
) -> Response {
    handle_get_model_for_uri(state, headers, uri, model_id).await
}

async fn handle_get_model<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    uri: Uri,
    Path(model_id): Path<String>,
) -> Response {
    handle_get_model_for_uri(state, headers, uri, model_id).await
}

async fn handle_get_model_for_uri<B: AcpBackend>(
    state: AppState<B>,
    headers: HeaderMap,
    uri: Uri,
    model_id: String,
) -> Response {
    if let Err(err) = check_auth(&headers, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }
    let resolved_prov = match state
        .telemetry
        .provider_registry()
        .resolve_for_request(uri.path(), &headers)
    {
        Ok(r) => r,
        Err(err) => return err.into_openai_response(),
    };
    let now = unix_timestamp_secs();
    let agy_models = if matches!(
        resolved_prov.profile.driver,
        liftgate_types::provider::ProviderDriverKind::AgyAcp
    ) {
        state.backend.refresh_models_if_empty().await
    } else {
        Vec::new()
    };
    let (prov_default, available) = state.telemetry.provider_registry().models_for_provider(
        &resolved_prov.profile.id,
        &agy_models,
        &state.config.default_model,
    );
    if let Some(exact) = available
        .iter()
        .find(|m| m.model_id.eq_ignore_ascii_case(&model_id))
    {
        let display = if exact.name.is_empty() {
            exact.model_id.clone()
        } else {
            exact.name.clone()
        };
        let meta = ProviderModelMeta::new(&state, &resolved_prov.profile);
        return Json(build_model_card(
            exact.model_id.clone(),
            display,
            now,
            &meta,
        ))
        .into_response();
    }

    let resolved =
        liftgate_types::model::resolve_model_id(Some(&model_id), None, &available, &prov_default);
    let display = available
        .iter()
        .find(|m| m.model_id == resolved.as_str())
        .filter(|m| !m.name.is_empty())
        .map_or_else(|| resolved.as_str().to_owned(), |m| m.name.clone());

    let meta = ProviderModelMeta::new(&state, &resolved_prov.profile);
    let mut card = build_model_card(resolved.as_str().to_owned(), display, now, &meta);
    card.id = model_id;
    Json(card).into_response()
}

async fn handle_get_provider_response<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    Path((_provider_spec, response_id)): Path<(String, String)>,
) -> Response {
    handle_get_response(State(state), headers, Path(response_id)).await
}

async fn handle_get_response<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    Path(response_id): Path<String>,
) -> Response {
    if let Err(err) = check_auth(&headers, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }
    match state.pool.get_response_json(&response_id) {
        Some(raw_json) => ([(header::CONTENT_TYPE, "application/json")], raw_json).into_response(),
        None => GatewayError::NotFound {
            resource: response_id,
        }
        .into_openai_response(),
    }
}

// ============================================================================
// OpenAI `/v1/responses` Handler (Non-Streaming + SSE Streaming)
// ============================================================================

#[derive(Clone, Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "explicit wire-rendering flags for OpenAI Responses output items"
)]
struct OpenAiRenderOptions {
    emit_web_search_items: bool,
    emit_web_fetch_items: bool,
    emit_tool_search_items: bool,
    include_encrypted_reasoning: bool,
    query_hint: Option<String>,
}

/// Id of a turn rejected before it got a response id of its own.
fn rejected_task_id(protocol: TaskProtocol) -> String {
    let prefix = match protocol {
        TaskProtocol::OpenaiResponses => "resp",
        TaskProtocol::AnthropicMessages => "msg",
    };
    format!("{prefix}_{}", generate_short_nonce())
}

/// `model` of a body that does not parse as a full request but is still a JSON object; other
/// fields are skipped without being materialized.
fn sniff_requested_model(raw_body: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct ModelOnly {
        #[serde(default)]
        model: Option<String>,
    }
    serde_json::from_slice::<ModelOnly>(raw_body)
        .ok()?
        .model
        .filter(|m| !m.trim().is_empty())
}

/// Keeps an authenticated turn whose body could not be parsed or normalized for failure
/// capture, with the body as received.
fn record_unparsed_turn(
    telemetry: &Arc<TelemetryHub>,
    protocol: TaskProtocol,
    requested_model: Option<String>,
    provider_id: Option<&str>,
    raw_body: &[u8],
    err: &GatewayError,
) {
    telemetry.record_unparsed_turn(
        rejected_task_id(protocol),
        protocol,
        requested_model,
        provider_id,
        raw_body,
        liftgate_types::error::format_error_chain(err),
    );
}

/// Keeps a turn whose provider could not be resolved (unknown or disabled provider, invalid
/// route, unreadable provider state) for failure capture. `normalized` uses the default
/// billing-noise policy because no provider policy applies; when normalization fails too, the
/// raw body is kept instead.
fn record_unroutable_turn(
    telemetry: &Arc<TelemetryHub>,
    protocol: TaskProtocol,
    requested_model: Option<String>,
    normalized: Result<NormalizedTurnRequest, ProtocolError>,
    raw_body: &[u8],
    err: &GatewayError,
) {
    let provider_id = match err {
        GatewayError::ProviderDisabled { provider_id } => provider_id.as_str(),
        GatewayError::NotFound { resource } => {
            resource.strip_prefix("provider:").unwrap_or(resource)
        }
        _ => "unresolved",
    };
    let Ok(req) = normalized else {
        record_unparsed_turn(
            telemetry,
            protocol,
            requested_model,
            Some(provider_id),
            raw_body,
            err,
        );
        return;
    };
    telemetry.record_rejected_turn(
        rejected_task_id(protocol),
        protocol,
        Some(provider_id),
        None,
        &req,
        liftgate_types::error::format_error_chain(err),
    );
}

async fn handle_create_response<B: AcpBackend>(
    State(state): State<AppState<B>>,
    http_req: Request,
) -> Response {
    let req_uri_path = http_req.uri().path().to_owned();
    let req_headers = http_req.headers().clone();
    let raw_body = match read_authenticated_body(&state, http_req).await {
        Ok(body) => body,
        Err(err) => return err.into_openai_response(),
    };
    let req: CreateResponseRequest = match serde_json::from_slice(&raw_body) {
        Ok(parsed) => parsed,
        Err(source) => {
            let err = GatewayError::from(RequestBodyError::from(source));
            record_unparsed_turn(
                &state.telemetry,
                TaskProtocol::OpenaiResponses,
                sniff_requested_model(&raw_body),
                None,
                &raw_body,
                &err,
            );
            return err.into_openai_response();
        }
    };
    let body_session_keys = extract_openai_body_session_keys(&req);
    let (mut resolved_provider, mut is_explicit_override) = match state
        .telemetry
        .provider_registry()
        .resolve_for_turn_request(
            &req_uri_path,
            &req_headers,
            &body_session_keys,
            req.previous_response_id.as_deref(),
            None,
        ) {
        Ok(r) => r,
        Err(err) => {
            record_unroutable_turn(
                &state.telemetry,
                TaskProtocol::OpenaiResponses,
                req.model.clone(),
                normalize_responses_request_with_options(&req, true),
                &raw_body,
                &err,
            );
            return err.into_openai_response();
        }
    };

    let mut normalized = match normalize_responses_request_with_options(
        &req,
        resolved_provider.optimization.strip_billing_noise,
    ) {
        Ok(n) => n,
        Err(err) => {
            let err = GatewayError::from(err);
            record_unparsed_turn(
                &state.telemetry,
                TaskProtocol::OpenaiResponses,
                req.model.clone(),
                Some(resolved_provider.profile.id.as_str()),
                &raw_body,
                &err,
            );
            return err.into_openai_response();
        }
    };
    // Kept only to save requests that fail before normalization; free it before the turn runs.
    drop(raw_body);
    let conv_anchor =
        compute_conversation_anchor_key(normalized.detected_harness, &normalized.messages);
    if !is_explicit_override
        && body_session_keys.is_empty()
        && req.previous_response_id.is_none()
        && conv_anchor.is_some()
        && let Ok((anchored, explicit)) = state
            .telemetry
            .provider_registry()
            .resolve_for_turn_request(
                &req_uri_path,
                &req_headers,
                &body_session_keys,
                None,
                conv_anchor.as_deref(),
            )
    {
        if anchored.optimization.strip_billing_noise
            != resolved_provider.optimization.strip_billing_noise
            && let Ok(renorm) = normalize_responses_request_with_options(
                &req,
                anchored.optimization.strip_billing_noise,
            )
        {
            normalized = renorm;
        }
        resolved_provider = anchored;
        is_explicit_override = explicit;
    }
    let CreateResponseRequest {
        model,
        input,
        instructions,
        previous_response_id,
        tools,
        tool_choice,
        parallel_tool_calls,
        reasoning,
        include,
        stream: _,
        max_output_tokens,
        temperature,
        top_p,
        store,
        prompt_cache_key: _,
        user: _,
        metadata,
    } = req;
    drop((model, input, reasoning, include));

    let is_stream = normalized.stream;
    if matches!(
        resolved_provider.optimization.mode(),
        liftgate_types::provider::OptimizationMode::Passthrough
    ) {
        normalized.clear_injected_web_tools();
    }
    let render_opts = OpenAiRenderOptions {
        emit_web_search_items: normalized.enable_native_web_search
            && !normalized.gateway_web_search_injected,
        emit_web_fetch_items: normalized.enable_native_web_fetch
            && !normalized.gateway_web_fetch_injected,
        emit_tool_search_items: tools.iter().any(|t| t.tool_type == "tool_search"),
        include_encrypted_reasoning: normalized.include_encrypted_reasoning,
        query_hint: extract_search_query_hint(&normalized.messages),
    };
    let resp_id = format!("resp_{}", generate_short_nonce());
    let created_at = unix_timestamp_secs();
    let mut base_resp = ResponseObject {
        id: resp_id.clone(),
        object: Cow::Borrowed("response"),
        created_at,
        status: Cow::Borrowed("in_progress"),
        error: None,
        incomplete_details: None,
        instructions,
        max_output_tokens,
        model: String::new(),
        output: Vec::new(),
        parallel_tool_calls: parallel_tool_calls.unwrap_or(true),
        previous_response_id,
        store: store.unwrap_or(true),
        temperature: temperature.unwrap_or(1.0),
        text: ResponseTextFormatConfig::default(),
        tool_choice: tool_choice.unwrap_or_else(|| json!("auto")),
        tools,
        top_p: top_p.unwrap_or(1.0),
        truncation: Cow::Borrowed("disabled"),
        usage: None,
        metadata: metadata.unwrap_or_default(),
    };

    let turn_stream = match execute_provider_aware_turn_with_affinity(
        Arc::clone(&state.backend),
        Arc::clone(&state.pool),
        &state.telemetry,
        &state.config,
        resolved_provider,
        TaskProtocol::OpenaiResponses,
        normalized,
        resp_id,
        &req_headers,
        &body_session_keys,
        conv_anchor.as_deref(),
        is_explicit_override,
    )
    .await
    {
        Ok(s) => s,
        Err(err) => return err.into_openai_response(),
    };
    base_resp.model = turn_stream.resolved_model.as_str().to_owned();

    if is_stream {
        stream_openai_responses(
            turn_stream,
            base_resp,
            render_opts,
            Arc::clone(&state.pool),
            state.config.limits.channel_capacity().get(),
        )
    } else {
        collect_openai_response(turn_stream, base_resp, render_opts, &state.pool).await
    }
}

async fn collect_openai_response(
    mut turn: ActiveTurnStream,
    mut resp: ResponseObject,
    opts: OpenAiRenderOptions,
    pool: &SessionPool,
) -> Response {
    let mut thought_text = String::new();
    let mut msg_text = String::new();
    let mut tool_items: Vec<ResponseOutputItem> = Vec::new();
    let mut search_items: Vec<(String, Option<String>, &'static str)> = Vec::new();
    let mut search_index_by_id: HashMap<String, usize> = HashMap::new();
    let mut fetch_items: Vec<(String, String, Option<String>, &'static str)> = Vec::new();
    let mut fetch_index_by_id: HashMap<String, usize> = HashMap::new();
    let mut final_usage = AcpUsage::default();

    while let Some(ev) = turn.rx.recv().await {
        match ev {
            TurnEvent::ThoughtDelta(delta) => thought_text.push_str(&delta),
            TurnEvent::WebSearch {
                call_id,
                status,
                query,
            } => {
                if opts.emit_web_search_items {
                    let item_status = match status.as_str() {
                        "completed" => "completed",
                        "failed" => "failed",
                        _ => "in_progress",
                    };
                    if !call_id.is_empty()
                        && let Some(&idx) = search_index_by_id.get(&call_id)
                    {
                        if let Some(slot) = search_items.get_mut(idx) {
                            if query.is_some() {
                                slot.1 = query;
                            }
                            slot.2 = item_status;
                        }
                    } else {
                        let idx = search_items.len();
                        if !call_id.is_empty() {
                            search_index_by_id.insert(call_id.clone(), idx);
                        }
                        search_items.push((call_id, query, item_status));
                    }
                }
            }
            TurnEvent::WebFetchStart {
                call_id,
                url,
                pattern,
            } => {
                if opts.emit_web_fetch_items || opts.emit_web_search_items {
                    if !call_id.is_empty()
                        && let Some(&idx) = fetch_index_by_id.get(&call_id)
                    {
                        if let Some(slot) = fetch_items.get_mut(idx) {
                            if !url.is_empty() {
                                slot.1 = url;
                            }
                            if pattern.is_some() {
                                slot.2 = pattern;
                            }
                        }
                    } else {
                        let idx = fetch_items.len();
                        if !call_id.is_empty() {
                            fetch_index_by_id.insert(call_id.clone(), idx);
                        }
                        fetch_items.push((call_id, url, pattern, "in_progress"));
                    }
                }
            }
            TurnEvent::WebFetchComplete {
                call_id,
                pattern,
                outcome,
            } => {
                if opts.emit_web_fetch_items || opts.emit_web_search_items {
                    let (url, item_status) = (
                        outcome.url().to_owned(),
                        if outcome.is_success() {
                            "completed"
                        } else {
                            "failed"
                        },
                    );
                    if !call_id.is_empty()
                        && let Some(&idx) = fetch_index_by_id.get(&call_id)
                    {
                        if let Some(slot) = fetch_items.get_mut(idx) {
                            if !url.is_empty() {
                                slot.1 = url;
                            }
                            if pattern.is_some() {
                                slot.2 = pattern;
                            }
                            slot.3 = item_status;
                        }
                    } else {
                        let idx = fetch_items.len();
                        if !call_id.is_empty() {
                            fetch_index_by_id.insert(call_id.clone(), idx);
                        }
                        fetch_items.push((call_id, url, pattern, item_status));
                    }
                }
            }
            TurnEvent::TextDelta(delta) => msg_text.push_str(&delta),
            TurnEvent::CommentaryBoundary
            | TurnEvent::ThoughtSignature(_)
            | TurnEvent::RedactedThinking(_)
            | TurnEvent::ClientToolCallStart { .. }
            | TurnEvent::ClientToolCallDelta { .. } => {}
            TurnEvent::ClientToolCall {
                call_id,
                name,
                arguments,
                is_custom,
            } => {
                tool_items.push(build_openai_client_tool_item(
                    call_id,
                    name,
                    arguments,
                    is_custom,
                    opts.emit_tool_search_items,
                ));
            }
            TurnEvent::Completed { usage, .. } => {
                final_usage = usage;
                break;
            }
            TurnEvent::Failed(err) => {
                return GatewayError::SharedAcp { source: err }.into_openai_response();
            }
        }
    }

    if !thought_text.trim().is_empty() {
        resp.output.push(ResponseOutputItem::Reasoning {
            id: format!("rs_{}", generate_short_nonce()),
            summary: vec![ReasoningSummaryPart {
                part_type: "summary_text".to_owned(),
                text: thought_text,
            }],
            encrypted_content: opts
                .include_encrypted_reasoning
                .then(|| "agy_reasoning_v1".to_owned()),
        });
    }

    let extracted_links = if !search_items.is_empty() || !fetch_items.is_empty() {
        extract_markdown_links(&msg_text)
    } else {
        Vec::new()
    };
    let ws_sources = build_openai_web_sources(&extracted_links);

    for (ws_id, query, raw_status) in search_items {
        let final_status = if raw_status == "completed" {
            "completed"
        } else {
            "failed"
        };
        resp.output.push(ResponseOutputItem::WebSearchCall {
            id: format!("ws_{}", sanitize_call_suffix(&ws_id)),
            status: final_status.to_owned(),
            action: Some(WebSearchAction {
                action_type: "search".to_owned(),
                query: query.or_else(|| opts.query_hint.clone()),
                url: None,
                pattern: None,
                sources: (!ws_sources.is_empty()).then(|| ws_sources.clone()),
            }),
        });
    }

    for (fetch_id, url, pattern, raw_status) in fetch_items {
        let final_status = if raw_status == "completed" {
            "completed"
        } else {
            "failed"
        };
        resp.output.push(ResponseOutputItem::WebSearchCall {
            id: format!("ws_{}", sanitize_call_suffix(&fetch_id)),
            status: final_status.to_owned(),
            action: Some(build_openai_web_fetch_action(url, pattern)),
        });
    }

    let trimmed_for_check = msg_text.trim();
    if !trimmed_for_check.is_empty() || tool_items.is_empty() {
        let final_text = if tool_items.is_empty() {
            msg_text
        } else {
            trimmed_for_check.to_owned()
        };
        let annotations = if !ws_sources.is_empty() || !extracted_links.is_empty() {
            build_openai_url_annotations(&final_text)
        } else {
            Vec::new()
        };
        let msg_phase = if tool_items.is_empty() {
            "final_answer"
        } else {
            "commentary"
        };
        resp.output.push(ResponseOutputItem::Message {
            id: format!("msg_{}", generate_short_nonce()),
            status: "completed".to_owned(),
            role: "assistant".to_owned(),
            phase: Some(msg_phase.to_owned()),
            content: vec![OutputMessageContentPart {
                part_type: "output_text".to_owned(),
                text: final_text,
                annotations,
            }],
        });
    }

    resp.output.extend(tool_items);
    resp.status = Cow::Borrowed("completed");
    resp.usage = Some(ResponsesUsage::from(final_usage));
    if resp.store {
        pool.store_response(resp.clone());
    }

    Json(resp).into_response()
}

struct OpenStreamingToolItem {
    idx: usize,
    item_id: String,
    is_custom: bool,
    emitted_any_delta: bool,
}

fn stream_openai_responses(
    mut turn: ActiveTurnStream,
    mut resp: ResponseObject,
    opts: OpenAiRenderOptions,
    pool: Arc<SessionPool>,
    channel_cap: usize,
) -> Response {
    let (sse_tx, sse_rx) = mpsc::channel::<Result<Bytes, Infallible>>(channel_cap);

    tokio::spawn(async move {
        let mut seq: u64 = 0;

        if !send_sse_frame(
            &sse_tx,
            "response.created",
            &json!({
                "type": "response.created",
                "sequence_number": next_seq(&mut seq),
                "response": &resp,
            }),
        )
        .await
        {
            return;
        }
        if !send_sse_frame(
            &sse_tx,
            "response.in_progress",
            &json!({
                "type": "response.in_progress",
                "sequence_number": next_seq(&mut seq),
                "response": &resp,
            }),
        )
        .await
        {
            return;
        }

        let mut output_index: usize = 0;
        let mut active_reasoning: Option<(usize, String, String)> = None;
        let mut active_message: Option<(usize, String, String)> = None;
        let mut open_searches: HashMap<String, (usize, String, Option<String>)> = HashMap::new();
        let mut open_fetches: HashMap<String, (usize, String, String, Option<String>)> =
            HashMap::new();
        let mut open_client_tools: HashMap<String, OpenStreamingToolItem> = HashMap::new();
        let mut emitted_client_tool_item = false;
        let mut used_web_grounding = false;
        let mut leading_ws_buf = String::new();
        let mut finalized_items: Vec<ResponseOutputItem> = Vec::new();
        let mut final_usage = AcpUsage::default();
        let mut failed_err: Option<Arc<crate::error::AcpError>> = None;

        loop {
            let ev = tokio::select! {
                biased;
                () = sse_tx.closed() => return,
                maybe_ev = turn.rx.recv() => match maybe_ev {
                    Some(ev) => ev,
                    None => break,
                },
            };
            match ev {
                TurnEvent::ThoughtDelta(delta) => {
                    if delta.is_empty() {
                        continue;
                    }
                    if active_message.is_some() {
                        close_active_message(
                            &sse_tx,
                            &mut seq,
                            &mut active_message,
                            used_web_grounding,
                            Some("commentary"),
                            &mut finalized_items,
                        )
                        .await;
                    }
                    let (idx, item_id, acc) = active_reasoning.get_or_insert_with(|| {
                        let idx = output_index;
                        output_index += 1;
                        (idx, format!("rs_{}", generate_short_nonce()), String::new())
                    });
                    if acc.is_empty() {
                        let mut item_json = json!({
                            "id": item_id,
                            "type": "reasoning",
                            "summary": []
                        });
                        if opts.include_encrypted_reasoning
                            && let Some(obj) = item_json.as_object_mut()
                        {
                            obj.insert("encrypted_content".to_owned(), json!("agy_reasoning_v1"));
                        }
                        let _ = send_sse_frame(
                            &sse_tx,
                            "response.output_item.added",
                            &json!({
                                "type": "response.output_item.added",
                                "sequence_number": next_seq(&mut seq),
                                "output_index": *idx,
                                "item": item_json,
                            }),
                        )
                        .await;
                        let _ = send_sse_frame(
                            &sse_tx,
                            "response.reasoning_summary_part.added",
                            &json!({
                                "type": "response.reasoning_summary_part.added",
                                "sequence_number": next_seq(&mut seq),
                                "item_id": item_id,
                                "output_index": *idx,
                                "summary_index": 0,
                                "part": { "type": "summary_text", "text": "" }
                            }),
                        )
                        .await;
                    }
                    acc.push_str(&delta);
                    if !send_sse_frame(
                        &sse_tx,
                        "response.reasoning_summary_text.delta",
                        &json!({
                            "type": "response.reasoning_summary_text.delta",
                            "sequence_number": next_seq(&mut seq),
                            "item_id": item_id,
                            "output_index": *idx,
                            "summary_index": 0,
                            "delta": delta,
                        }),
                    )
                    .await
                    {
                        return;
                    }
                }
                TurnEvent::ThoughtSignature(_) | TurnEvent::RedactedThinking(_) => {}
                TurnEvent::CommentaryBoundary => {
                    leading_ws_buf.clear();
                    close_active_reasoning(
                        &sse_tx,
                        &mut seq,
                        &mut active_reasoning,
                        opts.include_encrypted_reasoning,
                        &mut finalized_items,
                    )
                    .await;
                    close_active_message(
                        &sse_tx,
                        &mut seq,
                        &mut active_message,
                        used_web_grounding,
                        Some("commentary"),
                        &mut finalized_items,
                    )
                    .await;
                }
                TurnEvent::WebSearch {
                    call_id,
                    status,
                    query,
                } => {
                    close_active_reasoning(
                        &sse_tx,
                        &mut seq,
                        &mut active_reasoning,
                        opts.include_encrypted_reasoning,
                        &mut finalized_items,
                    )
                    .await;
                    close_active_message(
                        &sse_tx,
                        &mut seq,
                        &mut active_message,
                        used_web_grounding,
                        Some("commentary"),
                        &mut finalized_items,
                    )
                    .await;
                    if !opts.emit_web_search_items {
                        continue;
                    }
                    used_web_grounding = true;

                    let is_terminal = matches!(status.as_str(), "completed" | "failed");
                    if !is_terminal {
                        if let Some(entry) = open_searches.get_mut(&call_id) {
                            if query.is_some() {
                                entry.2 = query;
                            }
                        } else {
                            let idx = output_index;
                            output_index += 1;
                            let ws_id = format!("ws_{}", sanitize_call_suffix(&call_id));
                            let resolved_q = query.or_else(|| opts.query_hint.clone());
                            let added_item = ResponseOutputItem::WebSearchCall {
                                id: ws_id.clone(),
                                status: "in_progress".to_owned(),
                                action: Some(WebSearchAction {
                                    action_type: "search".to_owned(),
                                    query: resolved_q.clone(),
                                    url: None,
                                    pattern: None,
                                    sources: None,
                                }),
                            };
                            let _ = send_sse_frame(
                                &sse_tx,
                                "response.output_item.added",
                                &json!({
                                    "type": "response.output_item.added",
                                    "sequence_number": next_seq(&mut seq),
                                    "output_index": idx,
                                    "item": &added_item,
                                }),
                            )
                            .await;
                            let _ = send_sse_frame(
                                &sse_tx,
                                "response.web_search_call.in_progress",
                                &json!({
                                    "type": "response.web_search_call.in_progress",
                                    "sequence_number": next_seq(&mut seq),
                                    "output_index": idx,
                                    "item_id": ws_id,
                                }),
                            )
                            .await;
                            let _ = send_sse_frame(
                                &sse_tx,
                                "response.web_search_call.searching",
                                &json!({
                                    "type": "response.web_search_call.searching",
                                    "sequence_number": next_seq(&mut seq),
                                    "output_index": idx,
                                    "item_id": ws_id,
                                }),
                            )
                            .await;
                            open_searches.insert(call_id, (idx, ws_id, resolved_q));
                        }
                    } else {
                        let (idx, ws_id, prev_q) =
                            if let Some(opened) = open_searches.remove(&call_id) {
                                opened
                            } else {
                                let idx = output_index;
                                output_index += 1;
                                let ws_id = format!("ws_{}", sanitize_call_suffix(&call_id));
                                let init_q = query.clone().or_else(|| opts.query_hint.clone());
                                let added_item = ResponseOutputItem::WebSearchCall {
                                    id: ws_id.clone(),
                                    status: "in_progress".to_owned(),
                                    action: Some(WebSearchAction {
                                        action_type: "search".to_owned(),
                                        query: init_q.clone(),
                                        url: None,
                                        pattern: None,
                                        sources: None,
                                    }),
                                };
                                let _ = send_sse_frame(
                                    &sse_tx,
                                    "response.output_item.added",
                                    &json!({
                                        "type": "response.output_item.added",
                                        "sequence_number": next_seq(&mut seq),
                                        "output_index": idx,
                                        "item": &added_item,
                                    }),
                                )
                                .await;
                                let _ = send_sse_frame(
                                    &sse_tx,
                                    "response.web_search_call.in_progress",
                                    &json!({
                                        "type": "response.web_search_call.in_progress",
                                        "sequence_number": next_seq(&mut seq),
                                        "output_index": idx,
                                        "item_id": ws_id,
                                    }),
                                )
                                .await;
                                let _ = send_sse_frame(
                                    &sse_tx,
                                    "response.web_search_call.searching",
                                    &json!({
                                        "type": "response.web_search_call.searching",
                                        "sequence_number": next_seq(&mut seq),
                                        "output_index": idx,
                                        "item_id": ws_id,
                                    }),
                                )
                                .await;
                                (idx, ws_id, init_q)
                            };
                        let done_status = if status == "failed" {
                            "failed"
                        } else {
                            "completed"
                        };
                        let done_item = ResponseOutputItem::WebSearchCall {
                            id: ws_id.clone(),
                            status: done_status.to_owned(),
                            action: Some(WebSearchAction {
                                action_type: "search".to_owned(),
                                query: query.or(prev_q).or_else(|| opts.query_hint.clone()),
                                url: None,
                                pattern: None,
                                sources: None,
                            }),
                        };
                        if done_status == "completed" {
                            let _ = send_sse_frame(
                                &sse_tx,
                                "response.web_search_call.completed",
                                &json!({
                                    "type": "response.web_search_call.completed",
                                    "sequence_number": next_seq(&mut seq),
                                    "output_index": idx,
                                    "item_id": ws_id,
                                }),
                            )
                            .await;
                        }
                        let _ = send_sse_frame(
                            &sse_tx,
                            "response.output_item.done",
                            &json!({
                                "type": "response.output_item.done",
                                "sequence_number": next_seq(&mut seq),
                                "output_index": idx,
                                "item": &done_item,
                            }),
                        )
                        .await;
                        finalized_items.push(done_item);
                    }
                }
                TurnEvent::WebFetchStart {
                    call_id,
                    url,
                    pattern,
                } => {
                    close_active_reasoning(
                        &sse_tx,
                        &mut seq,
                        &mut active_reasoning,
                        opts.include_encrypted_reasoning,
                        &mut finalized_items,
                    )
                    .await;
                    close_active_message(
                        &sse_tx,
                        &mut seq,
                        &mut active_message,
                        used_web_grounding,
                        Some("commentary"),
                        &mut finalized_items,
                    )
                    .await;
                    if !(opts.emit_web_fetch_items || opts.emit_web_search_items) {
                        continue;
                    }
                    used_web_grounding = true;

                    let idx = output_index;
                    output_index += 1;
                    let ws_id = format!("ws_{}", sanitize_call_suffix(&call_id));
                    let added_item = ResponseOutputItem::WebSearchCall {
                        id: ws_id.clone(),
                        status: "in_progress".to_owned(),
                        action: Some(build_openai_web_fetch_action(url.clone(), pattern.clone())),
                    };
                    let _ = send_sse_frame(
                        &sse_tx,
                        "response.output_item.added",
                        &json!({
                            "type": "response.output_item.added",
                            "sequence_number": next_seq(&mut seq),
                            "output_index": idx,
                            "item": &added_item,
                        }),
                    )
                    .await;
                    let _ = send_sse_frame(
                        &sse_tx,
                        "response.web_search_call.in_progress",
                        &json!({
                            "type": "response.web_search_call.in_progress",
                            "sequence_number": next_seq(&mut seq),
                            "output_index": idx,
                            "item_id": ws_id,
                        }),
                    )
                    .await;
                    let _ = send_sse_frame(
                        &sse_tx,
                        "response.web_search_call.searching",
                        &json!({
                            "type": "response.web_search_call.searching",
                            "sequence_number": next_seq(&mut seq),
                            "output_index": idx,
                            "item_id": ws_id,
                        }),
                    )
                    .await;
                    open_fetches.insert(call_id, (idx, ws_id, url, pattern));
                }
                TurnEvent::WebFetchComplete {
                    call_id,
                    pattern,
                    outcome,
                } => {
                    close_active_reasoning(
                        &sse_tx,
                        &mut seq,
                        &mut active_reasoning,
                        opts.include_encrypted_reasoning,
                        &mut finalized_items,
                    )
                    .await;
                    close_active_message(
                        &sse_tx,
                        &mut seq,
                        &mut active_message,
                        used_web_grounding,
                        Some("commentary"),
                        &mut finalized_items,
                    )
                    .await;
                    if !(opts.emit_web_fetch_items || opts.emit_web_search_items) {
                        continue;
                    }
                    used_web_grounding = true;
                    let (outcome_url, done_status) = (
                        outcome.url().to_owned(),
                        if outcome.is_success() {
                            "completed"
                        } else {
                            "failed"
                        },
                    );
                    let (idx, ws_id, url, resolved_pat) =
                        if let Some((idx, ws_id, prev_url, prev_pat)) =
                            open_fetches.remove(&call_id)
                        {
                            let u = if prev_url.is_empty() {
                                outcome_url
                            } else {
                                prev_url
                            };
                            (idx, ws_id, u, pattern.or(prev_pat))
                        } else {
                            let idx = output_index;
                            output_index += 1;
                            let ws_id = format!("ws_{}", sanitize_call_suffix(&call_id));
                            let added_item = ResponseOutputItem::WebSearchCall {
                                id: ws_id.clone(),
                                status: "in_progress".to_owned(),
                                action: Some(build_openai_web_fetch_action(
                                    outcome_url.clone(),
                                    pattern.clone(),
                                )),
                            };
                            let _ = send_sse_frame(
                                &sse_tx,
                                "response.output_item.added",
                                &json!({
                                    "type": "response.output_item.added",
                                    "sequence_number": next_seq(&mut seq),
                                    "output_index": idx,
                                    "item": &added_item,
                                }),
                            )
                            .await;
                            let _ = send_sse_frame(
                                &sse_tx,
                                "response.web_search_call.in_progress",
                                &json!({
                                    "type": "response.web_search_call.in_progress",
                                    "sequence_number": next_seq(&mut seq),
                                    "output_index": idx,
                                    "item_id": ws_id,
                                }),
                            )
                            .await;
                            let _ = send_sse_frame(
                                &sse_tx,
                                "response.web_search_call.searching",
                                &json!({
                                    "type": "response.web_search_call.searching",
                                    "sequence_number": next_seq(&mut seq),
                                    "output_index": idx,
                                    "item_id": ws_id,
                                }),
                            )
                            .await;
                            (idx, ws_id, outcome_url, pattern)
                        };
                    let done_item = ResponseOutputItem::WebSearchCall {
                        id: ws_id.clone(),
                        status: done_status.to_owned(),
                        action: Some(build_openai_web_fetch_action(url, resolved_pat)),
                    };
                    if done_status == "completed" {
                        let _ = send_sse_frame(
                            &sse_tx,
                            "response.web_search_call.completed",
                            &json!({
                                "type": "response.web_search_call.completed",
                                "sequence_number": next_seq(&mut seq),
                                "output_index": idx,
                                "item_id": ws_id,
                            }),
                        )
                        .await;
                    }
                    let _ = send_sse_frame(
                        &sse_tx,
                        "response.output_item.done",
                        &json!({
                            "type": "response.output_item.done",
                            "sequence_number": next_seq(&mut seq),
                            "output_index": idx,
                            "item": &done_item,
                        }),
                    )
                    .await;
                    finalized_items.push(done_item);
                }
                TurnEvent::TextDelta(delta) => {
                    close_active_reasoning(
                        &sse_tx,
                        &mut seq,
                        &mut active_reasoning,
                        opts.include_encrypted_reasoning,
                        &mut finalized_items,
                    )
                    .await;

                    if active_message.is_none() && delta.trim().is_empty() {
                        leading_ws_buf.push_str(&delta);
                        continue;
                    }
                    let effective_delta = if !leading_ws_buf.is_empty() {
                        let mut combined = std::mem::take(&mut leading_ws_buf);
                        combined.push_str(&delta);
                        combined
                    } else {
                        delta
                    };
                    let effective_delta = if active_message.is_none() && !finalized_items.is_empty()
                    {
                        let trimmed = effective_delta.trim_start_matches(['\r', '\n']);
                        if trimmed.is_empty() {
                            continue;
                        }
                        trimmed.to_owned()
                    } else {
                        effective_delta
                    };

                    let is_new = active_message.is_none();
                    let (idx, msg_id, acc) = active_message.get_or_insert_with(|| {
                        let idx = output_index;
                        output_index += 1;
                        (
                            idx,
                            format!("msg_{}", generate_short_nonce()),
                            String::new(),
                        )
                    });
                    if is_new {
                        let _ = send_sse_frame(
                            &sse_tx,
                            "response.output_item.added",
                            &json!({
                                "type": "response.output_item.added",
                                "sequence_number": next_seq(&mut seq),
                                "output_index": *idx,
                                "item": {
                                    "id": msg_id,
                                    "type": "message",
                                    "status": "in_progress",
                                    "role": "assistant",
                                    "content": []
                                }
                            }),
                        )
                        .await;
                        let _ = send_sse_frame(
                            &sse_tx,
                            "response.content_part.added",
                            &json!({
                                "type": "response.content_part.added",
                                "sequence_number": next_seq(&mut seq),
                                "item_id": msg_id,
                                "output_index": *idx,
                                "content_index": 0,
                                "part": {
                                    "type": "output_text",
                                    "text": "",
                                    "annotations": []
                                }
                            }),
                        )
                        .await;
                    }
                    acc.push_str(&effective_delta);
                    if !send_sse_frame(
                        &sse_tx,
                        "response.output_text.delta",
                        &json!({
                            "type": "response.output_text.delta",
                            "sequence_number": next_seq(&mut seq),
                            "item_id": msg_id,
                            "output_index": *idx,
                            "content_index": 0,
                            "delta": effective_delta,
                            "logprobs": []
                        }),
                    )
                    .await
                    {
                        return;
                    }
                }
                TurnEvent::ClientToolCallStart {
                    call_id,
                    name,
                    is_custom,
                } => {
                    leading_ws_buf.clear();
                    close_active_reasoning(
                        &sse_tx,
                        &mut seq,
                        &mut active_reasoning,
                        opts.include_encrypted_reasoning,
                        &mut finalized_items,
                    )
                    .await;
                    close_active_message(
                        &sse_tx,
                        &mut seq,
                        &mut active_message,
                        used_web_grounding,
                        Some("commentary"),
                        &mut finalized_items,
                    )
                    .await;
                    emitted_client_tool_item = true;

                    if name == INTERNAL_CODEX_LOCAL_SHELL_TOOL
                        || (opts.emit_tool_search_items && name == INTERNAL_CODEX_TOOL_SEARCH_TOOL)
                    {
                        continue;
                    }

                    let idx = output_index;
                    output_index += 1;
                    let (namespace, bare_name) = split_namespaced_tool_name(&name);
                    let (item_id, added_item) = if is_custom {
                        let item_id = format!("ctc_{}", generate_short_nonce());
                        (
                            item_id.clone(),
                            ResponseOutputItem::CustomToolCall {
                                id: item_id,
                                status: "in_progress".to_owned(),
                                call_id: call_id.clone(),
                                namespace,
                                name: bare_name,
                                input: String::new(),
                            },
                        )
                    } else {
                        let item_id = format!("fc_{}", generate_short_nonce());
                        (
                            item_id.clone(),
                            ResponseOutputItem::FunctionCall {
                                id: item_id,
                                status: "in_progress".to_owned(),
                                call_id: call_id.clone(),
                                namespace,
                                name: bare_name,
                                arguments: String::new(),
                            },
                        )
                    };
                    if !send_sse_frame(
                        &sse_tx,
                        "response.output_item.added",
                        &json!({
                            "type": "response.output_item.added",
                            "sequence_number": next_seq(&mut seq),
                            "output_index": idx,
                            "item": &added_item,
                        }),
                    )
                    .await
                    {
                        return;
                    }
                    open_client_tools.insert(
                        call_id,
                        OpenStreamingToolItem {
                            idx,
                            item_id,
                            is_custom,
                            emitted_any_delta: false,
                        },
                    );
                }
                TurnEvent::ClientToolCallDelta { call_id, delta } => {
                    if !delta.is_empty()
                        && let Some(open) = open_client_tools.get_mut(&call_id)
                        && open.is_custom
                    {
                        open.emitted_any_delta = true;
                        if !send_sse_frame(
                            &sse_tx,
                            "response.custom_tool_call_input.delta",
                            &json!({
                                "type": "response.custom_tool_call_input.delta",
                                "sequence_number": next_seq(&mut seq),
                                "item_id": &open.item_id,
                                "call_id": call_id,
                                "output_index": open.idx,
                                "delta": delta,
                            }),
                        )
                        .await
                        {
                            return;
                        }
                    }
                }
                TurnEvent::ClientToolCall {
                    call_id,
                    name,
                    arguments,
                    is_custom,
                } => {
                    leading_ws_buf.clear();
                    close_active_reasoning(
                        &sse_tx,
                        &mut seq,
                        &mut active_reasoning,
                        opts.include_encrypted_reasoning,
                        &mut finalized_items,
                    )
                    .await;
                    close_active_message(
                        &sse_tx,
                        &mut seq,
                        &mut active_message,
                        used_web_grounding,
                        Some("commentary"),
                        &mut finalized_items,
                    )
                    .await;
                    emitted_client_tool_item = true;

                    if let Some(open) = open_client_tools.remove(&call_id) {
                        let (namespace, bare_name) = split_namespaced_tool_name(&name);
                        if open.is_custom {
                            if !open.emitted_any_delta {
                                let _ = send_sse_frame(
                                    &sse_tx,
                                    "response.custom_tool_call_input.delta",
                                    &json!({
                                        "type": "response.custom_tool_call_input.delta",
                                        "sequence_number": next_seq(&mut seq),
                                        "item_id": &open.item_id,
                                        "call_id": &call_id,
                                        "output_index": open.idx,
                                        "delta": &arguments,
                                    }),
                                )
                                .await;
                            }
                            let _ = send_sse_frame(
                                &sse_tx,
                                "response.custom_tool_call_input.done",
                                &json!({
                                    "type": "response.custom_tool_call_input.done",
                                    "sequence_number": next_seq(&mut seq),
                                    "item_id": &open.item_id,
                                    "call_id": &call_id,
                                    "output_index": open.idx,
                                    "input": &arguments,
                                }),
                            )
                            .await;
                            let done_item = ResponseOutputItem::CustomToolCall {
                                id: open.item_id,
                                status: "completed".to_owned(),
                                call_id,
                                namespace,
                                name: bare_name,
                                input: arguments,
                            };
                            let _ = send_sse_frame(
                                &sse_tx,
                                "response.output_item.done",
                                &json!({
                                    "type": "response.output_item.done",
                                    "sequence_number": next_seq(&mut seq),
                                    "output_index": open.idx,
                                    "item": &done_item,
                                }),
                            )
                            .await;
                            finalized_items.push(done_item);
                        } else {
                            let _ = send_sse_frame(
                                &sse_tx,
                                "response.function_call_arguments.delta",
                                &json!({
                                    "type": "response.function_call_arguments.delta",
                                    "sequence_number": next_seq(&mut seq),
                                    "item_id": &open.item_id,
                                    "output_index": open.idx,
                                    "delta": &arguments,
                                }),
                            )
                            .await;
                            let mut args_done = json!({
                                "type": "response.function_call_arguments.done",
                                "sequence_number": next_seq(&mut seq),
                                "item_id": &open.item_id,
                                "output_index": open.idx,
                                "name": &bare_name,
                                "arguments": &arguments,
                            });
                            if let Some(ns) = &namespace
                                && let Some(obj) = args_done.as_object_mut()
                            {
                                obj.insert("namespace".to_owned(), json!(ns));
                            }
                            let _ = send_sse_frame(
                                &sse_tx,
                                "response.function_call_arguments.done",
                                &args_done,
                            )
                            .await;
                            let done_item = ResponseOutputItem::FunctionCall {
                                id: open.item_id,
                                status: "completed".to_owned(),
                                call_id,
                                namespace,
                                name: bare_name,
                                arguments,
                            };
                            let _ = send_sse_frame(
                                &sse_tx,
                                "response.output_item.done",
                                &json!({
                                    "type": "response.output_item.done",
                                    "sequence_number": next_seq(&mut seq),
                                    "output_index": open.idx,
                                    "item": &done_item,
                                }),
                            )
                            .await;
                            finalized_items.push(done_item);
                        }
                        continue;
                    }

                    let idx = output_index;
                    output_index += 1;

                    if name == INTERNAL_CODEX_LOCAL_SHELL_TOOL {
                        let item_id = format!("lsh_{}", generate_short_nonce());
                        let action = parse_local_shell_action(&arguments);
                        let added_item = ResponseOutputItem::LocalShellCall {
                            id: item_id.clone(),
                            status: "in_progress".to_owned(),
                            call_id: call_id.clone(),
                            action: action.clone(),
                        };
                        let _ = send_sse_frame(
                            &sse_tx,
                            "response.output_item.added",
                            &json!({
                                "type": "response.output_item.added",
                                "sequence_number": next_seq(&mut seq),
                                "output_index": idx,
                                "item": &added_item,
                            }),
                        )
                        .await;
                        let done_item = ResponseOutputItem::LocalShellCall {
                            id: item_id,
                            status: "completed".to_owned(),
                            call_id,
                            action,
                        };
                        let _ = send_sse_frame(
                            &sse_tx,
                            "response.output_item.done",
                            &json!({
                                "type": "response.output_item.done",
                                "sequence_number": next_seq(&mut seq),
                                "output_index": idx,
                                "item": &done_item,
                            }),
                        )
                        .await;
                        finalized_items.push(done_item);
                    } else if opts.emit_tool_search_items && name == INTERNAL_CODEX_TOOL_SEARCH_TOOL
                    {
                        let item_id = format!("tsc_{}", generate_short_nonce());
                        let parsed_args =
                            serde_json::from_str::<Value>(&arguments).unwrap_or_else(|_| json!({}));
                        let added_item = ResponseOutputItem::ToolSearchCall {
                            id: item_id.clone(),
                            status: "in_progress".to_owned(),
                            call_id: call_id.clone(),
                            execution: "client".to_owned(),
                            arguments: parsed_args.clone(),
                        };
                        let _ = send_sse_frame(
                            &sse_tx,
                            "response.output_item.added",
                            &json!({
                                "type": "response.output_item.added",
                                "sequence_number": next_seq(&mut seq),
                                "output_index": idx,
                                "item": &added_item,
                            }),
                        )
                        .await;
                        let done_item = ResponseOutputItem::ToolSearchCall {
                            id: item_id,
                            status: "completed".to_owned(),
                            call_id,
                            execution: "client".to_owned(),
                            arguments: parsed_args,
                        };
                        let _ = send_sse_frame(
                            &sse_tx,
                            "response.output_item.done",
                            &json!({
                                "type": "response.output_item.done",
                                "sequence_number": next_seq(&mut seq),
                                "output_index": idx,
                                "item": &done_item,
                            }),
                        )
                        .await;
                        finalized_items.push(done_item);
                    } else if is_custom {
                        let (namespace, bare_name) = split_namespaced_tool_name(&name);
                        let item_id = format!("ctc_{}", generate_short_nonce());
                        let added_item = ResponseOutputItem::CustomToolCall {
                            id: item_id.clone(),
                            status: "in_progress".to_owned(),
                            call_id: call_id.clone(),
                            namespace: namespace.clone(),
                            name: bare_name.clone(),
                            input: String::new(),
                        };
                        let _ = send_sse_frame(
                            &sse_tx,
                            "response.output_item.added",
                            &json!({
                                "type": "response.output_item.added",
                                "sequence_number": next_seq(&mut seq),
                                "output_index": idx,
                                "item": &added_item,
                            }),
                        )
                        .await;
                        let _ = send_sse_frame(
                            &sse_tx,
                            "response.custom_tool_call_input.delta",
                            &json!({
                                "type": "response.custom_tool_call_input.delta",
                                "sequence_number": next_seq(&mut seq),
                                "item_id": item_id,
                                "call_id": call_id,
                                "output_index": idx,
                                "delta": arguments,
                            }),
                        )
                        .await;
                        let _ = send_sse_frame(
                            &sse_tx,
                            "response.custom_tool_call_input.done",
                            &json!({
                                "type": "response.custom_tool_call_input.done",
                                "sequence_number": next_seq(&mut seq),
                                "item_id": item_id,
                                "call_id": call_id,
                                "output_index": idx,
                                "input": arguments,
                            }),
                        )
                        .await;
                        let done_item = ResponseOutputItem::CustomToolCall {
                            id: item_id,
                            status: "completed".to_owned(),
                            call_id,
                            namespace,
                            name: bare_name,
                            input: arguments,
                        };
                        let _ = send_sse_frame(
                            &sse_tx,
                            "response.output_item.done",
                            &json!({
                                "type": "response.output_item.done",
                                "sequence_number": next_seq(&mut seq),
                                "output_index": idx,
                                "item": &done_item,
                            }),
                        )
                        .await;
                        finalized_items.push(done_item);
                    } else {
                        let (namespace, bare_name) = split_namespaced_tool_name(&name);
                        let item_id = format!("fc_{}", generate_short_nonce());
                        let added_item = ResponseOutputItem::FunctionCall {
                            id: item_id.clone(),
                            status: "in_progress".to_owned(),
                            call_id: call_id.clone(),
                            namespace: namespace.clone(),
                            name: bare_name.clone(),
                            arguments: String::new(),
                        };
                        let _ = send_sse_frame(
                            &sse_tx,
                            "response.output_item.added",
                            &json!({
                                "type": "response.output_item.added",
                                "sequence_number": next_seq(&mut seq),
                                "output_index": idx,
                                "item": &added_item,
                            }),
                        )
                        .await;
                        let _ = send_sse_frame(
                            &sse_tx,
                            "response.function_call_arguments.delta",
                            &json!({
                                "type": "response.function_call_arguments.delta",
                                "sequence_number": next_seq(&mut seq),
                                "item_id": item_id,
                                "output_index": idx,
                                "delta": arguments,
                            }),
                        )
                        .await;
                        let mut args_done = json!({
                            "type": "response.function_call_arguments.done",
                            "sequence_number": next_seq(&mut seq),
                            "item_id": item_id,
                            "output_index": idx,
                            "name": bare_name,
                            "arguments": arguments,
                        });
                        if let Some(ns) = &namespace
                            && let Some(obj) = args_done.as_object_mut()
                        {
                            obj.insert("namespace".to_owned(), json!(ns));
                        }
                        let _ = send_sse_frame(
                            &sse_tx,
                            "response.function_call_arguments.done",
                            &args_done,
                        )
                        .await;
                        let done_item = ResponseOutputItem::FunctionCall {
                            id: item_id,
                            status: "completed".to_owned(),
                            call_id,
                            namespace,
                            name: bare_name,
                            arguments,
                        };
                        let _ = send_sse_frame(
                            &sse_tx,
                            "response.output_item.done",
                            &json!({
                                "type": "response.output_item.done",
                                "sequence_number": next_seq(&mut seq),
                                "output_index": idx,
                                "item": &done_item,
                            }),
                        )
                        .await;
                        finalized_items.push(done_item);
                    }
                }
                TurnEvent::Completed { usage, .. } => {
                    final_usage = usage;
                    break;
                }
                TurnEvent::Failed(err) => {
                    failed_err = Some(err);
                    break;
                }
            }
        }

        // Close any still-open search/fetch items that never received a completion as failed
        for (_, (idx, ws_id, q)) in open_searches.drain() {
            let done_item = ResponseOutputItem::WebSearchCall {
                id: ws_id.clone(),
                status: "failed".to_owned(),
                action: Some(WebSearchAction {
                    action_type: "search".to_owned(),
                    query: q,
                    url: None,
                    pattern: None,
                    sources: None,
                }),
            };
            let _ = send_sse_frame(
                &sse_tx,
                "response.output_item.done",
                &json!({
                    "type": "response.output_item.done",
                    "sequence_number": next_seq(&mut seq),
                    "output_index": idx,
                    "item": &done_item,
                }),
            )
            .await;
            finalized_items.push(done_item);
        }
        for (_, (idx, ws_id, url, pat)) in open_fetches.drain() {
            let done_item = ResponseOutputItem::WebSearchCall {
                id: ws_id.clone(),
                status: "failed".to_owned(),
                action: Some(build_openai_web_fetch_action(url, pat)),
            };
            let _ = send_sse_frame(
                &sse_tx,
                "response.output_item.done",
                &json!({
                    "type": "response.output_item.done",
                    "sequence_number": next_seq(&mut seq),
                    "output_index": idx,
                    "item": &done_item,
                }),
            )
            .await;
            finalized_items.push(done_item);
        }

        close_active_reasoning(
            &sse_tx,
            &mut seq,
            &mut active_reasoning,
            opts.include_encrypted_reasoning,
            &mut finalized_items,
        )
        .await;
        let terminal_phase = if emitted_client_tool_item {
            "commentary"
        } else {
            "final_answer"
        };
        close_active_message(
            &sse_tx,
            &mut seq,
            &mut active_message,
            used_web_grounding,
            Some(terminal_phase),
            &mut finalized_items,
        )
        .await;

        if failed_err.is_none() && !open_client_tools.is_empty() {
            failed_err = Some(Arc::new(AcpError::UnclosedToolCallStream {
                protocol: "OpenAI Responses",
            }));
        }

        if let Some(acp_err) = failed_err {
            let gw_err = GatewayError::SharedAcp { source: acp_err };
            tracing::error!(error = ?gw_err, "OpenAI Responses SSE stream failed");
            let (_, code) = gw_err.stable_kind();
            resp.status = Cow::Borrowed("failed");
            resp.error = Some(ResponseInlineError {
                code: code.to_owned(),
                message: gw_err.openai_client_message(),
            });
            resp.output = finalized_items;
            let _ = send_sse_frame(
                &sse_tx,
                "response.failed",
                &json!({
                    "type": "response.failed",
                    "sequence_number": next_seq(&mut seq),
                    "response": &resp,
                }),
            )
            .await;
            return;
        }

        // Ensure at least an empty assistant message if nothing at all was emitted
        if finalized_items.is_empty() {
            let idx = output_index;
            let msg_id = format!("msg_{}", generate_short_nonce());
            let empty_item = ResponseOutputItem::Message {
                id: msg_id,
                status: "completed".to_owned(),
                role: "assistant".to_owned(),
                phase: Some(terminal_phase.to_owned()),
                content: vec![OutputMessageContentPart {
                    part_type: "output_text".to_owned(),
                    text: leading_ws_buf,
                    annotations: Vec::new(),
                }],
            };
            let _ = send_sse_frame(
                &sse_tx,
                "response.output_item.added",
                &json!({
                    "type": "response.output_item.added",
                    "sequence_number": next_seq(&mut seq),
                    "output_index": idx,
                    "item": &empty_item,
                }),
            )
            .await;
            let _ = send_sse_frame(
                &sse_tx,
                "response.output_item.done",
                &json!({
                    "type": "response.output_item.done",
                    "sequence_number": next_seq(&mut seq),
                    "output_index": idx,
                    "item": &empty_item,
                }),
            )
            .await;
            finalized_items.push(empty_item);
        }

        resp.status = Cow::Borrowed("completed");
        resp.output = finalized_items;
        resp.usage = Some(ResponsesUsage::from(final_usage));
        if resp.store {
            pool.store_response(resp.clone());
        }

        let _ = send_sse_frame(
            &sse_tx,
            "response.completed",
            &json!({
                "type": "response.completed",
                "sequence_number": next_seq(&mut seq),
                "response": &resp,
            }),
        )
        .await;
    });

    sse_body_response(sse_rx)
}

fn build_openai_client_tool_item(
    call_id: String,
    name: String,
    arguments: String,
    is_custom: bool,
    emit_tool_search_items: bool,
) -> ResponseOutputItem {
    if name == INTERNAL_CODEX_LOCAL_SHELL_TOOL {
        ResponseOutputItem::LocalShellCall {
            id: format!("lsh_{}", generate_short_nonce()),
            status: "completed".to_owned(),
            call_id,
            action: parse_local_shell_action(&arguments),
        }
    } else if emit_tool_search_items && name == INTERNAL_CODEX_TOOL_SEARCH_TOOL {
        ResponseOutputItem::ToolSearchCall {
            id: format!("tsc_{}", generate_short_nonce()),
            status: "completed".to_owned(),
            call_id,
            execution: "client".to_owned(),
            arguments: serde_json::from_str::<Value>(&arguments).unwrap_or_else(|_| json!({})),
        }
    } else if is_custom {
        let (namespace, bare_name) = split_namespaced_tool_name(&name);
        ResponseOutputItem::CustomToolCall {
            id: format!("ctc_{}", generate_short_nonce()),
            status: "completed".to_owned(),
            call_id,
            namespace,
            name: bare_name,
            input: arguments,
        }
    } else {
        let (namespace, bare_name) = split_namespaced_tool_name(&name);
        ResponseOutputItem::FunctionCall {
            id: format!("fc_{}", generate_short_nonce()),
            status: "completed".to_owned(),
            call_id,
            namespace,
            name: bare_name,
            arguments,
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ShellCommandField {
    Argv(Vec<String>),
    Single(String),
}

#[derive(Deserialize)]
struct RawLocalShellArgs {
    command: ShellCommandField,
    #[serde(default)]
    working_directory: Option<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

fn parse_local_shell_action(raw: &str) -> LocalShellAction {
    if let Ok(parsed) = serde_json::from_str::<RawLocalShellArgs>(raw) {
        let command = match parsed.command {
            ShellCommandField::Argv(v) if !v.is_empty() => v,
            ShellCommandField::Argv(_) => default_shell_wrap(""),
            ShellCommandField::Single(s) => default_shell_wrap(&s),
        };
        return LocalShellAction {
            action_type: "exec".to_owned(),
            command,
            working_directory: parsed.working_directory,
            timeout_ms: parsed.timeout_ms,
            env: parsed.env,
        };
    }
    LocalShellAction {
        action_type: "exec".to_owned(),
        command: default_shell_wrap(raw.trim()),
        working_directory: None,
        timeout_ms: None,
        env: BTreeMap::new(),
    }
}

fn default_shell_wrap(cmd: &str) -> Vec<String> {
    if cfg!(windows) {
        vec![
            "powershell.exe".to_owned(),
            "-NoProfile".to_owned(),
            "-Command".to_owned(),
            cmd.to_owned(),
        ]
    } else {
        vec!["sh".to_owned(), "-lc".to_owned(), cmd.to_owned()]
    }
}

fn build_openai_web_sources(
    links: &[liftgate_types::canonical::MarkdownLinkSpan],
) -> Vec<WebSearchSource> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for link in links {
        if seen.insert(link.url.clone()) {
            out.push(WebSearchSource {
                source_type: "url".to_owned(),
                url: link.url.clone(),
            });
        }
    }
    out
}

fn build_openai_web_fetch_action(url: String, pattern: Option<String>) -> WebSearchAction {
    if pattern.is_some() {
        WebSearchAction {
            action_type: "find_in_page".to_owned(),
            query: None,
            url: Some(url),
            pattern,
            sources: None,
        }
    } else {
        WebSearchAction {
            action_type: "open_page".to_owned(),
            query: None,
            url: Some(url),
            pattern: None,
            sources: None,
        }
    }
}

fn build_openai_url_annotations(text: &str) -> Vec<Value> {
    extract_markdown_links(text)
        .into_iter()
        .map(|link| {
            json!({
                "type": "url_citation",
                "start_index": link.start_char,
                "end_index": link.end_char,
                "title": link.title,
                "url": link.url,
            })
        })
        .collect()
}

async fn close_active_reasoning(
    sse_tx: &mpsc::Sender<Result<Bytes, Infallible>>,
    seq: &mut u64,
    active_reasoning: &mut Option<(usize, String, String)>,
    include_encrypted_reasoning: bool,
    finalized_items: &mut Vec<ResponseOutputItem>,
) {
    if let Some((idx, item_id, full_text)) = active_reasoning.take() {
        let _ = send_sse_frame(
            sse_tx,
            "response.reasoning_summary_text.done",
            &json!({
                "type": "response.reasoning_summary_text.done",
                "sequence_number": next_seq(seq),
                "item_id": item_id,
                "output_index": idx,
                "summary_index": 0,
                "text": full_text,
            }),
        )
        .await;
        let _ = send_sse_frame(
            sse_tx,
            "response.reasoning_summary_part.done",
            &json!({
                "type": "response.reasoning_summary_part.done",
                "sequence_number": next_seq(seq),
                "item_id": item_id,
                "output_index": idx,
                "summary_index": 0,
                "part": { "type": "summary_text", "text": full_text }
            }),
        )
        .await;
        let done_item = ResponseOutputItem::Reasoning {
            id: item_id,
            summary: vec![ReasoningSummaryPart {
                part_type: "summary_text".to_owned(),
                text: full_text,
            }],
            encrypted_content: include_encrypted_reasoning.then(|| "agy_reasoning_v1".to_owned()),
        };
        let _ = send_sse_frame(
            sse_tx,
            "response.output_item.done",
            &json!({
                "type": "response.output_item.done",
                "sequence_number": next_seq(seq),
                "output_index": idx,
                "item": &done_item,
            }),
        )
        .await;
        finalized_items.push(done_item);
    }
}

async fn close_active_message(
    sse_tx: &mpsc::Sender<Result<Bytes, Infallible>>,
    seq: &mut u64,
    active_message: &mut Option<(usize, String, String)>,
    emit_citations: bool,
    phase: Option<&str>,
    finalized_items: &mut Vec<ResponseOutputItem>,
) {
    if let Some((idx, msg_id, full_text)) = active_message.take() {
        let annotations = if emit_citations {
            build_openai_url_annotations(&full_text)
        } else {
            Vec::new()
        };
        for (ann_idx, ann) in annotations.iter().enumerate() {
            let _ = send_sse_frame(
                sse_tx,
                "response.output_text.annotation.added",
                &json!({
                    "type": "response.output_text.annotation.added",
                    "sequence_number": next_seq(seq),
                    "item_id": msg_id,
                    "output_index": idx,
                    "content_index": 0,
                    "annotation_index": ann_idx,
                    "annotation": ann,
                }),
            )
            .await;
        }
        let _ = send_sse_frame(
            sse_tx,
            "response.output_text.done",
            &json!({
                "type": "response.output_text.done",
                "sequence_number": next_seq(seq),
                "item_id": msg_id,
                "output_index": idx,
                "content_index": 0,
                "text": full_text,
                "logprobs": []
            }),
        )
        .await;
        let _ = send_sse_frame(
            sse_tx,
            "response.content_part.done",
            &json!({
                "type": "response.content_part.done",
                "sequence_number": next_seq(seq),
                "item_id": msg_id,
                "output_index": idx,
                "content_index": 0,
                "part": {
                    "type": "output_text",
                    "text": full_text,
                    "annotations": &annotations
                }
            }),
        )
        .await;
        let done_item = ResponseOutputItem::Message {
            id: msg_id,
            status: "completed".to_owned(),
            role: "assistant".to_owned(),
            phase: phase.map(str::to_owned),
            content: vec![OutputMessageContentPart {
                part_type: "output_text".to_owned(),
                text: full_text,
                annotations,
            }],
        };
        let _ = send_sse_frame(
            sse_tx,
            "response.output_item.done",
            &json!({
                "type": "response.output_item.done",
                "sequence_number": next_seq(seq),
                "output_index": idx,
                "item": &done_item,
            }),
        )
        .await;
        finalized_items.push(done_item);
    }
}

// ============================================================================
// Anthropic `/v1/messages` & `/v1/messages/count_tokens` Handlers
// ============================================================================

#[derive(Clone, Debug)]
struct AnthropicRenderOptions {
    emit_web_search: bool,
    emit_web_fetch: bool,
    query_hint: Option<String>,
}

async fn handle_anthropic_count_tokens<B: AcpBackend>(
    State(state): State<AppState<B>>,
    http_req: Request,
) -> Response {
    let req: AnthropicMessagesRequest = match read_authenticated_json_body(&state, http_req).await {
        Ok(parsed) => parsed,
        Err(err) => return err.into_anthropic_response(),
    };
    let input_tokens = estimate_anthropic_tokens(&req);
    Json(AnthropicCountTokensResponse { input_tokens }).into_response()
}

async fn handle_anthropic_messages<B: AcpBackend>(
    State(state): State<AppState<B>>,
    http_req: Request,
) -> Response {
    let req_uri_path = http_req.uri().path().to_owned();
    let req_headers = http_req.headers().clone();
    let raw_body = match read_authenticated_body(&state, http_req).await {
        Ok(body) => body,
        Err(err) => return err.into_anthropic_response(),
    };
    let req: AnthropicMessagesRequest = match serde_json::from_slice(&raw_body) {
        Ok(parsed) => parsed,
        Err(source) => {
            let err = GatewayError::from(RequestBodyError::from(source));
            record_unparsed_turn(
                &state.telemetry,
                TaskProtocol::AnthropicMessages,
                sniff_requested_model(&raw_body),
                None,
                &raw_body,
                &err,
            );
            return err.into_anthropic_response();
        }
    };
    let body_session_keys = extract_anthropic_body_session_keys(&req);
    let (mut resolved_provider, mut is_explicit_override) = match state
        .telemetry
        .provider_registry()
        .resolve_for_turn_request(&req_uri_path, &req_headers, &body_session_keys, None, None)
    {
        Ok(r) => r,
        Err(err) => {
            record_unroutable_turn(
                &state.telemetry,
                TaskProtocol::AnthropicMessages,
                Some(req.model.clone()),
                normalize_anthropic_request_with_options(req, true),
                &raw_body,
                &err,
            );
            return err.into_anthropic_response();
        }
    };

    let requested_model_echo = req.model.clone();

    let mut normalized = match normalize_anthropic_request_with_options(
        req,
        resolved_provider.optimization.strip_billing_noise,
    ) {
        Ok(n) => n,
        Err(err) => {
            let err = GatewayError::from(err);
            record_unparsed_turn(
                &state.telemetry,
                TaskProtocol::AnthropicMessages,
                Some(requested_model_echo.clone()),
                Some(resolved_provider.profile.id.as_str()),
                &raw_body,
                &err,
            );
            return err.into_anthropic_response();
        }
    };
    // Kept only to save requests that fail before normalization; free it before the turn runs.
    drop(raw_body);
    let conv_anchor =
        compute_conversation_anchor_key(normalized.detected_harness, &normalized.messages);
    if !is_explicit_override
        && body_session_keys.is_empty()
        && conv_anchor.is_some()
        && let Ok((anchored, explicit)) = state
            .telemetry
            .provider_registry()
            .resolve_for_turn_request(
                &req_uri_path,
                &req_headers,
                &body_session_keys,
                None,
                conv_anchor.as_deref(),
            )
    {
        resolved_provider = anchored;
        is_explicit_override = explicit;
    }

    let is_stream = normalized.stream;
    if matches!(
        resolved_provider.optimization.mode(),
        liftgate_types::provider::OptimizationMode::Passthrough
    ) {
        normalized.clear_injected_web_tools();
    }
    let render_opts = AnthropicRenderOptions {
        emit_web_search: normalized.enable_native_web_search
            && !normalized.gateway_web_search_injected,
        emit_web_fetch: normalized.enable_native_web_fetch
            && !normalized.gateway_web_fetch_injected,
        query_hint: extract_search_query_hint(&normalized.messages),
    };
    let msg_id = format!("msg_{}", generate_short_nonce());

    let turn_stream = match execute_provider_aware_turn_with_affinity(
        Arc::clone(&state.backend),
        Arc::clone(&state.pool),
        &state.telemetry,
        &state.config,
        resolved_provider,
        TaskProtocol::AnthropicMessages,
        normalized,
        msg_id.clone(),
        &req_headers,
        &body_session_keys,
        conv_anchor.as_deref(),
        is_explicit_override,
    )
    .await
    {
        Ok(s) => s,
        Err(err) => return err.into_anthropic_response(),
    };

    let model_name = if requested_model_echo.trim().is_empty() {
        turn_stream.resolved_model.as_str().to_owned()
    } else {
        requested_model_echo
    };

    if is_stream {
        stream_anthropic_messages(
            turn_stream,
            msg_id,
            model_name,
            render_opts,
            state.config.limits.channel_capacity().get(),
        )
    } else {
        collect_anthropic_messages(turn_stream, msg_id, model_name, render_opts).await
    }
}

async fn collect_anthropic_messages(
    mut turn: ActiveTurnStream,
    msg_id: String,
    model_name: String,
    opts: AnthropicRenderOptions,
) -> Response {
    let mut thinking_text = String::new();
    let mut content: Vec<AnthropicOutputBlock> = Vec::new();
    let mut current_text = String::new();
    let mut tool_uses: Vec<AnthropicOutputBlock> = Vec::new();
    let mut seen_searches: HashMap<String, Option<String>> = HashMap::new();
    let mut search_order: Vec<String> = Vec::new();
    let mut pending_fetch_srv_ids: Vec<(String, String)> = Vec::new();
    let mut web_search_requests: u64 = 0;
    let mut web_fetch_requests: u64 = 0;
    let mut final_usage = AcpUsage::default();
    let mut thinking_blocks: Vec<AnthropicOutputBlock> = Vec::new();

    while let Some(ev) = turn.rx.recv().await {
        match ev {
            TurnEvent::ThoughtDelta(delta) => thinking_text.push_str(&delta),
            TurnEvent::ThoughtSignature(sig) => {
                if !sig.is_empty() {
                    thinking_blocks.push(AnthropicOutputBlock::Thinking {
                        thinking: std::mem::take(&mut thinking_text),
                        signature: sig,
                    });
                }
            }
            TurnEvent::RedactedThinking(data) => {
                if !thinking_text.is_empty() {
                    thinking_blocks.push(AnthropicOutputBlock::Thinking {
                        thinking: std::mem::take(&mut thinking_text),
                        signature: ANTHROPIC_THOUGHT_SIGNATURE.to_owned(),
                    });
                }
                if !data.is_empty() {
                    thinking_blocks.push(AnthropicOutputBlock::RedactedThinking { data });
                }
            }
            TurnEvent::WebSearch {
                call_id,
                status,
                query,
            } => {
                if opts.emit_web_search {
                    match seen_searches.entry(call_id.clone()) {
                        std::collections::hash_map::Entry::Vacant(v) => {
                            search_order.push(call_id);
                            v.insert(query);
                            web_search_requests = web_search_requests.saturating_add(1);
                        }
                        std::collections::hash_map::Entry::Occupied(mut o) => {
                            if query.is_some() {
                                o.insert(query);
                            }
                        }
                    }
                } else if status == "completed" {
                    web_search_requests = web_search_requests.saturating_add(1);
                }
            }
            TurnEvent::WebFetchStart {
                call_id,
                url,
                pattern: _,
            } => {
                if opts.emit_web_fetch {
                    if !current_text.trim().is_empty() {
                        content.push(AnthropicOutputBlock::Text {
                            text: current_text.trim().to_owned(),
                        });
                        current_text.clear();
                    }
                    let srv_id = ensure_srvtoolu_id(&call_id);
                    web_fetch_requests = web_fetch_requests.saturating_add(1);
                    pending_fetch_srv_ids.push((srv_id.clone(), url.clone()));
                    content.push(AnthropicOutputBlock::ServerToolUse {
                        id: srv_id,
                        name: "web_fetch".to_owned(),
                        input: json!({ "url": url }),
                    });
                }
            }
            TurnEvent::WebFetchComplete {
                call_id,
                pattern: _,
                outcome,
            } => {
                if opts.emit_web_fetch {
                    let srv_id = ensure_srvtoolu_id(&call_id);
                    if let Some(pos) = pending_fetch_srv_ids
                        .iter()
                        .position(|(id, _)| id == &srv_id)
                    {
                        pending_fetch_srv_ids.remove(pos);
                    } else {
                        if !current_text.trim().is_empty() {
                            content.push(AnthropicOutputBlock::Text {
                                text: current_text.trim().to_owned(),
                            });
                            current_text.clear();
                        }
                        let outcome_url = outcome.url().to_owned();
                        web_fetch_requests = web_fetch_requests.saturating_add(1);
                        content.push(AnthropicOutputBlock::ServerToolUse {
                            id: srv_id.clone(),
                            name: "web_fetch".to_owned(),
                            input: json!({ "url": outcome_url }),
                        });
                    }
                    content.push(AnthropicOutputBlock::WebFetchToolResult {
                        tool_use_id: srv_id,
                        content: build_anthropic_web_fetch_result_content(&outcome),
                    });
                } else {
                    web_fetch_requests = web_fetch_requests.saturating_add(1);
                }
            }
            TurnEvent::TextDelta(delta) => current_text.push_str(&delta),
            TurnEvent::CommentaryBoundary
            | TurnEvent::ClientToolCallStart { .. }
            | TurnEvent::ClientToolCallDelta { .. } => {}
            TurnEvent::ClientToolCall {
                call_id,
                name,
                arguments,
                ..
            } => {
                let input_val: Value = serde_json::from_str(&arguments)
                    .unwrap_or_else(|_| json!({ "raw": arguments }));
                tool_uses.push(AnthropicOutputBlock::ToolUse {
                    id: ensure_toolu_id(&call_id),
                    name,
                    input: input_val,
                });
            }
            TurnEvent::Completed { usage, .. } => {
                final_usage = usage;
                break;
            }
            TurnEvent::Failed(err) => {
                return GatewayError::SharedAcp { source: err }.into_anthropic_response();
            }
        }
    }

    for (srv_id, url) in pending_fetch_srv_ids {
        let synth_outcome = WebFetchOutcome::Error {
            url,
            error_code: "url_not_accessible",
            message: "web fetch did not complete before turn ended".to_owned(),
        };
        content.push(AnthropicOutputBlock::WebFetchToolResult {
            tool_use_id: srv_id,
            content: build_anthropic_web_fetch_result_content(&synth_outcome),
        });
    }

    let mut ordered_blocks = Vec::new();
    if !thinking_text.is_empty() {
        thinking_blocks.push(AnthropicOutputBlock::Thinking {
            thinking: thinking_text,
            signature: ANTHROPIC_THOUGHT_SIGNATURE.to_owned(),
        });
    }
    ordered_blocks.extend(thinking_blocks);

    if !search_order.is_empty() {
        let search_results = build_anthropic_web_search_results(&current_text);
        for cid in &search_order {
            let srv_id = ensure_srvtoolu_id(cid);
            let q = seen_searches
                .get(cid)
                .and_then(Clone::clone)
                .or_else(|| opts.query_hint.clone())
                .unwrap_or_default();
            ordered_blocks.push(AnthropicOutputBlock::ServerToolUse {
                id: srv_id.clone(),
                name: "web_search".to_owned(),
                input: json!({ "query": q }),
            });
            ordered_blocks.push(AnthropicOutputBlock::WebSearchToolResult {
                tool_use_id: srv_id,
                content: search_results.clone(),
            });
        }
    }

    ordered_blocks.extend(content);

    let has_tools = !tool_uses.is_empty();
    let trimmed = current_text.trim();
    if !trimmed.is_empty() || (!has_tools && ordered_blocks.is_empty()) {
        ordered_blocks.push(AnthropicOutputBlock::Text {
            text: if has_tools {
                trimmed.to_owned()
            } else {
                current_text
            },
        });
    }
    ordered_blocks.extend(tool_uses);

    let stop_reason = if has_tools {
        Cow::Borrowed("tool_use")
    } else {
        Cow::Borrowed("end_turn")
    };

    let mut usage = AnthropicUsage::from(final_usage);
    if web_search_requests > 0 || web_fetch_requests > 0 {
        usage.server_tool_use = Some(AnthropicServerToolUsage {
            web_search_requests,
            web_fetch_requests,
        });
    }

    Json(AnthropicMessagesResponse {
        id: msg_id,
        object_type: Cow::Borrowed("message"),
        role: Cow::Borrowed("assistant"),
        model: model_name,
        content: ordered_blocks,
        stop_reason: Some(stop_reason),
        stop_sequence: None,
        usage,
    })
    .into_response()
}

fn stream_anthropic_messages(
    mut turn: ActiveTurnStream,
    msg_id: String,
    model_name: String,
    opts: AnthropicRenderOptions,
    channel_cap: usize,
) -> Response {
    let (sse_tx, sse_rx) = mpsc::channel::<Result<Bytes, Infallible>>(channel_cap);

    tokio::spawn(async move {
        let mut message_started = false;
        let mut next_block_idx: usize = 0;
        let mut active_thinking_idx: Option<usize> = None;
        let mut active_text_idx: Option<usize> = None;
        let mut active_thinking_has_sig = false;
        let mut leading_ws = String::new();
        let mut emitted_any_block = false;
        let mut has_tool_use = false;
        let mut emitted_search_srv_ids: HashSet<String> = HashSet::new();
        let mut pending_search_result_srv_ids: Vec<String> = Vec::new();
        let mut pending_fetch_srv_ids: Vec<(String, String)> = Vec::new();
        let mut open_tool_blocks: HashMap<String, usize> = HashMap::new();
        let mut post_search_text_buf = String::new();
        let mut web_search_requests: u64 = 0;
        let mut web_fetch_requests: u64 = 0;
        let mut final_usage = AcpUsage::default();

        loop {
            let ev = tokio::select! {
                biased;
                () = sse_tx.closed() => return,
                maybe_ev = turn.rx.recv() => match maybe_ev {
                    Some(ev) => ev,
                    None => break,
                },
            };
            match ev {
                TurnEvent::ThoughtDelta(delta) => {
                    if active_text_idx.is_some()
                        || !pending_search_result_srv_ids.is_empty()
                        || !post_search_text_buf.is_empty()
                    {
                        continue;
                    }
                    let idx = match active_thinking_idx {
                        Some(idx) => idx,
                        None => {
                            if !ensure_anthropic_message_started(
                                &sse_tx,
                                &mut message_started,
                                &msg_id,
                                &model_name,
                            )
                            .await
                            {
                                return;
                            }
                            let idx = next_block_idx;
                            next_block_idx += 1;
                            active_thinking_idx = Some(idx);
                            emitted_any_block = true;
                            let _ = send_sse_frame(
                                &sse_tx,
                                "content_block_start",
                                &json!({
                                    "type": "content_block_start",
                                    "index": idx,
                                    "content_block": { "type": "thinking", "thinking": "" }
                                }),
                            )
                            .await;
                            idx
                        }
                    };
                    if !send_sse_frame(
                        &sse_tx,
                        "content_block_delta",
                        &json!({
                            "type": "content_block_delta",
                            "index": idx,
                            "delta": { "type": "thinking_delta", "thinking": delta }
                        }),
                    )
                    .await
                    {
                        return;
                    }
                }
                TurnEvent::ThoughtSignature(sig) => {
                    if sig.is_empty()
                        || active_text_idx.is_some()
                        || !pending_search_result_srv_ids.is_empty()
                        || !post_search_text_buf.is_empty()
                    {
                        continue;
                    }
                    let idx = match active_thinking_idx {
                        Some(idx) => idx,
                        None => {
                            if !ensure_anthropic_message_started(
                                &sse_tx,
                                &mut message_started,
                                &msg_id,
                                &model_name,
                            )
                            .await
                            {
                                return;
                            }
                            let idx = next_block_idx;
                            next_block_idx += 1;
                            active_thinking_idx = Some(idx);
                            emitted_any_block = true;
                            let _ = send_sse_frame(
                                &sse_tx,
                                "content_block_start",
                                &json!({
                                    "type": "content_block_start",
                                    "index": idx,
                                    "content_block": { "type": "thinking", "thinking": "" }
                                }),
                            )
                            .await;
                            idx
                        }
                    };
                    active_thinking_has_sig = true;
                    if !send_sse_frame(
                        &sse_tx,
                        "content_block_delta",
                        &json!({
                            "type": "content_block_delta",
                            "index": idx,
                            "delta": { "type": "signature_delta", "signature": sig }
                        }),
                    )
                    .await
                    {
                        return;
                    }
                    close_anthropic_thinking(
                        &sse_tx,
                        &mut active_thinking_idx,
                        &mut active_thinking_has_sig,
                    )
                    .await;
                }
                TurnEvent::RedactedThinking(data) => {
                    if data.is_empty()
                        || active_text_idx.is_some()
                        || !pending_search_result_srv_ids.is_empty()
                        || !post_search_text_buf.is_empty()
                    {
                        continue;
                    }
                    if !ensure_anthropic_message_started(
                        &sse_tx,
                        &mut message_started,
                        &msg_id,
                        &model_name,
                    )
                    .await
                    {
                        return;
                    }
                    close_anthropic_thinking(
                        &sse_tx,
                        &mut active_thinking_idx,
                        &mut active_thinking_has_sig,
                    )
                    .await;
                    let idx = next_block_idx;
                    next_block_idx += 1;
                    emitted_any_block = true;
                    let _ = send_sse_frame(
                        &sse_tx,
                        "content_block_start",
                        &json!({
                            "type": "content_block_start",
                            "index": idx,
                            "content_block": { "type": "redacted_thinking", "data": data }
                        }),
                    )
                    .await;
                    let _ = send_sse_frame(
                        &sse_tx,
                        "content_block_stop",
                        &json!({ "type": "content_block_stop", "index": idx }),
                    )
                    .await;
                }
                TurnEvent::WebSearch {
                    call_id,
                    status,
                    query,
                } => {
                    if opts.emit_web_search {
                        let srv_id = ensure_srvtoolu_id(&call_id);
                        if emitted_search_srv_ids.insert(srv_id.clone()) {
                            if !ensure_anthropic_message_started(
                                &sse_tx,
                                &mut message_started,
                                &msg_id,
                                &model_name,
                            )
                            .await
                            {
                                return;
                            }
                            close_anthropic_thinking(
                                &sse_tx,
                                &mut active_thinking_idx,
                                &mut active_thinking_has_sig,
                            )
                            .await;
                            close_anthropic_text(&sse_tx, &mut active_text_idx).await;

                            let resolved_q = query
                                .or_else(|| opts.query_hint.clone())
                                .unwrap_or_default();
                            emit_anthropic_server_tool_use(
                                &sse_tx,
                                &mut next_block_idx,
                                &srv_id,
                                "web_search",
                                &json!({ "query": resolved_q }),
                            )
                            .await;
                            emitted_any_block = true;
                            web_search_requests = web_search_requests.saturating_add(1);
                            pending_search_result_srv_ids.push(srv_id);
                        }
                    } else if status == "completed" {
                        web_search_requests = web_search_requests.saturating_add(1);
                    }
                }
                TurnEvent::WebFetchStart {
                    call_id,
                    url,
                    pattern: _,
                } => {
                    if !opts.emit_web_fetch {
                        continue;
                    }
                    if !ensure_anthropic_message_started(
                        &sse_tx,
                        &mut message_started,
                        &msg_id,
                        &model_name,
                    )
                    .await
                    {
                        return;
                    }
                    flush_pending_anthropic_searches(
                        &sse_tx,
                        &mut next_block_idx,
                        &mut pending_search_result_srv_ids,
                        &mut post_search_text_buf,
                        &mut emitted_any_block,
                    )
                    .await;
                    close_anthropic_thinking(
                        &sse_tx,
                        &mut active_thinking_idx,
                        &mut active_thinking_has_sig,
                    )
                    .await;
                    close_anthropic_text(&sse_tx, &mut active_text_idx).await;

                    let srv_id = ensure_srvtoolu_id(&call_id);
                    emit_anthropic_server_tool_use(
                        &sse_tx,
                        &mut next_block_idx,
                        &srv_id,
                        "web_fetch",
                        &json!({ "url": url }),
                    )
                    .await;
                    pending_fetch_srv_ids.push((srv_id, url));
                    emitted_any_block = true;
                    web_fetch_requests = web_fetch_requests.saturating_add(1);
                }
                TurnEvent::WebFetchComplete {
                    call_id,
                    pattern: _,
                    outcome,
                } => {
                    if !opts.emit_web_fetch {
                        web_fetch_requests = web_fetch_requests.saturating_add(1);
                        continue;
                    }
                    if !ensure_anthropic_message_started(
                        &sse_tx,
                        &mut message_started,
                        &msg_id,
                        &model_name,
                    )
                    .await
                    {
                        return;
                    }
                    let srv_id = ensure_srvtoolu_id(&call_id);
                    if let Some(pos) = pending_fetch_srv_ids
                        .iter()
                        .position(|(id, _)| id == &srv_id)
                    {
                        pending_fetch_srv_ids.remove(pos);
                    } else {
                        flush_pending_anthropic_searches(
                            &sse_tx,
                            &mut next_block_idx,
                            &mut pending_search_result_srv_ids,
                            &mut post_search_text_buf,
                            &mut emitted_any_block,
                        )
                        .await;
                        close_anthropic_thinking(
                            &sse_tx,
                            &mut active_thinking_idx,
                            &mut active_thinking_has_sig,
                        )
                        .await;
                        close_anthropic_text(&sse_tx, &mut active_text_idx).await;
                        let outcome_url = outcome.url().to_owned();
                        emit_anthropic_server_tool_use(
                            &sse_tx,
                            &mut next_block_idx,
                            &srv_id,
                            "web_fetch",
                            &json!({ "url": outcome_url }),
                        )
                        .await;
                        web_fetch_requests = web_fetch_requests.saturating_add(1);
                    }
                    let result_content = build_anthropic_web_fetch_result_content(&outcome);
                    let idx = next_block_idx;
                    next_block_idx += 1;
                    emitted_any_block = true;
                    let _ = send_sse_frame(
                        &sse_tx,
                        "content_block_start",
                        &json!({
                            "type": "content_block_start",
                            "index": idx,
                            "content_block": {
                                "type": "web_fetch_tool_result",
                                "tool_use_id": srv_id,
                                "content": result_content
                            }
                        }),
                    )
                    .await;
                    let _ = send_sse_frame(
                        &sse_tx,
                        "content_block_stop",
                        &json!({ "type": "content_block_stop", "index": idx }),
                    )
                    .await;
                }
                TurnEvent::TextDelta(delta) => {
                    close_anthropic_thinking(
                        &sse_tx,
                        &mut active_thinking_idx,
                        &mut active_thinking_has_sig,
                    )
                    .await;

                    // Buffer post-search prose until completion so we can populate
                    // `web_search_tool_result.content` with actual `[Title](https://...)` hits
                    // right before emitting the `text` content block.
                    if !pending_search_result_srv_ids.is_empty() {
                        post_search_text_buf.push_str(&delta);
                        continue;
                    }

                    if active_text_idx.is_none() && delta.trim().is_empty() {
                        leading_ws.push_str(&delta);
                        continue;
                    }
                    let effective = if !leading_ws.is_empty() {
                        let mut combined = std::mem::take(&mut leading_ws);
                        combined.push_str(&delta);
                        combined
                    } else {
                        delta
                    };
                    let idx = match active_text_idx {
                        Some(idx) => idx,
                        None => {
                            if !ensure_anthropic_message_started(
                                &sse_tx,
                                &mut message_started,
                                &msg_id,
                                &model_name,
                            )
                            .await
                            {
                                return;
                            }
                            let idx = next_block_idx;
                            next_block_idx += 1;
                            active_text_idx = Some(idx);
                            emitted_any_block = true;
                            let _ = send_sse_frame(
                                &sse_tx,
                                "content_block_start",
                                &json!({
                                    "type": "content_block_start",
                                    "index": idx,
                                    "content_block": { "type": "text", "text": "" }
                                }),
                            )
                            .await;
                            idx
                        }
                    };
                    if !send_sse_frame(
                        &sse_tx,
                        "content_block_delta",
                        &json!({
                            "type": "content_block_delta",
                            "index": idx,
                            "delta": { "type": "text_delta", "text": effective }
                        }),
                    )
                    .await
                    {
                        return;
                    }
                }
                TurnEvent::ClientToolCallStart { call_id, name, .. } => {
                    if !ensure_anthropic_message_started(
                        &sse_tx,
                        &mut message_started,
                        &msg_id,
                        &model_name,
                    )
                    .await
                    {
                        return;
                    }
                    leading_ws.clear();
                    flush_pending_anthropic_searches(
                        &sse_tx,
                        &mut next_block_idx,
                        &mut pending_search_result_srv_ids,
                        &mut post_search_text_buf,
                        &mut emitted_any_block,
                    )
                    .await;
                    close_anthropic_thinking(
                        &sse_tx,
                        &mut active_thinking_idx,
                        &mut active_thinking_has_sig,
                    )
                    .await;
                    close_anthropic_text(&sse_tx, &mut active_text_idx).await;

                    has_tool_use = true;
                    emitted_any_block = true;
                    let idx = next_block_idx;
                    next_block_idx += 1;
                    let toolu_id = ensure_toolu_id(&call_id);
                    if !send_sse_frame(
                        &sse_tx,
                        "content_block_start",
                        &json!({
                            "type": "content_block_start",
                            "index": idx,
                            "content_block": {
                                "type": "tool_use",
                                "id": toolu_id,
                                "name": name,
                                "input": {}
                            }
                        }),
                    )
                    .await
                    {
                        return;
                    }
                    open_tool_blocks.insert(call_id, idx);
                }
                TurnEvent::CommentaryBoundary | TurnEvent::ClientToolCallDelta { .. } => {}
                TurnEvent::ClientToolCall {
                    call_id,
                    name,
                    arguments,
                    ..
                } => {
                    if !ensure_anthropic_message_started(
                        &sse_tx,
                        &mut message_started,
                        &msg_id,
                        &model_name,
                    )
                    .await
                    {
                        return;
                    }
                    leading_ws.clear();
                    flush_pending_anthropic_searches(
                        &sse_tx,
                        &mut next_block_idx,
                        &mut pending_search_result_srv_ids,
                        &mut post_search_text_buf,
                        &mut emitted_any_block,
                    )
                    .await;
                    close_anthropic_thinking(
                        &sse_tx,
                        &mut active_thinking_idx,
                        &mut active_thinking_has_sig,
                    )
                    .await;
                    close_anthropic_text(&sse_tx, &mut active_text_idx).await;

                    has_tool_use = true;
                    emitted_any_block = true;
                    let idx = if let Some(opened_idx) = open_tool_blocks.remove(&call_id) {
                        opened_idx
                    } else {
                        let idx = next_block_idx;
                        next_block_idx += 1;
                        let toolu_id = ensure_toolu_id(&call_id);
                        let _ = send_sse_frame(
                            &sse_tx,
                            "content_block_start",
                            &json!({
                                "type": "content_block_start",
                                "index": idx,
                                "content_block": {
                                    "type": "tool_use",
                                    "id": toolu_id,
                                    "name": name,
                                    "input": {}
                                }
                            }),
                        )
                        .await;
                        idx
                    };
                    let partial_json = match serde_json::from_str::<Value>(&arguments) {
                        Ok(Value::Object(_)) => arguments,
                        _ => json!({ "raw": arguments }).to_string(),
                    };
                    let _ = send_sse_frame(
                        &sse_tx,
                        "content_block_delta",
                        &json!({
                            "type": "content_block_delta",
                            "index": idx,
                            "delta": {
                                "type": "input_json_delta",
                                "partial_json": partial_json
                            }
                        }),
                    )
                    .await;
                    let _ = send_sse_frame(
                        &sse_tx,
                        "content_block_stop",
                        &json!({
                            "type": "content_block_stop",
                            "index": idx
                        }),
                    )
                    .await;
                }
                TurnEvent::Completed { usage, .. } => {
                    final_usage = usage;
                    break;
                }
                TurnEvent::Failed(acp_err) => {
                    let gw_err = GatewayError::SharedAcp { source: acp_err };
                    tracing::error!(
                        error = ?gw_err,
                        message_started,
                        "Anthropic Messages SSE stream failed"
                    );
                    let error_type = gw_err.anthropic_error_type();
                    let _ = send_sse_frame(
                        &sse_tx,
                        "error",
                        &json!({
                            "type": "error",
                            "error": {
                                "type": error_type,
                                "message": gw_err.anthropic_client_message()
                            }
                        }),
                    )
                    .await;
                    return;
                }
            }
        }

        if !open_tool_blocks.is_empty() {
            let gw_err = GatewayError::SharedAcp {
                source: Arc::new(AcpError::UnclosedToolCallStream {
                    protocol: "Anthropic Messages",
                }),
            };
            tracing::error!(
                error = ?gw_err,
                open_blocks = open_tool_blocks.len(),
                "Anthropic Messages SSE stream ended with unclosed tool_use block"
            );
            let error_type = gw_err.anthropic_error_type();
            let _ = send_sse_frame(
                &sse_tx,
                "error",
                &json!({
                    "type": "error",
                    "error": {
                        "type": error_type,
                        "message": gw_err.anthropic_client_message()
                    }
                }),
            )
            .await;
            return;
        }

        if !ensure_anthropic_message_started(&sse_tx, &mut message_started, &msg_id, &model_name)
            .await
        {
            return;
        }

        flush_pending_anthropic_searches(
            &sse_tx,
            &mut next_block_idx,
            &mut pending_search_result_srv_ids,
            &mut post_search_text_buf,
            &mut emitted_any_block,
        )
        .await;
        for (srv_id, url) in pending_fetch_srv_ids.drain(..) {
            close_anthropic_thinking(
                &sse_tx,
                &mut active_thinking_idx,
                &mut active_thinking_has_sig,
            )
            .await;
            close_anthropic_text(&sse_tx, &mut active_text_idx).await;
            let synth_outcome = WebFetchOutcome::Error {
                url,
                error_code: "url_not_accessible",
                message: "web fetch did not complete before turn ended".to_owned(),
            };
            let result_content = build_anthropic_web_fetch_result_content(&synth_outcome);
            let idx = next_block_idx;
            next_block_idx += 1;
            emitted_any_block = true;
            let _ = send_sse_frame(
                &sse_tx,
                "content_block_start",
                &json!({
                    "type": "content_block_start",
                    "index": idx,
                    "content_block": {
                        "type": "web_fetch_tool_result",
                        "tool_use_id": srv_id,
                        "content": result_content
                    }
                }),
            )
            .await;
            let _ = send_sse_frame(
                &sse_tx,
                "content_block_stop",
                &json!({ "type": "content_block_stop", "index": idx }),
            )
            .await;
        }
        close_anthropic_thinking(
            &sse_tx,
            &mut active_thinking_idx,
            &mut active_thinking_has_sig,
        )
        .await;
        close_anthropic_text(&sse_tx, &mut active_text_idx).await;

        if !emitted_any_block {
            let idx = next_block_idx;
            let _ = send_sse_frame(
                &sse_tx,
                "content_block_start",
                &json!({
                    "type": "content_block_start",
                    "index": idx,
                    "content_block": { "type": "text", "text": "" }
                }),
            )
            .await;
            if !leading_ws.is_empty() {
                let _ = send_sse_frame(
                    &sse_tx,
                    "content_block_delta",
                    &json!({
                        "type": "content_block_delta",
                        "index": idx,
                        "delta": { "type": "text_delta", "text": leading_ws }
                    }),
                )
                .await;
            }
            let _ = send_sse_frame(
                &sse_tx,
                "content_block_stop",
                &json!({ "type": "content_block_stop", "index": idx }),
            )
            .await;
        }

        let stop_reason = if has_tool_use { "tool_use" } else { "end_turn" };
        let mut usage = AnthropicUsage::from(final_usage);
        if web_search_requests > 0 || web_fetch_requests > 0 {
            usage.server_tool_use = Some(AnthropicServerToolUsage {
                web_search_requests,
                web_fetch_requests,
            });
        }

        let _ = send_sse_frame(
            &sse_tx,
            "message_delta",
            &json!({
                "type": "message_delta",
                "delta": {
                    "stop_reason": stop_reason,
                    "stop_sequence": null
                },
                "usage": usage
            }),
        )
        .await;
        let _ = send_sse_frame(&sse_tx, "message_stop", &json!({ "type": "message_stop" })).await;
    });

    sse_body_response(sse_rx)
}

async fn ensure_anthropic_message_started(
    sse_tx: &mpsc::Sender<Result<Bytes, Infallible>>,
    message_started: &mut bool,
    msg_id: &str,
    model_name: &str,
) -> bool {
    if *message_started {
        return true;
    }
    *message_started = true;
    send_sse_frame(
        sse_tx,
        "message_start",
        &json!({
            "type": "message_start",
            "message": {
                "id": msg_id,
                "type": "message",
                "role": "assistant",
                "model": model_name,
                "content": [],
                "stop_reason": null,
                "stop_sequence": null,
                "usage": {
                    "input_tokens": 0,
                    "cache_creation_input_tokens": 0,
                    "cache_read_input_tokens": 0,
                    "output_tokens": 1
                }
            }
        }),
    )
    .await
}

async fn emit_anthropic_server_tool_use(
    sse_tx: &mpsc::Sender<Result<Bytes, Infallible>>,
    next_block_idx: &mut usize,
    srv_id: &str,
    tool_name: &str,
    input_obj: &Value,
) {
    let idx = *next_block_idx;
    *next_block_idx += 1;
    let input_json = serde_json::to_string(input_obj).unwrap_or_else(|_| "{}".to_owned());
    let _ = send_sse_frame(
        sse_tx,
        "content_block_start",
        &json!({
            "type": "content_block_start",
            "index": idx,
            "content_block": {
                "type": "server_tool_use",
                "id": srv_id,
                "name": tool_name,
                "input": {}
            }
        }),
    )
    .await;
    let _ = send_sse_frame(
        sse_tx,
        "content_block_delta",
        &json!({
            "type": "content_block_delta",
            "index": idx,
            "delta": {
                "type": "input_json_delta",
                "partial_json": input_json
            }
        }),
    )
    .await;
    let _ = send_sse_frame(
        sse_tx,
        "content_block_stop",
        &json!({ "type": "content_block_stop", "index": idx }),
    )
    .await;
}

async fn flush_pending_anthropic_searches(
    sse_tx: &mpsc::Sender<Result<Bytes, Infallible>>,
    next_block_idx: &mut usize,
    pending_srv_ids: &mut Vec<String>,
    buffered_text: &mut String,
    emitted_any_block: &mut bool,
) {
    if pending_srv_ids.is_empty() {
        return;
    }
    let results = build_anthropic_web_search_results(buffered_text);
    for srv_id in pending_srv_ids.drain(..) {
        let idx = *next_block_idx;
        *next_block_idx += 1;
        *emitted_any_block = true;
        let _ = send_sse_frame(
            sse_tx,
            "content_block_start",
            &json!({
                "type": "content_block_start",
                "index": idx,
                "content_block": {
                    "type": "web_search_tool_result",
                    "tool_use_id": srv_id,
                    "content": &results
                }
            }),
        )
        .await;
        let _ = send_sse_frame(
            sse_tx,
            "content_block_stop",
            &json!({ "type": "content_block_stop", "index": idx }),
        )
        .await;
    }

    let trimmed = buffered_text.trim();
    if !trimmed.is_empty() {
        let text_to_emit = std::mem::take(buffered_text);
        let idx = *next_block_idx;
        *next_block_idx += 1;
        *emitted_any_block = true;
        let _ = send_sse_frame(
            sse_tx,
            "content_block_start",
            &json!({
                "type": "content_block_start",
                "index": idx,
                "content_block": { "type": "text", "text": "" }
            }),
        )
        .await;
        let _ = send_sse_frame(
            sse_tx,
            "content_block_delta",
            &json!({
                "type": "content_block_delta",
                "index": idx,
                "delta": { "type": "text_delta", "text": text_to_emit }
            }),
        )
        .await;
        let _ = send_sse_frame(
            sse_tx,
            "content_block_stop",
            &json!({ "type": "content_block_stop", "index": idx }),
        )
        .await;
    } else {
        buffered_text.clear();
    }
}

fn build_anthropic_web_search_results(text: &str) -> Vec<AnthropicWebSearchResultItem> {
    let mut seen_urls = HashSet::new();
    let mut items = Vec::new();
    for link in extract_markdown_links(text) {
        if seen_urls.insert(link.url.clone()) {
            items.push(AnthropicWebSearchResultItem {
                item_type: Cow::Borrowed("web_search_result"),
                title: link.title,
                url: link.url,
                encrypted_content: "agy_grounded_v1".to_owned(),
                page_age: None,
            });
            if items.len() >= 10 {
                break;
            }
        }
    }
    items
}

fn build_anthropic_web_fetch_result_content(outcome: &WebFetchOutcome) -> Value {
    match outcome {
        WebFetchOutcome::Provider { content, .. } => content.clone(),
        WebFetchOutcome::Success {
            url,
            title,
            media_type,
            content,
        } => json!({
            "type": "web_fetch_result",
            "url": url,
            "retrieved_at": iso8601_utc_now(),
            "content": {
                "type": "document",
                "title": title,
                "source": {
                    "type": "text",
                    "media_type": media_type,
                    "data": content
                }
            }
        }),
        WebFetchOutcome::Error { error_code, .. } => json!({
            "type": "web_fetch_tool_result_error",
            "error_code": error_code
        }),
    }
}

fn sanitize_call_suffix(raw: &str) -> String {
    let stripped = raw
        .strip_prefix("srvtoolu_")
        .or_else(|| raw.strip_prefix("call_"))
        .unwrap_or(raw);
    let cleaned: String = stripped
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    if cleaned.is_empty() {
        generate_short_nonce()
    } else {
        cleaned
    }
}

fn ensure_toolu_id(raw: &str) -> String {
    if raw.starts_with("toolu_") {
        raw.to_owned()
    } else {
        format!("toolu_{}", raw.strip_prefix("call_").unwrap_or(raw))
    }
}

fn ensure_srvtoolu_id(raw: &str) -> String {
    if raw.starts_with("srvtoolu_") {
        raw.to_owned()
    } else {
        format!("srvtoolu_{}", sanitize_call_suffix(raw))
    }
}

async fn close_anthropic_thinking(
    sse_tx: &mpsc::Sender<Result<Bytes, Infallible>>,
    active_thinking_idx: &mut Option<usize>,
    active_thinking_has_sig: &mut bool,
) {
    if let Some(idx) = active_thinking_idx.take() {
        let had_sig = std::mem::replace(active_thinking_has_sig, false);
        if !had_sig {
            let _ = send_sse_frame(
                sse_tx,
                "content_block_delta",
                &json!({
                    "type": "content_block_delta",
                    "index": idx,
                    "delta": {
                        "type": "signature_delta",
                        "signature": ANTHROPIC_THOUGHT_SIGNATURE
                    }
                }),
            )
            .await;
        }
        let _ = send_sse_frame(
            sse_tx,
            "content_block_stop",
            &json!({ "type": "content_block_stop", "index": idx }),
        )
        .await;
    }
}

async fn close_anthropic_text(
    sse_tx: &mpsc::Sender<Result<Bytes, Infallible>>,
    active_text_idx: &mut Option<usize>,
) {
    if let Some(idx) = active_text_idx.take() {
        let _ = send_sse_frame(
            sse_tx,
            "content_block_stop",
            &json!({ "type": "content_block_stop", "index": idx }),
        )
        .await;
    }
}

// ============================================================================
// Shared Auth, Time & SSE Framing Helpers
// ============================================================================

fn check_auth(headers: &HeaderMap, expected_key: Option<&str>) -> Result<(), GatewayError> {
    let Some(expected) = expected_key.filter(|k| !k.is_empty()) else {
        return Ok(());
    };

    if let Some(x_key) = headers.get("x-api-key").and_then(|v| v.to_str().ok())
        && x_key.trim() == expected
    {
        return Ok(());
    }

    if let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        && auth
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("bearer "))
        && let Some(token) = auth.get(7..)
        && token.trim() == expected
    {
        return Ok(());
    }

    Err(GatewayError::Unauthorized)
}

fn parse_content_length_hint(
    headers: &HeaderMap,
    max_body: usize,
) -> Result<Option<usize>, GatewayError> {
    let Some(raw) = headers.get(header::CONTENT_LENGTH) else {
        return Ok(None);
    };
    let trimmed = raw
        .to_str()
        .map_err(|_| RequestBodyError::InvalidContentLength)?
        .trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(RequestBodyError::InvalidContentLength.into());
    }
    let len = trimmed
        .parse::<usize>()
        .map_err(|_| GatewayError::PayloadTooLarge {
            max_bytes: max_body,
        })?;
    if len > max_body {
        return Err(GatewayError::PayloadTooLarge {
            max_bytes: max_body,
        });
    }
    Ok(Some(len))
}

async fn read_authenticated_json_body<T: serde::de::DeserializeOwned, B: AcpBackend>(
    state: &AppState<B>,
    req: Request,
) -> Result<T, GatewayError> {
    let buf = read_authenticated_body(state, req).await?;
    Ok(serde_json::from_slice(&buf).map_err(RequestBodyError::from)?)
}

/// Authenticates `req` and reads its body within the configured size and time limits.
async fn read_authenticated_body<B: AcpBackend>(
    state: &AppState<B>,
    req: Request,
) -> Result<Vec<u8>, GatewayError> {
    check_auth(req.headers(), state.config.api_key.as_deref())?;

    let max_body = state.config.limits.max_body_bytes().get();
    let header_length_hint = parse_content_length_hint(req.headers(), max_body)?;

    let timeout_secs = state.config.limits.turn_timeout_secs().get();
    let turn_timeout = Duration::from_secs(timeout_secs);
    let read_deadline = tokio::time::Instant::now() + turn_timeout.min(MAX_BODY_READ_TIMEOUT);

    let mut body = req.into_body();
    let body_exact_hint = match axum::body::HttpBody::size_hint(&body).exact() {
        Some(exact_u64) => {
            let exact = usize::try_from(exact_u64).map_err(|_| GatewayError::PayloadTooLarge {
                max_bytes: max_body,
            })?;
            if exact > max_body {
                return Err(GatewayError::PayloadTooLarge {
                    max_bytes: max_body,
                });
            }
            Some(exact)
        }
        None => None,
    };
    let exact_length_hint = header_length_hint.or(body_exact_hint);

    let mut buf = Vec::with_capacity(
        exact_length_hint
            .unwrap_or(0)
            .min(INITIAL_BODY_ALLOC_CAP_BYTES),
    );

    loop {
        let next_frame =
            tokio::time::timeout_at(read_deadline, http_body_util::BodyExt::frame(&mut body))
                .await
                .map_err(|_| RequestBodyError::ReadTimeout)?;
        let Some(frame_res) = next_frame else {
            break;
        };
        let frame = frame_res.map_err(|source| RequestBodyError::ReadFrame { source })?;
        let Ok(chunk) = frame.into_data() else {
            continue;
        };
        if chunk.is_empty() {
            continue;
        }
        let next_len = buf.len().saturating_add(chunk.len());
        if next_len > max_body {
            return Err(GatewayError::PayloadTooLarge {
                max_bytes: max_body,
            });
        }
        if let Some(exact) = exact_length_hint
            && next_len > exact
        {
            return Err(RequestBodyError::ExceededContentLength.into());
        }
        buf.extend_from_slice(&chunk);
    }

    if let Some(exact) = header_length_hint
        && buf.len() != exact
    {
        return Err(RequestBodyError::ContentLengthMismatch.into());
    }

    Ok(buf)
}

const fn next_seq(seq: &mut u64) -> u64 {
    let cur = *seq;
    *seq += 1;
    cur
}

async fn send_sse_frame<T: serde::Serialize>(
    tx: &mpsc::Sender<Result<Bytes, Infallible>>,
    event_name: &str,
    payload: &T,
) -> bool {
    let Ok(json_str) = serde_json::to_string(payload) else {
        return false;
    };
    let mut frame = String::with_capacity(event_name.len() + json_str.len() + 16);
    frame.push_str("event: ");
    frame.push_str(event_name);
    frame.push_str("\ndata: ");
    frame.push_str(&json_str);
    frame.push_str("\n\n");
    tx.send(Ok(Bytes::from(frame))).await.is_ok()
}

fn sse_body_response(rx: mpsc::Receiver<Result<Bytes, Infallible>>) -> Response {
    let (hb_tx, hb_rx) = mpsc::channel::<Result<Bytes, Infallible>>(32);
    tokio::spawn(async move {
        let mut rx = rx;
        let mut heartbeat = tokio::time::interval(Duration::from_secs(15));
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Consume the immediate initial tick so normal fast streams emit zero extra frames.
        let _ = heartbeat.tick().await;
        loop {
            tokio::select! {
                biased;
                () = hb_tx.closed() => break,
                maybe_frame = rx.recv() => {
                    match maybe_frame {
                        Some(frame) => {
                            if hb_tx.send(frame).await.is_err() {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                _ = heartbeat.tick() => {
                    if hb_tx.send(Ok(Bytes::from_static(b": keep-alive\n\n"))).await.is_err() {
                        break;
                    }
                }
            }
        }
    });
    let body = axum::body::Body::from_stream(ReceiverStream::new(hb_rx));
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/event-stream; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
            (header::CONNECTION, "keep-alive"),
        ],
        body,
    )
        .into_response()
}

fn unix_timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn iso8601_utc_now() -> String {
    let total_secs = unix_timestamp_secs();
    let days = i64::try_from(total_secs / 86_400).unwrap_or(0);
    let rem = total_secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = u64::try_from(z - era * 146_097).unwrap_or(0);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = i64::try_from(yoe).unwrap_or(0) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z")
}

// ============================================================================
// Companion Frontend Telemetry Endpoints, Static SPA Hosting & CORS Middleware
// ============================================================================

fn extract_query_api_key(uri: &Uri) -> Option<&str> {
    let query = uri.query()?;
    for pair in query.split('&') {
        if let Some(val) = pair.strip_prefix("api_key=") {
            return Some(val);
        }
    }
    None
}

fn check_auth_with_query(
    headers: &HeaderMap,
    uri: &Uri,
    expected_key: Option<&str>,
) -> Result<(), GatewayError> {
    if check_auth(headers, expected_key).is_ok() {
        return Ok(());
    }
    if let (Some(q), Some(exp)) = (
        extract_query_api_key(uri),
        expected_key.filter(|k| !k.is_empty()),
    ) && q.trim() == exp
    {
        return Ok(());
    }
    Err(GatewayError::Unauthorized)
}

fn build_telemetry_snapshot<B: AcpBackend>(state: &AppState<B>) -> GatewayTelemetrySnapshot {
    let acp_process = state.backend.process_telemetry(
        state.config.default_model.as_str(),
        state.config.acp_mode.as_str(),
    );
    let session_pool = state.pool.snapshot();
    let (metrics, cache_telemetry, active_tasks, recent_tasks) = state.telemetry.snapshot_tasks();
    let elastic_io = state.telemetry.elastic_io_snapshot();
    let registry = state.telemetry.provider_registry();
    let crate::provider_runtime::ProviderSnapshot {
        active_provider,
        optimization_mode,
        optimization_policy,
        providers,
    } = registry.snapshot();
    let agy_models = state.backend.available_models();
    let active_prov_id =
        liftgate_types::provider::ProviderId::try_new(&active_provider).unwrap_or_default();
    let (_, available_models) =
        registry.models_for_provider(&active_prov_id, &agy_models, &state.config.default_model);

    GatewayTelemetrySnapshot {
        generated_at_unix_ms: unix_timestamp_ms(),
        gateway_version: Cow::Borrowed(env!("CARGO_PKG_VERSION")),
        active_provider,
        optimization_mode,
        optimization_policy,
        providers,
        vision_offload_enabled: state.config.vision_offload.load(Ordering::Relaxed),
        mcp_tool_bridge_enabled: state.config.mcp_tool_bridge.load(Ordering::Relaxed),
        acp_process,
        session_pool,
        metrics,
        cache_telemetry,
        elastic_io,
        tool_call_telemetry: state.telemetry.tool_call_summary(),
        context_capture: state.telemetry.context_capture_summary(),
        usage: state.telemetry.usage_summary(),
        auto_update: state.telemetry.auto_update_summary(),
        active_tasks,
        recent_tasks,
        available_models,
    }
}

async fn handle_telemetry_snapshot<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(err) = check_auth_with_query(&headers, &uri, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }
    Json(build_telemetry_snapshot(&state)).into_response()
}

async fn handle_telemetry_events<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(err) = check_auth_with_query(&headers, &uri, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }

    let cap = state.config.limits.channel_capacity().get();
    let (sse_tx, sse_rx) = mpsc::channel::<Result<Bytes, Infallible>>(cap);
    let mut notify_rx = state.telemetry.subscribe();
    let mut shutdown_rx = state.telemetry.subscribe_shutdown();
    if *shutdown_rx.borrow() {
        return sse_body_response(sse_rx);
    }

    tokio::spawn(async move {
        let initial = build_telemetry_snapshot(&state);
        if !send_sse_frame(&sse_tx, "snapshot", &initial).await {
            return;
        }

        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let _ = tick.tick().await;

        loop {
            tokio::select! {
                biased;
                () = sse_tx.closed() => return,
                () = wait_shutdown_signal(&mut shutdown_rx) => return,
                recv_res = notify_rx.recv() => {
                    if matches!(recv_res, Err(tokio::sync::broadcast::error::RecvError::Closed)) {
                        return;
                    }
                    let snap = build_telemetry_snapshot(&state);
                    if !send_sse_frame(&sse_tx, "snapshot", &snap).await {
                        return;
                    }
                }
                _ = tick.tick() => {
                    let snap = build_telemetry_snapshot(&state);
                    if !send_sse_frame(&sse_tx, "snapshot", &snap).await {
                        return;
                    }
                }
            }
        }
    });

    sse_body_response(sse_rx)
}

async fn wait_shutdown_signal(rx: &mut tokio::sync::watch::Receiver<bool>) {
    let _ = rx.wait_for(|&stop| stop).await;
}

async fn handle_close_idle_session<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    uri: Uri,
) -> Response {
    if let Err(err) = check_auth_with_query(&headers, &uri, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }

    let closed = state.pool.close_idle_session(&session_id, &*state.backend);
    if closed {
        state.telemetry.notify_change();
    }
    Json(json!({ "closed": closed, "session_id": session_id })).into_response()
}

#[derive(Deserialize)]
struct VisionOffloadTogglePayload {
    #[serde(default)]
    enabled: Option<bool>,
}

fn parse_query_bool_param(uri: &Uri, param_key: &str) -> Result<Option<bool>, &'static str> {
    let Some(query) = uri.query() else {
        return Ok(None);
    };
    for pair in query.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        if k == param_key {
            return match v.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "on" | "yes" => Ok(Some(true)),
                "0" | "false" | "off" | "no" => Ok(Some(false)),
                _ => Err("invalid boolean query value (expected `true` or `false`)"),
            };
        }
    }
    Ok(None)
}

async fn handle_set_vision_offload<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    if let Err(err) = check_auth_with_query(&headers, &uri, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }

    let query_opt = match parse_query_bool_param(&uri, "enabled") {
        Ok(opt) => opt,
        Err(msg) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": {
                        "message": msg,
                        "type": "invalid_request_error",
                    }
                })),
            )
                .into_response();
        }
    };
    let body_opt = if query_opt.is_none() && !body.iter().all(u8::is_ascii_whitespace) {
        match serde_json::from_slice::<VisionOffloadTogglePayload>(&body) {
            Ok(parsed) => parsed.enabled,
            Err(err) => {
                return GatewayError::from(RequestBodyError::from(err)).into_openai_response();
            }
        }
    } else {
        None
    };

    let next = match query_opt.or(body_opt) {
        Some(explicit) => {
            state
                .config
                .vision_offload
                .store(explicit, Ordering::Release);
            explicit
        }
        None => !state
            .config
            .vision_offload
            .fetch_xor(true, Ordering::AcqRel),
    };
    if let Some(ref settings_path) = state.config.settings_path {
        crate::telemetry::sync_settings_json_bool_field(settings_path, "vision_offload", next);
    }
    state.telemetry.notify_change();
    Json(json!({ "vision_offload_enabled": next })).into_response()
}

async fn handle_set_mcp_tool_bridge<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    if let Err(err) = check_auth_with_query(&headers, &uri, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }

    let query_opt = match parse_query_bool_param(&uri, "enabled") {
        Ok(opt) => opt,
        Err(msg) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": {
                        "message": msg,
                        "type": "invalid_request_error",
                    }
                })),
            )
                .into_response();
        }
    };
    let body_opt = if query_opt.is_none() && !body.iter().all(u8::is_ascii_whitespace) {
        match serde_json::from_slice::<VisionOffloadTogglePayload>(&body) {
            Ok(parsed) => parsed.enabled,
            Err(err) => {
                return GatewayError::from(RequestBodyError::from(err)).into_openai_response();
            }
        }
    } else {
        None
    };

    let next = match query_opt.or(body_opt) {
        Some(explicit) => {
            state
                .config
                .mcp_tool_bridge
                .store(explicit, Ordering::Release);
            explicit
        }
        None => !state
            .config
            .mcp_tool_bridge
            .fetch_xor(true, Ordering::AcqRel),
    };
    if let Some(ref settings_path) = state.config.settings_path {
        crate::telemetry::sync_settings_json_bool_field(settings_path, "mcp_tool_bridge", next);
    }
    state.telemetry.notify_change();
    Json(json!({ "mcp_tool_bridge_enabled": next })).into_response()
}

async fn handle_get_low_cache_hits<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(err) = check_auth_with_query(&headers, &uri, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }
    Json(state.telemetry.low_cache_hits()).into_response()
}

async fn handle_get_low_cache_hit_detail<B: AcpBackend>(
    State(state): State<AppState<B>>,
    Path(task_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(err) = check_auth_with_query(&headers, &uri, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }
    match state.telemetry.low_cache_hit_detail(task_id.trim()) {
        Some(detail) => Json(detail).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({
                "error": {
                    "message": format!("low-cache diagnostic record `{}` not found", task_id.trim()),
                    "type": "not_found_error",
                }
            })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct ClearLowCachePayload {
    #[serde(default)]
    reset_totals: Option<bool>,
}

async fn handle_clear_low_cache_hits<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    if let Err(err) = check_auth_with_query(&headers, &uri, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }

    let query_opt = match parse_query_bool_param(&uri, "reset_totals") {
        Ok(opt) => opt,
        Err(msg) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": {
                        "message": msg,
                        "type": "invalid_request_error",
                    }
                })),
            )
                .into_response();
        }
    };
    let body_opt = if query_opt.is_none() && !body.iter().all(u8::is_ascii_whitespace) {
        match serde_json::from_slice::<ClearLowCachePayload>(&body) {
            Ok(parsed) => parsed.reset_totals,
            Err(err) => {
                return GatewayError::from(RequestBodyError::from(err)).into_openai_response();
            }
        }
    } else {
        None
    };

    let summary = state
        .telemetry
        .clear_low_cache_hits(query_opt.or(body_opt).unwrap_or(false));
    Json(summary).into_response()
}

#[derive(Deserialize)]
struct CacheConfigUpdatePayload {
    #[serde(default)]
    max_low_cache_records: Option<usize>,
    #[serde(default)]
    low_cache_threshold_bps: Option<u16>,
    #[serde(default)]
    low_cache_threshold_pct: Option<u8>,
    #[serde(default)]
    capture_request_details: Option<bool>,
}

async fn handle_set_cache_config<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    if let Err(err) = check_auth_with_query(&headers, &uri, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }

    let parsed: CacheConfigUpdatePayload = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(err) => {
            return GatewayError::from(RequestBodyError::from(err)).into_openai_response();
        }
    };

    let next_limit = match parsed.max_low_cache_records {
        Some(raw) => match LowCacheRecordLimit::try_new(raw) {
            Ok(valid) => Some(valid),
            Err(err) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error": {
                            "message": err.to_string(),
                            "type": "invalid_request_error",
                        }
                    })),
                )
                    .into_response();
            }
        },
        None => None,
    };

    let next_threshold = if let Some(bps) = parsed.low_cache_threshold_bps {
        match CacheHitThresholdBps::try_new(bps) {
            Ok(valid) => Some(valid),
            Err(err) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error": {
                            "message": err.to_string(),
                            "type": "invalid_request_error",
                        }
                    })),
                )
                    .into_response();
            }
        }
    } else if let Some(pct) = parsed.low_cache_threshold_pct {
        match CacheHitThresholdBps::try_from_percent(pct) {
            Ok(valid) => Some(valid),
            Err(err) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error": {
                            "message": err.to_string(),
                            "type": "invalid_request_error",
                        }
                    })),
                )
                    .into_response();
            }
        }
    } else {
        None
    };

    let summary = state.telemetry.update_cache_config(
        next_limit,
        next_threshold,
        parsed.capture_request_details,
    );
    Json(summary).into_response()
}

/// `GET /api/telemetry/quota[?provider=<id>][&refresh=1]`: plan quota of every enabled
/// stateful provider, read through its official CLI. Per-provider failures are reported inside
/// the body, so the endpoint answers `200` whenever the request itself is valid.
async fn handle_get_quota<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(err) = check_auth_with_query(&headers, &uri, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }
    // Every read may start provider CLIs and returns account data, so a cross-origin page must
    // not trigger one. Browsers send `GET`s without `Origin` (and to a plain-HTTP host without
    // `Sec-Fetch-*`), so a keyless gateway also requires a host DNS rebinding cannot reach,
    // whoever asks.
    let keyed = state.config.api_key.is_some();
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .or_else(|| uri.authority().map(|a| a.as_str()))
        .unwrap_or_default();
    if !(keyed || rebinding_safe_host(host))
        || !dashboard_origin_ok(&headers, keyed)
        || !quota_client_ok(&headers, host, keyed)
    {
        return forbidden_origin_response();
    }
    // `?provider=` names no provider: rejected, never read as "every provider".
    let only = match raw_query_param(&uri, "provider") {
        None => None,
        Some(raw) => match liftgate_types::provider::ProviderId::try_new(raw) {
            Ok(id) => Some(id),
            Err(_) => return invalid_provider_id_response(),
        },
    };
    let force =
        query_param(&uri, "refresh").is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let ctx = crate::quota::QuotaContext {
        agy: state.backend.agy_launch(),
        cwd: state
            .config
            .isolated_session_cwd
            .clone()
            .unwrap_or_else(std::env::temp_dir),
        limits: liftgate_provider_quota::QuotaLimits::default(),
    };
    let report =
        crate::quota::read_quota_report(state.telemetry.provider_registry(), ctx, only, force)
            .await;
    Json(report).into_response()
}

/// The trimmed value of `key` in the query string, empty included.
fn raw_query_param<'a>(uri: &'a Uri, key: &str) -> Option<&'a str> {
    uri.query()?.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        (k == key).then_some(v.trim())
    })
}

/// Header the dashboard sends with quota reads, and that direct clients of a keyless gateway
/// on a non-loopback address must send too (any value).
const QUOTA_CLIENT_HEADER: &str = "x-liftgate-client";

/// Over plain HTTP to a non-loopback address, a browser sends neither `Origin` nor
/// `Sec-Fetch-Site` on a cross-site no-CORS `GET` (`<img src>`), so any page could start the
/// CLIs of a keyless gateway there; and a page on another port of the same address is
/// `same-site`. Without `Origin`, such a request must be `same-origin` (or user-initiated,
/// `none`) or carry [`QUOTA_CLIENT_HEADER`], which a no-CORS request cannot send: a page can
/// only add it after a CORS preflight, and then its `Origin` shows. Loopback hosts are exempt:
/// browsers always send `Sec-Fetch-Site` to them, and loopback pages may use the gateway.
fn quota_client_ok(headers: &HeaderMap, host: &str, api_key_configured: bool) -> bool {
    let site = headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    api_key_configured
        || headers.contains_key(header::ORIGIN)
        || site.eq_ignore_ascii_case("same-origin")
        || site.eq_ignore_ascii_case("none")
        || is_loopback_host(&authority_host(host))
        || headers
            .get(QUOTA_CLIENT_HEADER)
            .is_some_and(|v| !v.is_empty())
}

fn telemetry_error(status: StatusCode, kind: &'static str, message: String) -> Response {
    (
        status,
        Json(json!({
            "error": {
                "message": message,
                "type": kind,
            }
        })),
    )
        .into_response()
}

async fn handle_get_tool_calls<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(err) = check_auth_with_query(&headers, &uri, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }
    let since = match query_param(&uri, "since").map(str::parse::<u64>) {
        None => None,
        Some(Ok(rev)) => Some(rev),
        Some(Err(_)) => {
            return telemetry_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "`since` must be a non-negative integer revision".to_owned(),
            );
        }
    };
    Json(state.telemetry.tool_calls(since)).into_response()
}

async fn handle_get_tool_call_detail<B: AcpBackend>(
    State(state): State<AppState<B>>,
    Path(call_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(err) = check_auth_with_query(&headers, &uri, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }
    match state.telemetry.tool_call_detail(call_id.trim()) {
        Some(detail) => Json(detail).into_response(),
        None => telemetry_error(
            StatusCode::NOT_FOUND,
            "not_found_error",
            format!("tool call `{}` is not in the buffer", call_id.trim()),
        ),
    }
}

async fn handle_get_session_tool_catalog<B: AcpBackend>(
    State(state): State<AppState<B>>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(err) = check_auth_with_query(&headers, &uri, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }
    let session_id = session_id.trim();
    let Some((handle, model_id)) = state.pool.mcp_handle_for(session_id) else {
        return telemetry_error(
            StatusCode::NOT_FOUND,
            "not_found_error",
            format!("session `{session_id}` is not in the pool or has no MCP tool bridge"),
        );
    };
    let sample = state.telemetry.session_context_sample(session_id);
    Json(build_session_tool_catalog(
        session_id, &handle, model_id, sample,
    ))
    .into_response()
}

async fn handle_get_context_captures<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(err) = check_auth_with_query(&headers, &uri, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }
    Json(state.telemetry.context_captures()).into_response()
}

async fn handle_get_context_capture_detail<B: AcpBackend>(
    State(state): State<AppState<B>>,
    Path(task_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(err) = check_auth_with_query(&headers, &uri, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }
    let task_id = task_id.trim().to_owned();
    let telemetry = Arc::clone(&state.telemetry);
    let lookup_id = task_id.clone();
    let loaded =
        tokio::task::spawn_blocking(move || telemetry.context_capture_detail(&lookup_id)).await;
    let not_found = || {
        telemetry_error(
            StatusCode::NOT_FOUND,
            "not_found_error",
            format!("no full-context capture for `{task_id}`"),
        )
    };
    match loaded {
        Ok(Ok(Some(detail))) => Json(detail).into_response(),
        Ok(Ok(None)) => not_found(),
        Ok(Err(ContextCaptureIoError::Read { source, .. }))
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            not_found()
        }
        Ok(Err(err)) => {
            tracing::warn!(error = ?err, "failed to load full-context capture");
            telemetry_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "api_error",
                "the capture file could not be read".to_owned(),
            )
        }
        Err(err) => {
            tracing::warn!(error = ?err, "full-context capture loader task failed");
            telemetry_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "api_error",
                "the capture file could not be read".to_owned(),
            )
        }
    }
}

async fn handle_get_usage<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(err) = check_auth_with_query(&headers, &uri, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }
    let range = match (query_param(&uri, "from"), query_param(&uri, "to")) {
        (None, None) => None,
        (Some(from), Some(to)) => match (from.parse::<u64>(), to.parse::<u64>()) {
            (Ok(from), Ok(to)) if from < to => Some((from, to)),
            _ => {
                return telemetry_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    "`from` and `to` must be unix-ms instants with `from` before `to`".to_owned(),
                );
            }
        },
        _ => {
            return telemetry_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "`from` and `to` must be given together".to_owned(),
            );
        }
    };
    Json(state.telemetry.usage_report(range)).into_response()
}

/// Parses `bounds` (`t0,t1,…` in unix ms, commas optionally percent-encoded): two to
/// [`MAX_SERIES_BOUNDS`] strictly ascending instants.
fn parse_series_bounds(raw: &str) -> Result<Vec<u64>, String> {
    let raw = raw.replace("%2C", ",").replace("%2c", ",");
    let mut bounds: Vec<u64> = Vec::new();
    for part in raw.split(',') {
        if bounds.len() >= MAX_SERIES_BOUNDS {
            return Err(format!(
                "`bounds` takes at most {MAX_SERIES_BOUNDS} instants"
            ));
        }
        let Ok(bound) = part.trim().parse::<u64>() else {
            return Err("`bounds` must be comma-separated unix-ms instants".to_owned());
        };
        if bounds.last().is_some_and(|last| *last >= bound) {
            return Err("`bounds` must be strictly ascending".to_owned());
        }
        bounds.push(bound);
    }
    if bounds.len() < 2 {
        return Err("`bounds` needs at least two instants".to_owned());
    }
    Ok(bounds)
}

async fn handle_get_usage_series<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(err) = check_auth_with_query(&headers, &uri, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }
    match query_param(&uri, "bounds").map(parse_series_bounds) {
        Some(Ok(bounds)) => Json(state.telemetry.usage_series(&bounds)).into_response(),
        Some(Err(message)) => {
            telemetry_error(StatusCode::BAD_REQUEST, "invalid_request_error", message)
        }
        None => telemetry_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "`bounds` is required: comma-separated, ascending unix-ms instants".to_owned(),
        ),
    }
}

async fn handle_reset_usage<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(err) = check_auth_with_query(&headers, &uri, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }
    let telemetry = Arc::clone(&state.telemetry);
    match tokio::task::spawn_blocking(move || telemetry.reset_usage()).await {
        Ok(summary) => Json(summary).into_response(),
        Err(err) => {
            tracing::warn!(error = ?err, "usage reset task failed");
            telemetry_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "api_error",
                "usage could not be reset".to_owned(),
            )
        }
    }
}

async fn handle_get_pricing<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(err) = check_auth_with_query(&headers, &uri, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }
    let catalog = state.backend.available_models();
    Json(state.telemetry.pricing_report(&catalog)).into_response()
}

/// `POST /api/telemetry/pricing`: `price: null` restores the default price of `key`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelPriceUpdatePayload {
    key: String,
    #[serde(default)]
    price: Option<ModelPrice>,
}

async fn handle_set_model_price<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    if let Err(err) = check_auth_with_query(&headers, &uri, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }
    let parsed: ModelPriceUpdatePayload = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(err) => {
            return GatewayError::from(RequestBodyError::from(err)).into_openai_response();
        }
    };
    let key = parsed.key.trim().to_owned();
    if key.is_empty() || key.len() > MAX_PRICING_KEY_BYTES {
        return telemetry_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            format!("`key` must be 1 to {MAX_PRICING_KEY_BYTES} bytes"),
        );
    }
    if let Some(Err(err)) = parsed.price.as_ref().map(ModelPrice::validate) {
        return telemetry_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            err.to_string(),
        );
    }
    let telemetry = Arc::clone(&state.telemetry);
    let price = parsed.price;
    let outcome =
        tokio::task::spawn_blocking(move || telemetry.set_custom_price(&key, price)).await;
    match outcome {
        Ok(PriceUpdate::Changed | PriceUpdate::Unchanged) => {
            let catalog = state.backend.available_models();
            Json(state.telemetry.pricing_report(&catalog)).into_response()
        }
        Ok(PriceUpdate::Full) => telemetry_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "too many custom prices; remove one before adding another".to_owned(),
        ),
        Err(err) => {
            tracing::warn!(error = ?err, "model price update task failed");
            telemetry_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "api_error",
                "price could not be saved".to_owned(),
            )
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContextCaptureUpdatePayload {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    capture_failures: Option<bool>,
    #[serde(default)]
    max_records: Option<usize>,
    #[serde(default)]
    max_total_mib: Option<usize>,
}

async fn handle_set_context_capture<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    if let Err(err) = check_auth_with_query(&headers, &uri, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }
    let parsed: ContextCaptureUpdatePayload = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(err) => {
            return GatewayError::from(RequestBodyError::from(err)).into_openai_response();
        }
    };
    let max_records = match parsed.max_records.map(ContextCaptureRecordLimit::try_new) {
        None => None,
        Some(Ok(limit)) => Some(limit),
        Some(Err(err)) => {
            return telemetry_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                err.to_string(),
            );
        }
    };
    let max_disk = match parsed.max_total_mib.map(ContextCaptureDiskMib::try_new) {
        None => None,
        Some(Ok(quota)) => Some(quota),
        Some(Err(err)) => {
            return telemetry_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                err.to_string(),
            );
        }
    };
    let telemetry = Arc::clone(&state.telemetry);
    let updated = tokio::task::spawn_blocking(move || {
        telemetry.update_context_capture(ContextCaptureUpdate {
            enabled: parsed.enabled,
            capture_failures: parsed.capture_failures,
            max_records,
            max_disk,
        })
    })
    .await;
    match updated {
        Ok(summary) => Json(summary).into_response(),
        Err(err) => {
            tracing::warn!(error = ?err, "full-context capture settings task failed");
            telemetry_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "api_error",
                "capture settings could not be applied".to_owned(),
            )
        }
    }
}

async fn handle_clear_context_captures<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(err) = check_auth_with_query(&headers, &uri, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }
    let telemetry = Arc::clone(&state.telemetry);
    match tokio::task::spawn_blocking(move || telemetry.clear_context_captures()).await {
        Ok(summary) => Json(summary).into_response(),
        Err(err) => {
            tracing::warn!(error = ?err, "full-context capture clear task failed");
            telemetry_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "api_error",
                "captures could not be cleared".to_owned(),
            )
        }
    }
}

async fn handle_admin_shutdown<B: AcpBackend>(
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

async fn handle_ui_static<B: AcpBackend>(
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

/// Path of the plan-quota endpoint.
const QUOTA_PATH: &str = "/api/telemetry/quota";

/// Every response on the quota path (answers, refusals, `405`s and CORS preflights alike) is
/// `Cache-Control: no-store`: account data and the guards' verdicts must never come from an
/// HTTP cache. Outermost, so nothing answers around it.
async fn no_store_for_quota(req: Request, next: Next) -> Response {
    let quota = req.uri().path() == QUOTA_PATH;
    let mut resp = next.run(req).await;
    if quota {
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    resp
}

async fn cors_middleware(req: Request, next: Next) -> Response {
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

#[derive(Deserialize)]
struct SetActiveProviderPayload {
    provider_id: String,
}

#[derive(Deserialize)]
struct TestProviderPayload {
    provider_id: String,
}

#[derive(Deserialize)]
struct SetOptimizationPayload {
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    policy: Option<liftgate_types::provider::OptimizationPolicy>,
}

async fn handle_get_providers<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(err) = check_auth_with_query(&headers, &uri, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }
    Json(state.telemetry.provider_registry().snapshot()).into_response()
}

async fn handle_set_active_provider<B: AcpBackend>(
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
    if let Err(err) = state.telemetry.provider_registry().set_active_provider(&id) {
        return registry_error_response(err);
    }
    state.telemetry.notify_change();
    Json(json!({ "ok": true, "active_provider": id.as_str() })).into_response()
}

async fn handle_set_optimization_policy<B: AcpBackend>(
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
    if let Err(err) = state
        .telemetry
        .provider_registry()
        .set_optimization_policy(next_policy.clone())
    {
        return registry_error_response(err);
    }
    state.telemetry.notify_change();
    Json(json!({
        "ok": true,
        "optimization_mode": mode,
        "optimization_policy": next_policy,
    }))
    .into_response()
}

async fn handle_test_provider<B: AcpBackend>(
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
    match registry.probe_provider(&id, state.backend.as_ref()).await {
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

async fn handle_reload_providers<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
) -> Response {
    if let Err(err) = check_auth(&headers, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }
    match state.telemetry.provider_registry().reload_from_disk() {
        Ok(reloaded) => {
            let registry = state.telemetry.provider_registry();
            registry.forget_removed_quota(&registry.profiles_with_effective_proxy());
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
fn dashboard_origin_ok(headers: &HeaderMap, api_key_configured: bool) -> bool {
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
fn authority_host(authority: &str) -> String {
    let without_port = match authority.rsplit_once(':') {
        Some((h, port)) if port.bytes().all(|b| b.is_ascii_digit()) => h,
        _ => authority,
    };
    without_port.trim_matches(['[', ']']).to_ascii_lowercase()
}

fn is_loopback_host(host: &str) -> bool {
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// A loopback or IP-literal `authority`: a page served under another name cannot rebind to it.
fn rebinding_safe_host(authority: &str) -> bool {
    let host = authority_host(authority);
    is_loopback_host(&host) || host.parse::<std::net::IpAddr>().is_ok()
}

fn forbidden_origin_response() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({ "error": { "type": "permission_error", "code": "cross_origin_rejected", "message": "this request must come from the dashboard origin" } })),
    )
        .into_response()
}

#[derive(Deserialize)]
struct UpsertProviderPayload {
    profile: liftgate_types::provider::ProviderProfileConfig,
    /// `None` keeps the stored key, `""` removes it, anything else stores it (write-only).
    #[serde(default)]
    api_key: Option<String>,
    /// Reject when a provider with this id already exists.
    #[serde(default)]
    create: bool,
}

#[derive(Deserialize)]
struct SetProviderEnabledPayload {
    provider_id: String,
    enabled: bool,
}

async fn handle_get_provider_templates<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(err) = check_auth_with_query(&headers, &uri, state.config.api_key.as_deref()) {
        return err.into_openai_response();
    }
    let templates: Vec<_> = liftgate_types::provider::ProviderDriverKind::ALL
        .iter()
        .map(|driver| {
            let placeholder = liftgate_types::provider::ProviderId::try_new(driver.as_str().replace('_', "-"))
                .unwrap_or_default();
            json!({
                "driver": driver,
                "display_name": driver.display_name(),
                "family": driver.family(),
                "profile": liftgate_types::provider::ProviderProfileConfig::builtin(placeholder, *driver),
            })
        })
        .collect();
    Json(json!({ "templates": templates })).into_response()
}

async fn handle_get_provider_detail<B: AcpBackend>(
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
    Json(json!({
        "profile": profile,
        "builtin": liftgate_types::provider::ProviderId::is_builtin_id_or_alias(id.as_str()),
        "has_stored_key": registry.has_stored_key(&id),
        "status": registry.readiness(&id),
        "catalog": registry.catalog_for(&id).unwrap_or_default(),
        "default_catalog": registry.default_catalog_for(&id).unwrap_or_default(),
    }))
    .into_response()
}

async fn handle_upsert_provider<B: AcpBackend>(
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
    if payload.create && registry.profile(&id).is_some() {
        return (
            StatusCode::CONFLICT,
            Json(json!({ "error": { "type": "invalid_request_error", "code": "provider_exists", "message": format!("provider `{id}` already exists") } })),
        )
            .into_response();
    }
    if let Err(err) = registry.upsert_provider(payload.profile, payload.api_key) {
        return registry_error_response(err);
    }
    let refresh = state.telemetry.provider_registry();
    let refresh_id = id.clone();
    tokio::spawn(async move { refresh.refresh_http_catalogs(Some(&refresh_id)).await });
    state.telemetry.notify_change();
    Json(json!({ "ok": true, "provider_id": id.as_str(), "status": registry.readiness(&id) }))
        .into_response()
}

async fn handle_remove_provider<B: AcpBackend>(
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
    match registry.remove_provider(&id) {
        Ok(removed) => {
            registry.set_discovered_models(&id, Vec::new());
            registry.forget_removed_quota(&registry.profiles_with_effective_proxy());
            state.telemetry.notify_change();
            Json(json!({
                "ok": true,
                "removed": removed,
                "reset": liftgate_types::provider::ProviderId::is_builtin_id_or_alias(id.as_str()),
                "active_provider": registry.active_provider().as_str(),
            }))
            .into_response()
        }
        Err(err) => registry_error_response(err),
    }
}

async fn handle_set_provider_enabled<B: AcpBackend>(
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
    match state
        .telemetry
        .provider_registry()
        .set_provider_enabled(&id, payload.enabled)
    {
        Ok(()) => {
            state.telemetry.notify_change();
            Json(json!({ "ok": true, "provider_id": id.as_str(), "enabled": payload.enabled }))
                .into_response()
        }
        Err(err) => registry_error_response(err),
    }
}

fn invalid_provider_id_response() -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": { "type": "invalid_request_error", "code": "invalid_provider_id", "message": "invalid provider_id" } })),
    )
        .into_response()
}

/// Maps a registry failure to a stable JSON error envelope; the cause chain goes to the log.
fn registry_error_response(err: liftgate_provider_registry::ProviderRegistryError) -> Response {
    tracing::warn!(error = ?err, "provider registry update failed");
    GatewayError::from(err).into_openai_response()
}
