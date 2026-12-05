use super::*;

#[tokio::test]
async fn serves_embedded_ui_assets_and_enforces_admin_shutdown_token() {
    static MOCK_UI: &[EmbeddedUiAsset] = &[
        ("index.html", b"<!doctype html><title>Liftgate</title>"),
        ("assets/app.js", b"console.log('ready');"),
    ];

    let backend = Arc::new(MockAcpBackend::new(Vec::new()));
    let limits =
        GatewayLimits::try_new(16 * 1024 * 1024, 12 * 1024 * 1024, 64, 16, 64, 30).unwrap();
    let (shutdown_handle, shutdown_rx) = AdminShutdownHandle::new(Arc::from("secret-stop-token"));
    let telemetry = Arc::new(TelemetryHub::new());
    let app = build_router(AppState {
        backend: Arc::clone(&backend),
        agy_backends: Arc::new(liftgate_server::agy_instances::AgyBackendPool::single(
            Arc::clone(&backend),
        )),
        pool: Arc::new(SessionPool::new(limits)),
        telemetry: Arc::clone(&telemetry),
        config: GatewayRuntimeConfig {
            title_model_file: None,
            spill_dir: None,
            settings_path: None,
            default_model: ModelId::try_new("gemini-4-carbon-high").unwrap(),
            acp_mode: AcpModeId::try_new("auto").unwrap(),
            api_key: None,
            limits,
            vision_offload: Arc::new(AtomicBool::new(false)),
            mcp_tool_bridge: Arc::new(AtomicBool::new(true)),
            mcp_server: None,
            isolated_session_cwd: None,
        },
        ui_dist_dir: None,
        embedded_ui: MOCK_UI,
        admin_shutdown: Some(shutdown_handle),
    });

    let root_resp = app
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(root_resp.status(), StatusCode::OK);
    assert_eq!(
        root_resp.headers().get("content-type").unwrap(),
        "text/html; charset=utf-8"
    );
    // Only the dashboard's own origin may frame it.
    assert_eq!(
        root_resp.headers()["content-security-policy"],
        "frame-ancestors 'self'"
    );
    assert_eq!(root_resp.headers()["x-frame-options"], "SAMEORIGIN");

    let js_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/assets/app.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(js_resp.status(), StatusCode::OK);
    assert_eq!(
        js_resp.headers().get("content-type").unwrap(),
        "application/javascript; charset=utf-8"
    );

    let unknown_api_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/nonexistent-endpoint")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unknown_api_resp.status(), StatusCode::NOT_FOUND);

    let bad_shutdown = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/admin/shutdown")
                .header(ADMIN_SHUTDOWN_HEADER, "wrong-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_shutdown.status(), StatusCode::UNAUTHORIZED);
    assert!(!*shutdown_rx.borrow());

    let ok_shutdown = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/admin/shutdown")
                .header(ADMIN_SHUTDOWN_HEADER, "secret-stop-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_shutdown.status(), StatusCode::OK);
    assert!(*shutdown_rx.borrow());

    let sse_resp = app
        .oneshot(
            Request::builder()
                .uri("/api/telemetry/events")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);
    let sse_bytes = sse_resp.into_body().collect().await.unwrap().to_bytes();
    assert!(sse_bytes.is_empty());
}

#[tokio::test]
async fn codex_responses_repairs_malformed_tool_escapes_raw_newlines_and_backtick_wrappers() {
    let backend = Arc::new(MockAcpBackend::new(vec![MockScript::Immediate {
        thoughts: Vec::new(),
        chunks_template: vec![
            "我现在更新 `routes.rs` 并检索会话记录。`<agy_tool_call_{NONCE}>\n\
             {\"name\": \"apply_patch\", \"input\": \"*** Begin Patch\\n*** Update File: src/routes.rs\\n@@\\n+#[derive(Clone, Debug)]\n+pub struct Guard {}\\n*** End Patch\"}\n\
             </agy_tool_call_{NONCE}>`\n\
             <agy_tool_call_{NONCE}>\n\
             {\"name\": \"exec_command\", \"arguments\": {\"cmd\": \"if ($t -notmatch '^# AGENTS\\.md') { Write-Output \\\"ok\\\" }\", \"workdir\": \"D:\\\\rust_pro\\\\agy\"}}\n\
             </agy_tool_call_{NONCE}>"
                .to_owned(),
        ],
    }]));

    let app = test_app(Arc::clone(&backend), 30);
    let req = json!({
        "model": "gpt-5.4",
        "stream": false,
        "tools": [
            {
                "type": "custom",
                "name": "apply_patch",
                "description": "Apply patch"
            },
            {
                "type": "function",
                "name": "exec_command",
                "description": "Run command",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "cmd": { "type": "string" },
                        "workdir": { "type": "string" }
                    },
                    "required": ["cmd"]
                }
            }
        ],
        "input": [
            { "type": "message", "role": "user", "content": "Update routes.rs and verify." }
        ]
    });

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(req.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let output = body["output"].as_array().unwrap();
    assert_eq!(output.len(), 3);

    assert_eq!(output[0]["type"], "message");
    let visible_text = output[0]["content"][0]["text"].as_str().unwrap();
    assert_eq!(visible_text, "我现在更新 `routes.rs` 并检索会话记录。");
    assert!(!visible_text.contains("agy_tool_call_"));

    assert_eq!(output[1]["type"], "custom_tool_call");
    assert_eq!(output[1]["name"], "apply_patch");
    assert!(
        output[1]["input"]
            .as_str()
            .unwrap()
            .contains("+#[derive(Clone, Debug)]\n+pub struct Guard {}")
    );

    assert_eq!(output[2]["type"], "function_call");
    assert_eq!(output[2]["name"], "exec_command");
    let parsed_args: Value = serde_json::from_str(output[2]["arguments"].as_str().unwrap())
        .expect("function_call arguments must be valid RFC-8259 JSON");
    assert!(
        parsed_args["cmd"]
            .as_str()
            .unwrap()
            .contains(r"'^# AGENTS\.md'")
    );
}

#[tokio::test]
async fn launcher_inventory_requires_dashboard_origin_and_gateway_auth() {
    let state = test_state(
        Arc::new(MockAcpBackend::new(Vec::new())),
        30,
        Some("dashboard-key"),
    );
    let app = liftgate_server::routes::build_router_with_launchers(state, |local_titles| {
        assert!(!local_titles);
        Some(liftgate_launcher_history::LauncherInventory {
            command_prefix: "lg".into(),
            directories: vec![],
            more_profiles: false,
        })
    });
    for (origin, token, expected) in [
        ("http://127.0.0.1:8787", "wrong", StatusCode::UNAUTHORIZED),
        (
            "https://example.org",
            "dashboard-key",
            StatusCode::FORBIDDEN,
        ),
        ("http://127.0.0.1:8787", "dashboard-key", StatusCode::OK),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/telemetry/launchers")
                    .header("host", "127.0.0.1:8787")
                    .header("origin", origin)
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), expected);
        assert_eq!(resp.headers()["cache-control"], "no-store");
    }
}

#[tokio::test]
async fn native_instance_login_requires_local_origin_auth_and_fixed_arguments()
-> Result<(), Box<dyn std::error::Error>> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    let state = test_state(
        Arc::new(MockAcpBackend::new(Vec::new())),
        30,
        Some("test-key"),
    );
    let root = std::env::temp_dir().join(format!("lg-dashboard-login-{}", uuid::Uuid::new_v4()));
    let registry = liftgate_server::provider_runtime::ProviderRuntimeRegistry::load_from_dir(
        &root,
        &ModelId::fallback_primary(),
        None,
    )?;
    state.telemetry.set_provider_registry(Arc::new(registry));
    let expected = root.join("providers/agy-2");
    let opened = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let record = Arc::clone(&opened);
    let app =
        liftgate_server::routes::DashboardLogin::install(build_router(state), move |dir, _| {
            assert_eq!(dir.as_ref(), Some(&expected));
            record.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            true
        });
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(liftgate_server::routes::serve_router(
        listener,
        app,
        async {
            let _ = stopped.await;
        },
    ));
    let post = async |path: &str,
                      origin: &str,
                      key: &str,
                      body: &str|
           -> Result<String, std::io::Error> {
        let mut tcp = TcpStream::connect(addr).await?;
        tcp.write_all(format!("POST /api/telemetry/providers/{path} HTTP/1.1\r\nHost: {addr}\r\nOrigin: {origin}\r\nAuthorization: Bearer {key}\r\nX-Liftgate-Client: dashboard\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",body.len()).as_bytes()).await?;
        let mut response = String::new();
        tcp.take(8192).read_to_string(&mut response).await?;
        Ok(response)
    };
    let origin = format!("http://{addr}");
    let created = post("instances", &origin, "test-key", r#"{"driver":"agy_acp"}"#).await?;
    assert!(
        created.starts_with("HTTP/1.1 201") && created.contains("agy-2"),
        "{created}"
    );
    let login = r#"{"provider_id":"agy-2"}"#;
    for (from, key, body, status) in [
        ("https://example.org", "test-key", login, "403"),
        ("http://localhost:1", "test-key", login, "403"),
        (origin.as_str(), "wrong", login, "401"),
        (
            origin.as_str(),
            "test-key",
            r#"{"provider_id":"agy","args":["--other"]}"#,
            "400",
        ),
        (
            origin.as_str(),
            "test-key",
            r#"{"provider_id":"openai"}"#,
            "422",
        ),
        (origin.as_str(), "test-key", login, "200"),
        (origin.as_str(), "test-key", login, "429"),
    ] {
        let response = post("login", from, key, body).await?;
        assert!(
            response.starts_with(&format!("HTTP/1.1 {status}")),
            "{response}"
        );
    }
    assert_eq!(opened.load(std::sync::atomic::Ordering::Relaxed), 1);
    let _ = stop.send(());
    task.await??;
    std::fs::remove_dir_all(root)?;
    Ok(())
}
