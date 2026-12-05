//! `GET /api/telemetry/quota`: reads every enabled stateful provider's plan quota through its
//! official CLI ([`liftgate_provider_quota`]) with the same program, arguments, environment and proxy
//! a turn child of that provider gets.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use liftgate_provider_quota::{
    LastGood, ProbeLogin, QuotaDriver, QuotaFailed, QuotaLimits, QuotaProbe, QuotaReading,
    QuotaSource,
};
use liftgate_provider_registry::launch_revision;
use liftgate_types::{
    config::ProxyUrl,
    provider::{ApiKeySource, ProviderId, ProviderProfileConfig},
    quota::{ProviderQuota, QuotaReport},
};
use tokio::time::Instant;

use crate::{
    acp_client::AgyLaunch,
    platform::acp_child_env,
    provider_runtime::{ProviderRuntimeRegistry, stateful_child_env},
};

/// What a quota read needs from the running gateway besides the registry.
#[derive(Clone, Debug)]
pub struct QuotaContext {
    /// How the gateway's live `agy acp` child was started (binary and proxy), when it runs.
    pub agy: Option<AgyLaunch>,
    /// Isolated empty session directory every provider child runs in.
    pub cwd: PathBuf,
    pub limits: QuotaLimits,
}

impl QuotaContext {
    /// Use identical launch inputs for background and dashboard probes.
    pub fn for_gateway<B: crate::acp_client::AcpBackend>(
        state: &crate::routes::AppState<B>,
    ) -> Self {
        Self {
            agy: state.backend.agy_launch(),
            cwd: state
                .config
                .isolated_session_cwd
                .clone()
                .unwrap_or_else(std::env::temp_dir),
            limits: QuotaLimits::default(),
        }
    }
}

pub(crate) static WARMUP: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| std::env::var("LIFTGATE_QUOTA_WARMUP").as_deref() != Ok("0"));

/// Whether the scheduler may read this quota unattended: never with a command or
/// arguments taken from an editable profile, and only under the CLI's own login.
pub(crate) fn automatic(profile: &ProviderProfileConfig, probe: &QuotaProbe) -> bool {
    profile.enabled
        && liftgate_provider_instances::uses_installation_launch(profile)
        && probe.login == ProbeLogin::Cli
}

pub(crate) fn plan_probe(
    registry: &ProviderRuntimeRegistry,
    ctx: &QuotaContext,
    profile: &ProviderProfileConfig,
    proxy: Option<&ProxyUrl>,
) -> Option<(QuotaDriver, QuotaProbe)> {
    if !profile.enabled {
        return None;
    }
    let driver = QuotaDriver::for_driver(profile.driver)?;
    let dir = registry.resolved_data_dir(profile);
    let probe = build_probe(driver, profile, dir.as_deref(), proxy, ctx, |k| {
        std::env::var(k).ok()
    });
    Some((driver, probe))
}

/// How a quota request may use the cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuotaRead {
    /// A fresh cached answer, else a new read. Profiles the scheduler keeps warm
    /// return their last answer at any age.
    Normal,
    /// Bypass the TTL (still at most one read per 5 s per provider).
    Force,
    /// Only the last completed answer; never starts a CLI.
    CacheOnly,
}

/// Reads the quota of every enabled quota-capable provider (or only `only`), in parallel.
/// Providers keep their `providers.json` order.
pub async fn read_quota_report(
    registry: Arc<ProviderRuntimeRegistry>,
    ctx: QuotaContext,
    only: Option<ProviderId>,
    mode: QuotaRead,
) -> QuotaReport {
    // One snapshot decides eligibility, command and proxy, so a concurrent edit cannot mix
    // two versions of a profile.
    let profiles = registry.profiles_with_effective_proxy();
    registry.forget_removed_quota(&profiles);

    // Every read is registered with the cache before anything awaits, so a provider removed
    // meanwhile is forgotten below together with its reads.
    let mut pending = Vec::new();
    for (profile, proxy) in profiles {
        if !profile.enabled || only.as_ref().is_some_and(|id| *id != profile.id) {
            continue;
        }
        let Some((driver, probe)) = plan_probe(&registry, &ctx, &profile, proxy.as_ref()) else {
            continue;
        };
        let revision = launch_revision(&profile, proxy.as_ref());
        // The deadline covers the time queued behind another read and finding the program.
        let deadline = Instant::now() + ctx.limits.timeout;
        let background = registry
            .scheduler
            .get()
            .filter(|_| *WARMUP && automatic(&profile, &probe))
            .and_then(|service| service.quota_warming(profile.id.as_str()));
        let cache = registry.quota_cache();
        let read = match mode {
            QuotaRead::CacheOnly => {
                let Some(read) = cache.cached(profile.id.as_str(), &driver, &probe) else {
                    continue;
                };
                read
            }
            QuotaRead::Normal if background == Some(true) => cache
                .cached(profile.id.as_str(), &driver, &probe)
                .unwrap_or_else(|| {
                    cache.begin(profile.id.as_str(), driver, probe, false, deadline)
                }),
            QuotaRead::Normal | QuotaRead::Force => cache.begin(
                profile.id.as_str(),
                driver,
                probe,
                matches!(mode, QuotaRead::Force),
                deadline,
            ),
        };
        pending.push((profile, revision, background, read));
    }
    // A removal that raced the registration above drops those reads' slots too.
    registry.forget_removed_quota(&registry.profiles_with_effective_proxy());

    // The reads already run on the cache's tasks: awaiting them in order costs no time.
    let mut providers = Vec::with_capacity(pending.len());
    for (profile, revision, background, read) in pending {
        providers.push(provider_quota(
            &profile,
            revision,
            background,
            read.wait().await,
        ));
    }
    QuotaReport { providers }
}

fn provider_quota(
    profile: &ProviderProfileConfig,
    launch_revision: String,
    background_refresh: Option<bool>,
    reading: QuotaReading,
) -> ProviderQuota {
    let (snapshot, error, fetched_at_unix_ms) = match reading.outcome {
        Ok(snapshot) => (Some(snapshot), None, reading.fetched_at_unix_ms),
        // A passing failure keeps the probe's last good answer, dated when it was read.
        Err(QuotaFailed {
            failure,
            last_good:
                Some(LastGood {
                    snapshot,
                    fetched_at_unix_ms,
                }),
        }) => (Some(snapshot), Some(failure), fetched_at_unix_ms),
        Err(QuotaFailed {
            failure,
            last_good: None,
        }) => (None, Some(failure), reading.fetched_at_unix_ms),
    };
    ProviderQuota {
        provider_id: profile.id.as_str().to_owned(),
        display_name: if profile.display_name.trim().is_empty() {
            profile.driver.display_name().to_owned()
        } else {
            profile.display_name.clone()
        },
        driver: profile.driver,
        launch_revision: Some(launch_revision),
        fetched_at_unix_ms,
        cached: reading.cached,
        background_refresh,
        snapshot,
        error,
    }
}

/// A profile with configured API-key auth signs its CLI in with that key (resolvable or not);
/// a CLI-login profile still does when the gateway passes down a non-empty key variable the
/// CLI reads. Either way there is no plan quota to read.
fn probe_login(
    driver: QuotaDriver,
    profile: &ProviderProfileConfig,
    env: impl Fn(&str) -> Option<String>,
) -> ProbeLogin {
    match profile.auth {
        ApiKeySource::Env { .. } | ApiKeySource::Stored => ProbeLogin::ApiKey,
        ApiKeySource::None => {
            let inherited = driver
                .env_api_keys()
                .iter()
                .any(|key| env(key).is_some_and(|v| !v.trim().is_empty()));
            if inherited {
                ProbeLogin::ApiKey
            } else {
                ProbeLogin::Cli
            }
        }
    }
}

fn resolve_program(
    driver: QuotaDriver,
    profile: &ProviderProfileConfig,
    ctx: &QuotaContext,
) -> PathBuf {
    let default_name = profile.driver.default_binary_name().unwrap_or("agy");
    let agy = matches!(driver, QuotaDriver::Agy(_))
        .then(|| ctx.agy.as_ref().map(|launch| launch.binary.clone()))
        .flatten();
    // A bare name is looked up on the child's `PATH` by the read itself, off the async workers.
    agy.or_else(|| profile.command.clone())
        .unwrap_or_else(|| PathBuf::from(default_name))
}

fn build_probe(
    driver: QuotaDriver,
    profile: &ProviderProfileConfig,
    data_dir: Option<&Path>,
    proxy: Option<&ProxyUrl>,
    ctx: &QuotaContext,
    env: impl Fn(&str) -> Option<String>,
) -> QuotaProbe {
    let program = resolve_program(driver, profile, ctx);
    let args = if driver.accepts_profile_args() && !profile.command_args.is_empty() {
        profile.command_args.clone()
    } else {
        driver.default_args(&program)
    };
    let (env_set, env_remove) = match driver {
        QuotaDriver::Agy(_) => {
            // `agy acp` runs behind the proxy it was started with, whatever the profile says.
            let proxy = ctx
                .agy
                .as_ref()
                .map_or(proxy, |launch| launch.proxy.as_ref());
            let child = acp_child_env(proxy);
            (
                child
                    .set
                    .into_iter()
                    .map(|(k, v)| (k.to_owned(), v))
                    .collect(),
                child.remove.into_iter().map(str::to_owned).collect(),
            )
        }
        // The turn child's environment minus the key: an API-key login answers `unsupported`
        // before anything starts.
        QuotaDriver::Codex(_) | QuotaDriver::Grok(_) => (
            stateful_child_env(profile, None, proxy, data_dir),
            Vec::new(),
        ),
    };
    let login = if matches!(driver, QuotaDriver::Agy(_))
        && (data_dir.is_some()
            || profile.uses_default_isolated_dir()
            || liftgate_provider_instances::has_agy_state_dir_arg(profile))
    {
        ProbeLogin::Unsupported {
            reason: "isolated agy instances do not support /usage quota probing yet",
        }
    } else if profile.uses_default_isolated_dir() && data_dir.is_none() {
        ProbeLogin::Unsupported {
            reason: "isolated login directory is unavailable",
        }
    } else {
        probe_login(driver, profile, env)
    };
    QuotaProbe {
        login,
        program,
        args,
        cwd: ctx.cwd.clone(),
        env: env_set,
        env_remove,
        limits: ctx.limits,
    }
}

#[cfg(test)]
mod tests {
    use liftgate_provider_quota::{AgyUsage, CodexRateLimits, GrokBilling};
    use liftgate_types::provider::ProviderDriverKind;

    use super::*;

    fn ctx() -> QuotaContext {
        QuotaContext {
            agy: Some(AgyLaunch {
                binary: PathBuf::from("/opt/agy"),
                proxy: None,
            }),
            cwd: PathBuf::from("/tmp/iso"),
            limits: QuotaLimits::default(),
        }
    }

    fn profile(id: &str, kind: ProviderDriverKind) -> ProviderProfileConfig {
        ProviderProfileConfig::builtin(ProviderId::try_new(id).unwrap(), kind)
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn agy_uses_the_gateway_binary_and_usage_args_and_strips_client_keys() {
        let mut agy = profile("agy", ProviderDriverKind::AgyAcp);
        agy.command_args = vec!["acp".to_owned()];
        let probe = build_probe(QuotaDriver::Agy(AgyUsage), &agy, None, None, &ctx(), no_env);
        assert_eq!(probe.program, PathBuf::from("/opt/agy"));
        assert_eq!(probe.args, ["-p", "/usage", "--output-format", "json"]);
        assert!(probe.env_remove.iter().any(|k| k == "OPENAI_API_KEY"));
        assert!(probe.env_remove.iter().any(|k| k == "HTTPS_PROXY"));
        assert_eq!(probe.cwd, PathBuf::from("/tmp/iso"));
        assert_eq!(probe.login, ProbeLogin::Cli);
    }

    #[test]
    fn agy_uses_the_live_backend_proxy_over_the_profile() {
        let agy = profile("agy", ProviderDriverKind::AgyAcp);
        let gateway = ProxyUrl::try_new("http://127.0.0.1:7890").ok();
        let profile_proxy = ProxyUrl::try_new("http://10.0.0.1:3128").ok();
        let mut live = ctx();
        if let Some(launch) = live.agy.as_mut() {
            launch.proxy = gateway.clone();
        }
        let probe = build_probe(
            QuotaDriver::Agy(AgyUsage),
            &agy,
            None,
            profile_proxy.as_ref(),
            &live,
            no_env,
        );
        let https = probe.env.iter().find(|(k, _)| k == "HTTPS_PROXY");
        assert_eq!(
            https.map(|(_, v)| v.as_str()),
            Some("http://127.0.0.1:7890")
        );

        // A backend started without a proxy stays direct even if the profile names one.
        let probe = build_probe(
            QuotaDriver::Agy(AgyUsage),
            &agy,
            None,
            profile_proxy.as_ref(),
            &ctx(),
            no_env,
        );
        assert!(probe.env.iter().all(|(k, _)| k != "HTTPS_PROXY"));
        assert!(probe.env_remove.iter().any(|k| k == "HTTPS_PROXY"));

        // Without a live backend (no `agy acp` running) the profile's proxy applies.
        let none = QuotaContext { agy: None, ..ctx() };
        let probe = build_probe(
            QuotaDriver::Agy(AgyUsage),
            &agy,
            None,
            profile_proxy.as_ref(),
            &none,
            no_env,
        );
        let https = probe.env.iter().find(|(k, _)| k == "HTTPS_PROXY");
        assert_eq!(https.map(|(_, v)| v.as_str()), Some("http://10.0.0.1:3128"));
    }

    #[test]
    fn codex_keeps_profile_args_and_gets_the_turn_environment() {
        let mut codex = profile("codex-app-server", ProviderDriverKind::CodexAppServer);
        codex.command = Some(PathBuf::from("/usr/bin/codex"));
        codex.command_args = vec!["app-server".to_owned(), "--x".to_owned()];
        let proxy = ProxyUrl::try_new("http://127.0.0.1:7890").ok();
        let probe = build_probe(
            QuotaDriver::Codex(CodexRateLimits),
            &codex,
            None,
            proxy.as_ref(),
            &ctx(),
            no_env,
        );
        assert_eq!(probe.program, PathBuf::from("/usr/bin/codex"));
        assert_eq!(probe.args, ["app-server", "--x"]);
        assert_eq!(probe.login, ProbeLogin::Cli);
        let has = |key: &str| probe.env.iter().any(|(k, _)| k == key);
        assert!(has("OPENAI_BASE_URL"));
        assert!(has("HTTPS_PROXY"));
    }

    #[test]
    fn api_key_profiles_and_inherited_keys_are_api_key_logins() {
        let mut stored = profile("codex-app-server", ProviderDriverKind::CodexAppServer);
        stored.auth = ApiKeySource::Stored;
        let codex = QuotaDriver::Codex(CodexRateLimits);
        assert_eq!(probe_login(codex, &stored, no_env), ProbeLogin::ApiKey);

        let mut env_auth = profile("grok-acp", ProviderDriverKind::GrokAcp);
        env_auth.auth = ApiKeySource::Env {
            var: "UNSET_FOR_TEST".to_owned(),
        };
        let grok = QuotaDriver::Grok(GrokBilling);
        assert_eq!(probe_login(grok, &env_auth, no_env), ProbeLogin::ApiKey);

        let cli = profile("grok-acp", ProviderDriverKind::GrokAcp);
        let xai = |k: &str| (k == "XAI_API_KEY").then(|| "xai-test".to_owned());
        let blank = |k: &str| (k == "XAI_API_KEY").then(|| " ".to_owned());
        assert_eq!(probe_login(grok, &cli, xai), ProbeLogin::ApiKey);
        assert_eq!(probe_login(grok, &cli, blank), ProbeLogin::Cli);
        // Codex reads no key variable on its own, so the same env leaves it on its login.
        let codex_cli = profile("codex-app-server", ProviderDriverKind::CodexAppServer);
        assert_eq!(probe_login(codex, &codex_cli, xai), ProbeLogin::Cli);
    }

    #[test]
    fn missing_or_argument_selected_isolation_never_reads_the_default_login() {
        let mut builtin = profile("agy", ProviderDriverKind::AgyAcp);
        builtin.command_args.push("--gemini_dir=work".to_owned());
        for p in [builtin, profile("agy-2", ProviderDriverKind::AgyAcp)] {
            let probe = build_probe(QuotaDriver::Agy(AgyUsage), &p, None, None, &ctx(), no_env);
            assert!(matches!(probe.login, ProbeLogin::Unsupported { .. }));
            assert!(!automatic(&p, &probe));
        }
    }

    #[test]
    fn isolated_agy_returns_unsupported_and_stateful_sets_home_env() {
        let agy2 = profile("agy-2", ProviderDriverKind::AgyAcp);
        let agy_dir = PathBuf::from("/tmp/agy-2");
        let agy_probe = build_probe(
            QuotaDriver::Agy(AgyUsage),
            &agy2,
            Some(&agy_dir),
            None,
            &ctx(),
            no_env,
        );
        assert_eq!(
            agy_probe.login,
            ProbeLogin::Unsupported {
                reason: "isolated agy instances do not support /usage quota probing yet"
            }
        );

        let codex2 = profile("codex-app-server-2", ProviderDriverKind::CodexAppServer);
        let codex_dir = PathBuf::from("/tmp/codex-2");
        let codex_probe = build_probe(
            QuotaDriver::Codex(CodexRateLimits),
            &codex2,
            Some(&codex_dir),
            None,
            &ctx(),
            no_env,
        );
        assert!(
            codex_probe
                .env
                .iter()
                .any(|(k, v)| k == "CODEX_HOME" && v == "/tmp/codex-2")
        );

        let grok2 = profile("grok-acp-2", ProviderDriverKind::GrokAcp);
        let grok_dir = PathBuf::from("/tmp/grok-2");
        let grok_probe = build_probe(
            QuotaDriver::Grok(GrokBilling),
            &grok2,
            Some(&grok_dir),
            None,
            &ctx(),
            no_env,
        );
        assert!(
            grok_probe
                .env
                .iter()
                .any(|(k, v)| k == "XDG_CONFIG_HOME" && v == "/tmp/grok-2")
        );
    }
}
