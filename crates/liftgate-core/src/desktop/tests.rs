use super::*;

#[test]
fn appx_manifest_parser_selects_primary_gui_application() {
    let claude_manifest = r#"
            <Package>
              <Applications>
                <Application Id="SshProxy" Executable="app\resources\claude-ssh-proxy.exe" />
                <Application Id="Claude" Executable="app\Claude.exe" EntryPoint="Windows.FullTrustApplication" />
              </Applications>
            </Package>
        "#;
    assert_eq!(
        parse_appx_manifest_primary_app(claude_manifest, &["Claude", "App"]),
        Some(("Claude".to_owned(), "app\\Claude.exe".to_owned()))
    );

    let codex_manifest = r#"
            <Package>
              <Applications>
                <Application Id="App" Executable="app/ChatGPT.exe" EntryPoint="Windows.FullTrustApplication" />
              </Applications>
            </Package>
        "#;
    assert_eq!(
        parse_appx_manifest_primary_app(codex_manifest, &["App"]),
        Some(("App".to_owned(), "app/ChatGPT.exe".to_owned()))
    );
}

#[test]
fn windows_command_line_quoting_roundtrips_spaces_and_quotes() {
    assert_eq!(quote_windows_arg("--flag=simple"), "--flag=simple");
    assert_eq!(
        join_windows_command_line_args(&[
            "--flag=simple".to_owned(),
            r"--user-data-dir=C:\Users\Alice Smith\.liftgate\codex-app".to_owned(),
        ]),
        r#"--flag=simple "--user-data-dir=C:\Users\Alice Smith\.liftgate\codex-app""#
    );
    assert_eq!(quote_windows_arg(r#"a\"b"#), r#""a\\\"b""#);
}

#[test]
fn desktop_exe_matcher_distinguishes_gui_apps_from_cli_binaries() {
    // CLI binaries must NEVER be mistaken for desktop GUI apps.
    assert!(!is_matching_desktop_exe_path(
        DesktopKind::ClaudeDesktop,
        "/Users/alice/.local/bin/claude",
        None,
    ));
    assert!(!is_matching_desktop_exe_path(
        DesktopKind::ClaudeDesktop,
        r"C:\Users\alice\.local\bin\claude.exe",
        None,
    ));
    assert!(!is_matching_desktop_exe_path(
        DesktopKind::CodexApp,
        r"C:\Program Files\WindowsApps\OpenAI.Codex_1.0\app\resources\codex.exe",
        None,
    ));
    assert!(!is_matching_desktop_exe_path(
        DesktopKind::ClaudeDesktop,
        "/Applications/Claude.app/Contents/Frameworks/Claude Helper (Renderer).app/Contents/MacOS/Claude Helper (Renderer)",
        None,
    ));

    // Genuine GUI binaries across macOS, Windows (MSIX & Squirrel), and Linux MUST match.
    assert!(is_matching_desktop_exe_path(
        DesktopKind::ClaudeDesktop,
        "/Applications/Claude.app/Contents/MacOS/Claude",
        None,
    ));
    assert!(is_matching_desktop_exe_path(
        DesktopKind::ClaudeDesktop,
        r"C:\Program Files\WindowsApps\Claude_4.29.0.0_x64__pzs8sxrjxfjjc\app\Claude.exe",
        None,
    ));
    assert!(is_matching_desktop_exe_path(
        DesktopKind::ClaudeDesktop,
        r"C:\Users\alice\AppData\Local\AnthropicClaude\app-1.2.3\claude.exe",
        None,
    ));
    assert!(is_matching_desktop_exe_path(
        DesktopKind::ClaudeDesktop,
        "/usr/bin/claude-desktop",
        None,
    ));
    assert!(is_matching_desktop_exe_path(
        DesktopKind::CodexApp,
        "/Applications/Codex.app/Contents/MacOS/Codex",
        None,
    ));
    assert!(is_matching_desktop_exe_path(
        DesktopKind::CodexApp,
        r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1_x64__2p2nqsd0c76g0\app\ChatGPT.exe",
        None,
    ));
    assert!(is_matching_desktop_exe_path(
        DesktopKind::CodexApp,
        "/usr/bin/codex-desktop",
        None,
    ));
    assert!(is_linux_electron_or_appimage_main(
        DesktopKind::ClaudeDesktop,
        "/usr/lib/electron34/electron",
        "/usr/lib/electron34/electron\0/usr/lib/claude-desktop/app.asar\0",
    ));
    assert!(is_linux_electron_or_appimage_main(
        DesktopKind::CodexApp,
        "/tmp/.mount_CodexAbCdEf/usr/bin/app",
        "/tmp/.mount_CodexAbCdEf/usr/bin/app\0",
    ));
    assert!(!is_linux_electron_or_appimage_main(
        DesktopKind::ClaudeDesktop,
        "/usr/bin/node",
        "/usr/bin/node\0/usr/local/bin/claude\0",
    ));
}

#[test]
fn cross_platform_claude_desktop_paths_cover_macos_linux_and_windows_msix() {
    let mac = macos_claude_desktop_paths(Path::new("/Users/alice"));
    assert_eq!(
        mac.normal_config_path,
        PathBuf::from("/Users/alice/Library/Application Support/Claude/claude_desktop_config.json")
    );
    assert_eq!(
        mac.threep_dir,
        PathBuf::from("/Users/alice/Library/Application Support/Claude-3p")
    );

    let linux_xdg = linux_claude_desktop_paths(
        Path::new("/home/alice"),
        Some(Path::new("/custom/xdg")),
        false,
    );
    assert_eq!(
        linux_xdg.normal_config_path,
        PathBuf::from("/custom/xdg/Claude/claude_desktop_config.json")
    );
    let linux_flatpak = linux_claude_desktop_paths(
        Path::new("/home/alice"),
        Some(Path::new("/home/alice/.var/app/x/config")),
        true,
    );
    assert_eq!(
        linux_flatpak.normal_config_path,
        PathBuf::from("/home/alice/.config/Claude/claude_desktop_config.json")
    );

    let tmp = std::env::temp_dir().join(format!("lg-win-paths-{}", Uuid::new_v4()));
    let roaming = tmp.join("Roaming");
    let local = tmp.join("Local");
    let msix_cache = local
        .join("Packages")
        .join("Claude_pzs8sxrjxfjjc")
        .join("LocalCache");
    fs::create_dir_all(msix_cache.join("Roaming")).unwrap();
    fs::create_dir_all(msix_cache.join("Local")).unwrap();

    let sets = windows_claude_desktop_path_sets(&roaming, &local);
    assert_eq!(sets.len(), 4);

    let fp_app = tmp
        .join(".var")
        .join("app")
        .join("io.github.aaddrick.claude-desktop-debian")
        .join("config");
    fs::create_dir_all(&fp_app).unwrap();
    let fp_sets = linux_flatpak_claude_desktop_path_sets(&tmp);
    assert_eq!(fp_sets.len(), 1);
    assert_eq!(fp_sets[0].threep_dir, fp_app.join("Claude-3p"));
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn seed_ephemeral_codex_home_preserves_source_dir_and_never_copies_chatgpt_oauth_tokens() {
    // A relative --state-dir must generate a catalog path usable from the app's own cwd.
    let tmp = PathBuf::from(format!("lg-codex-app-seed-{}", Uuid::new_v4()));
    let fake_user_codex = tmp.join("dot-codex");
    let ephemeral_home = tmp.join("ephemeral-home");
    fs::create_dir_all(&fake_user_codex).unwrap();

    let original_config = "model = \"gpt-5\"\ncli_auth_credentials_store = \"keyring\"\nforced_login_method = \"chatgpt\"\n\n[mcp_servers.demo]\ncommand = \"npx\"\n";
    let original_oauth = r#"{"auth_mode":"chatgpt","tokens":{"access_token":"secret-user-oauth","account_id":"acct_real"}}"#;
    fs::write(fake_user_codex.join("config.toml"), original_config).unwrap();
    fs::write(fake_user_codex.join("auth.json"), original_oauth).unwrap();
    fs::write(fake_user_codex.join("AGENTS.md"), "# User rules\n").unwrap();

    seed_ephemeral_codex_home(
        &ephemeral_home,
        Some(&fake_user_codex),
        "http://127.0.0.1:8787",
        "gemini-4-carbon-high",
        "agy-local",
        b"{\"models\":[]}\n",
        false,
        false,
        false,
    )
    .unwrap();

    // Original `~/.codex` must remain 100% untouched (zero pollution).
    assert_eq!(
        fs::read_to_string(fake_user_codex.join("config.toml")).unwrap(),
        original_config
    );
    assert_eq!(
        fs::read_to_string(fake_user_codex.join("auth.json")).unwrap(),
        original_oauth
    );
    assert!(!fake_user_codex.join("agy-models.json").exists());

    // Ephemeral CODEX_HOME gets isolated API-key config/auth and never leaks ChatGPT OAuth.
    let merged = fs::read_to_string(ephemeral_home.join("config.toml")).unwrap();
    assert!(merged.contains("model_provider = \"agy\""));
    assert!(merged.contains("model = \"gemini-4-carbon-high\""));
    assert!(merged.contains("cli_auth_credentials_store = \"file\""));
    assert!(merged.contains("forced_login_method = \"api\""));
    assert!(merged.contains("requires_openai_auth = false"));
    assert!(merged.contains("experimental_bearer_token = \"agy-local\""));
    assert!(merged.contains("remote_control = false"));
    assert!(merged.contains("[mcp_servers.demo]"));
    assert!(!merged.contains("keyring"));

    let catalog_value = merged
        .lines()
        .find_map(|line| line.strip_prefix("model_catalog_json = "))
        .unwrap();
    let catalog: String = serde_json::from_str(catalog_value).unwrap();
    assert_eq!(
        Path::new(&catalog),
        dunce::canonicalize(&ephemeral_home)
            .unwrap()
            .join("agy-models.json")
    );

    let written_auth: Value =
        serde_json::from_slice(&fs::read(ephemeral_home.join("auth.json")).unwrap()).unwrap();
    assert_eq!(
        written_auth,
        json!({
            "auth_mode": "apikey",
            "OPENAI_API_KEY": "agy-local",
        })
    );
    assert!(ephemeral_home.join("agy-models.json").is_file());
    assert!(ephemeral_home.join("AGENTS.md").is_file());

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn msix_launch_helper_unlinks_spec_and_records_spawned_pid_with_injected_env() {
    let tmp = std::env::temp_dir().join(format!("lg-msix-helper-{}", Uuid::new_v4()));
    fs::create_dir_all(&tmp).unwrap();
    let spec_path = tmp.join("spec.json");
    let result_path = tmp.join("result.json");
    let probe_tmp = tmp.join("probe.tmp");
    let probe_out = tmp.join("probe.txt");
    let probe_src = tmp.join("probe_bin.rs");
    let probe_bin = tmp.join(if cfg!(windows) {
        "probe_bin.exe"
    } else {
        "probe_bin"
    });

    let code = r#"
fn main() {
    let mut args = std::env::args_os().skip(1);
    let tmp_path = args.next().unwrap();
    let out_path = args.next().unwrap();
    let val = std::env::var("CODEX_HOME").unwrap_or_default();
    std::fs::write(&tmp_path, val.as_bytes()).unwrap();
    std::fs::rename(&tmp_path, &out_path).unwrap();
}
"#;
    fs::write(&probe_src, code).unwrap();
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let compile_status = std::process::Command::new(rustc)
        .arg(&probe_src)
        .arg("-o")
        .arg(&probe_bin)
        .status()
        .unwrap();
    assert!(compile_status.success(), "rustc failed to build probe_bin");

    let spec = MsixLaunchSpec {
        executable: probe_bin,
        args: vec![
            probe_tmp.display().to_string(),
            probe_out.display().to_string(),
        ],
        env: vec![("CODEX_HOME".to_owned(), "/isolated/codex-home".to_owned())],
        result_path: result_path.clone(),
    };
    fs::write(&spec_path, serde_json::to_vec(&spec).unwrap()).unwrap();

    run_desktop_msix_launch(DesktopMsixLaunchArgs {
        spec: spec_path.clone(),
    })
    .unwrap();

    assert!(!spec_path.exists());
    let res: MsixLaunchResult = serde_json::from_slice(&fs::read(&result_path).unwrap()).unwrap();
    assert!(res.error.is_none());
    assert!(res.pid.unwrap_or(0) > 0);

    for _ in 0..100u8 {
        if probe_out.is_file() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        fs::read_to_string(&probe_out).unwrap_or_default(),
        "/isolated/codex-home"
    );
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn claude_desktop_3p_session_surgically_restores_and_keeps_concurrent_mcp_edits() {
    let tmp = std::env::temp_dir().join(format!("lg-claude-3p-{}", Uuid::new_v4()));
    let paths = ClaudeDesktopPathSet::from_dirs(tmp.join("Claude"), tmp.join("Claude-3p"));
    fs::create_dir_all(&paths.normal_dir).unwrap();
    fs::write(
        &paths.normal_config_path,
        r#"{"mcpServers":{"fs":{"command":"node"}}}"#,
    )
    .unwrap();

    let path_sets = vec![paths.clone()];
    let backups = snapshot_claude_desktop_path_sets(&path_sets).unwrap();
    let profile = build_claude_desktop_3p_profile(
        "http://127.0.0.1:8787/claude-desktop",
        "agy-local",
        "gemini-4-carbon-high",
        &[DiscoveredModel {
            id: "gemini-4-carbon-high".to_owned(),
            display_name: "Gemini 4 Carbon (High)".to_owned(),
            context_window: 500_000,
            auto_compact_token_limit: 425_000,
            ..Default::default()
        }],
    );
    assert_eq!(profile["inferenceProvider"], "gateway");
    assert_eq!(profile["inferenceGatewayAuthScheme"], "bearer");
    assert_eq!(profile["defaultModelEffort"], "high");
    assert_eq!(profile["modelDiscoveryEnabled"], false);
    let (_, token) = profile["inferenceGatewayBaseUrl"]
        .as_str()
        .unwrap()
        .rsplit_once("/s/")
        .unwrap();
    let plan = liftgate_desktop_catalog::ClaudeDesktopSlotPlan::decode(token).unwrap();
    assert_eq!(
        plan.resolve(profile["inferenceModels"][0]["name"].as_str().unwrap()),
        Some("gemini-4-carbon")
    );
    apply_claude_desktop_3p_profile(&path_sets, &profile).unwrap();

    // Verify 3P config is active and route IDs satisfy Claude Desktop's strict whitelist.
    let active_cfg = read_json_object_or_empty(&paths.normal_config_path).unwrap();
    assert_eq!(active_cfg.get("deploymentMode"), Some(&json!("3p")));
    assert!(paths.profile_path.is_file());
    let written_profile = read_json_object_or_empty(&paths.profile_path).unwrap();
    let first_model = written_profile
        .get("inferenceModels")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .unwrap();
    let first_model_name = first_model.get("name").and_then(Value::as_str).unwrap();
    assert!(liftgate_types::model::is_claude_desktop_safe_model_id(
        first_model_name
    ));
    assert_eq!(first_model.get("supports1m"), Some(&json!(true)));
    assert_eq!(first_model.get("prefer1m"), Some(&json!(true)));

    // Simulate the user adding a new MCP server inside Claude Desktop while running!
    patch_json_key_atomic(
        &paths.normal_config_path,
        "preferences",
        Some(json!({"coworkScheduledTasksEnabled": true})),
        false,
    )
    .unwrap();

    let history = paths.threep_dir.join("conversations");
    fs::create_dir(&history).unwrap();
    fs::write(history.join("saved"), "first conversation").unwrap();
    let mut meta = read_json_object_or_empty(&paths.meta_path).unwrap();
    meta.get_mut("entries")
        .unwrap()
        .as_array_mut()
        .unwrap()
        .push(json!({"id": "personal"}));
    meta.insert("appliedId".into(), json!("personal"));
    write_json_object_atomic(&paths.meta_path, &meta, false).unwrap();

    restore_claude_desktop_backups(&backups);

    assert_eq!(
        fs::read(history.join("saved")).unwrap(),
        b"first conversation"
    );
    assert!(!paths.profile_path.exists());
    let restored_meta = read_json_object_or_empty(&paths.meta_path).unwrap();
    assert_eq!(restored_meta["entries"], json!([{"id": "personal"}]));
    assert_eq!(restored_meta["appliedId"], "personal");
    let restored_cfg = read_json_object_or_empty(&paths.normal_config_path).unwrap();
    assert_eq!(restored_cfg["deploymentMode"], "1p");
    assert!(restored_cfg.contains_key("mcpServers"));
    assert_eq!(
        restored_cfg.get("preferences"),
        Some(&json!({"coworkScheduledTasksEnabled": true}))
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[tokio::test(start_paused = true)]
async fn interrupted_legacy_home_can_be_reopened_without_a_late_watcher_erasing_the_new_launch() {
    let id = Uuid::new_v4().simple().to_string();
    let root = std::env::temp_dir().join(format!("lg-profile-test-{id}"));
    let paths = StatePaths::resolve(Some(root.clone())).unwrap();
    let dir = paths
        .ensure_desktop_sessions_dir()
        .unwrap()
        .join(format!("codex-app-{id}"));
    let home = dir.join("codex-home");
    fs::create_dir_all(&home).unwrap();
    fs::write(home.join("state.sqlite"), b"original index").unwrap();
    fs::write(home.join("auth.json"), b"first launch").unwrap();
    let path = paths
        .ensure_desktop_journals_dir()
        .unwrap()
        .join(format!("codex-app-{id}.json"));
    let old: DesktopSessionJournal = serde_json::from_value(json!({
        "session_id": id, "kind": "codex-app", "created_at_unix_ms": 0, "launcher_pid": 0,
        "payload": {"session_type": "codex-app", "session_dir": dir, "user_data_dir": dir.join("user-data"), "ephemeral_user_data": true}
    })).unwrap();
    write_journal_file(&path, &old).unwrap();
    cleanup_session_journal(&path, &old).unwrap();
    assert!(!home.join("auth.json").exists());
    let inventory = launcher_storage(&paths, false).unwrap();
    assert!(
        inventory
            .directories
            .iter()
            .any(|row| row.profile_id.as_deref() == Some(&id)
                && canonicalize_clean(&row.path) == home)
    );

    let current = DesktopSessionJournal {
        session_id: Uuid::new_v4().to_string(),
        payload: DesktopSessionPayload::CodexProfile {
            session_dir: dir,
            user_data_dir: None,
        },
        ..old.clone()
    };
    write_journal_file(&path, &current).unwrap();
    fs::write(home.join("auth.json"), b"second launch").unwrap();
    run_desktop_watch(DesktopWatchArgs {
        journal: path.clone(),
        session_id: Some(old.session_id.clone()),
    })
    .await
    .unwrap();
    cleanup_session_journal(&path, &old).unwrap();
    assert_eq!(fs::read(home.join("auth.json")).unwrap(), b"second launch");
    cleanup_session_journal(&path, &current).unwrap();
    assert_eq!(
        fs::read(home.join("state.sqlite")).unwrap(),
        b"original index"
    );
    fs::remove_dir_all(root).unwrap();
}
