use super::*;

pub(super) async fn run_agy_status(
    state_paths: &StatePaths,
    explicit_agy_bin: Option<PathBuf>,
    args: AgyStatusArgs,
    json_out: bool,
) -> Result<(), CliError> {
    let sp = (!json_out).then(|| Spinner::start("Inspecting Antigravity CLI (`agy`) environment…"));
    let report_res = inspect_agy_status(state_paths, explicit_agy_bin, &args).await;
    if let Some(s) = sp {
        s.finish_and_clear().await;
    }
    let report = report_res?;

    if json_out {
        let auth_detail = match &report.auth_status {
            AgyAuthStatus::SignedIn {
                model_count,
                source,
            } => json!({ "signed_in": true, "model_count": model_count, "source": source }),
            AgyAuthStatus::NotSignedIn { detail } => {
                json!({ "signed_in": false, "detail": detail })
            }
            AgyAuthStatus::NetworkError { detail } => {
                json!({ "signed_in": false, "network_error": true, "detail": detail })
            }
            AgyAuthStatus::NotInstalled => json!({ "signed_in": false }),
            AgyAuthStatus::Skipped => json!({ "skipped": true }),
        };
        let payload = json!({
            "installed": report.installed,
            "binary_path": report.binary_path,
            "version": report.version,
            "latest_version": report.latest_version,
            "update_available": report.update_available,
            "auth_status": report.auth_status.status_slug(),
            "auth": auth_detail,
            "proxy": report.effective_proxy.as_ref().map(|p| p.redacted_display()),
            "auto_update_enabled": report.auto_update_enabled,
            "daemon_auto_update": report.live_telemetry.as_ref().map(|t| {
                json!({
                    "enabled": t.acp_process.auto_update_enabled,
                    "last_check_unix_ms": t.acp_process.last_update_check_unix_ms,
                    "last_auto_update_unix_ms": t.acp_process.last_auto_update_unix_ms,
                    "last_auto_updated_from": t.acp_process.last_auto_updated_from,
                    "note": t.acp_process.auto_update_note,
                })
            }),
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_owned())
        );
        return Ok(());
    }

    let bin = invoked_bin_name();
    let pill = match (&report.binary_path, &report.auth_status) {
        (None, _) => (Tone::Err, "NOT INSTALLED"),
        (Some(_), AgyAuthStatus::SignedIn { .. }) => (Tone::Ok, "READY · SIGNED IN"),
        (Some(_), AgyAuthStatus::NotSignedIn { .. }) => (Tone::Warn, "LOGIN REQUIRED"),
        (Some(_), AgyAuthStatus::NetworkError { .. }) => (Tone::Warn, "NETWORK / PROXY ISSUE"),
        (Some(_), AgyAuthStatus::NotInstalled | AgyAuthStatus::Skipped) => {
            (Tone::Info, "INSTALLED")
        }
    };
    let subtitle = report.version.as_deref().map(|v| format!("agy v{v}"));
    ui::banner("Antigravity CLI (`agy`)", Some(pill), subtitle.as_deref());
    println!();

    let mut table = ui::new_table(&["Item", "Status", "Details"]);
    match &report.binary_path {
        Some(path) => table.add_row(vec![
            ui::accent_cell("Executable"),
            ui::status_cell("installed", Tone::Ok),
            Cell::new(path.display().to_string()),
        ]),
        None => table.add_row(vec![
            ui::accent_cell("Executable"),
            ui::status_cell("missing", Tone::Err),
            Cell::new(format!(
                "not found in PATH — run `{bin} agy install` to install automatically"
            )),
        ]),
    };

    let (ver_status, ver_tone, ver_detail) = match (&report.version, &report.latest_version) {
        (Some(cur), Some(lat)) if report.update_available => (
            "outdated",
            Tone::Warn,
            format!("v{cur} -> v{lat} available (run `{bin} agy update`)"),
        ),
        (Some(cur), Some(_)) => (
            "up to date",
            Tone::Ok,
            format!("v{cur} (latest official build)"),
        ),
        (Some(cur), None) => ("installed", Tone::Ok, format!("v{cur}")),
        (None, Some(lat)) => (
            "not installed",
            Tone::Warn,
            format!("latest upstream build is v{lat}"),
        ),
        (None, None) => ("unknown", Tone::Muted, "—".to_owned()),
    };
    table.add_row(vec![
        ui::accent_cell("CLI Version"),
        ui::status_cell(ver_status, ver_tone),
        Cell::new(ver_detail),
    ]);

    let (auth_label, auth_tone, auth_detail) = match &report.auth_status {
        AgyAuthStatus::SignedIn {
            model_count,
            source,
        } => (
            "signed in",
            Tone::Ok,
            format!("{model_count} account models unlocked (verified via {source})"),
        ),
        AgyAuthStatus::NotSignedIn { detail } => (
            "login needed",
            Tone::Warn,
            format!("{detail} — run `{bin} agy login`"),
        ),
        AgyAuthStatus::NetworkError { detail } => (
            "unreachable",
            Tone::Err,
            format!("{detail} — check `{bin} proxy`"),
        ),
        AgyAuthStatus::NotInstalled => {
            ("unavailable", Tone::Muted, "install `agy` first".to_owned())
        }
        AgyAuthStatus::Skipped => ("skipped", Tone::Muted, "--no-auth-check".to_owned()),
    };
    table.add_row(vec![
        ui::accent_cell("Google Account"),
        ui::status_cell(auth_label, auth_tone),
        Cell::new(auth_detail),
    ]);

    match &report.effective_proxy {
        Some(proxy) => table.add_row(vec![
            ui::accent_cell("Forced Proxy"),
            ui::status_cell("active", Tone::Info),
            Cell::new(format!(
                "{}  (disable with `{bin} proxy off`)",
                proxy.redacted_display()
            )),
        ]),
        None => table.add_row(vec![
            ui::accent_cell("Forced Proxy"),
            ui::status_cell("none", Tone::Ok),
            Cell::new(format!(
                "direct connection by default (set with `{bin} proxy 7890`)"
            )),
        ]),
    };

    let mut auto_detail = if report.auto_update_enabled {
        format!(
            "checks & updates `agy` automatically while gateway is idle (`{bin} agy auto-update off` to disable)"
        )
    } else {
        format!("disabled (`{bin} agy auto-update on` to re-enable)")
    };
    if let Some(snap) = &report.live_telemetry
        && let Some(prev) = &snap.acp_process.last_auto_updated_from
    {
        let cur = snap
            .acp_process
            .agent_version
            .as_deref()
            .unwrap_or("latest");
        auto_detail = format!("{auto_detail} · last updated v{prev} -> v{cur}");
    }
    table.add_row(vec![
        ui::accent_cell("Idle Auto-Update"),
        ui::status_cell(
            if report.auto_update_enabled {
                "enabled"
            } else {
                "disabled"
            },
            if report.auto_update_enabled {
                Tone::Ok
            } else {
                Tone::Muted
            },
        ),
        Cell::new(auto_detail),
    ]);

    println!("{table}");
    println!();

    if report.binary_path.is_none() {
        ui::cmd_hint(
            "Download & install `agy` now",
            &format!("{bin} agy install"),
        );
    } else if !report.auth_status.is_signed_in()
        && !matches!(report.auth_status, AgyAuthStatus::Skipped)
    {
        ui::cmd_hint("Sign in with Google account", &format!("{bin} agy login"));
    } else if report.update_available {
        ui::cmd_hint(
            "Update `agy` to latest version",
            &format!("{bin} agy update"),
        );
    }
    Ok(())
}

pub async fn run_agy_install(
    state_paths: &StatePaths,
    args: AgyInstallArgs,
    json_out: bool,
) -> Result<AgyInstallOutcome, CliError> {
    let msg = if args.check {
        "Querying official Antigravity CLI manifest…"
    } else {
        "Preparing Antigravity CLI (`agy`) download…"
    };
    let started = Instant::now();
    let (prog_tx, progress_display) = if json_out {
        (None, None)
    } else {
        let (tx, rx) = watch::channel(TransferProgress::checking(msg));
        (Some(tx), Some(TransferProgressDisplay::start(rx)))
    };
    let out_res = execute_agy_install_with_progress(state_paths, &args, prog_tx).await;
    let stats = match progress_display {
        Some(display) => display.finish_and_clear().await,
        None => ui::TransferDisplayStats::default(),
    };
    let out = out_res?;
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&out).unwrap_or_else(|_| "{}".to_owned())
        );
        return Ok(out);
    }

    match out.status {
        AgyInstallStatus::Checked => {
            ui::headline(
                Tone::Info,
                &format!(
                    "Official `agy` latest version: v{} ({})",
                    out.version, out.platform
                ),
            );
        }
        AgyInstallStatus::AlreadyInstalled => {
            ui::headline(
                Tone::Ok,
                &format!(
                    "Antigravity CLI v{} is already installed and up to date",
                    out.version
                ),
            );
        }
        AgyInstallStatus::Installed => {
            ui::headline(
                Tone::Ok,
                &format!(
                    "Installed official Antigravity CLI v{} (SHA-512 verified)",
                    out.version
                ),
            );
            if stats.downloaded_bytes > 0 {
                let avg_rate =
                    stats.downloaded_bytes as f64 / started.elapsed().as_secs_f64().max(0.001);
                ui::kv(
                    "Transfer",
                    &format!(
                        "{} in {} (avg {})",
                        ui::format_bytes(stats.downloaded_bytes),
                        ui::format_latency_ms(elapsed_ms),
                        ui::format_transfer_rate(avg_rate),
                    ),
                );
            } else {
                ui::kv("Completed In", &ui::format_latency_ms(elapsed_ms));
            }
        }
    }
    ui::kv_accent("Binary Path", &out.binary_path.display().to_string());
    if !out.dir_in_path {
        ui::note(
            Tone::Info,
            "Directory is outside PATH; Liftgate recorded `agy_bin` in `~/.liftgate/settings.json`.",
        );
    }
    if out.daemon_restarted {
        ui::note(
            Tone::Ok,
            "Restarted background gateway onto newly installed `agy`.",
        );
    }
    Ok(out)
}

pub(super) async fn run_agy_update(
    state_paths: &StatePaths,
    explicit_agy_bin: Option<PathBuf>,
    args: AgyUpdateArgs,
    json_out: bool,
) -> Result<AgyUpdateOutcome, CliError> {
    let msg = if args.check {
        "Checking official Antigravity CLI release manifest…"
    } else {
        "Preparing Antigravity CLI (`agy`) update…"
    };
    let started = Instant::now();
    let (prog_tx, progress_display) = if json_out {
        (None, None)
    } else {
        let (tx, rx) = watch::channel(TransferProgress::checking(msg));
        (Some(tx), Some(TransferProgressDisplay::start(rx)))
    };
    let out_res =
        execute_agy_update_with_progress(state_paths, explicit_agy_bin, &args, prog_tx).await;
    let stats = match progress_display {
        Some(display) => display.finish_and_clear().await,
        None => ui::TransferDisplayStats::default(),
    };
    let out = out_res?;
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&out).unwrap_or_else(|_| "{}".to_owned())
        );
        return Ok(out);
    }

    match out.status {
        AgyUpdateStatus::UpdateAvailable => {
            ui::headline(
                Tone::Warn,
                &format!(
                    "Update available: v{} -> v{}",
                    out.previous_version.as_deref().unwrap_or("unknown"),
                    out.latest_version
                ),
            );
        }
        AgyUpdateStatus::UpToDate => {
            ui::headline(
                Tone::Ok,
                &format!("`agy` v{} is already up to date", out.latest_version),
            );
        }
        AgyUpdateStatus::Updated | AgyUpdateStatus::InstalledFresh => {
            ui::headline(
                Tone::Ok,
                &format!(
                    "Updated `agy` to v{} (SHA-512 verified)",
                    out.latest_version
                ),
            );
            if stats.downloaded_bytes > 0 {
                let avg_rate =
                    stats.downloaded_bytes as f64 / started.elapsed().as_secs_f64().max(0.001);
                ui::kv(
                    "Transfer",
                    &format!(
                        "{} in {} (avg {})",
                        ui::format_bytes(stats.downloaded_bytes),
                        ui::format_latency_ms(elapsed_ms),
                        ui::format_transfer_rate(avg_rate),
                    ),
                );
            } else {
                ui::kv("Completed In", &ui::format_latency_ms(elapsed_ms));
            }
        }
    }
    ui::kv_accent("Binary Path", &out.binary_path.display().to_string());
    if out.daemon_restarted {
        ui::note(Tone::Ok, "Restarted background gateway onto updated `agy`.");
    }
    Ok(out)
}

pub async fn run_agy_login(
    state_paths: &StatePaths,
    explicit_agy_bin: Option<PathBuf>,
    args: AgyLoginArgs,
) -> Result<i32, CliError> {
    let target = resolve_agy_login_target(state_paths, explicit_agy_bin, &args)?;
    let agy_bin = match target.binary_path {
        Some(found) => found,
        None => {
            if args.install || prompt_install_missing_agy()? {
                run_agy_install(
                    state_paths,
                    AgyInstallArgs {
                        proxy: args.proxy.clone(),
                        ..AgyInstallArgs::default()
                    },
                    false,
                )
                .await?
                .binary_path
            } else {
                return Err(CliError::AgyBinaryNotFound);
            }
        }
    };

    ui::headline(
        Tone::Action,
        "Launching official Antigravity Google Sign-In (`agy acp --login`)…",
    );
    ui::kv("Provider", &target.provider_id);
    if let Some(dir) = &target.data_dir {
        ui::kv("Profile dir", &dir.display().to_string());
    }
    if let Some(p) = &target.proxy {
        ui::kv("Forced Proxy", &p.redacted_display());
    }

    let mut argv = vec![OsString::from("acp"), OsString::from("--login")];
    argv.extend(target.extra_args.into_iter().map(OsString::from));
    let exit_code = spawn_interactive_agy(&agy_bin, &argv, target.proxy.as_ref()).await?;

    if exit_code == 0 {
        if target.data_dir.is_some() {
            ui::headline(
                Tone::Ok,
                &format!("Signed in to `{}` (isolated profile)", target.provider_id),
            );
            ui::cmd_hint(
                "Verify account models via gateway",
                &format!(
                    "{} provider test {}",
                    invoked_bin_name(),
                    target.provider_id
                ),
            );
        } else {
            let auth = probe_agy_auth(state_paths, &agy_bin, target.proxy.as_ref()).await;
            if let AgyAuthStatus::SignedIn { model_count, .. } = auth {
                ui::headline(
                    Tone::Ok,
                    &format!("Signed in successfully ({model_count} Antigravity models available)"),
                );
                if !args.no_restart
                    && let Some(d) = state_paths.read_daemon()?
                    && is_pid_alive(d.pid)
                {
                    let _ = restart_daemon(state_paths, RestartArgs::default()).await?;
                    ui::note(
                        Tone::Ok,
                        "Restarted background gateway to refresh authenticated model catalog.",
                    );
                }
            }
        }
    }
    Ok(exit_code)
}

fn prompt_install_missing_agy() -> Result<bool, CliError> {
    if !stdin().is_terminal() || !stdout().is_terminal() {
        return Ok(false);
    }
    print!("`agy` is not installed. Download & verify official Antigravity CLI now? [Y/n] ");
    let _ = stdout().flush();
    let mut line = String::new();
    let _ = stdin().read_line(&mut line);
    let ans = line.trim();
    Ok(ans.is_empty() || ans.eq_ignore_ascii_case("y") || ans.eq_ignore_ascii_case("yes"))
}

pub fn run_alias(args: AliasArgs) -> Result<(), CliError> {
    let out = execute_alias(&args)?;
    match out.status {
        AliasActionStatus::Installed => {
            ui::headline(
                Tone::Ok,
                &format!(
                    "Installed `{}` command alias -> {}",
                    out.stem,
                    out.target_path.display()
                ),
            );
            if let Some(strategy) = out.strategy {
                ui::kv("Link Strategy", strategy);
            }
            if !out.dir_in_path
                && let Some(parent) = out.target_path.parent()
            {
                ui::note(
                    Tone::Warn,
                    &format!(
                        "Add `{}` to PATH to invoke `{}` from any shell.",
                        parent.display(),
                        out.stem
                    ),
                );
            }
        }
        AliasActionStatus::AlreadyActive => {
            ui::headline(
                Tone::Ok,
                &format!(
                    "Alias `{}` already points to this executable ({})",
                    out.stem,
                    out.target_path.display()
                ),
            );
        }
        AliasActionStatus::Removed => {
            ui::headline(
                Tone::Ok,
                &format!(
                    "Removed `{}` alias at {}",
                    out.stem,
                    out.target_path.display()
                ),
            );
        }
        AliasActionStatus::NotPresent => {
            ui::headline(
                Tone::Muted,
                &format!(
                    "No `{}` alias found at {}",
                    out.stem,
                    out.target_path.display()
                ),
            );
        }
    }
    Ok(())
}
