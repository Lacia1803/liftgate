use super::*;

pub(super) async fn handle_claude_desktop_bootstrap<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if let Err(err) = check_auth(&headers, state.config.api_key.as_deref()) {
        return err.into_anthropic_response();
    }
    if let Err(err) = parse_claude_desktop_slot_plan_from_path(uri.path()) {
        return err.into_anthropic_response();
    }
    Json(json!({
        "builtinBrowserEnabled": true,
    }))
    .into_response()
}

pub(super) fn is_claude_desktop_request_path(path: &str) -> bool {
    desktop_path(path).is_some()
}

fn desktop_path(path: &str) -> Option<&str> {
    let path = path
        .strip_prefix("/p/")
        .and_then(|p| p.split_once('/').map(|(_, suffix)| suffix))
        .unwrap_or_else(|| path.trim_start_matches('/'));
    path.strip_prefix("claude-desktop/")
}

pub(super) fn parse_claude_desktop_slot_plan_from_path(
    path: &str,
) -> Result<Option<liftgate_desktop_catalog::ClaudeDesktopSlotPlan>, GatewayError> {
    let Some(token) = desktop_path(path)
        .and_then(|p| p.strip_prefix("s/"))
        .and_then(|p| p.split('/').next())
    else {
        return Ok(None);
    };
    liftgate_desktop_catalog::ClaudeDesktopSlotPlan::decode(token)
        .map(Some)
        .ok_or_else(|| {
            GatewayError::from(ProtocolError::from(
                ValidationError::InvalidClaudeDesktopSlotPlan,
            ))
        })
}

fn desktop_families<B: AcpBackend>(
    state: &AppState<B>,
    profile: &ProviderProfileConfig,
    available: &[liftgate_types::acp::AvailableModel],
    plan: Option<&liftgate_desktop_catalog::ClaudeDesktopSlotPlan>,
) -> Vec<liftgate_desktop_catalog::ClaudeDesktopModelFamily> {
    let meta = ProviderModelMeta::new(state, profile);
    let inputs: Vec<_> = available
        .iter()
        .map(|m| liftgate_desktop_catalog::ClaudeDesktopModelInput {
            id: m.model_id.clone(),
            display_name: m.name.clone(),
            context_window: meta.limits(&m.model_id).harness_context_window,
        })
        .collect();
    if let Some(plan) = plan {
        let mut families =
            liftgate_desktop_catalog::plan_claude_desktop_models_with_pinned(&inputs, plan);
        families.retain(|f| {
            liftgate_desktop_catalog::slot_index(&f.slot_id).is_none()
                || plan.resolve(&f.slot_id).is_some()
        });
        families
    } else {
        state
            .telemetry
            .provider_registry()
            .desktop_families(&profile.id, &inputs)
    }
}

/// Select a concrete tier from the bound family. Missing bindings must never reach the
/// general harness alias fallback, which could dispatch the request to a different model.
pub(super) fn desktop_model<B: AcpBackend>(
    state: &AppState<B>,
    profile: &ProviderProfileConfig,
    requested: &str,
    effort: Option<liftgate_types::canonical::ReasoningEffort>,
    available: &[liftgate_types::acp::AvailableModel],
    plan: Option<&liftgate_desktop_catalog::ClaudeDesktopSlotPlan>,
) -> Result<Option<String>, GatewayError> {
    use liftgate_types::model::strip_context_window_tag;
    let id = strip_context_window_tag(requested.trim());
    let decoded = liftgate_types::model::decode_claude_desktop_route_id(id);
    let registry = state.telemetry.provider_registry();
    let base = if let Some(model) = decoded {
        // A legacy alias can name an exact tier, even when the picker requests a different effort.
        if available
            .iter()
            .any(|m| m.model_id.eq_ignore_ascii_case(&model))
        {
            return Ok(Some(model));
        }
        Some(model)
    } else if liftgate_desktop_catalog::slot_index(id).is_none() {
        if !liftgate_types::model::is_claude_desktop_safe_model_id(id) {
            return Ok(None);
        }
        Some(id.to_owned())
    } else if let Some(plan) = plan {
        plan.resolve(id).map(str::to_owned)
    } else {
        registry.desktop_binding(&profile.id, id).or_else(|| {
            desktop_families(state, profile, available, None)
                .into_iter()
                .find(|f| f.slot_id.eq_ignore_ascii_case(id))
                .map(|f| f.upstream_base_id)
        })
    };
    if let Some(base) = base
        && let Some(model) = liftgate_types::model::resolve_effort_family(&base, effort, available)
    {
        return Ok(Some(model.as_str().to_owned()));
    }
    Err(GatewayError::UpstreamProviderHttp {
        status: StatusCode::NOT_FOUND,
        openai_type: "invalid_request_error",
        openai_code: "model_not_found",
        anthropic_type: "not_found_error",
        message: format!("Claude Desktop model {id} is unavailable in this provider catalog"),
    })
}

pub(super) async fn claude_desktop_available_models<B: AcpBackend>(
    state: &AppState<B>,
    profile: &ProviderProfileConfig,
) -> (
    liftgate_types::config::ModelId,
    Vec<liftgate_types::acp::AvailableModel>,
) {
    let agy_models = if matches!(
        profile.driver,
        liftgate_types::provider::ProviderDriverKind::AgyAcp
    ) {
        match state.resolve_agy_backend(profile).await {
            Ok(backend) => backend.refresh_models_if_empty().await,
            Err(_) => Vec::new(),
        }
    } else {
        Vec::new()
    };
    let (default_model_id, mut available) = state
        .telemetry
        .provider_registry()
        .models_for_provider(&profile.id, &agy_models, &state.config.default_model);
    if available.is_empty() {
        let fallback = default_model_id.as_str().to_owned();
        available.push(liftgate_types::acp::AvailableModel {
            model_id: fallback.clone(),
            name: fallback,
        });
    }
    (default_model_id, available)
}

pub(super) async fn handle_claude_desktop_models<B: AcpBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    const MAX_DESCRIPTION_CHARS: usize = 100;

    if let Err(err) = check_auth(&headers, state.config.api_key.as_deref()) {
        return err.into_anthropic_response();
    }
    let session_slot_plan = match parse_claude_desktop_slot_plan_from_path(uri.path()) {
        Ok(plan) => plan,
        Err(err) => return err.into_anthropic_response(),
    };
    let resolved_prov = match state
        .telemetry
        .provider_registry()
        .resolve_for_request(uri.path(), &headers)
    {
        Ok(r) => r,
        Err(err) => return err.into_anthropic_response(),
    };
    let (default_model_id, available) =
        claude_desktop_available_models(&state, &resolved_prov.profile).await;
    let default_base = liftgate_types::model::strip_known_effort_suffix(default_model_id.as_str());

    let meta = ProviderModelMeta::new(&state, &resolved_prov.profile);
    let mut families = desktop_families(
        &state,
        &resolved_prov.profile,
        &available,
        session_slot_plan.as_ref(),
    );
    liftgate_desktop_catalog::prepare_picker(&mut families, default_base);

    let data: Vec<Value> = families
        .into_iter()
        .map(|family| {
            let supports_extended =
                family.context_window > liftgate_types::model::CLAUDE_DEFAULT_WINDOW;
            let raw_desc = format!(
                "{}k ctx \u{00b7} {} ({})",
                family.context_window / 1_000,
                meta.label,
                family.upstream_base_id
            );
            let description: String = raw_desc.chars().take(MAX_DESCRIPTION_CHARS).collect();
            let mut item = json!({
                "type": "model",
                "id": family.slot_id,
                "display_name": family.display_name,
                "created_at": "2026-01-01T00:00:00Z",
                "description": description,
            });
            if let Some(obj) = item.as_object_mut() {
                if let Some(max_effort) = family.max_effort {
                    obj.insert("maxEffort".to_owned(), json!(max_effort.as_suffix()));
                }
                if supports_extended {
                    obj.insert("supports1m".to_owned(), json!(true));
                    obj.insert("prefer1m".to_owned(), json!(true));
                }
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
