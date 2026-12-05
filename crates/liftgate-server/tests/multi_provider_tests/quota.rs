use super::*;
/// Plain `AcpBackend` that reports a scripted stand-in as the gateway's resolved `agy` binary.
#[cfg(unix)]
struct FakeAgyBackend(std::path::PathBuf);

#[cfg(unix)]
impl liftgate_server::agy_instances::ManagedAgyBackend for FakeAgyBackend {}

#[cfg(unix)]
impl AcpBackend for FakeAgyBackend {
    fn available_models(&self) -> Vec<AvailableModel> {
        Vec::new()
    }

    fn agy_launch(&self) -> Option<liftgate_server::acp_client::AgyLaunch> {
        Some(liftgate_server::acp_client::AgyLaunch {
            binary: self.0.clone(),
            proxy: None,
        })
    }

    async fn create_session(&self, system_append: &str) -> Result<SessionNewResult, AcpError> {
        DummyAcpBackend.create_session(system_append).await
    }

    async fn set_session_model(&self, s: &SessionId, m: &ModelId) -> Result<(), AcpError> {
        DummyAcpBackend.set_session_model(s, m).await
    }

    async fn set_session_mode(&self, s: &SessionId, m: &AcpModeId) -> Result<(), AcpError> {
        DummyAcpBackend.set_session_mode(s, m).await
    }

    async fn start_prompt(
        &self,
        s: &SessionId,
        prompt: &[AcpPromptBlock],
        tx: mpsc::Sender<SessionUpdatePayload>,
    ) -> Result<PromptTurnResult, AcpError> {
        DummyAcpBackend.start_prompt(s, prompt, tx).await
    }

    fn abort_session_nonblocking(&self, s: &SessionId) {
        DummyAcpBackend.abort_session_nonblocking(s);
    }

    async fn close_session(&self, s: &SessionId) -> Result<(), AcpError> {
        DummyAcpBackend.close_session(s).await
    }
}

/// `GET /api/telemetry/quota` reads every enabled stateful provider through its CLI (scripted
/// `/bin/sh` stand-ins here), keeps `providers.json` order, reports per-provider failures in
/// the body, skips HTTP providers, filters by `?provider=` and serves repeats from the cache.
#[cfg(unix)]
#[tokio::test]
async fn quota_endpoint_reads_each_stateful_provider_through_its_cli() {
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};

    /// A private directory (unpredictable name, created exclusively, owner-only), removed on drop.
    struct PrivateDir(std::path::PathBuf);
    impl Drop for PrivateDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let path = std::env::temp_dir().join(format!("liftgate-quota-e2e-{}", uuid::Uuid::new_v4()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&path)
        .unwrap();
    // Guarded only once created here, so a failed creation removes nothing.
    let private = PrivateDir(path);
    let dir = private.0.clone();
    // Exits non-zero unless invoked exactly as `agy -p /usage --output-format json`.
    let fake_agy = dir.join("fake-agy");
    std::fs::write(
        &fake_agy,
        r#"#!/bin/sh
[ "$*" = "-p /usage --output-format json" ] || { echo "unexpected args: $*" >&2; exit 2; }
echo '{"status":"SUCCESS","command":{"data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-5h","window":"5h","remaining_fraction":0.5}]}]}}}'
"#,
    )
    .unwrap();
    std::fs::set_permissions(&fake_agy, std::fs::Permissions::from_mode(0o755)).unwrap();

    let codex_script = r#"read -r a; echo '{"id":1,"result":{}}'; read -r b; read -r c; echo '{"id":2,"result":{"account":null,"requiresOpenaiAuth":true}}'; sleep 5"#;
    let grok_script = r#"read -r a; echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'; read -r b; echo '{"jsonrpc":"2.0","id":2,"result":{"config":{"creditUsagePercent":25,"currentPeriod":{"type":"USAGE_PERIOD_TYPE_WEEKLY"}},"subscription_tier":"SuperGrok"}}'; sleep 5"#;
    let mut reg_cfg = ProviderRegistryConfig::default();
    for (id, driver, script) in [
        (
            "codex-app-server",
            ProviderDriverKind::CodexAppServer,
            codex_script,
        ),
        ("grok-acp", ProviderDriverKind::GrokAcp, grok_script),
    ] {
        let mut profile = ProviderProfileConfig::builtin(ProviderId::try_new(id).unwrap(), driver);
        profile.command = Some(std::path::PathBuf::from("/bin/sh"));
        profile.command_args = vec!["-c".to_owned(), script.to_owned()];
        reg_cfg.upsert(profile);
    }

    let telemetry = Arc::new(TelemetryHub::new());
    telemetry.set_provider_registry(Arc::new(ProviderRuntimeRegistry::in_memory(reg_cfg, None)));
    let limits = GatewayLimits::default();
    let backend = Arc::new(FakeAgyBackend(fake_agy));
    let state = AppState {
        backend: Arc::clone(&backend),
        agy_backends: Arc::new(liftgate_server::agy_instances::AgyBackendPool::single(
            Arc::clone(&backend),
        )),
        pool: Arc::new(SessionPool::new(limits)),
        telemetry,
        config: GatewayRuntimeConfig {
            title_model_file: None,
            spill_dir: None,
            settings_path: Some(dir.join("settings.json")),
            default_model: ModelId::fallback_primary(),
            acp_mode: AcpModeId::try_new("agent").unwrap(),
            api_key: None,
            limits,
            vision_offload: Arc::new(AtomicBool::new(false)),
            mcp_tool_bridge: Arc::new(AtomicBool::new(true)),
            mcp_server: None,
            isolated_session_cwd: Some(dir.clone()),
        },
        ui_dist_dir: None,
        embedded_ui: &[],
        admin_shutdown: None,
    };
    let router = build_router(state.clone());
    let get = |uri: &'static str| {
        let router = router.clone();
        async move {
            let resp = router
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header("host", "127.0.0.1:8787")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = resp.status();
            if uri.starts_with("/api/telemetry/quota") {
                // Account data and refusals alike: never reused by an HTTP cache.
                assert_eq!(
                    resp.headers()["cache-control"],
                    "no-store",
                    "{uri} {status}"
                );
            }
            let body = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
            (status, serde_json::from_slice::<Value>(&body).unwrap())
        }
    };

    // A cold cache-only request never starts a CLI, even with refresh=1.
    let (_, cold) = get("/api/telemetry/quota?cache_only=1&refresh=1").await;
    assert_eq!(cold["providers"], serde_json::json!([]));
    if std::env::var("LIFTGATE_QUOTA_WARMUP").as_deref() != Ok("0") {
        use liftgate_server::scheduler::{Completion, Details, UpdateJob};
        struct BusyUpdater;
        impl UpdateJob for BusyUpdater {
            fn initial_secs(&self) -> u32 {
                0
            }
            fn refresh_period(&self) -> Option<u32> {
                Some(900)
            }
            fn sweep(&self) -> std::pin::Pin<Box<dyn Future<Output = Completion> + Send + '_>> {
                Box::pin(async {
                    Completion {
                        status: "deferred_busy",
                        details: Some(Details {
                            targets: vec![],
                            reason: Some("active session".into()),
                        }),
                        retry_secs: Some(60),
                    }
                })
            }
        }
        // A file from before auto-update joined the wheel keeps its policies.
        let legacy = serde_json::json!({"tick_ms":500,"slots":64,"concurrency":3,
          "defaults":{"quota":{"enabled":true,"period_secs":300,"jitter_secs":30},
          "session-cleanup":{"enabled":true,"period_secs":90,"jitter_secs":0}},"overrides":{}});
        std::fs::write(dir.join("scheduler.json"), legacy.to_string()).unwrap();
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let worker = tokio::spawn(liftgate_server::scheduler::run(
            state.clone(),
            stopped,
            Some(Arc::new(BusyUpdater)),
        ));
        // Warming fills the cache with no dashboard read. Profiles with a custom
        // command stay on demand, so only the installation's agy appears.
        let warmed = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let (_, report) = get("/api/telemetry/quota?cache_only=1").await;
                if report["providers"]
                    .as_array()
                    .is_some_and(|p| !p.is_empty())
                {
                    break report;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(warmed["providers"].as_array().map(Vec::len), Some(1));
        let row = &warmed["providers"][0];
        assert_eq!(row["provider_id"], "agy");
        assert_eq!(row["background_refresh"], true);
        assert!(row["snapshot"].is_object());

        let (status, report) = get("/api/telemetry/scheduler").await;
        assert_eq!(status, StatusCode::OK);
        let jobs = &report["wheel"]["jobs"];
        assert_eq!(jobs["session-cleanup"]["policy"]["period_secs"], 90);
        let update = &jobs["auto-update"];
        assert_eq!(
            update["policy"]["period_secs"], 900,
            "inherits the fleet interval"
        );
        assert_eq!(update["last"], "deferred_busy");
        assert_eq!(update["retry"], true);
        assert_eq!(update["completed"], 0);
        assert_eq!(update["details"]["reason"], "active session");
        assert_eq!(
            report["updates"],
            serde_json::json!({"attempts":1,"deferred":1,"updated_targets":0})
        );
        assert!(jobs["quota/agy"]["bucket"].is_array());
        assert!(
            !report.to_string().contains("fake-agy"),
            "no commands in snapshots"
        );

        let post = |origin: &'static str, tick_ms: u32| {
            let router = router.clone();
            async move {
                let body = serde_json::json!({"type":"wheel","tick_ms":tick_ms,"slots":32,"concurrency":2});
                let resp = router
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri("/api/telemetry/scheduler")
                            .header("host", "127.0.0.1:8787")
                            .header("origin", origin)
                            .header("content-type", "application/json")
                            .body(Body::from(body.to_string()))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(resp.headers()["cache-control"], "no-store");
                resp.status()
            }
        };
        let saved = || std::fs::read_to_string(dir.join("scheduler.json")).unwrap();
        assert_eq!(
            post("https://other.invalid", 500).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            post("http://127.0.0.1:8787", 0).await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(saved(), legacy.to_string(), "refused edits are not saved");
        assert_eq!(post("http://127.0.0.1:8787", 500).await, StatusCode::OK);
        let config: Value = serde_json::from_str(&saved()).unwrap();
        assert_eq!(
            get("/api/telemetry/scheduler").await.1["wheel"]["config"],
            config
        );
        let _ = stop.send_replace(true);
        assert!(worker.await.is_ok());
    }

    let (status, report) = get("/api/telemetry/quota").await;
    assert_eq!(status, StatusCode::OK, "{report}");
    let providers = report["providers"].as_array().unwrap();
    let ids: Vec<&str> = providers
        .iter()
        .map(|p| p["provider_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        ["agy", "codex-app-server", "grok-acp"],
        "HTTP providers are skipped"
    );

    let agy = &providers[0];
    // Each answer names the profile revision it was read with, as the provider summaries do.
    let (_, summaries) = get("/api/telemetry/providers").await;
    for quota in providers {
        let summary = summaries["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == quota["provider_id"])
            .unwrap();
        assert_eq!(quota["launch_revision"].as_str().map(str::len), Some(16));
        assert_eq!(
            quota["launch_revision"], summary["launch_revision"],
            "{quota}"
        );
    }
    assert_eq!(
        agy["snapshot"]["groups"][0]["meters"][0]["window_mins"], 300,
        "{agy}"
    );
    assert_eq!(agy["snapshot"]["groups"][0]["meters"][0]["remaining"], 0.5);

    let codex = &providers[1];
    assert!(codex.get("snapshot").is_none());
    assert_eq!(codex["error"]["kind"], "signed_out");

    let grok = &providers[2];
    // The login gate reads the gateway's own environment: with `XAI_API_KEY` exported, `grok`
    // would sign in with that key, so the CLI-login profile answers `unsupported` unstarted.
    if std::env::var("XAI_API_KEY").is_ok_and(|key| !key.trim().is_empty()) {
        assert_eq!(grok["error"]["kind"], "unsupported", "{grok}");
    } else {
        assert_eq!(grok["snapshot"]["plan"], "SuperGrok");
        assert_eq!(
            grok["snapshot"]["groups"][0]["meters"][0]["remaining"],
            0.75
        );
        assert_eq!(
            grok["snapshot"]["groups"][0]["meters"][0]["window_mins"],
            10080
        );
    }
    assert_eq!(grok["cached"], false);

    let (_, again) = get("/api/telemetry/quota?provider=grok-acp").await;
    let only = again["providers"].as_array().unwrap();
    assert_eq!(only.len(), 1);
    assert_eq!(only[0]["cached"], true);

    // A forced refresh right after a read is throttled to the cached answer.
    let (_, forced) = get("/api/telemetry/quota?provider=grok-acp&refresh=1").await;
    assert_eq!(forced["providers"][0]["cached"], true);

    for uri in [
        "/api/telemetry/quota?provider=bad%20id",
        // An empty filter is no filter for "every provider".
        "/api/telemetry/quota?provider=",
        "/api/telemetry/quota?provider",
    ] {
        assert_eq!(get(uri).await.0, StatusCode::BAD_REQUEST, "{uri}");
    }

    // Responses the handler never sees (a wrong method, a CORS preflight) are uncacheable too.
    for (method, status) in [
        ("POST", StatusCode::METHOD_NOT_ALLOWED),
        ("OPTIONS", StatusCode::NO_CONTENT),
    ] {
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri("/api/telemetry/quota")
                    .header("host", "127.0.0.1:8787")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), status, "{method}");
        assert_eq!(resp.headers()["cache-control"], "no-store", "{method}");
    }

    // A keyed gateway refuses a request without its key, also uncacheably.
    let keyed = build_router(AppState {
        config: GatewayRuntimeConfig {
            api_key: Some(Arc::from("quota-test-key")),
            ..state.config.clone()
        },
        ..state.clone()
    });
    let refused = keyed
        .oneshot(
            Request::builder()
                .uri("/api/telemetry/quota")
                .header("host", "127.0.0.1:8787")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(refused.headers()["cache-control"], "no-store");

    // Browser requests must come from the dashboard, for plain reads and refreshes alike.
    let browser = |uri: &'static str, headers: &'static [(&'static str, &'static str)]| {
        let router = router.clone();
        async move {
            let mut req = Request::builder().uri(uri);
            for (name, value) in headers {
                req = req.header(*name, *value);
            }
            let resp = router
                .oneshot(req.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(
                resp.headers()["cache-control"],
                "no-store",
                "{uri} {headers:?}"
            );
            resp.status()
        }
    };
    const LOOPBACK: (&str, &str) = ("host", "127.0.0.1:8787");
    for uri in [
        "/api/telemetry/quota",
        "/api/telemetry/quota?provider=grok-acp&refresh=1",
    ] {
        for headers in [
            &[LOOPBACK, ("origin", "https://evil.example")][..],
            // No-CORS subresources and navigations carry no `Origin`.
            &[LOOPBACK, ("sec-fetch-site", "cross-site")][..],
            // DNS rebinding: a same-origin request to a keyless gateway under a foreign name.
            &[
                ("host", "rebind.example:8787"),
                ("sec-fetch-site", "same-origin"),
            ][..],
            // The same over plain HTTP, where browsers send no fetch metadata at all.
            &[("host", "rebind.example:8787")][..],
            // A cross-site `<img src>` to a LAN address over plain HTTP: no browser signal.
            &[("host", "192.168.1.5:8787")][..],
            &[("host", "192.168.1.5:8787"), ("x-liftgate-client", "")][..],
            // A page on another port of the same LAN address is same-site, not same-origin.
            &[
                ("host", "192.168.1.5:8787"),
                ("sec-fetch-site", "same-site"),
            ][..],
            // Same authority, another scheme: not the plain-HTTP gateway's own origin.
            &[
                ("host", "192.168.1.5:8787"),
                ("origin", "https://192.168.1.5:8787"),
            ][..],
            // Without a port, `http://ip` (80) and `https://ip` (443) share an authority.
            &[("host", "192.168.1.5"), ("origin", "http://192.168.1.5")][..],
        ] {
            assert_eq!(
                browser(uri, headers).await,
                StatusCode::FORBIDDEN,
                "{uri} {headers:?}"
            );
        }
    }
    for headers in [
        // The dashboard served by the gateway itself.
        &[LOOPBACK, ("sec-fetch-site", "same-origin")][..],
        // The dashboard on its own `--ui-listen` port or the Vite dev server.
        &[LOOPBACK, ("origin", "http://127.0.0.1:5173")][..],
        &[LOOPBACK, ("origin", "http://127.0.0.1:8787")][..],
        // `curl` and `lg` on the gateway host.
        &[LOOPBACK][..],
        // The dashboard (or a direct client) on a LAN address names itself.
        &[
            ("host", "192.168.1.5:8787"),
            ("x-liftgate-client", "dashboard"),
        ][..],
        // The dashboard served by the gateway on its LAN address, over HTTPS.
        &[
            ("host", "192.168.1.5:8787"),
            ("sec-fetch-site", "same-origin"),
        ][..],
        // A CORS request from the gateway's own plain-HTTP LAN origin.
        &[
            ("host", "192.168.1.5:8787"),
            ("origin", "http://192.168.1.5:8787"),
        ][..],
    ] {
        assert_eq!(
            browser("/api/telemetry/quota?provider=grok-acp", headers).await,
            StatusCode::OK,
            "{headers:?}"
        );
    }
}
