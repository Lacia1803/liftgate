use super::*;

// ============================================================================
// `lg proxy` & `lg agy proxy`
// ============================================================================

#[derive(Clone, Debug, Serialize)]
pub struct ProxyConnectivityProbe {
    pub ok: bool,
    pub latency_ms: u64,
    pub latest_agy_version: Option<String>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ProxyOutcome {
    pub updated: bool,
    pub configured_proxy: Option<ProxyUrl>,
    pub env_override: Option<String>,
    pub effective_proxy: Option<ProxyUrl>,
    pub ambient_system_proxy: Option<String>,
    pub settings_file: PathBuf,
    pub daemon_restarted: bool,
    pub connectivity_probe: Option<ProxyConnectivityProbe>,
}

#[must_use]
pub fn detect_ambient_system_proxy() -> Option<String> {
    detect_system_proxy_url()
}

pub async fn execute_proxy(
    state_paths: &StatePaths,
    args: &ProxyArgs,
) -> Result<ProxyOutcome, CliError> {
    let mut settings = state_paths.read_settings()?;
    let previous_proxy = settings.agy_proxy.clone();
    let mut mutated = false;

    if args.off {
        settings.agy_proxy = None;
        mutated = true;
    } else if args.from_system {
        let detected = detect_system_proxy_url().ok_or(CliError::NoSystemProxyDetected)?;
        settings.agy_proxy = Some(ProxyUrl::try_new(detected)?);
        mutated = true;
    } else if let Some(raw_target) = args
        .target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("status"))
    {
        if is_proxy_disable_keyword(raw_target) {
            settings.agy_proxy = None;
            mutated = true;
        } else if raw_target.eq_ignore_ascii_case("system") {
            let detected = detect_system_proxy_url().ok_or(CliError::NoSystemProxyDetected)?;
            settings.agy_proxy = Some(ProxyUrl::try_new(detected)?);
            mutated = true;
        } else {
            settings.agy_proxy = Some(ProxyUrl::try_new(raw_target)?);
            mutated = true;
        }
    }

    if mutated {
        state_paths.write_settings(&settings)?;
        crate::auto_update::sync_daemon_state_toggles(state_paths, &settings);
    }

    let env_override_raw = std::env::var("AGY_PROXY")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let effective_proxy = resolve_effective_agy_proxy(env_override_raw.as_deref(), &settings)?;

    let mut daemon_restarted = false;
    if mutated
        && !args.no_restart
        && previous_proxy != settings.agy_proxy
        && let Some(d) = state_paths.read_daemon()?
        && daemon::is_pid_alive(d.pid)
    {
        let _ = daemon::restart_daemon(state_paths, RestartArgs::default()).await?;
        daemon_restarted = true;
    }

    let connectivity_probe = if args.test {
        let slug = detect_agy_platform_slug().unwrap_or("windows_amd64");
        let started = Instant::now();
        let res = fetch_agy_manifest(None, slug, effective_proxy.as_ref()).await;
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        Some(match res {
            Ok(m) => ProxyConnectivityProbe {
                ok: true,
                latency_ms: elapsed_ms,
                latest_agy_version: Some(m.version),
                error: None,
            },
            Err(err) => ProxyConnectivityProbe {
                ok: false,
                latency_ms: elapsed_ms,
                latest_agy_version: None,
                error: Some(err.display_chain()),
            },
        })
    } else {
        None
    };

    Ok(ProxyOutcome {
        updated: mutated,
        configured_proxy: settings.agy_proxy,
        env_override: env_override_raw,
        effective_proxy,
        ambient_system_proxy: detect_system_proxy_url(),
        settings_file: state_paths.settings_file(),
        daemon_restarted,
        connectivity_probe,
    })
}
