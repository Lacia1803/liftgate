use super::*;

pub async fn run_logs(state_paths: &StatePaths, args: LogsArgs) -> Result<(), CliError> {
    let log_path = state_paths.log_file();
    if args.path {
        println!("{}", log_path.display());
        return Ok(());
    }
    if args.clear {
        let cleared = clear_gateway_log(state_paths)?;
        ui::headline(
            Tone::Ok,
            &format!("Cleared gateway log at {}", cleared.display()),
        );
        return Ok(());
    }

    if log_path.is_file() {
        let tail = read_log_tail(&log_path, args.lines)?;
        if !tail.is_empty() {
            for line in tail.lines() {
                ui::print_log_line(line);
            }
        }
    } else if !args.follow && !args.acp {
        ui::headline(
            Tone::Muted,
            &format!("No log file yet at {}", log_path.display()),
        );
        return Ok(());
    }

    if args.acp {
        let settings = state_paths.read_settings().unwrap_or_default();
        if let Ok(EffectiveTargetMode::Remote { endpoint, api_key }) = resolve_effective_target_mode(
            None,
            args.remote.as_deref(),
            args.api_key.as_deref(),
            &settings,
        ) {
            let client = GatewayClient::from_endpoint(endpoint, api_key);
            if let Ok(snap) = client.fetch_telemetry().await
                && !snap.acp_process.recent_stderr.is_empty()
            {
                ui::section("`agy acp` Recent Stderr (Remote)");
                for entry in &snap.acp_process.recent_stderr {
                    ui::print_log_line(&format!(
                        "{}  {}",
                        ui::format_utc_hms(entry.timestamp_unix_ms),
                        entry.line
                    ));
                }
            }
        } else {
            let daemon = state_paths.read_daemon().ok().flatten();
            let active_daemon = daemon.as_ref().filter(|d| is_pid_alive(d.pid));
            let mut candidate_addrs = Vec::with_capacity(2);
            if let Some(d) = active_daemon {
                candidate_addrs.push(d.listen);
            } else {
                if let Some(d) = daemon.as_ref() {
                    candidate_addrs.push(d.listen);
                }
                let default_listen = ServeArgs::default().listen;
                if !candidate_addrs.contains(&default_listen) {
                    candidate_addrs.push(default_listen);
                }
            }

            for listen in candidate_addrs {
                let key = resolve_client_api_key(args.api_key.as_deref(), active_daemon, listen);
                let client = GatewayClient::new(listen, key);
                if let Ok(snap) = client.fetch_telemetry().await {
                    if !snap.acp_process.recent_stderr.is_empty() {
                        ui::section("`agy acp` Recent Stderr");
                        for entry in &snap.acp_process.recent_stderr {
                            ui::print_log_line(&format!(
                                "{}  {}",
                                ui::format_utc_hms(entry.timestamp_unix_ms),
                                entry.line
                            ));
                        }
                    }
                    break;
                }
            }
        }
    }

    if !args.follow {
        return Ok(());
    }

    let mut offset = std::fs::metadata(&log_path).map_or(0, |m| m.len());
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    loop {
        tokio::select! {
            biased;
            _ = &mut ctrl_c => break,
            () = tokio::time::sleep(Duration::from_millis(250)) => {
                if let Ok(meta) = std::fs::metadata(&log_path) {
                    if meta.len() < offset {
                        offset = 0;
                    }
                    if meta.len() > offset
                        && let Ok(mut file) = File::open(&log_path)
                        && file.seek(SeekFrom::Start(offset)).is_ok()
                    {
                        let mut reader = BufReader::new(file);
                        let mut line = String::new();
                        while let Ok(n) = reader.read_line(&mut line) {
                            if n == 0 {
                                break;
                            }
                            offset = offset.saturating_add(u64::try_from(n).unwrap_or(0));
                            ui::print_log_line(line.trim_end_matches(&['\r', '\n'][..]));
                            line.clear();
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

pub async fn run_ui(state_paths: &StatePaths, args: UiArgs) -> Result<(), CliError> {
    let resolved = resolve_ui_target(state_paths, &args).await?;
    if args.print {
        println!("{}", resolved.authenticated_url);
        return Ok(());
    }
    ui::headline(Tone::Ok, "Opening Liftgate Web Dashboard in browser");
    ui::kv_accent("Dashboard URL", &resolved.display_url);
    open_browser(&resolved.authenticated_url)
}

pub async fn run_models(state_paths: &StatePaths, args: ModelsArgs) -> Result<(), CliError> {
    let sp = (!args.json && !args.pick)
        .then(|| Spinner::start("Fetching live Antigravity model catalog…"));
    let report_res = inspect_models(state_paths, &args).await;
    if let Some(s) = sp {
        s.finish_and_clear().await;
    }
    let report = report_res?;

    if args.json {
        let payload = json!({
            "default_model": report.default_model,
            "fast_model": report.fast_model,
            "title_model": report.title_model,
            "count": report.models.len(),
            "models": report.models.iter().map(|m| {
                let (context_window, auto_compact_token_limit) = m.context_limits();
                json!({
                    "id": m.id,
                    "display_name": m.display_name,
                    "context_window": context_window,
                    "auto_compact_token_limit": auto_compact_token_limit,
                })
            }).collect::<Vec<_>>(),
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_owned())
        );
        return Ok(());
    }

    if args.pick {
        let chosen =
            crate::tui::run_model_picker(&report.models, &report.default_model, &report.fast_model)
                .await?;
        let Some(selected) = chosen else {
            return Ok(());
        };
        let bin = invoked_bin_name();
        if selected == report.default_model {
            ui::headline(
                Tone::Info,
                &format!("Default model is already `{selected}`"),
            );
            return Ok(());
        }
        if report.is_remote {
            return Err(CliError::UnsupportedInRemoteMode {
                operation: "lg models --pick",
                endpoint: report.gateway_url,
            });
        }
        let managed_running = state_paths
            .read_daemon()?
            .is_some_and(|d| is_pid_alive(d.pid));
        if managed_running {
            run_restart(
                state_paths,
                RestartArgs {
                    default_model: Some(selected.clone()),
                    ..RestartArgs::default()
                },
            )
            .await?;
        } else {
            ui::headline(Tone::Ok, &format!("Selected model `{selected}`"));
            ui::cmd_hint(
                "Start gateway with this model",
                &format!("{bin} up --default-model {selected}"),
            );
        }
        return Ok(());
    }

    ui::banner(
        "Antigravity Model Catalog",
        Some((Tone::Ok, &format!("{} MODELS", report.models.len()))),
        Some(&report.gateway_url),
    );
    ui::kv_accent("Default Model", &report.default_model);
    ui::kv("Fast Subagent", &report.fast_model);
    println!();

    let mut table = ui::new_table(&["Model ID", "Display Name", "Context", "Compact At", "Role"]);
    for m in &report.models {
        let (ctx_win, compact_at) = m.context_limits();
        let mut roles = Vec::new();
        if m.id == report.default_model {
            roles.push("default");
        }
        if m.id == report.fast_model {
            roles.push("fast");
        }
        let role_str = if roles.is_empty() {
            "—".to_owned()
        } else {
            roles.join(", ")
        };
        table.add_row(vec![
            ui::accent_cell(&m.id),
            Cell::new(&m.display_name),
            ui::right_cell(ui::format_tokens(ctx_win)),
            ui::right_cell(ui::format_tokens(compact_at)),
            if roles.is_empty() {
                ui::dim_cell(role_str)
            } else {
                ui::status_cell(&role_str, Tone::Ok)
            },
        ]);
    }
    println!("{table}");
    Ok(())
}

pub async fn run_claude_cli(state_paths: &StatePaths, args: ClaudeArgs) -> Result<i32, CliError> {
    if args.desktop {
        return run_claude_desktop_cli(
            state_paths,
            ClaudeDesktopArgs {
                listen: args.listen,
                remote: args.remote,
                api_key: args.api_key,
                provider: args.provider,
                opt: args.opt,
                model: args.model,
                restart_app: args.restart_app,
                restore: false,
                wait: args.wait,
                claude_desktop_bin: args.claude_desktop_bin,
                passthrough_args: args.passthrough_args,
            },
        )
        .await;
    }
    harness::run_claude(state_paths, args).await
}

pub async fn run_codex_cli(state_paths: &StatePaths, args: CodexArgs) -> Result<i32, CliError> {
    if args.app {
        return run_codex_app_cli(state_paths, args.into()).await;
    }
    harness::run_codex(state_paths, args).await
}

pub async fn run_opencode_cli(
    state_paths: &StatePaths,
    args: OpencodeArgs,
) -> Result<i32, CliError> {
    harness::run_opencode(state_paths, args).await
}

pub async fn run_omp_cli(state_paths: &StatePaths, args: OmpArgs) -> Result<i32, CliError> {
    harness::run_omp(state_paths, args).await
}

pub async fn run_pi_cli(state_paths: &StatePaths, args: PiArgs) -> Result<i32, CliError> {
    harness::run_pi(state_paths, args).await
}

pub async fn run_dsh_cli(state_paths: &StatePaths, args: DshArgs) -> Result<i32, CliError> {
    harness::run_dsh(state_paths, args).await
}

pub async fn run_claude_desktop_cli(
    state_paths: &StatePaths,
    args: ClaudeDesktopArgs,
) -> Result<i32, CliError> {
    let sp = Spinner::start("Preparing isolated Claude Desktop session…");
    let out_res = launch_claude_desktop(state_paths, args).await;
    sp.finish_and_clear().await;
    let out = out_res?;
    print_desktop_launch_outcome(&out);
    Ok(0)
}

pub async fn run_codex_app_cli(
    state_paths: &StatePaths,
    args: CodexAppArgs,
) -> Result<i32, CliError> {
    let sp = Spinner::start("Preparing isolated Codex App session…");
    let out_res = launch_codex_app(state_paths, args).await;
    sp.finish_and_clear().await;
    let out = out_res?;
    print_desktop_launch_outcome(&out);
    Ok(0)
}

fn print_desktop_launch_outcome(out: &DesktopLaunchOutcome) {
    let tone = if out.restored_sessions == Some(0) {
        Tone::Muted
    } else {
        Tone::Ok
    };
    ui::headline(tone, &out.headline);
    for (k, v) in &out.rows {
        if v.starts_with("http://") || v.starts_with("https://") {
            ui::kv_accent(k, v);
        } else {
            ui::kv(k, v);
        }
    }
    if out.watcher_fallback_warn {
        ui::note(
            Tone::Warn,
            "Background cleanup watcher could not detach; run `--restore` after closing if needed.",
        );
    }
}

pub async fn run_config(state_paths: &StatePaths, args: ConfigArgs) -> Result<(), CliError> {
    let print_mode = args.print;
    let sp = (!print_mode && !args.uninstall)
        .then(|| Spinner::start("Synchronizing persistent harness configuration…"));
    let out_res = execute_config_sync(state_paths, &args).await;
    if let Some(s) = sp {
        s.finish_and_clear().await;
    }
    let out = out_res?;

    for item in &out.results {
        let key_note = item.require_env_key_warn.then_some(match item.target {
            "dsh" => "Set LIFTGATE_DSH_API_KEY in the DSH launch environment to the gateway key, or to local-agy for a keyless gateway.",
            "pi" => "Set LIFTGATE_PI_API_KEY in the Pi launch environment to the gateway key, or to local-agy for a keyless gateway.",
            _ => "Gateway requires an API key. Export AGY_GATEWAY_API_KEY in shells invoking codex directly.",
        });
        match item.action {
            "printed" => {
                println!("# --- {} ---", item.config_path.display());
                if let Some(note) = key_note {
                    println!("# {note}");
                }
                if let Some(preview) = &item.rendered_preview {
                    print!("{preview}");
                    if !preview.ends_with('\n') {
                        println!();
                    }
                }
            }
            "removed" => {
                ui::headline(
                    Tone::Ok,
                    &format!(
                        "Removed Liftgate {} configuration from {}",
                        item.target,
                        item.config_path.display()
                    ),
                );
            }
            "noop" | "not_present" => {
                ui::headline(
                    Tone::Muted,
                    &format!(
                        "No Liftgate {} settings found at {}",
                        item.target,
                        item.config_path.display()
                    ),
                );
            }
            _ => {
                let label = match item.target {
                    "claude" => "Updated Claude Code configuration",
                    "codex" => "Updated Codex CLI configuration",
                    "opencode" => "Updated OpenCode configuration",
                    "omp" => "Updated Oh My Pi (omp) configuration",
                    "pi" => "Updated Pi (pi) configuration",
                    "dsh" => "Updated DeepSeek Harness (dsh) configuration",
                    _ => "Updated harness configuration",
                };
                ui::headline(Tone::Ok, label);
                ui::kv_accent("Config File", &item.config_path.display().to_string());
                if let Some(cat) = &item.catalog_path {
                    let aux_label = match item.target {
                        "omp" | "pi" => "Provider File",
                        "dsh" => "Credentials File",
                        _ => "Model Catalog",
                    };
                    ui::kv(aux_label, &cat.display().to_string());
                }
                if let (Some(p), Some(f)) = (&item.primary_model, &item.fast_model) {
                    ui::kv("Model Routing", &format!("primary={p} · fast={f}"));
                }
                if !out.global && item.target == "dsh" {
                    ui::note(
                        Tone::Info,
                        "Tip: pass `dsh --profile web --patch .dsh/liftgate.patch.yml` (or run `lg dsh`, or `lg config dsh --global`).",
                    );
                }
                if item.project_untrusted_codex_note {
                    ui::note(
                        Tone::Info,
                        "Tip: project `.codex/config.toml` applies once the directory is trusted in Codex (`lg config --global` syncs user-wide).",
                    );
                }
                if let Some(note) = key_note {
                    ui::note(Tone::Warn, note);
                }
            }
        }
    }
    Ok(())
}

pub async fn run_doctor(state_paths: &StatePaths, args: DoctorArgs) -> Result<(), CliError> {
    let bin = invoked_bin_name();
    let sp = (!args.json).then(|| Spinner::start("Running Liftgate environment diagnostics…"));
    let report_res = inspect_doctor(state_paths, &args, &bin).await;
    if let Some(s) = sp {
        s.finish_and_clear().await;
    }
    let report = report_res?;

    if args.json {
        let payload = json!({
            "ok": report.ok,
            "warnings": report.warnings,
            "checks": report.checks.iter().map(|c| json!({
                "name": c.name,
                "status": c.status,
                "detail": c.detail,
            })).collect::<Vec<_>>(),
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_owned())
        );
        return Ok(());
    }

    let summary_pill = if !report.ok {
        (Tone::Err, "ACTION REQUIRED")
    } else if report.warnings {
        (Tone::Warn, "READY WITH NOTES")
    } else {
        (Tone::Ok, "ALL SYSTEMS READY")
    };
    ui::banner(
        "Liftgate Environment Doctor",
        Some(summary_pill),
        Some(&format!("v{}", env!("CARGO_PKG_VERSION"))),
    );
    println!();

    let mut table = ui::new_table(&["Component", "Status", "Details"]);
    for row in &report.checks {
        table.add_row(vec![
            ui::accent_cell(row.name),
            ui::status_cell(row.status, Tone::from(row.tone)),
            Cell::new(&row.detail),
        ]);
    }
    println!("{table}");

    if report.agy_missing {
        println!();
        ui::cmd_hint("Install Antigravity CLI", &format!("{bin} agy install"));
    } else if report.login_needed {
        println!();
        ui::cmd_hint("Sign in with Google Account", &format!("{bin} agy login"));
    }
    Ok(())
}
