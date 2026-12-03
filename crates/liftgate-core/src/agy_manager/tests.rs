use super::*;
use flate2::Compression;
use flate2::write::GzEncoder;
use serde_json::json;
use tar::{Builder, Header};
use tokio::io::AsyncWriteExt as _;
use tokio::net::TcpListener;

#[test]
fn platform_mapping_matches_official_install_scripts() {
    assert_eq!(
        detect_agy_platform_for("windows", "x86_64", false).unwrap(),
        "windows_amd64"
    );
    assert_eq!(
        detect_agy_platform_for("windows", "aarch64", false).unwrap(),
        "windows_arm64"
    );
    assert_eq!(
        detect_agy_platform_for("macos", "aarch64", false).unwrap(),
        "darwin_arm64"
    );
    assert_eq!(
        detect_agy_platform_for("linux", "x86_64", false).unwrap(),
        "linux_amd64"
    );
    assert_eq!(
        detect_agy_platform_for("linux", "x86_64", true).unwrap(),
        "linux_amd64_musl"
    );
    assert!(detect_agy_platform_for("freebsd", "x86_64", false).is_err());
}

#[test]
fn parses_agy_models_and_auth_classification_accurately() {
    let sample = "Fetching available models...\ngemini-4-carbon-high\tGemini 4 Carbon (High)\nclaude-sonnet-5-5-high\tClaude Sonnet 5.5 (High)\n";
    assert_eq!(count_agy_models_output(sample), 2);

    assert!(matches!(
        classify_auth_probe_failure("", "Error: not authenticated; please run agy acp --login"),
        AgyAuthStatus::NotSignedIn { .. }
    ));
    assert!(matches!(
        classify_auth_probe_failure(
            "",
            "Post https://googleapis.com: proxyconnect tcp: dial tcp 127.0.0.1:7890: connection refused"
        ),
        AgyAuthStatus::NetworkError { .. }
    ));
}

#[test]
fn tar_gz_extractor_unpacks_antigravity_entry_and_verifies_sha512() {
    let temp = std::env::temp_dir().join(format!("lg-agy-tar-test-{}", Uuid::new_v4()));
    fs::create_dir_all(&temp).unwrap();
    let tar_gz_path = temp.join("cli_linux_x64.tar.gz");
    let payload = b"#!/bin/sh\necho 1.5.9\n";

    {
        let f = File::create(&tar_gz_path).unwrap();
        let enc = GzEncoder::new(f, Compression::default());
        let mut builder = Builder::new(enc);
        let mut header = Header::new_gnu();
        header.set_size(payload.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        builder
            .append_data(&mut header, "antigravity", &payload[..])
            .unwrap();
        builder.into_inner().unwrap().finish().unwrap();
    }

    let hash = compute_file_sha512_hex(&tar_gz_path).unwrap();
    assert!(is_valid_sha512_hex(&hash));

    let out_bin = temp.join("agy");
    extract_agy_from_tar_gz(&tar_gz_path, &out_bin).unwrap();
    assert_eq!(fs::read(&out_bin).unwrap(), payload);

    // Exceeding the extracted binary limit must fail closed and delete partial output.
    let out_over = temp.join("agy-over");
    let err = extract_agy_from_tar_gz_with_limit(&tar_gz_path, &out_over, 4).unwrap_err();
    assert!(matches!(
        err,
        CliError::AgyArchive {
            source: ArchiveError::ExtractedBinaryTooLarge { .. },
            ..
        }
    ));
    assert!(!out_over.exists());

    let _ = fs::remove_dir_all(&temp);
}

#[tokio::test]
async fn mock_manifest_install_verifies_sha512_and_rejects_tampered_payload() {
    let temp = std::env::temp_dir().join(format!("lg-agy-inst-test-{}", Uuid::new_v4()));
    let state_paths = StatePaths::resolve(Some(temp.join("state"))).unwrap();
    let install_dir = temp.join("bin");
    fs::create_dir_all(&install_dir).unwrap();

    // Reuse our own compiled test binary or a valid system executable (`curl` / `cmd`)?
    // Even simpler: copy `std::env::current_exe()`? No, test binary exits 0 on `--version`? No, clap/libtest accepts `--help`, wait:
    // Let's check what executable exits 0 on `--version` on every OS: `curl` (`curl.exe --version` on Windows & `curl --version` on Unix)!
    // Or build a tiny payload to test SHA-512 mismatch deterministically first!
    let fake_bytes = b"corrupted-or-fake-payload".to_vec();
    let wrong_sha512 = "a".repeat(128);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let slug = detect_agy_platform_slug().unwrap();
    let manifest_body = serde_json::to_vec(&json!({
        "version": "9.9.9",
        "url": format!("http://{addr}/payload.bin"),
        "sha512": wrong_sha512,
    }))
    .unwrap();
    let expected_manifest_path = format!("/manifests/{slug}.json");

    let srv = tokio::spawn(async move {
        for _ in 0..2 {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let mut req_buf = vec![0u8; 2048];
            let n = stream.read(&mut req_buf).await.unwrap_or(0);
            let req_str = String::from_utf8_lossy(&req_buf[..n]);
            let body = if req_str.contains(&expected_manifest_path) {
                manifest_body.clone()
            } else {
                fake_bytes.clone()
            };
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes()).await;
            let _ = stream.write_all(&body).await;
        }
    });

    let err = execute_agy_install(
        &state_paths,
        &AgyInstallArgs {
            check: false,
            force: true,
            dir: Some(install_dir.clone()),
            proxy: None,
            skip_path: true,
            manifest_base_url: Some(format!("http://{addr}")),
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(err, CliError::AgyChecksumMismatch { .. }));
    assert!(!install_dir.join(agy_binary_filename()).exists());

    srv.abort();
    let _ = fs::remove_dir_all(&temp);
}

fn compile_mock_agy_binary(out_path: &Path, version: &str, fail_on_acp: bool) {
    let src_path = out_path.with_extension("rs");
    let fail_lit = if fail_on_acp { "true" } else { "false" };
    let code = format!(
        r#"use std::io::{{BufRead, Write}};
fn extract_id(line: &str) -> Option<u64> {{
    let rest = line.split("\"id\":").nth(1)?.trim_start();
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}}
fn main() {{
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--version") {{
        println!("{version}");
        return;
    }}
    if {fail_lit} {{
        eprintln!("mock broken agy binary");
        std::process::exit(1);
    }}
    let px = std::env::var("HTTPS_PROXY").unwrap_or_else(|_| "none".to_string());
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {{
        let Ok(line) = line else {{ break }};
        let Some(id) = extract_id(&line) else {{ continue }};
        if line.contains("\"method\":\"initialize\"") {{
            let _ = writeln!(stdout, "{{{{\"jsonrpc\":\"2.0\",\"id\":{{}},\"result\":{{{{\"protocolVersion\":1,\"agentInfo\":{{{{\"name\":\"MockAgy(px={{}})\",\"version\":\"{version}\"}}}}}}}}}}}}", id, px);
            let _ = stdout.flush();
        }} else if line.contains("\"method\":\"session/new\"") {{
            let _ = writeln!(stdout, "{{{{\"jsonrpc\":\"2.0\",\"id\":{{}},\"result\":{{{{\"sessionId\":\"sess-mock\",\"models\":{{{{\"availableModels\":[{{{{\"modelId\":\"gemini-4-carbon-high\",\"name\":\"Gemini 4 Carbon\"}}}}]}}}}}}}}}}}}", id);
            let _ = stdout.flush();
        }} else {{
            let _ = writeln!(stdout, "{{{{\"jsonrpc\":\"2.0\",\"id\":{{}},\"result\":{{{{}}}}}}}}", id);
            let _ = stdout.flush();
        }}
    }}
}}
"#
    );
    fs::write(&src_path, code).unwrap();
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let status = std::process::Command::new(rustc)
        .arg(&src_path)
        .arg("-O")
        .arg("-o")
        .arg(out_path)
        .status()
        .unwrap();
    assert!(status.success(), "rustc failed to compile mock agy binary");
    let _ = fs::remove_file(&src_path);
}

#[tokio::test]
async fn proxy_status_preserves_saved_settings() {
    let root = std::env::temp_dir().join(format!("lg-proxy-{}", Uuid::new_v4()));
    let paths = StatePaths::resolve(Some(root.clone())).unwrap();
    let mut settings = paths.read_settings().unwrap();
    settings.agy_proxy = Some(ProxyUrl::try_new("7890").unwrap());
    paths.write_settings(&settings).unwrap();
    let before = fs::read(paths.settings_file()).unwrap();
    let status = execute_proxy(
        &paths,
        &ProxyArgs {
            target: Some("status".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(!status.updated && !status.daemon_restarted);
    assert_eq!(fs::read(paths.settings_file()).unwrap(), before);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn proxy_injection_rollback_and_idle_auto_update_hot_swap_end_to_end() {
    use liftgate_server::acp_client::LiveAcpConfig;
    use liftgate_types::config::GatewayLimits;
    use liftgate_types::telemetry::TaskProtocol;

    let temp = std::env::temp_dir().join(format!("lg-agy-hotswap-{}", Uuid::new_v4()));
    let state_paths = StatePaths::resolve(Some(temp.join("state"))).unwrap();
    let bin_dir = temp.join("bin");
    let cwd_dir = temp.join("cwd");
    let build_dir = temp.join("build");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::create_dir_all(&cwd_dir).unwrap();
    fs::create_dir_all(&build_dir).unwrap();

    let active_bin = bin_dir.join(agy_binary_filename());
    let v2_raw_bin = build_dir.join(format!("v2-{}", agy_binary_filename()));
    let broken_bin = build_dir.join(format!("broken-{}", agy_binary_filename()));
    compile_mock_agy_binary(&active_bin, "1.5.8", false);
    compile_mock_agy_binary(&v2_raw_bin, "1.5.9", false);
    compile_mock_agy_binary(&broken_bin, "1.6.0", true);

    let limits = GatewayLimits::default();

    // 1. Default policy (`agy_proxy: None`) strips all proxy env vars.
    let direct_client = LiveAcpClient::spawn_and_init(LiveAcpConfig {
        binary_path: active_bin.clone(),
        extra_args: Vec::new(),
        session_cwd: cwd_dir.clone(),
        spill_dir: None,
        limits,
        agy_proxy: None,
        auto_update_enabled: true,
    })
    .await
    .unwrap();
    let direct_tel = direct_client.process_telemetry("gemini-4-carbon-high", "auto");
    assert_eq!(direct_tel.agent_name.as_deref(), Some("MockAgy(px=none)"));
    assert_eq!(direct_tel.agent_version.as_deref(), Some("1.5.8"));
    assert_eq!(direct_tel.agy_proxy, None);
    let _ = direct_client.close().await;

    // 2. Forced proxy (`7890` -> `http://127.0.0.1:7890`) is injected into `agy acp`.
    let forced_proxy = ProxyUrl::try_new("7890").unwrap();
    let live_client = Arc::new(
        LiveAcpClient::spawn_and_init(LiveAcpConfig {
            binary_path: active_bin.clone(),
            extra_args: Vec::new(),
            session_cwd: cwd_dir.clone(),
            spill_dir: None,
            limits,
            agy_proxy: Some(forced_proxy),
            auto_update_enabled: true,
        })
        .await
        .unwrap(),
    );
    let proxied_tel = live_client.process_telemetry("gemini-4-carbon-high", "auto");
    assert_eq!(
        proxied_tel.agent_name.as_deref(),
        Some("MockAgy(px=http://127.0.0.1:7890)")
    );
    assert_eq!(
        proxied_tel.agy_proxy.as_deref(),
        Some("http://127.0.0.1:7890")
    );

    // Clear proxy on a fresh client so local loopback manifest download uses direct HTTP.
    if let Ok(owned) = Arc::try_unwrap(live_client) {
        let _ = owned.close().await;
    }
    let live_client = Arc::new(
        LiveAcpClient::spawn_and_init(LiveAcpConfig {
            binary_path: active_bin.clone(),
            extra_args: Vec::new(),
            session_cwd: cwd_dir,
            spill_dir: None,
            limits,
            agy_proxy: None,
            auto_update_enabled: true,
        })
        .await
        .unwrap(),
    );
    let pool = Arc::new(SessionPool::new(limits));
    let telemetry = Arc::new(TelemetryHub::new());

    // 3. Broken candidate binary fails ACP handshake and rolls back cleanly to v1.5.8!
    let broken_stage = broken_bin.clone();
    let swap_err = live_client
        .hot_swap_binary_when_idle(
            &pool,
            None,
            || true,
            move |target| install_staged_agy_binary(&broken_stage, target),
        )
        .await;
    assert!(swap_err.is_err());
    let after_rollback = live_client.process_telemetry("gemini-4-carbon-high", "auto");
    assert!(after_rollback.connected);
    assert_eq!(after_rollback.agent_version.as_deref(), Some("1.5.8"));

    // 4. Serve v1.5.9 artifact (raw `.exe` on Windows, `.tar.gz` with `antigravity` on Unix).
    let (artifact_name, artifact_bytes) = if cfg!(windows) {
        ("agy.exe", fs::read(&v2_raw_bin).unwrap())
    } else {
        let tgz_path = build_dir.join("cli.tar.gz");
        let v2_bytes = fs::read(&v2_raw_bin).unwrap();
        {
            let f = File::create(&tgz_path).unwrap();
            let enc = GzEncoder::new(f, Compression::default());
            let mut builder = Builder::new(enc);
            let mut header = Header::new_gnu();
            header.set_size(v2_bytes.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, "antigravity", v2_bytes.as_slice())
                .unwrap();
            builder.into_inner().unwrap().finish().unwrap();
        }
        ("cli.tar.gz", fs::read(&tgz_path).unwrap())
    };
    let artifact_for_hash = build_dir.join(artifact_name);
    fs::write(&artifact_for_hash, &artifact_bytes).unwrap();
    let sha512 = compute_file_sha512_hex(&artifact_for_hash).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let slug = detect_agy_platform_slug().unwrap();
    let manifest_path = format!("/manifests/{slug}.json");
    let manifest_json = serde_json::to_vec(&json!({
        "version": "1.5.9",
        "url": format!("http://{addr}/{artifact_name}"),
        "sha512": sha512,
    }))
    .unwrap();

    let srv = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut req_buf = vec![0u8; 2048];
            let n = stream.read(&mut req_buf).await.unwrap_or(0);
            let req_str = String::from_utf8_lossy(&req_buf[..n]);
            let body = if req_str.contains(&manifest_path) {
                manifest_json.clone()
            } else {
                artifact_bytes.clone()
            };
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(hdr.as_bytes()).await;
            let _ = stream.write_all(&body).await;
        }
    });

    // Hold an active in-flight turn first to prove auto-update defers while busy.
    let active_turn = telemetry.begin_task(
        "task-busy-1".to_owned(),
        TaskProtocol::OpenaiResponses,
        true,
        "gemini-4-carbon-high".to_owned(),
        None,
        &[],
    );

    let (stop_tx, stop_rx) = watch::channel(false);
    let updater_client = Arc::clone(&live_client);
    let updater_pool = Arc::clone(&pool);
    let updater_tel = Arc::clone(&telemetry);
    let updater_paths = state_paths.clone();
    let updater_handle = tokio::spawn(async move {
        run_idle_agy_auto_updater_with_options(
            updater_paths,
            updater_client,
            updater_pool,
            updater_tel,
            stop_rx,
            IdleAutoUpdateOptions {
                initial_delay: Duration::from_millis(20),
                check_interval: Duration::from_secs(60),
                defer_retry: Duration::from_millis(60),
                empty_pool_cooldown_ms: 0,
                warm_pool_cooldown_ms: 0,
                manifest_base_url: Some(format!("http://{addr}")),
            },
        )
        .await;
    });

    // Wait until the updater detects 1.5.9 and defers because `active_turn` is in flight.
    for _ in 0..200 {
        let snap = live_client.process_telemetry("gemini-4-carbon-high", "auto");
        if snap.latest_known_version.as_deref() == Some("1.5.9") {
            assert_eq!(snap.agent_version.as_deref(), Some("1.5.8"));
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        live_client.current_agent_version().as_deref(),
        Some("1.5.8")
    );

    // Complete the turn so the gateway transitions to idle; updater should hot-swap to 1.5.9.
    active_turn.complete(
        "end_turn".to_owned(),
        liftgate_types::acp::AcpUsage::default(),
    );

    for _ in 0..250 {
        if live_client.current_agent_version().as_deref() == Some("1.5.9") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    let updated_tel = live_client.process_telemetry("gemini-4-carbon-high", "auto");
    assert!(updated_tel.connected);
    assert_eq!(updated_tel.agent_version.as_deref(), Some("1.5.9"));
    assert_eq!(updated_tel.last_auto_updated_from.as_deref(), Some("1.5.8"));

    let _ = stop_tx.send_replace(true);
    let _ = updater_handle.await;
    srv.abort();
    if let Ok(owned) = Arc::try_unwrap(live_client) {
        let _ = owned.close().await;
    }
    let _ = fs::remove_dir_all(&temp);
}

#[test]
fn bare_agy_login_target_honors_builtin_agy_profile_and_cli_proxy_precedence() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let temp = std::env::temp_dir().join(format!(
        "liftgate-agy-login-target-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&temp).unwrap();
    let state_paths = StatePaths::resolve(Some(temp.clone())).unwrap();

    // Without providers.json, bare `lg agy login` falls back to unisolated built-in defaults.
    let default_target = resolve_agy_login_target(
        &state_paths,
        None,
        &crate::cli::AgyLoginArgs {
            install: false,
            proxy: None,
            no_restart: false,
            provider: None,
        },
    )
    .unwrap();
    assert_eq!(default_target.provider_id, "agy");
    assert!(default_target.data_dir.is_none());
    assert!(default_target.extra_args.is_empty());

    // Configure built-in `agy` profile with custom data_dir, command, command_args, and proxy.
    let custom_data_dir = temp.join("custom-agy-home");
    let fake_bin = temp.join("custom-agy-bin");
    fs::write(&fake_bin, "#!/bin/sh\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fake_bin, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let reg = liftgate_server::provider_runtime::ProviderRuntimeRegistry::load_from_dir(
        state_paths.root(),
        &liftgate_types::config::ModelId::fallback_primary(),
        None,
    )
    .unwrap();
    let mut agy_profile = reg
        .config_snapshot()
        .get(&liftgate_types::provider::ProviderId::agy())
        .cloned()
        .unwrap();
    agy_profile.data_dir = Some(custom_data_dir.clone());
    agy_profile.command = Some(fake_bin.clone());
    agy_profile.command_args = vec!["--custom-flag".to_owned()];
    agy_profile.proxy = Some(ProxyUrl::try_new("http://127.0.0.1:9123").unwrap());
    reg.upsert_provider(agy_profile, None).unwrap();

    let profile_target = resolve_agy_login_target(
        &state_paths,
        None,
        &crate::cli::AgyLoginArgs {
            install: false,
            proxy: None,
            no_restart: false,
            provider: None,
        },
    )
    .unwrap();
    assert_eq!(profile_target.provider_id, "agy");
    assert_eq!(
        profile_target.data_dir.as_deref(),
        Some(custom_data_dir.as_path())
    );
    assert!(custom_data_dir.exists());
    assert_eq!(
        profile_target.extra_args,
        vec![
            "--gemini-dir".to_owned(),
            custom_data_dir.to_string_lossy().into_owned(),
            "--custom-flag".to_owned(),
        ]
    );
    assert_eq!(
        profile_target.proxy.as_ref().map(ProxyUrl::as_str),
        Some("http://127.0.0.1:9123")
    );
    let expected_bin = liftgate_server::platform::canonicalize_clean(&fake_bin);
    assert_eq!(
        profile_target.binary_path.as_deref(),
        Some(expected_bin.as_path())
    );

    // CLI `--proxy` still takes precedence over the built-in `agy` profile proxy.
    let cli_override_target = resolve_agy_login_target(
        &state_paths,
        None,
        &crate::cli::AgyLoginArgs {
            install: false,
            proxy: Some("http://127.0.0.1:9999".to_owned()),
            no_restart: false,
            provider: None,
        },
    )
    .unwrap();
    assert_eq!(
        cli_override_target.proxy.as_ref().map(ProxyUrl::as_str),
        Some("http://127.0.0.1:9999")
    );

    let _ = fs::remove_dir_all(&temp);
}
