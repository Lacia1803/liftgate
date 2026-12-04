use super::*;

/// Launches **Codex App** routed through Liftgate with a persistent, isolated `CODEX_HOME`.
pub async fn launch_codex_app(
    state_paths: &StatePaths,
    args: CodexAppArgs,
) -> Result<DesktopLaunchOutcome, CliError> {
    sweep_stale_desktop_sessions(state_paths);
    retire_legacy_v1_codex_app_sessions(state_paths).await;

    let app_bin = resolve_codex_app(args.codex_app_bin.as_deref())?;
    let explicit_codex_cli = match args.codex_bin.as_deref() {
        Some(explicit) => Some(resolve_codex_command(Some(explicit))?.program),
        None => None,
    };

    if args.restart_app {
        stop_running_desktop_app(DesktopKind::CodexApp, args.codex_app_bin.as_deref()).await;
        sweep_stale_desktop_sessions(state_paths);
    }

    let target = ensure_gateway_ready_for_provider_target(
        state_paths,
        args.listen,
        args.remote.as_deref(),
        args.api_key.clone(),
        args.model.as_deref(),
        args.provider.as_deref(),
        args.opt.as_deref(),
        true,
    )
    .await?;

    let primary_model = args
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&target.default_model)
        .to_owned();
    let normalized_key = normalize_optional_api_key(target.api_key.as_deref());
    let auth_token = normalized_key.unwrap_or_else(|| PLACEHOLDER_API_KEY.to_owned());

    let tool_mode = if args.no_code_mode {
        "direct"
    } else if args.code_mode_only {
        "code_mode_only"
    } else {
        "code_mode"
    };

    let catalog_bytes = match target
        .client
        .fetch_codex_catalog_json_for_route(
            target.route_spec.as_deref(),
            &primary_model,
            Some(tool_mode),
        )
        .await
    {
        Ok(bytes) => bytes,
        Err(_) => {
            let discovered = target
                .client
                .fetch_models_for_route(target.route_spec.as_deref())
                .await
                .unwrap_or_default();
            build_offline_codex_catalog_bytes_with_mode(
                &discovered,
                &primary_model,
                Some(tool_mode),
            )?
        }
    };

    let session_id = Uuid::new_v4().simple().to_string();
    let sessions_root = state_paths.ensure_desktop_sessions_dir()?;
    let profile_id = args.history_profile.map(|id| id.simple().to_string());
    let name = if args.ephemeral {
        format!("disposable-{session_id}")
    } else {
        profile_id.as_ref().map_or_else(
            || DEFAULT_CODEX_PROFILE.to_owned(),
            |id| format!("codex-app-{id}"),
        )
    };
    let session_dir = sessions_root.join(&name);
    let codex_home = session_dir.join("codex-home");
    if redirected_codex_home(&session_dir, &codex_home) {
        return Err(CliError::StateIo {
            path: codex_home,
            source: std::io::Error::other("expected a physical Liftgate profile directory"),
        });
    }
    if profile_id.is_some() {
        fs::read_dir(&codex_home).map_err(|source| CliError::StateIo {
            path: codex_home.clone(),
            source,
        })?;
    }
    let mut launch_args = args.passthrough_args;
    let mut flags = launch_args.iter();
    let mut custom_dir = None;
    while let Some(arg) = flags.next() {
        if let Some(dir) = arg.strip_prefix("--user-data-dir=") {
            custom_dir = Some(dir);
        } else if arg == "--user-data-dir" {
            custom_dir = flags.next().map(String::as_str);
        }
    }
    let user_data_dir = if let Some(dir) = custom_dir {
        std::path::absolute(dir).map_err(|source| CliError::StateIo {
            path: dir.into(),
            source,
        })?
    } else {
        let dir = if args.ephemeral || profile_id.is_some() {
            session_dir.join("user-data")
        } else {
            sessions_root.with_file_name(CODEX_APP_ISOLATED_PROFILE_DIR)
        };
        launch_args.insert(0, format!("--user-data-dir={}", dir.display()));
        dir
    };
    let journal_path = state_paths
        .ensure_desktop_journals_dir()?
        .join(format!("{name}.json"));
    let initial_journal = DesktopSessionJournal {
        session_id,
        kind: DesktopKind::CodexApp,
        created_at_unix_ms: now_unix_ms(),
        launcher_pid: std::process::id(),
        watcher_pid: None,
        tracked_pids: Vec::new(),
        explicit_bin: args.codex_app_bin.clone(),
        payload: if args.ephemeral {
            DesktopSessionPayload::CodexApp {
                session_dir: session_dir.clone(),
                user_data_dir: user_data_dir.clone(),
                ephemeral_user_data: true,
                disposable: true,
            }
        } else {
            DesktopSessionPayload::CodexProfile {
                session_dir: session_dir.clone(),
                user_data_dir: Some(user_data_dir.clone()),
            }
        },
    };
    if args.restart_app && !args.ephemeral {
        wait_for_journal_release(&journal_path).await;
    }
    let reservation = if args.ephemeral {
        None
    } else {
        Some(lock_profile_journal(&journal_path, DesktopKind::CodexApp)?)
    };
    if journal_path
        .try_exists()
        .map_err(|source| CliError::StateIo {
            path: journal_path.clone(),
            source,
        })?
        || is_electron_profile_locked(&user_data_dir)
    {
        return Err(CliError::CodexProfileInUse { path: codex_home });
    }
    let mut guard = ForegroundJournalGuard::create(journal_path, initial_journal, reservation)?;
    let source_codex_dir = native_codex_home()?;
    let scoped_base_url = target.scoped_base_url();
    seed_codex_home(
        &codex_home,
        Some(&source_codex_dir),
        &scoped_base_url,
        &primary_model,
        &auth_token,
        &catalog_bytes,
        args.no_bypass,
        args.no_code_mode,
        args.code_mode_only,
    )?;
    fs::create_dir_all(&user_data_dir).map_err(|source| CliError::StateIo {
        path: user_data_dir.clone(),
        source,
    })?;

    let proxy_env = desktop_no_proxy(target.client.base_url());
    let mut extra_env: Vec<(String, String)> = vec![
        ("CODEX_HOME".to_owned(), codex_home.display().to_string()),
        (
            "CODEX_SQLITE_HOME".to_owned(),
            codex_home.display().to_string(),
        ),
        ("AGY_GATEWAY_API_KEY".to_owned(), auth_token),
    ];
    extra_env.extend(proxy_env);
    if let Some(cli_bin) = &explicit_codex_cli {
        extra_env.push(("CODEX_CLI_PATH".to_owned(), cli_bin.display().to_string()));
    }

    let tracked_pids = spawn_desktop_application(
        state_paths,
        DesktopKind::CodexApp,
        &app_bin,
        args.codex_app_bin.as_deref(),
        &launch_args,
        &extra_env,
    )
    .await?;

    finalize_or_watch_session(
        &mut guard,
        tracked_pids,
        args.wait,
        "Codex App launched via Liftgate (zero-pollution)",
        vec![
            ("App", app_bin.display_label().to_owned()),
            ("Gateway", format!("{}/v1", target.client.base_url())),
            ("Default Model", primary_model),
            ("Code Mode", tool_mode.to_owned()),
            ("CODEX_HOME", codex_home.display().to_string()),
            ("Isolated Profile", user_data_dir.display().to_string()),
        ],
    )
    .await
}

/// Launches **Claude Desktop** routed through Liftgate's `/claude-desktop` 3P endpoint,
/// restoring original user configuration automatically once Claude Desktop closes.
pub async fn launch_claude_desktop(
    state_paths: &StatePaths,
    args: ClaudeDesktopArgs,
) -> Result<DesktopLaunchOutcome, CliError> {
    if args.restore {
        let restored = force_restore_claude_desktop_sessions(state_paths)?;
        let headline = if restored > 0 {
            format!("Restored {restored} Claude Desktop Liftgate session(s) to original state")
        } else {
            "No active or leftover Liftgate Claude Desktop session state found".to_owned()
        };
        return Ok(DesktopLaunchOutcome {
            kind: DesktopKind::ClaudeDesktop,
            headline,
            rows: Vec::new(),
            restored_sessions: Some(restored),
            waited_foreground: false,
            watcher_fallback_warn: false,
        });
    }

    sweep_stale_desktop_sessions(state_paths);

    let app_bin = resolve_claude_desktop(args.claude_desktop_bin.as_deref())?;
    let running = find_running_desktop_pids(
        DesktopKind::ClaudeDesktop,
        args.claude_desktop_bin.as_deref(),
    );
    if !running.is_empty() {
        if !args.restart_app {
            let pids = running
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            return Err(CliError::DesktopAppAlreadyRunning {
                app: "Claude Desktop",
                pids,
            });
        }
        stop_running_desktop_app(
            DesktopKind::ClaudeDesktop,
            args.claude_desktop_bin.as_deref(),
        )
        .await;
    }

    let target = ensure_gateway_ready_for_provider_target(
        state_paths,
        args.listen,
        args.remote.as_deref(),
        args.api_key.clone(),
        args.model.as_deref(),
        args.provider.as_deref(),
        args.opt.as_deref(),
        true,
    )
    .await?;

    let primary_model = args
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&target.default_model)
        .to_owned();
    let auth_token = normalize_optional_api_key(target.api_key.as_deref())
        .unwrap_or_else(|| PLACEHOLDER_API_KEY.to_owned());

    let discovered = target
        .client
        .fetch_models_for_route(target.route_spec.as_deref())
        .await
        .unwrap_or_default();

    let path_sets = resolve_claude_desktop_path_sets()?;
    let journals = state_paths.ensure_desktop_journals_dir()?;
    let journal_path = journals.join("claude-desktop.json");
    // A just-closed window may still have a watcher restoring its previous settings.
    wait_for_journal_release(&journal_path).await;
    let reservation = lock_profile_journal(&journal_path, DesktopKind::ClaudeDesktop)?;
    // Earlier versions used one journal per launch; their watchers can still be restoring the same profile.
    let journal_io = |source| CliError::StateIo {
        path: journals.clone(),
        source,
    };
    for entry in fs::read_dir(&journals).map_err(&journal_io)? {
        let entry = entry.map_err(&journal_io)?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with("claude-desktop") && name.ends_with(".json"))
        {
            return Err(CliError::ClaudeProfileInUse { path: entry.path() });
        }
    }
    let journal = DesktopSessionJournal {
        session_id: Uuid::new_v4().simple().to_string(),
        kind: DesktopKind::ClaudeDesktop,
        created_at_unix_ms: now_unix_ms(),
        launcher_pid: std::process::id(),
        watcher_pid: None,
        tracked_pids: Vec::new(),
        explicit_bin: args.claude_desktop_bin.clone(),
        payload: DesktopSessionPayload::ClaudeDesktop {
            backups: snapshot_claude_desktop_path_sets(&path_sets)?,
        },
    };
    let mut guard = ForegroundJournalGuard::create(journal_path, journal, Some(reservation))?;

    let scoped_base_url = target.scoped_base_url();
    let gateway_3p_url = format!("{}/claude-desktop", scoped_base_url.trim_end_matches('/'));
    let profile_doc =
        build_claude_desktop_3p_profile(&gateway_3p_url, &auth_token, &primary_model, &discovered);
    apply_claude_desktop_3p_profile(&path_sets, &profile_doc)?;

    let proxy_env = desktop_no_proxy(target.client.base_url());

    let tracked_pids = spawn_desktop_application(
        state_paths,
        DesktopKind::ClaudeDesktop,
        &app_bin,
        args.claude_desktop_bin.as_deref(),
        &args.passthrough_args,
        &proxy_env,
    )
    .await?;

    finalize_or_watch_session(
        &mut guard,
        tracked_pids,
        args.wait,
        "Claude Desktop launched via Liftgate (auto-restore armed)",
        vec![
            ("App", app_bin.display_label().to_owned()),
            ("3P Gateway", gateway_3p_url),
            ("Default Model", primary_model),
            (
                "Auto-Restore",
                "restores original 1P/3P state automatically when Claude Desktop exits".to_owned(),
            ),
        ],
    )
    .await
}

fn desktop_no_proxy(base_url: &str) -> [(String, String); 2] {
    let value = merge_endpoint_no_proxy(
        std::env::var("NO_PROXY")
            .or_else(|_| std::env::var("no_proxy"))
            .ok()
            .as_deref(),
        Some(base_url),
    );
    [
        ("NO_PROXY".to_owned(), value.clone()),
        ("no_proxy".to_owned(), value),
    ]
}
