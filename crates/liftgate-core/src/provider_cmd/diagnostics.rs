use super::*;

fn probe_failure_row(id: &ProviderId, kind: &str, error: String) -> ProviderTestRow {
    ProviderTestRow {
        provider_id: id.as_str().to_owned(),
        ok: false,
        report: None,
        error_kind: Some(kind.to_owned()),
        error: Some(error),
    }
}

/// Probes one provider through the gateway when one is running, otherwise in-process.
pub(super) async fn probe_one(
    link: &GatewayLink,
    local: Option<&ProviderRuntimeRegistry>,
    state_paths: &StatePaths,
    id: &ProviderId,
) -> ProviderTestRow {
    if let Some(client) = link.client() {
        return match client.probe_provider(id.as_str()).await {
            Ok(Ok(report)) => ProviderTestRow {
                provider_id: id.as_str().to_owned(),
                ok: true,
                report: Some(report),
                error_kind: None,
                error: None,
            },
            Ok(Err(failure)) => probe_failure_row(id, &failure.kind, failure.error),
            Err(err) => probe_failure_row(
                id,
                "gateway_error",
                liftgate_types::error::format_error_chain(&err),
            ),
        };
    }
    let Some(reg) = local else {
        return probe_failure_row(
            id,
            "provider_state_error",
            "registry unavailable".to_owned(),
        );
    };
    let agy_profile = reg
        .config_snapshot()
        .get(id)
        .filter(|p| p.driver == ProviderDriverKind::AgyAcp)
        .cloned();
    if let Some(profile) = agy_profile {
        // Without a running gateway there is no `agy acp` process to ask; check discovery only.
        let settings = state_paths.read_settings().unwrap_or_default();
        let bin = profile
            .command
            .and_then(|p| resolve_effective_agy_bin(Some(p), &settings))
            .or_else(|| resolve_effective_agy_bin(None, &settings));
        return match bin {
            Some(bin) => ProviderTestRow {
                provider_id: id.as_str().to_owned(),
                ok: true,
                report: Some(ProviderProbeReport {
                    ok: true,
                    provider_id: id.as_str().to_owned(),
                    driver: ProviderDriverKind::AgyAcp,
                    latency_ms: 0,
                    endpoint: None,
                    binary: Some(bin.display().to_string()),
                    models_discovered: None,
                }),
                error_kind: None,
                error: None,
            },
            None => probe_failure_row(
                id,
                "binary_not_found",
                "`agy` was not found; run `lg agy install`".to_owned(),
            ),
        };
    }
    let no_agy: Option<Arc<LiveAcpClient>> = None;
    match reg.probe_provider(id, &no_agy).await {
        Ok(report) => ProviderTestRow {
            provider_id: id.as_str().to_owned(),
            ok: true,
            report: Some(report),
            error_kind: None,
            error: None,
        },
        Err(err) => probe_failure_row(
            id,
            err.kind(),
            liftgate_types::error::format_error_chain(&err),
        ),
    }
}

pub(super) async fn test_providers(
    state_paths: &StatePaths,
    link: &GatewayLink,
    raw_id: Option<&str>,
    all: bool,
) -> Result<ProviderTestReport, CliError> {
    let local = match link {
        GatewayLink::Remote(_) => None,
        GatewayLink::Local(_) | GatewayLink::Offline => Some(load_local_registry(state_paths)?),
    };
    let snapshot = current_snapshot(state_paths, link).await?;
    let targets: Vec<ProviderId> = if all {
        snapshot
            .providers
            .iter()
            .filter(|p| p.enabled)
            .filter_map(|p| ProviderId::try_new(&p.id).ok())
            .collect()
    } else {
        let raw = raw_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&snapshot.active_provider);
        vec![parse_provider_id(raw)?]
    };
    let mut results = Vec::with_capacity(targets.len());
    for id in &targets {
        let summary = snapshot.providers.iter().find(|p| p.id == id.as_str());
        if let Some(p) = summary
            && p.status == ProviderReadiness::MissingCredentials
        {
            results.push(probe_failure_row(
                id,
                "missing_credentials",
                format!(
                    "no API key ({}); run `lg provider login {id}`",
                    p.auth_source
                ),
            ));
            continue;
        }
        results.push(probe_one(link, local.as_ref(), state_paths, id).await);
    }
    Ok(ProviderTestReport { results })
}

pub(super) async fn list_models(
    state_paths: &StatePaths,
    link: &GatewayLink,
    raw_id: Option<&str>,
) -> Result<ProviderModelsReport, CliError> {
    let snapshot = current_snapshot(state_paths, link).await?;
    let id = parse_provider_id(
        raw_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&snapshot.active_provider),
    )?;
    let summary = snapshot
        .providers
        .iter()
        .find(|p| p.id == id.as_str())
        .cloned()
        .ok_or_else(|| unknown_provider(&id))?;

    let mut rows: Vec<ProviderModelRow> = Vec::new();
    if let Some(client) = link.client()
        && let Ok(live) = client.fetch_models_for_route(Some(id.as_str())).await
    {
        rows = live
            .into_iter()
            .map(|m| {
                let (ctx, compact) = if m.context_window > 0 {
                    (m.context_window, m.auto_compact_token_limit)
                } else {
                    context_limits_for_driver(&m.id, summary.driver)
                };
                ProviderModelRow {
                    id: m.id,
                    display_name: m.display_name,
                    context_window_tokens: ctx,
                    auto_compact_token_limit: compact,
                }
            })
            .collect();
    }
    if rows.is_empty()
        && !matches!(link, GatewayLink::Remote(_))
        && let Some(profile) = load_local_registry(state_paths)?
            .config_snapshot()
            .get(&id)
            .cloned()
    {
        rows = profile
            .effective_models()
            .into_iter()
            .map(|m| ProviderModelRow {
                id: m.id,
                display_name: m.display_name,
                context_window_tokens: m.context_window_tokens,
                auto_compact_token_limit: m.auto_compact_token_limit,
            })
            .collect();
    }
    Ok(ProviderModelsReport {
        provider_id: id.as_str().to_owned(),
        driver: summary.driver,
        default_model: summary.default_model,
        fast_model: summary.fast_model,
        title_model: summary.title_model,
        models: rows,
    })
}

pub(super) async fn set_optimization(
    state_paths: &StatePaths,
    link: &GatewayLink,
    args: ProviderOptArgs,
) -> Result<ProviderOptReport, CliError> {
    let current = current_snapshot(state_paths, link)
        .await?
        .optimization_policy;
    let has_granular = args.prompt_distillation.is_some()
        || args.tool_virtualization.is_some()
        || args.code_mode.is_some()
        || args.strip_billing.is_some()
        || args.spill.is_some()
        || args.media_retention.is_some();
    if args.mode.is_none() && !has_granular {
        return Ok(ProviderOptReport {
            updated: false,
            mode: current.mode(),
            policy: current,
            sync: None,
        });
    }

    let mut policy = match args.mode.as_deref().map(str::trim) {
        Some(raw) => {
            OptimizationPolicy::from_slug(raw).ok_or_else(|| CliError::InvalidOptimizationMode {
                raw: raw.to_owned(),
            })?
        }
        None => current,
    };
    if let Some(v) = args.prompt_distillation {
        policy.prompt_distillation = v;
    }
    if let Some(v) = args.tool_virtualization {
        policy.tool_virtualization = v;
    }
    if let Some(v) = args.code_mode {
        policy.code_mode_enhancements = v;
    }
    if let Some(v) = args.strip_billing {
        policy.strip_billing_noise = v;
    }
    if let Some(v) = args.spill {
        policy.spill_truncation = Some(v);
    }
    if let Some(v) = args.media_retention {
        policy.media_retention = v;
    }

    let sync = if let GatewayLink::Remote(client) = link {
        client
            .set_optimization_policy(&serde_json::json!({ "policy": policy }))
            .await?;
        GatewaySync::Remote
    } else {
        load_local_registry(state_paths)?
            .set_optimization_policy(policy.clone())
            .map_err(registry_error)?;
        link.sync_local_change().await
    };
    Ok(ProviderOptReport {
        updated: true,
        mode: policy.mode(),
        policy,
        sync: Some(sync),
    })
}
