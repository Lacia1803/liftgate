use super::*;

/// Per-provider model metadata source for `/v1/models`-style listings: the provider's merged
/// catalog (curated + discovered + user overrides) with a curated per-driver fallback.
pub(super) struct ProviderModelMeta {
    pub(super) driver: ProviderDriverKind,
    pub(super) catalog: Vec<ProviderModelEntry>,
    pub(super) label: String,
}

impl ProviderModelMeta {
    pub(super) fn new<B: AcpBackend>(state: &AppState<B>, profile: &ProviderProfileConfig) -> Self {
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

    pub(super) fn limits(&self, model_id: &str) -> ModelContextLimits {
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

pub(super) async fn handle_list_models<B: AcpBackend>(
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
        match state.resolve_agy_backend(&resolved_prov.profile).await {
            Ok(backend) => backend.refresh_models_if_empty().await,
            Err(err) => return GatewayError::from(err).into_openai_response(),
        }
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

pub(super) fn query_param<'a>(uri: &'a Uri, key: &str) -> Option<&'a str> {
    uri.query()?.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        let trimmed = v.trim();
        (k == key && !trimmed.is_empty()).then_some(trimmed)
    })
}

pub(super) async fn handle_codex_model_catalog<B: AcpBackend>(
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
        match state.resolve_agy_backend(&resolved_prov.profile).await {
            Ok(backend) => backend.refresh_models_if_empty().await,
            Err(err) => return GatewayError::from(err).into_openai_response(),
        }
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

#[derive(serde::Deserialize)]
pub(super) struct ModelPath {
    pub(super) model_id: String,
}

pub(super) async fn handle_get_model<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    uri: Uri,
    Path(path): Path<ModelPath>,
) -> Response {
    handle_get_model_for_uri(state, headers, uri, path.model_id).await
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
    let session_slot_plan = match parse_claude_desktop_slot_plan_from_path(uri.path()) {
        Ok(plan) => plan,
        Err(err) => return err.into_openai_response(),
    };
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
        match state.resolve_agy_backend(&resolved_prov.profile).await {
            Ok(backend) => backend.refresh_models_if_empty().await,
            Err(err) => return GatewayError::from(err).into_openai_response(),
        }
    } else {
        Vec::new()
    };
    let (prov_default, available) = state.telemetry.provider_registry().models_for_provider(
        &resolved_prov.profile.id,
        &agy_models,
        &state.config.default_model,
    );
    let effective_lookup = if is_claude_desktop_request_path(uri.path()) {
        match desktop_model(
            &state,
            &resolved_prov.profile,
            &model_id,
            None,
            &available,
            session_slot_plan.as_ref(),
        ) {
            Ok(id) => id,
            Err(err) => return err.into_anthropic_response(),
        }
    } else {
        None
    };
    if effective_lookup
        .as_deref()
        .is_none_or(|mapped| mapped.eq_ignore_ascii_case(&model_id))
        && let Some(exact) = available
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
    let lookup_id = effective_lookup.as_deref().unwrap_or(&model_id);
    let resolved =
        liftgate_types::model::resolve_model_id(Some(lookup_id), None, &available, &prov_default);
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
