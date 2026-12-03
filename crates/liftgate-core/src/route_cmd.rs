//! Headless engine behind `lg route`: list, show, add, enable, disable, remove, and
//! clear-cooldown for weighted/priority model orchestration routes (`route:<id>`).

use liftgate_server::provider_runtime::ProviderRegistryError;
use liftgate_types::config::ModelId;
use liftgate_types::provider::{OptimizationPolicy, ProviderId};
use liftgate_types::route::{
    FallbackCondition, ROUTE_SPEC_PREFIX, RouteConfig, RouteCooldownSnapshot, RouteFallbackEvent,
    RouteId, RouteMemberConfig, RouteMemberRole, RouteStrategy,
};
use serde::Serialize;

use crate::cli::{RouteAddArgs, RouteClearCooldownArgs, RouteCommand};
use crate::error::CliError;
use crate::provider_cmd::{
    GatewayLink, GatewaySync, RegistrySource, gateway_link, load_local_registry, parse_provider_id,
    registry_error,
};
use crate::state::StatePaths;

/// Ready-to-paste ways to route traffic to one orchestration route.
#[derive(Clone, Debug, Serialize)]
pub struct RouteUsageHints {
    pub launch: String,
    pub openai_base_url: String,
    pub anthropic_base_url: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct RouteListReport {
    pub source: RegistrySource,
    pub routes: Vec<RouteConfig>,
    pub cooldowns: Vec<RouteCooldownSnapshot>,
    pub recent_fallbacks: Vec<RouteFallbackEvent>,
}

#[derive(Clone, Debug, Serialize)]
pub struct RouteDetailReport {
    pub source: RegistrySource,
    pub route: RouteConfig,
    pub cooldowns: Vec<RouteCooldownSnapshot>,
    pub recent_fallbacks: Vec<RouteFallbackEvent>,
    pub usage: RouteUsageHints,
}

#[derive(Clone, Debug, Serialize)]
pub struct RouteMutationReport {
    pub headline: String,
    pub route_id: String,
    pub sync: GatewaySync,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct RouteCooldownClearedReport {
    pub provider_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub cleared: bool,
}

#[derive(Clone, Debug)]
pub enum RouteCommandOutcome {
    List(RouteListReport),
    Show(Box<RouteDetailReport>),
    Mutated(RouteMutationReport),
    CooldownCleared(RouteCooldownClearedReport),
}

/// Parses a route id, accepting either a bare id (`coding`) or a prefixed spec (`route:coding`).
pub fn parse_route_id(raw: &str) -> Result<RouteId, CliError> {
    let trimmed = raw.trim();
    let bare = trimmed.strip_prefix(ROUTE_SPEC_PREFIX).unwrap_or(trimmed);
    RouteId::try_new(bare).map_err(|source| CliError::InvalidRouteId {
        raw: raw.to_owned(),
        source,
    })
}

/// Parses a member spec of the form `<provider>[:<model>][=<weight>]`.
pub fn parse_member_spec(raw: &str, role: RouteMemberRole) -> Result<RouteMemberConfig, CliError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CliError::InvalidRouteArgument {
            message: "member spec cannot be empty (expected `<provider>[:<model>][=<weight>]`)"
                .to_owned(),
        });
    }

    let (target, weight) = match trimmed.split_once('=') {
        Some((lhs, rhs)) => {
            let weight_str = rhs.trim();
            let parsed = weight_str
                .parse::<u32>()
                .map_err(|_| CliError::InvalidRouteArgument {
                    message: format!(
                        "invalid weight `{weight_str}` in member spec `{raw}` (expected positive integer)"
                    ),
                })?;
            if parsed == 0 {
                return Err(CliError::InvalidRouteArgument {
                    message: format!("weight must be >= 1 in member spec `{raw}`"),
                });
            }
            (lhs.trim(), parsed)
        }
        None => (trimmed, 1),
    };

    let (provider_raw, model_raw) = match target.split_once(':') {
        Some((p, m)) => {
            let m = m.trim();
            if m.is_empty() {
                return Err(CliError::InvalidRouteArgument {
                    message: format!("empty model after `:` in member spec `{raw}`"),
                });
            }
            (p.trim(), Some(m))
        }
        None => (target, None),
    };

    let provider =
        ProviderId::try_new(provider_raw).map_err(|source| CliError::InvalidProviderId {
            raw: provider_raw.to_owned(),
            source,
        })?;

    let model = match model_raw {
        Some(m) => Some(
            ModelId::try_new(m).map_err(|err| CliError::InvalidRouteArgument {
                message: format!("invalid model `{m}` in member spec `{raw}`: {err}"),
            })?,
        ),
        None => None,
    };

    Ok(RouteMemberConfig {
        provider,
        model,
        weight,
        role,
        budget: None,
    })
}

pub async fn execute_route_command(
    state_paths: &StatePaths,
    action: Option<RouteCommand>,
) -> Result<RouteCommandOutcome, CliError> {
    let link = gateway_link(state_paths).await?;
    match action {
        None | Some(RouteCommand::List) => Ok(RouteCommandOutcome::List(
            list_routes(state_paths, &link).await?,
        )),
        Some(RouteCommand::Show(arg)) => Ok(RouteCommandOutcome::Show(Box::new(
            show_route(state_paths, &link, &arg.id).await?,
        ))),
        Some(RouteCommand::Add(args)) => Ok(RouteCommandOutcome::Mutated(
            add_route(state_paths, &link, *args).await?,
        )),
        Some(RouteCommand::Enable(arg)) => Ok(RouteCommandOutcome::Mutated(
            set_route_enabled(state_paths, &link, &arg.id, true).await?,
        )),
        Some(RouteCommand::Disable(arg)) => Ok(RouteCommandOutcome::Mutated(
            set_route_enabled(state_paths, &link, &arg.id, false).await?,
        )),
        Some(RouteCommand::Remove(arg)) => Ok(RouteCommandOutcome::Mutated(
            remove_route(state_paths, &link, &arg.id).await?,
        )),
        Some(RouteCommand::ClearCooldown(args)) => Ok(RouteCommandOutcome::CooldownCleared(
            clear_cooldown(&link, args).await?,
        )),
    }
}

fn route_usage_hints(base_url: &str, id: &RouteId) -> RouteUsageHints {
    let base = base_url.trim_end_matches('/');
    let spec = id.to_prefixed();
    RouteUsageHints {
        launch: format!("lg cx -P {spec}"),
        openai_base_url: format!("{base}/p/{spec}/v1"),
        anthropic_base_url: format!("{base}/p/{spec}"),
    }
}

async fn list_routes(
    state_paths: &StatePaths,
    link: &GatewayLink,
) -> Result<RouteListReport, CliError> {
    if let Some(client) = link.client() {
        let resp = client.fetch_routes().await?;
        return Ok(RouteListReport {
            source: link.source(),
            routes: resp.routes,
            cooldowns: resp.cooldowns,
            recent_fallbacks: resp.recent_fallbacks,
        });
    }
    let registry = load_local_registry(state_paths)?;
    Ok(RouteListReport {
        source: RegistrySource::LocalFile,
        routes: registry.routes(),
        cooldowns: Vec::new(),
        recent_fallbacks: Vec::new(),
    })
}

async fn show_route(
    state_paths: &StatePaths,
    link: &GatewayLink,
    raw_id: &str,
) -> Result<RouteDetailReport, CliError> {
    let id = parse_route_id(raw_id)?;
    let usage = route_usage_hints(&link.base_url(), &id);

    if let Some(client) = link.client() {
        let resp = client.fetch_route_detail(id.as_str()).await?;
        return Ok(RouteDetailReport {
            source: link.source(),
            route: resp.route,
            cooldowns: resp.cooldowns,
            recent_fallbacks: resp.recent_fallbacks,
            usage,
        });
    }

    let registry = load_local_registry(state_paths)?;
    let route = registry.route(&id).ok_or_else(|| {
        registry_error(ProviderRegistryError::UnknownRoute {
            route_id: id.as_str().to_owned(),
        })
    })?;
    Ok(RouteDetailReport {
        source: RegistrySource::LocalFile,
        route,
        cooldowns: Vec::new(),
        recent_fallbacks: Vec::new(),
        usage,
    })
}

async fn add_route(
    state_paths: &StatePaths,
    link: &GatewayLink,
    args: RouteAddArgs,
) -> Result<RouteMutationReport, CliError> {
    link.require_local()?;
    let id = parse_route_id(&args.id)?;
    let strategy =
        RouteStrategy::from_slug(&args.strategy).ok_or_else(|| CliError::InvalidRouteArgument {
            message: format!(
                "unknown strategy `{}` (expected `weighted` or `priority`)",
                args.strategy
            ),
        })?;

    if args.members.is_empty() {
        return Err(CliError::InvalidRouteArgument {
            message: "at least one `--member <provider>[:<model>][=<weight>]` is required"
                .to_owned(),
        });
    }

    let mut members = Vec::with_capacity(args.members.len() + args.fallbacks.len());
    for raw in &args.members {
        members.push(parse_member_spec(raw, RouteMemberRole::Primary)?);
    }
    for raw in &args.fallbacks {
        members.push(parse_member_spec(raw, RouteMemberRole::Fallback)?);
    }

    let fallback_on = if args.fallback_on.is_empty() {
        vec![
            FallbackCondition::QuotaExhausted,
            FallbackCondition::BudgetExceeded,
        ]
    } else {
        let mut conditions = Vec::with_capacity(args.fallback_on.len());
        for raw in &args.fallback_on {
            let cond = FallbackCondition::from_slug(raw).ok_or_else(|| {
                CliError::InvalidRouteArgument {
                    message: format!(
                        "unknown fallback condition `{raw}` (expected `quota_exhausted`, `budget_exceeded`, or `rate_limited`)"
                    ),
                }
            })?;
            conditions.push(cond);
        }
        conditions
    };

    let optimization = match args.opt.as_deref() {
        Some(raw) => {
            let policy = OptimizationPolicy::from_slug(raw).ok_or_else(|| {
                CliError::InvalidRouteArgument {
                    message: format!(
                        "unknown optimization preset `{raw}` (expected `optimized` or `passthrough`)"
                    ),
                }
            })?;
            Some(policy)
        }
        None => None,
    };

    let route = RouteConfig {
        id: id.clone(),
        strategy,
        members,
        fallback_on,
        optimization,
        cooldown_secs: args.cooldown,
        enabled: !args.disabled,
    };

    let registry = load_local_registry(state_paths)?;
    let existed = registry.route(&id).is_some();
    registry.upsert_route(route).map_err(registry_error)?;
    let sync = link.sync_local_change().await;

    let verb = if existed { "Updated" } else { "Saved" };
    Ok(RouteMutationReport {
        headline: format!("{verb} route `{}`", id.to_prefixed()),
        route_id: id.as_str().to_owned(),
        sync,
        hint: Some(format!("lg cx -P {}", id.to_prefixed())),
    })
}

async fn set_route_enabled(
    state_paths: &StatePaths,
    link: &GatewayLink,
    raw_id: &str,
    enabled: bool,
) -> Result<RouteMutationReport, CliError> {
    link.require_local()?;
    let id = parse_route_id(raw_id)?;
    let registry = load_local_registry(state_paths)?;
    registry
        .set_route_enabled(&id, enabled)
        .map_err(registry_error)?;
    let sync = link.sync_local_change().await;
    let verb = if enabled { "Enabled" } else { "Disabled" };
    Ok(RouteMutationReport {
        headline: format!("{verb} route `{}`", id.to_prefixed()),
        route_id: id.as_str().to_owned(),
        sync,
        hint: None,
    })
}

async fn remove_route(
    state_paths: &StatePaths,
    link: &GatewayLink,
    raw_id: &str,
) -> Result<RouteMutationReport, CliError> {
    link.require_local()?;
    let id = parse_route_id(raw_id)?;
    let registry = load_local_registry(state_paths)?;
    let removed = registry.remove_route(&id).map_err(registry_error)?;
    if !removed {
        return Err(registry_error(ProviderRegistryError::UnknownRoute {
            route_id: id.as_str().to_owned(),
        }));
    }
    let sync = link.sync_local_change().await;
    Ok(RouteMutationReport {
        headline: format!("Removed route `{}`", id.to_prefixed()),
        route_id: id.as_str().to_owned(),
        sync,
        hint: None,
    })
}

async fn clear_cooldown(
    link: &GatewayLink,
    args: RouteClearCooldownArgs,
) -> Result<RouteCooldownClearedReport, CliError> {
    let client = link
        .client()
        .ok_or(CliError::RouteCooldownRequiresGateway)?;
    let provider_id = parse_provider_id(&args.provider_id)?;
    let model = match args.model.as_deref().map(str::trim) {
        Some(raw) if !raw.is_empty() => {
            Some(
                ModelId::try_new(raw).map_err(|err| CliError::InvalidRouteArgument {
                    message: format!("invalid model `{raw}`: {err}"),
                })?,
            )
        }
        _ => None,
    };
    let cleared = client
        .clear_route_cooldown(provider_id.as_str(), model.as_ref().map(ModelId::as_str))
        .await?;
    Ok(RouteCooldownClearedReport {
        provider_id: provider_id.as_str().to_owned(),
        model: model.map(|m| m.as_str().to_owned()),
        cleared,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::RouteIdArg;

    #[test]
    fn parse_member_spec_handles_all_valid_forms() {
        let m1 = parse_member_spec("agy", RouteMemberRole::Primary).expect("bare provider");
        assert_eq!(m1.provider.as_str(), "agy");
        assert_eq!(m1.model, None);
        assert_eq!(m1.weight, 1);
        assert_eq!(m1.role, RouteMemberRole::Primary);

        let m2 = parse_member_spec("agy=70", RouteMemberRole::Primary).expect("provider+weight");
        assert_eq!(m2.provider.as_str(), "agy");
        assert_eq!(m2.model, None);
        assert_eq!(m2.weight, 70);

        let m3 = parse_member_spec("openai:gpt-5.4=30", RouteMemberRole::Primary)
            .expect("provider+model+weight");
        assert_eq!(m3.provider.as_str(), "openai");
        assert_eq!(m3.model.as_ref().map(ModelId::as_str), Some("gpt-5.4"));
        assert_eq!(m3.weight, 30);

        let m4 = parse_member_spec("anthropic:claude-sonnet-4-6", RouteMemberRole::Fallback)
            .expect("fallback with model");
        assert_eq!(m4.provider.as_str(), "anthropic");
        assert_eq!(
            m4.model.as_ref().map(ModelId::as_str),
            Some("claude-sonnet-4-6")
        );
        assert_eq!(m4.weight, 1);
        assert_eq!(m4.role, RouteMemberRole::Fallback);
    }

    #[test]
    fn parse_member_spec_rejects_invalid_inputs() {
        assert!(parse_member_spec("", RouteMemberRole::Primary).is_err());
        assert!(parse_member_spec("agy=0", RouteMemberRole::Primary).is_err());
        assert!(parse_member_spec("agy=abc", RouteMemberRole::Primary).is_err());
        assert!(parse_member_spec("agy:", RouteMemberRole::Primary).is_err());
        assert!(parse_member_spec("bad id=10", RouteMemberRole::Primary).is_err());
    }

    #[tokio::test]
    async fn offline_route_lifecycle_add_list_show_toggle_remove() {
        let unique = format!(
            "liftgate-route-cmd-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        );
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let paths = StatePaths::resolve(Some(dir.clone())).expect("resolve state paths");

        // Add a route referencing built-in `agy` and `openai`.
        let add_args = RouteAddArgs {
            id: "route:coding".to_owned(),
            strategy: "weighted".to_owned(),
            members: vec!["agy=70".to_owned(), "openai:gpt-5.4=30".to_owned()],
            fallbacks: vec!["anthropic".to_owned()],
            fallback_on: Vec::new(),
            cooldown: 120,
            opt: Some("optimized".to_owned()),
            disabled: false,
        };
        let added = execute_route_command(&paths, Some(RouteCommand::Add(Box::new(add_args))))
            .await
            .expect("add route");
        match added {
            RouteCommandOutcome::Mutated(r) => {
                assert_eq!(r.route_id, "coding");
                assert_eq!(r.sync, GatewaySync::Offline);
            }
            other => panic!("expected Mutated, got {other:?}"),
        }

        // List routes.
        let listed = execute_route_command(&paths, None)
            .await
            .expect("list routes");
        match listed {
            RouteCommandOutcome::List(r) => {
                assert_eq!(r.source, RegistrySource::LocalFile);
                assert_eq!(r.routes.len(), 1);
                assert_eq!(r.routes[0].id.as_str(), "coding");
                assert_eq!(r.routes[0].members.len(), 3);
            }
            other => panic!("expected List, got {other:?}"),
        }

        // Show route.
        let shown = execute_route_command(
            &paths,
            Some(RouteCommand::Show(RouteIdArg {
                id: "coding".to_owned(),
            })),
        )
        .await
        .expect("show route");
        match shown {
            RouteCommandOutcome::Show(r) => {
                assert_eq!(r.route.id.as_str(), "coding");
                assert!(r.route.enabled);
                assert_eq!(r.route.cooldown_secs, 120);
                assert_eq!(r.usage.launch, "lg cx -P route:coding");
            }
            other => panic!("expected Show, got {other:?}"),
        }

        // Disable then enable.
        execute_route_command(
            &paths,
            Some(RouteCommand::Disable(RouteIdArg {
                id: "coding".to_owned(),
            })),
        )
        .await
        .expect("disable route");
        let disabled = execute_route_command(
            &paths,
            Some(RouteCommand::Show(RouteIdArg {
                id: "coding".to_owned(),
            })),
        )
        .await
        .expect("show disabled");
        match disabled {
            RouteCommandOutcome::Show(r) => assert!(!r.route.enabled),
            other => panic!("expected Show, got {other:?}"),
        }

        execute_route_command(
            &paths,
            Some(RouteCommand::Enable(RouteIdArg {
                id: "coding".to_owned(),
            })),
        )
        .await
        .expect("enable route");

        // Remove.
        execute_route_command(
            &paths,
            Some(RouteCommand::Remove(RouteIdArg {
                id: "coding".to_owned(),
            })),
        )
        .await
        .expect("remove route");

        let after_remove = execute_route_command(&paths, Some(RouteCommand::List))
            .await
            .expect("list after remove");
        match after_remove {
            RouteCommandOutcome::List(r) => assert!(r.routes.is_empty()),
            other => panic!("expected List, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
