//! Gateway jobs on the shared scheduler: quota warming, idle-session cleanup and
//! auto-update sweeps. Snapshots never contain commands or credentials.
use crate::{
    acp_client::AcpBackend,
    quota::{QuotaContext, WARMUP, automatic, plan_probe},
    routes::AppState,
};
use liftgate_provider_registry::{
    launch_revision,
    persist::{PersistError, write_json_private},
};
use liftgate_scheduler::{Config, Edit, PERIOD_SECS, Policy, Scheduler, Spec};
use liftgate_types::{provider::ProviderId, quota::QuotaFailureKind};
use std::{
    collections::BTreeMap,
    io::Read,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::{
    sync::{Notify, watch},
    time::Instant,
};

pub use liftgate_scheduler::{Completion, Details, Target};

const QUOTA: &str = "quota";
const UPDATE: &str = "auto-update";
const CLEANUP: &str = "session-cleanup";
/// Shortest auto-update period a task override may set.
const MIN_UPDATE_SECS: u32 = 300;
/// Longest gap between session cleanups, random delay included. Cleanup frees the idle sessions
/// upgrades wait for, so it is never paused either.
const MAX_CLEANUP_SECS: u32 = 3600;
/// Random delay added to the inherited auto-update period.
const UPDATE_JITTER_SECS: u32 = 30;
/// How often the job list is rebuilt from providers and update settings.
const RECONCILE_MS: u64 = 5_000;
const MAX_CONFIG_BYTES: u64 = 1 << 20;

/// The control plane's updater. The scheduler owns every deadline; the updater
/// only runs sweeps.
pub trait UpdateJob: Send + Sync {
    /// Delay before the first sweep.
    fn initial_secs(&self) -> u32;
    /// The fleet interval from settings, or `None` while a sweep is running.
    fn refresh_period(&self) -> Option<u32>;
    /// One idle-gated sweep. A deferred sweep requests a retry.
    fn sweep(&self) -> Pin<Box<dyn Future<Output = Completion> + Send + '_>>;
}

fn defaults() -> Config {
    Config::new(BTreeMap::from([
        (QUOTA.into(), Policy::every(300, 30)),
        (UPDATE.into(), Policy::every(1_800, UPDATE_JITTER_SECS)),
        (CLEANUP.into(), Policy::every(60, 5)),
    ]))
}

#[derive(Debug, thiserror::Error)]
enum LoadError {
    #[error("cannot read the file")]
    Read(#[from] std::io::Error),
    #[error("the file is larger than 1 MiB")]
    TooLarge,
    #[error("the file is not valid scheduler JSON")]
    Parse(#[from] serde_json::Error),
    #[error("a group is missing or unknown, or a setting is out of range")]
    Invalid,
}

/// Why a dashboard edit was refused.
#[derive(Debug, thiserror::Error)]
pub(crate) enum EditError {
    #[error("scheduler.json is invalid; repair it and restart the gateway")]
    Disabled,
    #[error("unknown job or group, or a setting out of range")]
    Rejected,
    #[error(
        "session cleanup frees the idle sessions upgrades wait for, so it stays on and runs at least hourly"
    )]
    Essential,
    #[error("cannot save scheduler.json")]
    Persist(#[from] PersistError),
}

fn load(path: &Path) -> Result<Config, LoadError> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(defaults()),
        Err(e) => return Err(e.into()),
    };
    let mut bytes = Vec::new();
    file.take(MAX_CONFIG_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return Err(LoadError::TooLarge);
    }
    let mut config: Config = serde_json::from_slice(&bytes)?;
    // Files from before auto-update joined the wheel lack its group; the host supplies it.
    if let Some(update) = defaults().defaults.get(UPDATE) {
        config.defaults.entry(UPDATE.into()).or_insert(*update);
    }
    // A file that paused or slowed session cleanup gets the default back.
    if config
        .overrides
        .get(CLEANUP)
        .is_some_and(|p| !keeps_cleanup(p))
    {
        config.overrides.remove(CLEANUP);
    }
    if let Some(cleanup) = defaults().defaults.get(CLEANUP)
        && config
            .defaults
            .get(CLEANUP)
            .is_some_and(|p| !keeps_cleanup(p))
    {
        config.defaults.insert(CLEANUP.into(), *cleanup);
    }
    let too_short = |p: &Policy| p.period_secs < MIN_UPDATE_SECS;
    if !config.is_valid()
        || !config.defaults.keys().eq(defaults().defaults.keys())
        || config.overrides.get(UPDATE).is_some_and(too_short)
    {
        return Err(LoadError::Invalid);
    }
    Ok(config)
}

/// Session cleanup must stay on and run at least hourly, random delay included.
fn keeps_cleanup(policy: &Policy) -> bool {
    policy.enabled && policy.period_secs.saturating_add(policy.jitter_secs) <= MAX_CLEANUP_SECS
}

/// Gateway-lifetime upgrade counters, independent of the bounded event log.
#[derive(Default, serde::Serialize)]
struct UpdateStats {
    attempts: u64,
    deferred: u64,
    updated_targets: u64,
}

impl UpdateStats {
    fn record(&mut self, result: &Completion) {
        self.attempts += 1;
        self.deferred += u64::from(result.retry_secs.is_some());
        // A sweep can update some targets before a later one finds the gateway busy.
        let updated = result.details.as_ref().map_or(0, |d| {
            d.targets
                .iter()
                .filter(|target| target.outcome == "updated")
                .count()
        });
        self.updated_targets += updated as u64;
    }
}

struct State {
    scheduler: Scheduler,
    updates: UpdateStats,
}

/// The gateway's scheduler, reachable from routes through the provider registry.
pub(crate) struct Service {
    start: Instant,
    state: Mutex<State>,
    /// Held while an edit is validated and saved, so the file matches the live config.
    edits: Mutex<()>,
    path: Option<PathBuf>,
    /// `scheduler.json` failed to load: edits, warming and upgrades stay off.
    invalid: bool,
    wake: Notify,
}

impl Service {
    /// Monotonic milliseconds since the scheduler started.
    fn now(&self) -> u64 {
        u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the background quota job for `id` is enabled; `None` when the
    /// settings are invalid or no policy applies.
    pub(crate) fn quota_warming(&self, id: &str) -> Option<bool> {
        if self.invalid {
            return None;
        }
        let state = self.state();
        let policy = state
            .scheduler
            .config()
            .policy(&format!("{QUOTA}/{id}"), QUOTA)?;
        Some(policy.enabled)
    }

    pub(crate) fn snapshot(&self) -> serde_json::Value {
        let state = self.state();
        serde_json::json!({
            "wheel": state.scheduler,
            "updates": state.updates,
            "now": self.now(),
            "invalid": self.invalid,
            "warmup": *WARMUP,
        })
    }

    /// Validates `edit`, saves it and applies it, in that order.
    pub(crate) fn edit(&self, edit: Edit) -> Result<(), EditError> {
        let _saving = self.edits.lock().unwrap_or_else(PoisonError::into_inner);
        if self.invalid {
            return Err(EditError::Disabled);
        }
        // The host owns the auto-update default; overrides keep a minimum period.
        let refused = match &edit {
            Edit::Group { id, .. } => id == UPDATE,
            Edit::Task { id, policy } => id == UPDATE && policy.period_secs < MIN_UPDATE_SECS,
            Edit::Wheel { .. } | Edit::Reset { .. } => false,
        };
        if refused {
            return Err(EditError::Rejected);
        }
        if let Edit::Group { id, policy } | Edit::Task { id, policy } = &edit
            && id == CLEANUP
            && !keeps_cleanup(policy)
        {
            return Err(EditError::Essential);
        }
        let config = self
            .state()
            .scheduler
            .edited_config(edit)
            .ok_or(EditError::Rejected)?;
        if let Some(path) = &self.path {
            write_json_private(path, &config)?;
        }
        let now = self.now();
        self.state().scheduler.configure(config, now);
        self.wake.notify_one();
        Ok(())
    }

    /// Lets the auto-update group default follow the fleet interval. Skipped
    /// while a dashboard edit is being saved or a sweep is running.
    async fn inherit_update_period(&self, updater: &Arc<dyn UpdateJob>) {
        let host = Arc::clone(updater);
        let Ok(Some(period)) = tokio::task::spawn_blocking(move || host.refresh_period()).await
        else {
            return;
        };
        let Ok(_saving) = self.edits.try_lock() else {
            return;
        };
        let period = period.clamp(*PERIOD_SECS.start(), *PERIOD_SECS.end());
        let inherited = Policy::every(period, UPDATE_JITTER_SECS.min(period));
        let now = self.now();
        let mut state = self.state();
        if state.scheduler.config().defaults.get(UPDATE) != Some(&inherited) {
            let mut config = state.scheduler.config().clone();
            config.defaults.insert(UPDATE.into(), inherited);
            state.scheduler.configure(config, now);
        }
    }

    fn finish(&self, run: liftgate_scheduler::Run, result: Completion) {
        let now = self.now();
        let mut state = self.state();
        if &*run.group == UPDATE {
            state.updates.record(&result);
        }
        state.scheduler.finish(run, result, now);
    }
}

/// Quota jobs for every profile whose plan quota can be read unattended, plus cleanup.
fn specs<B: AcpBackend>(
    state: &AppState<B>,
    ctx: &QuotaContext,
    warm: bool,
) -> BTreeMap<String, Spec> {
    let mut specs = BTreeMap::from([(
        CLEANUP.into(),
        Spec {
            group: CLEANUP.into(),
            revision: String::new(),
            initial_secs: None,
        },
    )]);
    if !warm {
        return specs;
    }
    let registry = state.telemetry.provider_registry();
    let profiles = registry.profiles_with_effective_proxy();
    registry.forget_removed_quota(&profiles);
    for (profile, proxy) in profiles {
        let eligible = plan_probe(&registry, ctx, &profile, proxy.as_ref())
            .is_some_and(|(_, probe)| automatic(&profile, &probe));
        if eligible {
            let spec = Spec {
                group: QUOTA.into(),
                revision: launch_revision(&profile, proxy.as_ref()),
                initial_secs: Some(0),
            };
            specs.insert(format!("{QUOTA}/{}", profile.id.as_str()), spec);
        }
    }
    specs
}

fn cleanup<B: AcpBackend>(state: &AppState<B>) {
    let reaped = state.pool.reap_expired_idle_sessions_with_pool(
        crate::telemetry::unix_timestamp_ms(),
        crate::session_pool::DEFAULT_MAX_IDLE_SESSION_AGE_MS,
        &state.agy_backends,
    );
    if reaped > 0 {
        tracing::info!(
            reaped_sessions = reaped,
            "reaped expired idle agy acp sessions"
        );
        state.telemetry.notify_change();
    }
}

/// Refreshes one provider's quota through the shared cache. A profile that was
/// removed, edited or became ineligible since the job was planned is skipped. A
/// failure keeps the gateway's own message (never CLI output) as its reason.
async fn refresh_quota<B: AcpBackend>(state: AppState<B>, id: &str, revision: &str) -> Completion {
    let registry = state.telemetry.provider_registry();
    let Some(profile) = id
        .strip_prefix("quota/")
        .and_then(|id| ProviderId::try_new(id).ok())
        .and_then(|id| registry.profile(&id))
    else {
        return "cancelled".into();
    };
    let ctx = QuotaContext::for_gateway(&state);
    let proxy = registry.effective_proxy_for(&profile);
    let Some((driver, probe)) = plan_probe(&registry, &ctx, &profile, proxy.as_ref()) else {
        return "cancelled".into();
    };
    if !automatic(&profile, &probe) || launch_revision(&profile, proxy.as_ref()) != revision {
        return "cancelled".into();
    }
    let deadline = Instant::now() + ctx.limits.timeout;
    let pending = registry
        .quota_cache()
        .begin(profile.id.as_str(), driver, probe, false, deadline);
    registry.forget_removed_quota(&registry.profiles_with_effective_proxy());
    let answer = pending.wait().await;
    let failure = match answer.outcome {
        Ok(_) if answer.cached => return "shared".into(),
        Ok(_) => return "ok".into(),
        Err(e) => e.failure,
    };
    let status = match failure.kind {
        QuotaFailureKind::NotInstalled => "missing",
        QuotaFailureKind::SignedOut => "signed_out",
        QuotaFailureKind::Timeout => "timeout",
        QuotaFailureKind::Unsupported => "unsupported",
        QuotaFailureKind::Upstream | QuotaFailureKind::Malformed | QuotaFailureKind::Unknown => {
            "failed"
        }
    };
    Completion {
        status,
        details: Some(Details::because(failure.message)),
        retry_secs: None,
    }
}

/// Loads `scheduler.json`. A file that fails to load disables edits and unattended work.
async fn load_service<B: AcpBackend>(state: &AppState<B>) -> Option<Service> {
    let path = state
        .config
        .settings_path
        .as_ref()
        .map(|p| p.with_file_name("scheduler.json"));
    let loaded = match path.clone() {
        Some(path) => tokio::task::spawn_blocking(move || load(&path))
            .await
            .unwrap_or_else(|join| Err(LoadError::Read(std::io::Error::other(join)))),
        None => Ok(defaults()),
    };
    let invalid = loaded.is_err();
    if let Err(err) = &loaded {
        tracing::error!(error = ?err, "invalid scheduler.json: upgrades, quota warming and edits are disabled");
    }
    let scheduler = Scheduler::new(loaded.unwrap_or_else(|_| defaults()))?;
    Some(Service {
        start: Instant::now(),
        state: Mutex::new(State {
            scheduler,
            updates: UpdateStats::default(),
        }),
        edits: Mutex::new(()),
        path,
        invalid,
        wake: Notify::new(),
    })
}

/// Runs the gateway's background jobs until `stop`. Start once per gateway;
/// dropping the future aborts any job still running.
pub async fn run<B: AcpBackend>(
    state: AppState<B>,
    mut stop: watch::Receiver<bool>,
    updater: Option<Arc<dyn UpdateJob>>,
) {
    let registry = state.telemetry.provider_registry();
    let Some(service) = load_service(&state).await else {
        return;
    };
    // Routes and quota reads reach the service through the registry.
    if registry.scheduler.set(service).is_err() {
        return;
    }
    let Some(service) = registry.scheduler.get() else {
        return;
    };
    let ctx = QuotaContext::for_gateway(&state);
    let mut runner = liftgate_task_runner::Runner::default();
    let cleanup_state = state.clone();
    runner.register(CLEANUP, move |_| {
        cleanup(&cleanup_state);
        std::future::ready("ok".into())
    });
    let quota_state = state.clone();
    runner.register(QUOTA, move |job| {
        let state = quota_state.clone();
        async move { refresh_quota(state, &job.id, &job.revision).await }
    });
    let updater = updater.filter(|_| !service.invalid);
    if let Some(host) = updater.clone() {
        runner.register(UPDATE, move |_| {
            let host = Arc::clone(&host);
            async move { host.sweep().await }
        });
    }

    let mut next_reconcile = 0;
    while !*stop.borrow() {
        if service.now() >= next_reconcile {
            let mut specs = specs(&state, &ctx, *WARMUP && !service.invalid);
            if let Some(updater) = &updater {
                service.inherit_update_period(updater).await;
                let spec = Spec {
                    group: UPDATE.into(),
                    revision: String::new(),
                    initial_secs: Some(updater.initial_secs()),
                };
                specs.insert(UPDATE.into(), spec);
            }
            let now = service.now();
            service.state().scheduler.reconcile(specs, now);
            next_reconcile = now + RECONCILE_MS;
        }
        let wake_at = {
            let now = service.now();
            let mut guard = service.state();
            runner.advance_to(&mut guard.scheduler, now);
            let tick_ms = guard.scheduler.config().tick_ms;
            let next_tick = (now / tick_ms + 1) * tick_ms;
            service.start + Duration::from_millis(next_tick.min(next_reconcile))
        };
        tokio::select! {
            biased;
            _ = stop.wait_for(|stop| *stop) => break,
            Some((run, result)) = runner.next(), if !runner.is_empty() => service.finish(run, result),
            () = service.wake.notified() => {}
            () = tokio::time::sleep_until(wake_at) => {}
        }
    }
}
