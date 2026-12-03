use liftgate_core::cli::RouteArgs;
use liftgate_core::provider_cmd::{GatewaySync, RegistrySource};
use liftgate_core::route_cmd::{
    RouteCommandOutcome, RouteDetailReport, RouteListReport, execute_route_command,
};
use liftgate_types::route::{RouteCooldownSnapshot, RouteMemberConfig, RouteMemberRole};

use super::*;

pub async fn run_route(state_paths: &StatePaths, args: RouteArgs) -> Result<(), CliError> {
    let RouteArgs { action, json } = args;
    let outcome = execute_route_command(state_paths, action).await?;
    if json {
        let rendered = match &outcome {
            RouteCommandOutcome::List(r) => serde_json::to_string_pretty(r),
            RouteCommandOutcome::Show(r) => serde_json::to_string_pretty(r),
            RouteCommandOutcome::Mutated(r) => serde_json::to_string_pretty(r),
            RouteCommandOutcome::CooldownCleared(r) => serde_json::to_string_pretty(r),
        };
        println!("{}", rendered.unwrap_or_else(|_| "{}".to_owned()));
        return Ok(());
    }

    let bin = invoked_bin_name();
    match outcome {
        RouteCommandOutcome::List(report) => render_route_list(&report, &bin),
        RouteCommandOutcome::Show(report) => render_route_detail(&report),
        RouteCommandOutcome::Mutated(report) => {
            ui::headline(Tone::Ok, &report.headline);
            ui::kv("Route", &format!("route:{}", report.route_id));
            ui::kv("Gateway", route_sync_label(report.sync));
            if let Some(hint) = &report.hint {
                ui::cmd_hint("Start a session on it", hint);
            }
        }
        RouteCommandOutcome::CooldownCleared(report) => {
            let target = match &report.model {
                Some(model) => format!("{}:{model}", report.provider_id),
                None => report.provider_id.clone(),
            };
            if report.cleared {
                ui::headline(Tone::Ok, &format!("Cleared cooldown for `{target}`"));
            } else {
                ui::headline(Tone::Muted, &format!("No active cooldown for `{target}`"));
            }
        }
    }
    Ok(())
}

fn render_route_list(report: &RouteListReport, bin: &str) {
    let source = match report.source {
        RegistrySource::Gateway => "live gateway",
        RegistrySource::RemoteGateway => "remote gateway",
        RegistrySource::LocalFile => "routes.json (gateway offline)",
    };
    ui::headline(Tone::Info, &format!("Orchestration routes ({source})"));

    if report.routes.is_empty() {
        ui::note(Tone::Muted, "No orchestration routes configured yet.");
        ui::cmd_hint(
            "Create one",
            &format!(
                "{bin} route add coding --strategy weighted --member agy=70 --member openai:gpt-5.4=30 --fallback anthropic"
            ),
        );
        return;
    }

    let mut table = ui::new_table(&["Route", "Strategy", "Status", "Members", "Cooldowns"]);
    for route in &report.routes {
        let status = if route.enabled {
            ui::status_cell("enabled", Tone::Ok)
        } else {
            ui::status_cell("disabled", Tone::Muted)
        };
        let members = route
            .members
            .iter()
            .map(format_member_brief)
            .collect::<Vec<_>>()
            .join(", ");
        let active_cooldowns = report
            .cooldowns
            .iter()
            .filter(|cd| {
                route.members.iter().any(|m| {
                    m.provider == cd.provider && (cd.model.is_none() || m.model == cd.model)
                })
            })
            .count();
        let cooldown_cell = if active_cooldowns > 0 {
            ui::status_cell(&format!("{active_cooldowns} active"), Tone::Warn)
        } else {
            ui::status_cell("none", Tone::Muted)
        };
        table.add_row(vec![
            ui::accent_cell(route.id.to_prefixed()),
            Cell::new(route.strategy.as_str()),
            status,
            Cell::new(members),
            cooldown_cell,
        ]);
    }
    println!("{table}");
}

fn render_route_detail(report: &RouteDetailReport) {
    let route = &report.route;
    ui::headline(Tone::Info, &format!("Route `{}`", route.id.to_prefixed()));
    ui::kv("Strategy", route.strategy.as_str());
    ui::kv("Status", if route.enabled { "enabled" } else { "disabled" });
    ui::kv("Cooldown", &format!("{}s", route.cooldown_secs));
    let fallback_on = route
        .fallback_on
        .iter()
        .map(|c| c.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    ui::kv(
        "Fallback on",
        if fallback_on.is_empty() {
            "none"
        } else {
            &fallback_on
        },
    );
    if let Some(opt) = &route.optimization {
        ui::kv("Optimization", opt.mode().as_str());
    }

    let mut table = ui::new_table(&["Provider", "Model", "Role", "Weight", "Health"]);
    for member in &route.members {
        let cooldown = member_cooldown(member, &report.cooldowns);
        let health = match cooldown {
            Some(cd) => ui::status_cell(&format!("cooldown ({})", cd.reason.as_str()), Tone::Warn),
            None => ui::status_cell("ready", Tone::Ok),
        };
        table.add_row(vec![
            Cell::new(member.provider.as_str()),
            Cell::new(member.model.as_ref().map_or("(default)", |m| m.as_str())),
            Cell::new(member.role.as_str()),
            ui::right_cell(member.weight.to_string()),
            health,
        ]);
    }
    println!("{table}");

    if !report.cooldowns.is_empty() {
        ui::note(Tone::Warn, "Active cooldowns:");
        for cd in &report.cooldowns {
            let target = match &cd.model {
                Some(m) => format!("{}:{}", cd.provider.as_str(), m.as_str()),
                None => cd.provider.as_str().to_owned(),
            };
            ui::kv(
                &target,
                &format!(
                    "{} (expires unix {})",
                    cd.reason.as_str(),
                    cd.expires_at_secs
                ),
            );
        }
    }

    if !report.recent_fallbacks.is_empty() {
        ui::note(Tone::Info, "Recent fallbacks:");
        let mut fb_table = ui::new_table(&["Timestamp", "From", "To", "Reason"]);
        for ev in report.recent_fallbacks.iter().rev().take(10) {
            let from = match &ev.from_model {
                Some(m) => format!("{}:{}", ev.from_provider.as_str(), m.as_str()),
                None => ev.from_provider.as_str().to_owned(),
            };
            let to = match &ev.to_model {
                Some(m) => format!("{}:{}", ev.to_provider.as_str(), m.as_str()),
                None => ev.to_provider.as_str().to_owned(),
            };
            fb_table.add_row(vec![
                Cell::new(ev.timestamp_secs.to_string()),
                Cell::new(from),
                Cell::new(to),
                Cell::new(ev.reason.as_str()),
            ]);
        }
        println!("{fb_table}");
    }

    ui::cmd_hint("Launch with Codex", &report.usage.launch);
    ui::kv("OpenAI base URL", &report.usage.openai_base_url);
    ui::kv("Anthropic base URL", &report.usage.anthropic_base_url);
}

fn format_member_brief(member: &RouteMemberConfig) -> String {
    let target = match &member.model {
        Some(m) => format!("{}:{}", member.provider.as_str(), m.as_str()),
        None => member.provider.as_str().to_owned(),
    };
    match member.role {
        RouteMemberRole::Primary => format!("{target}={}", member.weight),
        RouteMemberRole::Fallback => format!("{target} [fallback]"),
    }
}

fn member_cooldown<'a>(
    member: &RouteMemberConfig,
    cooldowns: &'a [RouteCooldownSnapshot],
) -> Option<&'a RouteCooldownSnapshot> {
    cooldowns.iter().find(|cd| {
        cd.provider == member.provider && (cd.model.is_none() || cd.model == member.model)
    })
}

const fn route_sync_label(sync: GatewaySync) -> &'static str {
    match sync {
        GatewaySync::Reloaded => "reloaded live",
        GatewaySync::ReloadFailed => "saved locally (restart gateway to apply)",
        GatewaySync::Offline => "saved locally (applies on next start)",
        GatewaySync::Remote => "applied on remote gateway",
    }
}
