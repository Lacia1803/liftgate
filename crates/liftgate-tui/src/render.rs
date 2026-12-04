//! Terminal rendering, progress spinners, UTF-8 tables, and `--json` output for `liftgate` CLI.
//! All business logic, HTTP/SSE I/O, config mutations, and process management delegate to `liftgate_core`.

use std::ffi::OsString;
use std::fs::File;
use std::io::{
    BufRead as _, BufReader, IsTerminal as _, Seek as _, SeekFrom, Write as _, stdin, stdout,
};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use comfy_table::Cell;
use liftgate_cli_args::{
    AgyArgs, AgyCommand, AgyInstallArgs, AgyLoginArgs, AgyStatusArgs, AgyUpdateArgs, AliasArgs,
    AutoUpdateArgs, AutoUpdateCommand, ClaudeArgs, ClaudeDesktopArgs, CodexAppArgs, CodexArgs,
    ConfigArgs, DoctorArgs, DshArgs, LogsArgs, ModelsArgs, OmpArgs, OpencodeArgs, PiArgs,
    ProviderArgs, ProviderCommand, ProxyArgs, RemoteArgs, RestartArgs, ServeArgs, StartArgs,
    StatusArgs, UiArgs, UpgradeArgs, invoked_bin_name,
};
use liftgate_core::{
    agy_manager::{
        AgyAuthStatus, AgyInstallOutcome, AgyInstallStatus, AgyUpdateOutcome, AgyUpdateStatus,
        execute_agy_auto_update, execute_agy_install_with_progress,
        execute_agy_update_with_progress, execute_proxy, inspect_agy_status, probe_agy_auth,
        resolve_agy_login_target, run_agy_passthrough, spawn_interactive_agy,
    },
    auto_update::{
        apply_interval_change, apply_targets_toggle, execute_manual_auto_update_run,
        inspect_auto_update_status, reset_to_defaults,
    },
    client::GatewayClient,
    config_sync::execute_config_sync,
    daemon::{
        AliasActionStatus, GatewayStatusMode, build_authenticated_dashboard_url, clear_gateway_log,
        execute_alias, execute_remote, inspect_doctor, inspect_gateway_status, inspect_models,
        is_pid_alive, open_browser, read_log_tail, resolve_client_api_key, resolve_ui_target,
        restart_daemon, start_daemon, stop_daemon,
    },
    desktop::{DesktopLaunchOutcome, launch_claude_desktop, launch_codex_app},
    error::CliError,
    harness,
    provider_cmd::{
        GatewaySync, ProviderCommandOutcome, ProviderDetailReport, ProviderListReport,
        ProviderTestRow, RegistrySource, SecretInput, execute_provider_command,
    },
    state::{DaemonState, EffectiveTargetMode, StatePaths, resolve_effective_target_mode},
    upgrade::execute_upgrade_with_progress,
};
use liftgate_types::telemetry::{ProviderReadiness, TaskPhase, TaskProtocol};
use serde_json::json;
use tokio::sync::watch;

use crate::ui::{self, Spinner, Tone, TransferProgressDisplay};
use liftgate_transfer_progress::TransferProgress;

pub async fn run_start(state_paths: &StatePaths, args: StartArgs) -> Result<(), CliError> {
    let sp = Spinner::start(format!(
        "Starting Liftgate background daemon on {}…",
        args.serve.listen
    ));
    let out_res = start_daemon(state_paths, args.serve, args.force).await;
    sp.finish_and_clear().await;
    let out = out_res?;

    if out.already_running {
        if out.config_matches {
            ui::headline(
                Tone::Ok,
                &format!(
                    "Liftgate daemon is already running (PID {})",
                    out.daemon.pid
                ),
            );
        } else {
            ui::headline(
                Tone::Warn,
                &format!(
                    "Liftgate daemon is already running (PID {}); pass `--force` or `restart` to apply new flags",
                    out.daemon.pid
                ),
            );
        }
    } else {
        ui::headline(
            Tone::Ok,
            &format!(
                "Liftgate background daemon started (PID {})",
                out.daemon.pid
            ),
        );
    }
    print_daemon_summary(&out.daemon, out.live_model_count);

    if args.open {
        let url = build_authenticated_dashboard_url(
            &out.daemon.dashboard_base_url(),
            &out.daemon.connect_base_url(),
            out.daemon.api_key.as_deref(),
        );
        open_browser(&url)?;
    }
    Ok(())
}

pub async fn run_stop(state_paths: &StatePaths) -> Result<(), CliError> {
    let sp = Spinner::start("Stopping Liftgate background daemon…");
    let out_res = stop_daemon(state_paths).await;
    sp.finish_and_clear().await;
    let out = out_res?;
    match out.stopped_pid {
        Some(pid) => ui::headline(
            Tone::Ok,
            &format!("Stopped Liftgate background daemon (PID {pid})"),
        ),
        None => ui::headline(
            Tone::Muted,
            "No managed Liftgate background daemon is running",
        ),
    }
    Ok(())
}

pub async fn run_restart(state_paths: &StatePaths, args: RestartArgs) -> Result<(), CliError> {
    let sp = Spinner::start("Restarting Liftgate background daemon…");
    let out_res = restart_daemon(state_paths, args).await;
    sp.finish_and_clear().await;
    let out = out_res?;
    ui::headline(
        Tone::Ok,
        &format!(
            "Restarted Liftgate background daemon (PID {})",
            out.daemon.pid
        ),
    );
    print_daemon_summary(&out.daemon, out.live_model_count);
    Ok(())
}

fn print_daemon_summary(d: &DaemonState, live_model_count: usize) {
    ui::kv_accent("Gateway API", &format!("{}/", d.connect_base_url()));
    ui::kv_accent("Web Dashboard", &format!("{}/", d.dashboard_base_url()));
    ui::kv(
        "Default Model",
        &format!("{} (mode: {})", d.default_model, d.acp_mode),
    );
    if live_model_count > 0 {
        ui::kv("Live Models", &format!("{live_model_count} synchronized"));
    }
}

pub async fn run_status(state_paths: &StatePaths, args: StatusArgs) -> Result<(), CliError> {
    let sp = (!args.json).then(|| Spinner::start("Inspecting Liftgate gateway status…"));
    let report_res = inspect_gateway_status(state_paths, &args).await;
    if let Some(s) = sp {
        s.finish_and_clear().await;
    }
    let report = report_res?;

    if args.json {
        let payload = json!({
            "status": report.mode.status_label(),
            "healthy": report.healthy,
            "is_remote": report.is_remote,
            "pid": report.pid,
            "gateway_url": report.gateway_url,
            "dashboard_url": report.dashboard_url,
            "auth_enabled": report.auth_enabled,
            "state_dir": report.state_dir,
            "log_file": report.log_file,
            "models_count": report.models.as_ref().map(Vec::len),
            "agy": {
                "installed": report.agy_binary_path.is_some(),
                "binary_path": report.agy_binary_path,
                "version": report.agy_version,
                "proxy": report.agy_proxy_display,
                "auto_update_enabled": report.agy_auto_update_enabled,
                "vision_offload_enabled": report.vision_offload_enabled,
                "mcp_tool_bridge_enabled": report.mcp_tool_bridge_enabled,
                "latest_known_version": report.telemetry.as_ref().and_then(|t| t.acp_process.latest_known_version.clone()),
                "auto_update_note": report.telemetry.as_ref().and_then(|t| t.acp_process.auto_update_note.clone()),
            },
            "telemetry": report.telemetry,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_owned())
        );
        return Ok(());
    }

    let pill_tone = match report.mode {
        GatewayStatusMode::Managed => Tone::Ok,
        GatewayStatusMode::Starting | GatewayStatusMode::External | GatewayStatusMode::Remote => {
            Tone::Info
        }
        GatewayStatusMode::Offline => Tone::Err,
    };
    ui::banner(
        "Liftgate Gateway",
        Some((pill_tone, report.mode.pill_text())),
        Some(&format!("v{}", env!("CARGO_PKG_VERSION"))),
    );

    if let Some(pid) = report.pid {
        ui::kv("Service PID", &pid.to_string());
    }
    ui::kv_accent("Gateway API", &format!("{}/", report.gateway_url));
    ui::kv_accent("Web Dashboard", &report.dashboard_url);
    ui::kv(
        "Authentication",
        if report.auth_enabled {
            "API key required (Bearer / x-api-key)"
        } else {
            "open loopback (no API key required)"
        },
    );
    let bin = invoked_bin_name();
    match (&report.agy_binary_path, &report.agy_version) {
        (Some(path), Some(ver)) => {
            ui::kv("Antigravity CLI", &format!("v{ver}  ({})", path.display()));
        }
        (Some(path), None) => {
            ui::kv("Antigravity CLI", &path.display().to_string());
        }
        (None, Some(ver)) if report.is_remote => {
            ui::kv("Antigravity CLI", &format!("v{ver}  (remote host)"));
        }
        (None, None) if report.is_remote => {
            ui::kv("Antigravity CLI", "managed on remote host");
        }
        (None, _) => {
            ui::kv(
                "Antigravity CLI",
                &format!("missing — run `{bin} agy install` to install"),
            );
        }
    }
    ui::kv(
        "AGY Proxy",
        &report
            .agy_proxy_display
            .as_deref()
            .map_or_else(|| "none (direct)".to_owned(), |p| format!("forced -> {p}")),
    );
    let auto_update_suffix = report
        .telemetry
        .as_ref()
        .and_then(|t| t.acp_process.auto_update_note.as_deref())
        .map_or_else(String::new, |note| format!("  ({note})"));
    ui::kv(
        "AGY Auto-Update",
        &format!(
            "{}{auto_update_suffix}",
            if report.agy_auto_update_enabled {
                "enabled (idle hot-swap)"
            } else {
                "disabled"
            }
        ),
    );
    ui::kv(
        "Vision Offload",
        if report.vision_offload_enabled {
            "enabled (>=300k ephemeral sub-session)"
        } else {
            "disabled"
        },
    );
    ui::kv(
        "MCP Tool Bridge",
        if report.mcp_tool_bridge_enabled {
            "enabled (loopback MCP suspension + XML coexistence)"
        } else {
            "disabled (XML-only client tools)"
        },
    );
    ui::kv(
        "Context Policy",
        "native single-turn (500k Gemini / 200k Claude / 128k GPT-OSS)",
    );
    if !report.is_remote {
        ui::kv("Service Log", &report.log_file.display().to_string());
    }

    if let Some(snap) = report.telemetry {
        println!();
        let mut table = ui::new_table(&["Subsystem", "Status", "Telemetry Summary"]);

        let acp_tone = if snap.acp_process.connected {
            Tone::Ok
        } else {
            Tone::Err
        };
        let agy_pid = snap
            .acp_process
            .pid
            .map_or_else(|| "—".to_owned(), |p| p.to_string());
        let acp_detail = format!(
            "up {} · model={} · mode={} · agy_pid={agy_pid}",
            ui::format_duration_secs(snap.acp_process.uptime_secs),
            snap.acp_process.default_model,
            snap.acp_process.acp_mode,
        );
        table.add_row(vec![
            ui::accent_cell("ACP Engine"),
            ui::status_cell(
                if snap.acp_process.connected {
                    "connected"
                } else {
                    "disconnected"
                },
                acp_tone,
            ),
            Cell::new(acp_detail),
        ]);

        let cached_total = snap
            .session_pool
            .idle_cached_sessions
            .saturating_add(snap.session_pool.suspended_mcp_sessions);
        let pool_bar = ui::progress_bar(cached_total, snap.session_pool.max_idle_sessions, 8);
        let mut hot_idle = 0usize;
        let mut warm_idle = 0usize;
        let mut cold_idle = 0usize;
        for sess in &snap.session_pool.sessions {
            match sess.cache_warmth {
                liftgate_types::telemetry::PromptCacheWarmth::Hot => hot_idle += 1,
                liftgate_types::telemetry::PromptCacheWarmth::Warm => warm_idle += 1,
                liftgate_types::telemetry::PromptCacheWarmth::Cold => cold_idle += 1,
                liftgate_types::telemetry::PromptCacheWarmth::Active
                | liftgate_types::telemetry::PromptCacheWarmth::Unknown => {}
            }
        }
        let cache_breakdown = if cached_total > 0 {
            format!(" [kv: {hot_idle} hot, {warm_idle} warm, {cold_idle} cold]")
        } else {
            String::new()
        };
        let pool_detail = format!(
            "{pool_bar}  {} active · {} mcp-wait · {}/{} idle{cache_breakdown}  (reused {}, mcp-cont {}, created {}, evicted {})",
            snap.session_pool.active_leased_sessions,
            snap.session_pool.suspended_mcp_sessions,
            snap.session_pool.idle_cached_sessions,
            snap.session_pool.max_idle_sessions,
            snap.session_pool.total_sessions_reused,
            snap.session_pool.mcp_continuations,
            snap.session_pool.total_sessions_created,
            snap.session_pool.total_sessions_closed_or_evicted,
        );
        table.add_row(vec![
            ui::accent_cell("Session Pool"),
            ui::status_cell("ready", Tone::Ok),
            Cell::new(pool_detail),
        ]);

        let traffic_tone =
            if snap.metrics.failed_requests > 0 && snap.metrics.completed_requests == 0 {
                Tone::Warn
            } else {
                Tone::Ok
            };
        let traffic_detail = format!(
            "{} total ({} ok, {} err, {} in-flight) · tokens in {} / out {} / think {}",
            snap.metrics.total_requests,
            snap.metrics.completed_requests,
            snap.metrics.failed_requests,
            snap.metrics.active_requests,
            ui::format_tokens(snap.metrics.total_input_tokens),
            ui::format_tokens(snap.metrics.total_output_tokens),
            ui::format_tokens(snap.metrics.total_thought_tokens),
        );
        table.add_row(vec![
            ui::accent_cell("API Traffic"),
            ui::status_cell(
                &format!("{} active", snap.metrics.active_requests),
                traffic_tone,
            ),
            Cell::new(traffic_detail),
        ]);

        let ct = &snap.cache_telemetry;
        let (cache_status_label, cache_tone) = match ct.total_cache_hit_rate_bps {
            Some(bps) => {
                let tone = if bps >= ct.low_cache_threshold_bps {
                    Tone::Ok
                } else {
                    Tone::Warn
                };
                (format!("{}.{:02}% hit", bps / 100, bps % 100), tone)
            }
            None => ("no turns".to_owned(), Tone::Muted),
        };
        let warm_str = match ct.warm_cache_hit_rate_bps {
            Some(bps) => format!("{}.{:02}%", bps / 100, bps % 100),
            None => "—".to_owned(),
        };
        let cache_detail = format!(
            "warm {warm_str} · cached {} / prompt {} · low-hit {}/{} (<{}%, payload:{})",
            ui::format_tokens(ct.total_cached_read_tokens),
            ui::format_tokens(ct.total_prompt_tokens),
            ct.stored_low_cache_count,
            ct.max_low_cache_records,
            ct.low_cache_threshold_bps / 100,
            if ct.capture_request_details {
                "on"
            } else {
                "off"
            },
        );
        table.add_row(vec![
            ui::accent_cell("Prompt Cache"),
            ui::status_cell(&cache_status_label, cache_tone),
            Cell::new(cache_detail),
        ]);

        let eio = &snap.elastic_io;
        let zero_rtt_total = eio
            .mcp_zero_rtt_searches
            .saturating_add(eio.mcp_zero_rtt_spill_reads)
            .saturating_add(eio.mcp_zero_rtt_preflight_heals);
        let inline_fit = eio
            .mcp_tool_results_total
            .saturating_sub(eio.mcp_tool_results_spilled)
            .saturating_mul(100)
            .checked_div(eio.mcp_tool_results_total)
            .map_or_else(
                || "no mcp outputs".to_owned(),
                |pct| {
                    format!(
                        "{pct}% <9.6KB ({}/{} spilled)",
                        eio.mcp_tool_results_spilled, eio.mcp_tool_results_total,
                    )
                },
            );
        let eio_status = eio
            .mcp_orchestrator_calls
            .saturating_mul(100)
            .checked_div(eio.mcp_forwarded_tool_calls)
            .map_or_else(|| "calibrated".to_owned(), |pct| format!("{pct}% compound"));
        let eio_detail = format!(
            "orchestrators {}/{} · multi-patch {}/{} ({} files) · {inline_fit} · 0-RTT {zero_rtt_total} · sessions {} direct / {} hub",
            eio.mcp_orchestrator_calls,
            eio.mcp_forwarded_tool_calls,
            eio.mcp_multi_file_patch_calls,
            eio.mcp_patch_calls,
            eio.mcp_patch_files_total,
            eio.passthrough_sessions,
            eio.virtualized_sessions,
        );
        table.add_row(vec![
            ui::accent_cell("Elastic I/O"),
            ui::status_cell(
                &eio_status,
                if eio.mcp_forwarded_tool_calls > 0 {
                    Tone::Ok
                } else {
                    Tone::Info
                },
            ),
            Cell::new(eio_detail),
        ]);

        if let Some(list) = &report.models {
            let model_tone = if list.len() > 1 { Tone::Ok } else { Tone::Warn };
            table.add_row(vec![
                ui::accent_cell("Model Catalog"),
                ui::status_cell(&format!("{} live", list.len()), model_tone),
                Cell::new(if list.len() > 1 {
                    "Antigravity live catalog synchronized".to_owned()
                } else {
                    format!("Fallback catalog only (run `{bin} agy login` to authenticate)")
                }),
            ]);
        }

        println!("{table}");

        if !snap.active_tasks.is_empty() {
            ui::section("Active In-Flight Turns");
            let mut turns = ui::new_table(&["Turn", "Surface", "Model", "Phase", "Elapsed"]);
            for t in &snap.active_tasks {
                let surface = match t.protocol {
                    TaskProtocol::OpenaiResponses => "OpenAI",
                    TaskProtocol::AnthropicMessages => "Anthropic",
                };
                let phase = match t.phase {
                    TaskPhase::InitializingSession => "init",
                    TaskPhase::Thinking => "thinking",
                    TaskPhase::SearchingWeb => "web-search",
                    TaskPhase::FetchingWeb => "web-fetch",
                    TaskPhase::StreamingText => "streaming",
                    TaskPhase::CallingClientTool => "client-tool",
                    TaskPhase::Completed => "done",
                    TaskPhase::Failed => "failed",
                    TaskPhase::Cancelled => "cancelled",
                };
                turns.add_row(vec![
                    ui::dim_cell(&t.task_id),
                    Cell::new(surface),
                    ui::accent_cell(&t.resolved_model),
                    Cell::new(phase),
                    ui::right_cell(ui::format_latency_ms(t.elapsed_ms)),
                ]);
            }
            println!("{turns}");
        }
    } else if report.mode == GatewayStatusMode::Offline {
        println!();
        ui::cmd_hint("Start background gateway", &format!("{bin} up"));
        ui::cmd_hint("Open interactive TUI", &bin);
    }
    Ok(())
}

mod gateway;
pub use gateway::*;

mod maintenance;
pub use maintenance::*;

mod agy;
pub use agy::*;

mod fleet;
pub use fleet::*;

mod providers;
pub use providers::*;

mod routes;
pub use routes::run_route;
