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
        extract_anthropic_body_session_keys, normalize_anthropic_request,
        normalize_anthropic_request_with_policy,
    },
    canonical::{NormalizedTurnRequest, extract_markdown_links, extract_search_query_hint},
    config::{
        CacheHitThresholdBps, ContextCaptureDiskMib, ContextCaptureRecordLimit, LowCacheRecordLimit,
    },
    error::{ProtocolError, ValidationError},
    openai::{
        CodexCatalogLimits, CreateResponseRequest, LocalShellAction, ModelCard, ModelChatMetadata,
        ModelListResponse, ModelModalities, OutputMessageContentPart, ReasoningSummaryPart,
        ResponseInlineError, ResponseObject, ResponseOutputItem, ResponsesUsage, WebSearchAction,
        WebSearchSource, build_codex_model_catalog_with_limits, extract_openai_body_session_keys,
        normalize_responses_request_with_options, split_namespaced_tool_name,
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
    agy_instances::AgyBackendPool,
    codex_rollover::CodexRollover,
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
    pub agy_backends: Arc<AgyBackendPool<B>>,
    pub pool: Arc<SessionPool>,
    pub telemetry: Arc<TelemetryHub>,
    pub config: GatewayRuntimeConfig,
    pub ui_dist_dir: Option<PathBuf>,
    pub embedded_ui: &'static [EmbeddedUiAsset],
    pub admin_shutdown: Option<AdminShutdownHandle>,
}

impl<B: AcpBackend> AppState<B> {
    /// Resolves the `agy acp` backend for `profile`, spawning an isolated instance when needed.
    pub async fn resolve_agy_backend(
        &self,
        profile: &ProviderProfileConfig,
    ) -> Result<Arc<B>, AcpError> {
        let registry = self.telemetry.provider_registry();
        let data_dir = registry.resolved_data_dir(profile);
        let proxy = registry
            .profiles_with_effective_proxy()
            .into_iter()
            .find(|(p, _)| p.id == profile.id)
            .and_then(|(_, proxy)| proxy);
        self.agy_backends
            .resolve(profile, data_dir.as_deref(), proxy.as_ref())
            .await
            .map_err(AcpError::from)
    }
}

impl<B: AcpBackend> Clone for AppState<B> {
    fn clone(&self) -> Self {
        Self {
            backend: Arc::clone(&self.backend),
            agy_backends: Arc::clone(&self.agy_backends),
            pool: Arc::clone(&self.pool),
            telemetry: Arc::clone(&self.telemetry),
            config: self.config.clone(),
            ui_dist_dir: self.ui_dist_dir.clone(),
            embedded_ui: self.embedded_ui,
            admin_shutdown: self.admin_shutdown.clone(),
        }
    }
}

type InspectLaunchers =
    Arc<dyn Fn(bool) -> Option<liftgate_launcher_history::LauncherInventory> + Send + Sync>;

/// Only a loopback-bound listener serves local Codex conversation titles.
#[derive(Clone, Copy)]
struct LocalDashboard(bool);

/// Adds the control plane's local launcher inspection to the web dashboard.
pub fn build_router_with_launchers<B: AcpBackend>(
    state: AppState<B>,
    inventory: impl Fn(bool) -> Option<liftgate_launcher_history::LauncherInventory>
    + Send
    + Sync
    + 'static,
) -> Router {
    build_router(state).layer(axum::Extension(Arc::new(inventory) as InspectLaunchers))
}

/// Builds the complete HTTP gateway `Router` exposing OpenAI `/v1/responses`,
/// Anthropic `/v1/messages`, `/v1/models`, `/healthz`, real-time `/api/telemetry/*`,
/// and optional companion web UI static hosting.
pub fn build_router<B: AcpBackend>(state: AppState<B>) -> Router {
    let mut turn_routes = Router::new()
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
        );

    let mut control_routes = Router::new()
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
            get(handle_get_model::<B>),
        )
        .route(
            "/p/{provider_spec}/models/{model_id}",
            get(handle_get_model::<B>),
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
            "/api/telemetry/tool-failures",
            get(handle_get_tool_failures::<B>),
        )
        .route(
            "/api/telemetry/tool-failures/clear",
            post(handle_clear_tool_failures::<B>),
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
        .route(LAUNCHERS_PATH, get(handle_get_launchers::<B>))
        .route(QUOTA_PATH, get(handle_get_quota::<B>))
        .route(
            SCHEDULER_PATH,
            get(handle_scheduler::<B>).post(handle_scheduler::<B>),
        )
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
            "/api/telemetry/providers/instances",
            post(handle_add_driver_instance::<B>),
        )
        .route(
            "/api/telemetry/providers/login",
            post(handle_native_login::<B>),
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
        .route("/api/telemetry/routes", get(handle_get_routes::<B>))
        .route(
            "/api/telemetry/routes/upsert",
            post(handle_upsert_route::<B>),
        )
        .route(
            "/api/telemetry/routes/remove",
            post(handle_remove_route::<B>),
        )
        .route(
            "/api/telemetry/routes/enabled",
            post(handle_set_route_enabled::<B>),
        )
        .route(
            "/api/telemetry/routes/cooldown/clear",
            post(handle_clear_route_cooldown::<B>),
        )
        .route(
            "/api/telemetry/routes/{route_id}",
            get(handle_get_route_detail::<B>),
        )
        .route(
            "/api/admin/providers/reload",
            post(handle_reload_providers::<B>),
        )
        .route("/api/admin/shutdown", post(handle_admin_shutdown::<B>))
        .fallback(handle_ui_static::<B>);
    for prefix in [
        "/claude-desktop",
        "/p/{provider_spec}/claude-desktop",
        "/claude-desktop/s/{slot_plan}",
        "/p/{provider_spec}/claude-desktop/s/{slot_plan}",
    ] {
        for version in ["", "/v1"] {
            let base = format!("{prefix}{version}");
            turn_routes = turn_routes
                .route(
                    &format!("{base}/messages"),
                    post(handle_anthropic_messages::<B>),
                )
                .route(
                    &format!("{base}/messages/count_tokens"),
                    post(handle_anthropic_count_tokens::<B>),
                );
            control_routes = control_routes
                .route(
                    &format!("{base}/models"),
                    get(handle_claude_desktop_models::<B>),
                )
                .route(
                    &format!("{base}/models/{{model_id}}"),
                    get(handle_get_model::<B>),
                );
        }
        control_routes = control_routes
            .route(
                &format!("{prefix}/api/event_logging/batch"),
                post(handle_event_logging_noop),
            )
            .route(
                &format!("{prefix}/user/bootstrap"),
                get(handle_claude_desktop_bootstrap::<B>),
            );
    }
    let control_routes =
        control_routes.layer(DefaultBodyLimit::max(CONTROL_ROUTE_BODY_LIMIT_BYTES));
    let turn_routes = turn_routes.layer(DefaultBodyLimit::disable());

    control_routes
        .merge(turn_routes)
        .layer(middleware::from_fn(cors_middleware))
        .layer(middleware::from_fn(no_store_for_private_dashboard_reads))
        .with_state(state)
}

/// Serves `router` over `listener` with graceful shutdown without exposing `axum`
/// directly to the thin binary crate.
pub async fn serve_router(
    listener: tokio::net::TcpListener,
    router: Router,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    use axum::serve::ListenerExt;

    let router = router.layer(axum::Extension(LocalDashboard(
        listener.local_addr()?.ip().is_loopback(),
    )));
    let listener = listener.tap_io(|tcp_stream| {
        let _ = tcp_stream.set_nodelay(true);
    });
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

mod desktop_catalog;
use desktop_catalog::*;

mod models;
use models::*;

mod responses;
use responses::*;

mod responses_stream;
use responses_stream::*;

mod response_items;
use response_items::*;

mod messages;
use messages::*;

mod messages_stream;
use messages_stream::*;

mod message_items;
use message_items::*;

mod wire;
use wire::*;

mod telemetry_api;
use telemetry_api::*;

mod inspection;
use inspection::*;

mod dashboard;
use dashboard::*;

mod instances;
pub use instances::DashboardLogin;
use instances::{handle_add_driver_instance, handle_native_login};
mod providers;
use providers::*;

mod orchestration;
use orchestration::*;
