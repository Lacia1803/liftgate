//! `GET /api/telemetry/quota`: reads every enabled stateful provider's plan quota through its
//! official CLI ([`liftgate_provider_quota`]) and the provider's own spawn settings.

use std::path::PathBuf;
use std::sync::Arc;

use liftgate_provider_quota::{QuotaDriver, QuotaLimits, QuotaProbe, QuotaReading, QuotaSource};
use liftgate_provider_registry::which_in_path;
use liftgate_types::{
    config::ProxyUrl,
    provider::{ProviderId, ProviderProfileConfig},
    quota::{ProviderQuota, QuotaReport},
};
use tokio::task::JoinSet;

use crate::{
    platform::{
        ACP_CHILD_ISOLATION_ENV, CLIENT_ENV_VARS_TO_STRIP, OUTBOUND_PROXY_ENV_KEYS,
        merge_loopback_no_proxy,
    },
    provider_runtime::ProviderRuntimeRegistry,
};

/// What a quota read needs from the running gateway besides the registry.
#[derive(Clone, Debug)]
pub struct QuotaContext {
    /// The `agy` binary the gateway already resolved for its ACP backend.
    pub agy_binary: Option<PathBuf>,
    /// Isolated empty session directory every provider child runs in.
    pub cwd: PathBuf,
    pub limits: QuotaLimits,
}

/// Reads the quota of every enabled quota-capable provider (or only `only`), in parallel.
/// `force` bypasses the cache TTL. Providers keep their `providers.json` order.
pub async fn read_quota_report(
    registry: Arc<ProviderRuntimeRegistry>,
    ctx: QuotaContext,
    only: Option<ProviderId>,
    force: bool,
) -> QuotaReport {
    let profiles = registry.config_snapshot().providers;
    registry
        .quota_cache()
        .retain(|key| profiles.iter().any(|p| p.id.as_str() == key));

    let mut reads = JoinSet::new();
    for (index, profile) in profiles.into_iter().enumerate() {
        if !profile.enabled || only.as_ref().is_some_and(|id| *id != profile.id) {
            continue;
        }
        let Some(driver) = QuotaDriver::for_driver(profile.driver) else {
            continue;
        };
        let Ok((profile, api_key, proxy)) = registry.probe_target(&profile.id) else {
            continue;
        };
        let probe = build_probe(driver, &profile, api_key.is_some(), proxy.as_ref(), &ctx);
        let registry = Arc::clone(&registry);
        reads.spawn(async move {
            let reading = registry
                .quota_cache()
                .read(profile.id.as_str(), &driver, &probe, force)
                .await;
            (index, provider_quota(&profile, reading))
        });
    }

    let mut done = Vec::with_capacity(reads.len());
    while let Some(joined) = reads.join_next().await {
        match joined {
            Ok(entry) => done.push(entry),
            Err(err) => tracing::warn!(error = ?err, "provider quota task failed"),
        }
    }
    done.sort_unstable_by_key(|(index, _)| *index);
    QuotaReport {
        providers: done.into_iter().map(|(_, quota)| quota).collect(),
    }
}

fn provider_quota(profile: &ProviderProfileConfig, reading: QuotaReading) -> ProviderQuota {
    let (snapshot, error) = match reading.outcome {
        Ok(snapshot) => (Some(snapshot), None),
        Err(failure) => (None, Some(failure)),
    };
    ProviderQuota {
        provider_id: profile.id.as_str().to_owned(),
        display_name: if profile.display_name.trim().is_empty() {
            profile.driver.display_name().to_owned()
        } else {
            profile.display_name.clone()
        },
        driver: profile.driver,
        fetched_at_unix_ms: reading.fetched_at_unix_ms,
        cached: reading.cached,
        snapshot,
        error,
    }
}

fn resolve_program(
    driver: QuotaDriver,
    profile: &ProviderProfileConfig,
    ctx: &QuotaContext,
) -> PathBuf {
    let default_name = profile.driver.default_binary_name().unwrap_or("agy");
    let agy = matches!(driver, QuotaDriver::Agy(_))
        .then(|| ctx.agy_binary.clone())
        .flatten();
    agy.or_else(|| profile.command.clone())
        .or_else(|| which_in_path(default_name))
        // Spawning the bare name fails with `NotFound`, reported as "not installed".
        .unwrap_or_else(|| PathBuf::from(default_name))
}

fn build_probe(
    driver: QuotaDriver,
    profile: &ProviderProfileConfig,
    api_key_login: bool,
    proxy: Option<&ProxyUrl>,
    ctx: &QuotaContext,
) -> QuotaProbe {
    let program = resolve_program(driver, profile, ctx);
    let args = if driver.accepts_profile_args() && !profile.command_args.is_empty() {
        profile.command_args.clone()
    } else {
        driver.default_args(&program)
    };
    let (env, env_remove) = match driver {
        QuotaDriver::Agy(_) => agy_env(proxy),
        QuotaDriver::Codex(_) | QuotaDriver::Grok(_) => (stdio_env(proxy), Vec::new()),
    };
    QuotaProbe {
        program,
        args,
        cwd: ctx.cwd.clone(),
        env,
        env_remove,
        api_key_login,
        limits: ctx.limits,
    }
}

/// The same environment policy as the gateway's `agy acp` child
/// (`platform::configure_acp_child_env`).
fn agy_env(proxy: Option<&ProxyUrl>) -> (Vec<(String, String)>, Vec<String>) {
    let mut remove: Vec<String> = CLIENT_ENV_VARS_TO_STRIP
        .iter()
        .map(|k| (*k).to_owned())
        .collect();
    let mut env: Vec<(String, String)> = ACP_CHILD_ISOLATION_ENV
        .iter()
        .map(|&(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    let no_proxy = merge_loopback_no_proxy(
        std::env::var("NO_PROXY")
            .ok()
            .or_else(|| std::env::var("no_proxy").ok())
            .as_deref(),
    );
    env.push(("NO_PROXY".to_owned(), no_proxy.clone()));
    env.push(("no_proxy".to_owned(), no_proxy));
    match proxy {
        Some(proxy) => env.extend(
            OUTBOUND_PROXY_ENV_KEYS
                .iter()
                .map(|k| ((*k).to_owned(), proxy.as_str().to_owned())),
        ),
        None => remove.extend(OUTBOUND_PROXY_ENV_KEYS.iter().map(|k| (*k).to_owned())),
    }
    (env, remove)
}

/// The proxy a stateful turn child gets; credentials stay the CLI's own login.
fn stdio_env(proxy: Option<&ProxyUrl>) -> Vec<(String, String)> {
    proxy.map_or_else(Vec::new, |p| {
        vec![
            ("HTTPS_PROXY".to_owned(), p.as_str().to_owned()),
            ("HTTP_PROXY".to_owned(), p.as_str().to_owned()),
        ]
    })
}

#[cfg(test)]
mod tests {
    use liftgate_provider_quota::{AgyUsage, CodexRateLimits};
    use liftgate_types::provider::ProviderDriverKind;

    use super::*;

    fn ctx() -> QuotaContext {
        QuotaContext {
            agy_binary: Some(PathBuf::from("/opt/agy")),
            cwd: PathBuf::from("/tmp/iso"),
            limits: QuotaLimits::default(),
        }
    }

    #[test]
    fn agy_uses_the_gateway_binary_and_usage_args_and_strips_client_keys() {
        let mut profile = ProviderProfileConfig::builtin(
            ProviderId::try_new("agy").unwrap(),
            ProviderDriverKind::AgyAcp,
        );
        profile.command_args = vec!["acp".to_owned()];
        let probe = build_probe(QuotaDriver::Agy(AgyUsage), &profile, false, None, &ctx());
        assert_eq!(probe.program, PathBuf::from("/opt/agy"));
        assert_eq!(probe.args, ["-p", "/usage", "--output-format", "json"]);
        assert!(probe.env_remove.iter().any(|k| k == "OPENAI_API_KEY"));
        assert!(probe.env_remove.iter().any(|k| k == "HTTPS_PROXY"));
        assert_eq!(probe.cwd, PathBuf::from("/tmp/iso"));
    }

    #[test]
    fn stdio_providers_keep_profile_args_and_get_the_proxy() {
        let mut profile = ProviderProfileConfig::builtin(
            ProviderId::try_new("codex-app-server").unwrap(),
            ProviderDriverKind::CodexAppServer,
        );
        profile.command = Some(PathBuf::from("/usr/bin/codex"));
        profile.command_args = vec!["app-server".to_owned(), "--x".to_owned()];
        let proxy = ProxyUrl::try_new("http://127.0.0.1:7890").ok();
        let probe = build_probe(
            QuotaDriver::Codex(CodexRateLimits),
            &profile,
            true,
            proxy.as_ref(),
            &ctx(),
        );
        assert_eq!(probe.program, PathBuf::from("/usr/bin/codex"));
        assert_eq!(probe.args, ["app-server", "--x"]);
        assert!(probe.api_key_login);
        assert!(
            probe
                .env
                .iter()
                .any(|(k, v)| k == "HTTPS_PROXY" && v.starts_with("http://127.0.0.1"))
        );
    }
}
