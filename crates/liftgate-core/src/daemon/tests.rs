use super::*;

#[test]
fn session_route_spec_combines_provider_and_opt_flags() {
    assert_eq!(
        resolve_session_route_spec(None, None).unwrap(),
        (None, None)
    );
    let (route, prov) = resolve_session_route_spec(Some("openai"), None).unwrap();
    assert_eq!(route.as_deref(), Some("openai"));
    assert_eq!(prov, Some(ProviderId::openai()));
    let (route, _) = resolve_session_route_spec(Some("claude@raw"), None).unwrap();
    assert_eq!(route.as_deref(), Some("anthropic@passthrough"));
    let (route, _) =
        resolve_session_route_spec(Some("gemini@passthrough"), Some("optimized")).unwrap();
    assert_eq!(route.as_deref(), Some("gemini@optimized"));
    let (route, prov) = resolve_session_route_spec(None, Some("passthrough")).unwrap();
    assert_eq!(route.as_deref(), Some("@passthrough"));
    assert_eq!(prov, None);
    assert!(matches!(
        resolve_session_route_spec(Some("summarize the repo"), None),
        Err(CliError::InvalidProviderRoute { .. })
    ));
    assert!(matches!(
        resolve_session_route_spec(None, Some("turbo")),
        Err(CliError::InvalidOptimizationMode { .. })
    ));
}

#[test]
fn current_process_pid_is_detected_alive() {
    assert!(is_pid_alive(std::process::id()));
}

#[test]
fn tail_file_lines_returns_requested_suffix() {
    let tmp = std::env::temp_dir().join(format!("liftgate-tail-{}.log", Uuid::new_v4()));
    fs::write(&tmp, "line1\nline2\nline3\nline4\n").unwrap();
    let out = tail_file_lines(&tmp, 2).unwrap();
    assert_eq!(out, "line3\nline4");
    let _ = fs::remove_file(&tmp);
}

#[test]
fn managed_daemon_api_key_takes_precedence_over_ambient_env_unless_explicitly_overridden() {
    let listen: SocketAddr = "127.0.0.1:18789".parse().unwrap();
    let daemon = DaemonState {
        phase: Default::default(),
        pid: std::process::id(),
        listen,
        ui_listen: None,
        default_model: "gemini-4-carbon-high".to_owned(),
        acp_mode: "auto".to_owned(),
        api_key: Some("daemon-secret".to_owned()),
        agy_bin: None,
        acp_cwd: None,
        ui_dir: None,
        agy_proxy: None,
        lg_auto_update: true,
        agy_auto_update: true,
        vision_offload: false,
        mcp_tool_bridge: true,
        max_low_cache_records: liftgate_types::config::LowCacheRecordLimit::default(),
        low_cache_threshold_bps: liftgate_types::config::CacheHitThresholdBps::default(),
        capture_low_cache_request_details: true,
        capture_full_context: false,
        max_context_captures: liftgate_types::config::ContextCaptureRecordLimit::default(),
        max_context_capture_mib: liftgate_types::config::ContextCaptureDiskMib::default(),
        max_line_bytes: liftgate_types::config::DEFAULT_MAX_LINE_BYTES,
        max_body_bytes: liftgate_types::config::DEFAULT_MAX_BODY_BYTES,
        channel_capacity: liftgate_types::config::DEFAULT_CHANNEL_CAPACITY,
        max_idle_sessions: liftgate_types::config::DEFAULT_MAX_IDLE_SESSIONS,
        max_stored_responses: liftgate_types::config::DEFAULT_MAX_STORED_RESPONSES,
        turn_timeout_secs: liftgate_types::config::DEFAULT_TURN_TIMEOUT_SECS,
        shutdown_token: "tok".to_owned(),
        started_at_unix_ms: 1,
        log_file: Path::new("gateway.log").to_path_buf(),
    };
    assert_eq!(
        resolve_client_api_key(None, Some(&daemon), listen).as_deref(),
        Some("daemon-secret")
    );
    assert_eq!(
        resolve_client_api_key(Some("cli-override"), Some(&daemon), listen).as_deref(),
        Some("cli-override")
    );
    assert_eq!(
        resolve_client_api_key(Some("local-agy"), None, listen),
        None
    );
}

#[test]
fn serve_args_from_daemon_state_preserves_custom_paths_and_limits() {
    let daemon = DaemonState {
        phase: Default::default(),
        pid: 99,
        listen: "127.0.0.1:18790".parse().unwrap(),
        ui_listen: Some("127.0.0.1:18791".parse().unwrap()),
        default_model: "claude-opus-4-6-thinking".to_owned(),
        acp_mode: "accept-edits".to_owned(),
        api_key: Some("k".to_owned()),
        agy_bin: Some(PathBuf::from("/opt/custom/agy")),
        acp_cwd: Some(PathBuf::from("/tmp/acp-work")),
        ui_dir: Some(PathBuf::from("/srv/ui")),
        agy_proxy: None,
        lg_auto_update: true,
        agy_auto_update: false,
        vision_offload: false,
        mcp_tool_bridge: false,
        max_low_cache_records: liftgate_types::config::LowCacheRecordLimit::try_new(250).unwrap(),
        low_cache_threshold_bps: liftgate_types::config::CacheHitThresholdBps::try_from_percent(40)
            .unwrap(),
        capture_low_cache_request_details: false,
        capture_full_context: true,
        max_context_captures: liftgate_types::config::ContextCaptureRecordLimit::try_new(40)
            .unwrap(),
        max_context_capture_mib: liftgate_types::config::ContextCaptureDiskMib::try_new(2048)
            .unwrap(),
        max_line_bytes: 67_108_864,
        max_body_bytes: 33_554_432,
        channel_capacity: 512,
        max_idle_sessions: 32,
        max_stored_responses: 128,
        turn_timeout_secs: 3600,
        shutdown_token: "tok".to_owned(),
        started_at_unix_ms: 1,
        log_file: PathBuf::from("gateway.log"),
    };
    let restored = serve_args_from_daemon_state(&daemon);
    assert_eq!(restored.agy_bin, Some(PathBuf::from("/opt/custom/agy")));
    assert_eq!(restored.acp_cwd, Some(PathBuf::from("/tmp/acp-work")));
    assert_eq!(restored.ui_dir, Some(PathBuf::from("/srv/ui")));
    assert_eq!(restored.vision_offload, Some(false));
    assert_eq!(restored.mcp_tool_bridge, Some(false));
    assert_eq!(restored.max_low_cache_records, Some(250));
    assert_eq!(restored.low_cache_threshold_pct, Some(40));
    assert_eq!(restored.low_cache_capture_payload, Some(false));
    assert_eq!(restored.capture_full_context, Some(true));
    assert_eq!(restored.max_context_captures, Some(40));
    assert_eq!(restored.max_context_capture_mib, Some(2048));
    assert_eq!(restored.max_line_bytes, 67_108_864);
    assert_eq!(
        restored.max_body_bytes, 33_554_432,
        "explicit limits are kept"
    );

    let mut legacy = daemon.clone();
    legacy.max_line_bytes = liftgate_types::config::LEGACY_DEFAULT_MAX_LINE_BYTES;
    legacy.max_body_bytes = liftgate_types::config::LEGACY_DEFAULT_MAX_BODY_BYTES;
    let upgraded = serve_args_from_daemon_state(&legacy);
    assert_eq!(
        upgraded.max_body_bytes,
        liftgate_types::config::DEFAULT_MAX_BODY_BYTES
    );
    assert_eq!(
        upgraded.max_line_bytes,
        liftgate_types::config::DEFAULT_MAX_LINE_BYTES
    );
    assert_eq!(restored.max_idle_sessions, 32);
    assert_eq!(restored.turn_timeout_secs, 3600);
}

#[test]
fn recognizes_both_liftgate_and_lg_process_image_names() {
    assert!(is_recognized_gateway_exe_path(
        r"C:\Users\dev\.cargo\bin\liftgate.exe"
    ));
    assert!(is_recognized_gateway_exe_path(
        r"C:\Users\dev\.cargo\bin\lg.exe"
    ));
    assert!(is_recognized_gateway_exe_path("/usr/local/bin/liftgate"));
    assert!(is_recognized_gateway_exe_path("/usr/local/bin/lg"));
    assert!(!is_recognized_gateway_exe_path("/usr/bin/python3"));
    assert!(!is_recognized_gateway_exe_path(r"C:\liftgate\other.exe"));
}

#[test]
fn alias_lifecycle_validates_installs_overwrites_and_uninstalls() {
    assert!(validate_alias_stem("lg").is_ok());
    assert_eq!(validate_alias_stem("lg.exe").unwrap(), "lg");
    assert!(validate_alias_stem("../bad").is_err());
    assert!(validate_alias_stem("bad/name").is_err());

    let dir = std::env::temp_dir().join(format!("liftgate-alias-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let fake_src = alias_binary_path(&dir, "liftgate");
    fs::write(&fake_src, b"fake-binary-bytes").unwrap();
    let target = alias_binary_path(&dir, "lg");

    install_or_remove_alias(&fake_src, &target, "lg", false, false).unwrap();
    assert!(target.is_file());

    let other_src = alias_binary_path(&dir, "other");
    fs::write(&other_src, b"different-bytes").unwrap();
    assert!(matches!(
        install_or_remove_alias(&other_src, &target, "lg", false, false),
        Err(CliError::AliasTargetExists { .. })
    ));
    install_or_remove_alias(&other_src, &target, "lg", true, false).unwrap();

    install_or_remove_alias(&other_src, &target, "lg", false, true).unwrap();
    assert!(!target.exists());
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn reuses_healthy_daemon_before_requiring_discoverable_agy_binary() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    let temp = std::env::temp_dir().join(format!("liftgate-reuse-daemon-{}", Uuid::new_v4()));
    let state_paths = StatePaths::resolve(Some(temp.clone())).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        for _ in 0..4 {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let mut req_buf = [0u8; 1024];
            let n = stream.read(&mut req_buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&req_buf[..n]);
            let body = if req.starts_with("GET /v1/models ") {
                r#"{"object":"list","data":[{"id":"claude-opus-4-6-thinking"}]}"#
            } else {
                r#"{"status":"ok"}"#
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });

    let daemon = DaemonState {
        phase: Default::default(),
        pid: std::process::id(),
        listen: addr,
        ui_listen: None,
        default_model: "claude-opus-4-6-thinking".to_owned(),
        acp_mode: "agent".to_owned(),
        api_key: None,
        agy_bin: Some(PathBuf::from("/custom/non-path/agy")),
        acp_cwd: None,
        ui_dir: None,
        agy_proxy: None,
        lg_auto_update: true,
        agy_auto_update: true,
        vision_offload: false,
        mcp_tool_bridge: true,
        max_low_cache_records: liftgate_types::config::LowCacheRecordLimit::default(),
        low_cache_threshold_bps: liftgate_types::config::CacheHitThresholdBps::default(),
        capture_low_cache_request_details: true,
        capture_full_context: false,
        max_context_captures: liftgate_types::config::ContextCaptureRecordLimit::default(),
        max_context_capture_mib: liftgate_types::config::ContextCaptureDiskMib::default(),
        max_line_bytes: 33_554_432,
        max_body_bytes: 16_777_216,
        channel_capacity: 256,
        max_idle_sessions: 16,
        max_stored_responses: 64,
        turn_timeout_secs: 1800,
        shutdown_token: "tok".to_owned(),
        started_at_unix_ms: 1,
        log_file: state_paths.log_file(),
    };
    state_paths.write_daemon(&daemon).unwrap();

    let serve = ServeArgs {
        listen: addr,
        default_model: "claude-opus-4-6-thinking".to_owned(),
        acp_mode: "agent".to_owned(),
        max_line_bytes: 33_554_432,
        max_body_bytes: 16_777_216,
        channel_capacity: 256,
        max_idle_sessions: 16,
        max_stored_responses: 64,
        turn_timeout_secs: 1800,
        agy_bin: Some(temp.join("missing-agy-binary")),
        ..ServeArgs::default()
    };
    let outcome = start_daemon_with_exe(&state_paths, None, serve.clone(), false)
        .await
        .unwrap();
    assert!(outcome.already_running);
    assert!(outcome.config_matches);
    assert_eq!(outcome.daemon.listen, addr);
    assert_eq!(outcome.live_model_count, 1);

    let mut mismatched_serve = serve;
    mismatched_serve.no_mcp_tool_bridge = true;
    let mismatch_outcome = start_daemon_with_exe(&state_paths, None, mismatched_serve, false)
        .await
        .unwrap();
    assert!(mismatch_outcome.already_running);
    assert!(
        !mismatch_outcome.config_matches,
        "toggling --no-mcp-tool-bridge must be detected by config_matches"
    );

    server_task.abort();
    let _ = fs::remove_dir_all(&temp);
}

#[tokio::test]
async fn remote_endpoint_mode_connects_without_spawning_local_daemon_and_resets_cleanly() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    let temp = std::env::temp_dir().join(format!("liftgate-remote-mode-{}", Uuid::new_v4()));
    let state_paths = StatePaths::resolve(Some(temp.clone())).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        for _ in 0..32 {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let mut req_buf = [0u8; 2048];
            let n = stream.read(&mut req_buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&req_buf[..n]);
            let is_health = req.starts_with("GET /healthz ");
            let authed = req
                .lines()
                .any(|l| l.eq_ignore_ascii_case("authorization: bearer remote-secret"));
            let (status_line, body) = if is_health {
                ("200 OK", r#"{"status":"ok"}"#.to_owned())
            } else if !authed {
                ("401 Unauthorized", r#"{"error":"unauthorized"}"#.to_owned())
            } else if req.starts_with("GET /v1/models ") {
                (
                    "200 OK",
                    r#"{"object":"list","data":[{"id":"gemini-4-carbon-high","display_name":"Gemini 4 Carbon"},{"id":"gemini-3.8-flash-low","display_name":"Gemini 3.8 Flash"}]}"#.to_owned(),
                )
            } else {
                (
                    "200 OK",
                    serde_json::to_string(&GatewayTelemetrySnapshot {
                        generated_at_unix_ms: 1,
                        gateway_version: std::borrow::Cow::Borrowed("0.2.13"),
                        active_provider: "agy".to_owned(),
                        optimization_mode: liftgate_types::provider::OptimizationMode::Optimized,
                        optimization_policy: OptimizationPolicy::optimized(),
                        providers: Vec::new(),
                        vision_offload_enabled: false,
                        mcp_tool_bridge_enabled: true,
                        acp_process: liftgate_types::telemetry::AcpProcessTelemetry {
                            connected: true,
                            pid: Some(4242),
                            binary_path: "/usr/local/bin/agy".to_owned(),
                            session_cwd: "/srv/workspace".to_owned(),
                            os: std::borrow::Cow::Borrowed("linux"),
                            arch: std::borrow::Cow::Borrowed("x86_64"),
                            supervision_strategy: std::borrow::Cow::Borrowed("prctl"),
                            protocol_version: 1,
                            agent_name: Some("antigravity".to_owned()),
                            agent_version: Some("2.2.2".to_owned()),
                            started_at_unix_ms: 1,
                            uptime_secs: 60,
                            default_model: "gemini-4-carbon-high".to_owned(),
                            acp_mode: "agent".to_owned(),
                            rpc_requests_sent: 10,
                            rpc_responses_received: 10,
                            rpc_notifications_received: 20,
                            rpc_pending_in_flight: 0,
                            active_prompt_streams: 0,
                            recent_stderr: Vec::new(),
                            agy_proxy: None,
                            auto_update_enabled: true,
                            latest_known_version: None,
                            last_update_check_unix_ms: None,
                            last_auto_update_unix_ms: None,
                            last_auto_updated_from: None,
                            auto_update_note: None,
                        },
                        session_pool: liftgate_types::telemetry::SessionPoolTelemetry {
                            active_leased_sessions: 0,
                            suspended_mcp_sessions: 0,
                            idle_cached_sessions: 1,
                            max_idle_sessions: 16,
                            stored_responses: 2,
                            max_stored_responses: 64,
                            total_sessions_created: 1,
                            total_sessions_reused: 4,
                            mcp_continuations: 2,
                            total_sessions_closed_or_evicted: 0,
                            sessions: Vec::new(),
                        },
                        metrics: liftgate_types::telemetry::GatewayMetricsSummary::default(),
                        cache_telemetry: liftgate_types::telemetry::CacheTelemetrySummary::default(
                        ),
                        elastic_io: liftgate_types::telemetry::ElasticIoTelemetry::default(),
                        tool_call_telemetry:
                            liftgate_types::telemetry::ToolCallTelemetrySummary::default(),
                        context_capture: liftgate_types::telemetry::ContextCaptureSummary::default(
                        ),
                        usage: liftgate_types::pricing::UsageSummary::default(),
                        auto_update: None,
                        active_tasks: Vec::new(),
                        recent_tasks: Vec::new(),
                        available_models: Vec::new(),
                        routes: Vec::new(),
                        route_cooldowns: Vec::new(),
                        route_fallbacks: Vec::new(),
                    })
                    .unwrap(),
                )
            };
            let resp = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });

    // 1. Missing API key on protected remote endpoint fails verification before mutating settings
    let unauthed_res = execute_remote(
        &state_paths,
        &RemoteArgs {
            target: Some(addr.to_string()),
            ..RemoteArgs::default()
        },
    )
    .await;
    assert!(matches!(
        unauthed_res,
        Err(CliError::GatewayHttpStatus { status: 401, .. })
    ));
    assert_eq!(
        state_paths.read_settings().unwrap().target_mode,
        GatewayTargetMode::Local
    );

    // 1b. Ambient `AGY_GATEWAY_API_KEY` verifies protected remote endpoint without leaking
    //     the ambient secret into persisted `settings.json`!
    let env_verified = execute_remote_with_ambient_key(
        &state_paths,
        &RemoteArgs {
            target: Some(addr.to_string()),
            ..RemoteArgs::default()
        },
        Some("remote-secret".to_owned()),
    )
    .await
    .unwrap();
    assert!(env_verified.updated);
    assert!(env_verified.effective_is_remote);
    assert!(
        !env_verified.has_saved_api_key,
        "ambient environment API key must not be persisted into settings.json"
    );
    assert!(
        state_paths
            .read_settings()
            .unwrap()
            .remote_api_key
            .is_none()
    );

    // 2. Setting remote endpoint with explicit `--api-key` verifies and persists cleanly
    let set_out = execute_remote(
        &state_paths,
        &RemoteArgs {
            target: Some(addr.to_string()),
            api_key: Some("remote-secret".to_owned()),
            ..RemoteArgs::default()
        },
    )
    .await
    .unwrap();
    assert!(set_out.updated);
    assert!(set_out.effective_is_remote);
    assert!(set_out.has_saved_api_key);
    assert_eq!(
        set_out.probe.as_ref().and_then(|p| p.live_model_count),
        Some(2)
    );
    assert!(!state_paths.daemon_file().exists());

    // 3. `ensure_gateway_ready_for_target`, `inspect_gateway_status`, and `inspect_doctor`
    //    all route to the remote endpoint without needing a local `agy` binary or daemon!
    let ready = ensure_gateway_ready_for_target(&state_paths, None, None, None, None, true)
        .await
        .unwrap();
    assert!(ready.is_remote);
    assert_eq!(ready.default_model, "gemini-4-carbon-high");
    assert!(!state_paths.daemon_file().exists());

    let status = inspect_gateway_status(&state_paths, &StatusArgs::default())
        .await
        .unwrap();
    assert_eq!(status.mode, GatewayStatusMode::Remote);
    assert!(status.healthy);
    assert!(status.is_remote);

    let doctor = inspect_doctor(
        &state_paths,
        &DoctorArgs {
            agy_bin: Some(temp.join("nonexistent-agy")),
            ..DoctorArgs::default()
        },
        "lg",
    )
    .await
    .unwrap();
    assert!(
        doctor.ok,
        "doctor must pass in remote mode even without a local agy binary: {:?}",
        doctor.checks
    );

    // 4. `lg remote local` switches back to local mode cleanly
    let reset_out = execute_remote(
        &state_paths,
        &RemoteArgs {
            target: Some("local".to_owned()),
            clear_key: true,
            ..RemoteArgs::default()
        },
    )
    .await
    .unwrap();
    assert!(reset_out.updated);
    assert!(!reset_out.effective_is_remote);
    assert!(!reset_out.has_saved_api_key);

    server_task.abort();
    let _ = fs::remove_dir_all(&temp);
}
