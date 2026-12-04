use super::*;

#[test]
fn ephemeral_guard_removes_file_on_drop_leaving_zero_artifacts() {
    let temp_root = std::env::temp_dir().join(format!("liftgate-state-test-{}", Uuid::new_v4()));
    let paths = StatePaths::resolve(Some(temp_root.clone())).unwrap();
    let dead_orphan = paths
        .ensure_ephemeral_dir()
        .unwrap()
        .join("claude-99999999-deadbeef.json");
    fs::write(&dead_orphan, b"{}").unwrap();
    assert!(dead_orphan.is_file());

    let created_path = {
        let guard = EphemeralFileGuard::create(&paths, "claude", "json", b"{}").unwrap();
        assert!(guard.path().is_file());
        assert!(!dead_orphan.exists());
        guard.path().to_path_buf()
    };
    assert!(!created_path.exists());

    let _ = fs::remove_dir_all(&temp_root);
}

#[test]
fn atomic_daemon_state_roundtrip() {
    let temp_root = std::env::temp_dir().join(format!("liftgate-daemon-test-{}", Uuid::new_v4()));
    let paths = StatePaths::resolve(Some(temp_root.clone())).unwrap();

    let sample = DaemonState {
        phase: Default::default(),
        pid: 4242,
        listen: "127.0.0.1:8787".parse().unwrap(),
        ui_listen: Some("127.0.0.1:5173".parse().unwrap()),
        default_model: "gemini-4-carbon-high".to_owned(),
        acp_mode: "auto".to_owned(),
        api_key: Some("secret".to_owned()),
        agy_bin: None,
        acp_cwd: None,
        ui_dir: None,
        agy_proxy: None,
        lg_auto_update: true,
        agy_auto_update: true,
        vision_offload: true,
        mcp_tool_bridge: true,
        max_low_cache_records: LowCacheRecordLimit::default(),
        low_cache_threshold_bps: CacheHitThresholdBps::default(),
        capture_low_cache_request_details: true,
        capture_full_context: true,
        max_context_captures: ContextCaptureRecordLimit::default(),
        max_context_capture_mib: ContextCaptureDiskMib::default(),
        max_line_bytes: DEFAULT_MAX_LINE_BYTES,
        max_body_bytes: DEFAULT_MAX_BODY_BYTES,
        channel_capacity: DEFAULT_CHANNEL_CAPACITY,
        max_idle_sessions: DEFAULT_MAX_IDLE_SESSIONS,
        max_stored_responses: DEFAULT_MAX_STORED_RESPONSES,
        turn_timeout_secs: DEFAULT_TURN_TIMEOUT_SECS,
        shutdown_token: "tok-123".to_owned(),
        started_at_unix_ms: 1000,
        log_file: paths.log_file(),
    };
    paths.write_daemon(&sample).unwrap();
    let loaded = paths.read_daemon().unwrap().unwrap();
    assert_eq!(loaded.pid, 4242);
    assert_eq!(loaded.dashboard_base_url(), "http://127.0.0.1:5173");
    assert!(loaded.agy_auto_update);
    assert!(loaded.vision_offload);
    assert!(loaded.mcp_tool_bridge);
    assert!(loaded.agy_proxy.is_none());
    assert!(loaded.capture_full_context);
    assert_eq!(loaded.max_context_capture_mib.get(), 512);

    paths.remove_daemon().unwrap();
    assert!(paths.read_daemon().unwrap().is_none());

    let defaults = paths.read_settings().unwrap();
    assert!(defaults.agy_proxy.is_none());
    assert!(defaults.agy_auto_update);
    assert!(!defaults.vision_offload);
    assert!(!resolve_effective_vision_offload(None, false, &defaults));
    assert!(resolve_effective_vision_offload(
        Some(true),
        false,
        &defaults
    ));
    assert!(!resolve_effective_vision_offload(None, true, &defaults));
    assert!(defaults.mcp_tool_bridge);
    assert!(resolve_effective_mcp_tool_bridge(None, false, &defaults));
    assert!(!resolve_effective_mcp_tool_bridge(None, true, &defaults));
    assert!(!resolve_effective_mcp_tool_bridge(
        Some(false),
        false,
        &defaults
    ));
    assert!(!defaults.capture_full_context);
    assert!(!resolve_effective_capture_full_context(
        None, false, &defaults
    ));
    assert!(resolve_effective_capture_full_context(
        Some(true),
        false,
        &defaults
    ));
    assert!(!resolve_effective_capture_full_context(
        Some(true),
        true,
        &defaults
    ));
    assert_eq!(
        resolve_effective_max_context_captures(None, &defaults)
            .unwrap()
            .get(),
        200
    );
    assert!(resolve_effective_max_context_captures(Some(0), &defaults).is_err());
    assert_eq!(
        resolve_effective_max_context_capture_mib(Some(1024), &defaults)
            .unwrap()
            .bytes(),
        1024 * 1024 * 1024
    );
    assert!(resolve_effective_max_context_capture_mib(Some(8), &defaults).is_err());

    let mut updated = defaults;
    updated.agy_proxy = Some(ProxyUrl::try_new("7890").unwrap());
    updated.agy_auto_update = false;
    updated.vision_offload = true;
    updated.mcp_tool_bridge = false;
    updated.capture_full_context = true;
    paths.write_settings(&updated).unwrap();
    let reloaded = paths.read_settings().unwrap();
    assert_eq!(
        reloaded.agy_proxy.as_ref().map(ProxyUrl::as_str),
        Some("http://127.0.0.1:7890")
    );
    assert!(!reloaded.agy_auto_update);
    assert!(reloaded.vision_offload);
    assert!(!reloaded.mcp_tool_bridge);
    assert!(resolve_effective_capture_full_context(
        None, false, &reloaded
    ));
    assert!(!resolve_effective_mcp_tool_bridge(None, false, &reloaded));
    assert!(resolve_effective_mcp_tool_bridge(
        Some(true),
        false,
        &reloaded
    ));
    let _ = fs::remove_dir_all(&temp_root);
}
