//! Idle-gated fleet auto-update sweeps, persistent state ledger, cached version probes,
//! and supervised coding-harness updaters for Liftgate (`lg`, `agy`, `codex`, `claude`,
//! `opencode`, `omp`, `pi`, and `dsh`).
//!
//! Safety invariants:
//! - Periodic background checks **and** binary updates run strictly when zero sessions are active
//!   as reported by [`FleetUpdateBackend::evaluate_idle_gate`].
//! - `lg` and `agy` auto-updates default to `true`; third-party coding harnesses default to `false`.
//! - All child subprocesses run non-interactively with `Stdio::null()` stdin, bounded capture
//!   buffers, per-command timeouts, and pluggable OS process-group / Win32 Job Object supervision.

#![forbid(unsafe_code)]

pub mod harness_runner;
pub mod ledger;
mod report;

use std::ffi::OsStr;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub use harness_runner::{
    ChildGroupSupervisor, DefaultChildSupervisor, extract_clean_version_token, probe_harness_info,
    probe_resolved_command_version, resolve_harness_for_target, run_harness_target_pass,
    run_supervised_resolved_command,
};
pub use ledger::{
    AutoUpdateLedger, FleetSwitchSnapshot, HarnessAutoUpdateSettings, LedgerError,
    TargetAutoUpdateRecord, build_target_telemetry_rows, persist_target_result_file,
    read_ledger_file, write_ledger_file_atomic,
};
use liftgate_types::{
    config::AutoUpdateTarget,
    telemetry::{AutoUpdateLastOutcome, AutoUpdateTargetTelemetry, AutoUpdateTelemetrySummary},
};
pub use report::{SweepReport, SweepStatus, TargetOutcome, TargetReport};
use serde::Serialize;
use thiserror::Error;
use tokio::sync::watch;

const DEFAULT_INITIAL_DELAY_SECS: u64 = 45;
const DEFAULT_DEFER_RETRY_SECS: u64 = 60;
const DEFAULT_EMPTY_POOL_COOLDOWN_MS: u64 = 15_000;
const DEFAULT_WARM_POOL_COOLDOWN_MS: u64 = 5 * 60 * 1_000;

/// Optional command-line overrides supplied to `liftgate serve` (`None` = track `settings.json` live).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AutoUpdateCliOverrides {
    pub lg: Option<bool>,
    pub agy: Option<bool>,
}

impl AutoUpdateCliOverrides {
    /// Resolves whether `target` is enabled after applying explicit CLI overrides over `switches`.
    #[must_use]
    pub const fn effective_enabled(
        self,
        target: AutoUpdateTarget,
        switches: FleetSwitchSnapshot,
    ) -> bool {
        match target {
            AutoUpdateTarget::Liftgate => match self.lg {
                Some(v) => v,
                None => switches.lg_auto_update,
            },
            AutoUpdateTarget::Agy => match self.agy {
                Some(v) => v,
                None => switches.agy_auto_update,
            },
            AutoUpdateTarget::Codex
            | AutoUpdateTarget::Claude
            | AutoUpdateTarget::Opencode
            | AutoUpdateTarget::Omp
            | AutoUpdateTarget::Pi
            | AutoUpdateTarget::Dsh => switches.is_enabled(target),
        }
    }
}

/// Timing and mirror overrides for [`Fleet::sweep`].
#[derive(Clone, Debug)]
pub struct FleetAutoUpdateOptions {
    pub initial_delay: Duration,
    pub interval_override: Option<Duration>,
    pub defer_retry: Duration,
    pub empty_pool_cooldown_ms: u64,
    pub warm_pool_cooldown_ms: u64,
    pub agy_manifest_base_url: Option<String>,
}

impl Default for FleetAutoUpdateOptions {
    fn default() -> Self {
        Self {
            initial_delay: Duration::from_secs(DEFAULT_INITIAL_DELAY_SECS),
            interval_override: None,
            defer_retry: Duration::from_secs(DEFAULT_DEFER_RETRY_SECS),
            empty_pool_cooldown_ms: DEFAULT_EMPTY_POOL_COOLDOWN_MS,
            warm_pool_cooldown_ms: DEFAULT_WARM_POOL_COOLDOWN_MS,
            agy_manifest_base_url: None,
        }
    }
}

impl FleetAutoUpdateOptions {
    /// Reads optional timing and manifest overrides from environment variables.
    #[must_use]
    pub fn from_env() -> Self {
        Self {
            initial_delay: env_duration_secs(
                "LIFTGATE_AUTO_UPDATE_INITIAL_DELAY_SECS",
                env_u64_opt("LIFTGATE_AGY_UPDATE_INITIAL_DELAY_SECS")
                    .unwrap_or(DEFAULT_INITIAL_DELAY_SECS),
            ),
            interval_override: env_u64_opt("LIFTGATE_AUTO_UPDATE_INTERVAL_SECS")
                .or_else(|| env_u64_opt("LIFTGATE_AGY_UPDATE_INTERVAL_SECS"))
                .map(|secs| Duration::from_secs(secs.max(1))),
            defer_retry: env_duration_secs(
                "LIFTGATE_AUTO_UPDATE_DEFER_SECS",
                env_u64_opt("LIFTGATE_AGY_UPDATE_DEFER_SECS").unwrap_or(DEFAULT_DEFER_RETRY_SECS),
            ),
            empty_pool_cooldown_ms: env_u64_ms(
                "LIFTGATE_AUTO_UPDATE_EMPTY_COOLDOWN_MS",
                env_u64_opt("LIFTGATE_AGY_IDLE_EMPTY_COOLDOWN_MS")
                    .unwrap_or(DEFAULT_EMPTY_POOL_COOLDOWN_MS),
            ),
            warm_pool_cooldown_ms: env_u64_ms(
                "LIFTGATE_AUTO_UPDATE_WARM_COOLDOWN_MS",
                env_u64_opt("LIFTGATE_AGY_IDLE_WARM_COOLDOWN_MS")
                    .unwrap_or(DEFAULT_WARM_POOL_COOLDOWN_MS),
            ),
            agy_manifest_base_url: std::env::var("LIFTGATE_AGY_MANIFEST_BASE_URL")
                .ok()
                .filter(|s| !s.trim().is_empty()),
        }
    }
}

/// Result of evaluating whether the gateway and client sessions currently have zero active turns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IdleGateEvaluation {
    Idle,
    Busy(String),
}

impl IdleGateEvaluation {
    #[must_use]
    pub const fn is_idle(&self) -> bool {
        matches!(self, Self::Idle)
    }

    #[must_use]
    pub fn busy_reason(&self) -> Option<&str> {
        match self {
            Self::Idle => None,
            Self::Busy(reason) => Some(reason.as_str()),
        }
    }
}

/// Structured status report returned by `lg auto-update status` and consumed by the TUI.
#[derive(Clone, Debug, Serialize)]
pub struct AutoUpdateStatusReport {
    pub settings_file: PathBuf,
    pub ledger_file: PathBuf,
    pub daemon_running: bool,
    pub daemon_pid: Option<u32>,
    pub interval_mins: u64,
    pub idle_ready: bool,
    pub busy_reason: Option<String>,
    pub sweep_in_progress: bool,
    pub active_target: Option<AutoUpdateTarget>,
    pub targets: Vec<AutoUpdateTargetTelemetry>,
}

/// Result of running an immediate or scheduled check/update for a single target.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SingleTargetRunResult {
    pub target: AutoUpdateTarget,
    pub status: AutoUpdateLastOutcome,
    pub previous_version: Option<String>,
    pub current_version: Option<String>,
    pub latest_version: Option<String>,
    pub note: String,
}

/// Probed executable path and version string for one [`AutoUpdateTarget`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProbedTargetInfo {
    pub binary_path: Option<String>,
    pub installed_version: Option<String>,
}

/// Cached binary version probes reused across TUI refresh ticks to avoid spawning `--version`
/// subprocesses on every UI poll.
#[derive(Clone, Debug, Default)]
pub struct AutoUpdateProbeCache(Option<[ProbedTargetInfo; AutoUpdateTarget::ALL.len()]>);

impl AutoUpdateProbeCache {
    /// Returns the cached probe array, populating it with `probe_fn` when empty or `force_reprobe` is set.
    pub async fn get_or_probe_with<F, Fut>(
        &mut self,
        force_reprobe: bool,
        probe_fn: F,
    ) -> &[ProbedTargetInfo; AutoUpdateTarget::ALL.len()]
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = [ProbedTargetInfo; AutoUpdateTarget::ALL.len()]>,
    {
        if force_reprobe || self.0.is_none() {
            self.0 = Some(probe_fn().await);
        }
        // `self.0` was populated on the branch above whenever `None`.
        match &self.0 {
            Some(arr) => arr,
            None => unreachable_empty_probe_ref(),
        }
    }

    /// Clears cached binary probes so the next inspection re-probes installed versions.
    pub fn invalidate(&mut self) {
        self.0 = None;
    }
}

fn unreachable_empty_probe_ref() -> &'static [ProbedTargetInfo; AutoUpdateTarget::ALL.len()] {
    static EMPTY: [ProbedTargetInfo; AutoUpdateTarget::ALL.len()] = [
        ProbedTargetInfo {
            binary_path: None,
            installed_version: None,
        },
        ProbedTargetInfo {
            binary_path: None,
            installed_version: None,
        },
        ProbedTargetInfo {
            binary_path: None,
            installed_version: None,
        },
        ProbedTargetInfo {
            binary_path: None,
            installed_version: None,
        },
        ProbedTargetInfo {
            binary_path: None,
            installed_version: None,
        },
        ProbedTargetInfo {
            binary_path: None,
            installed_version: None,
        },
        ProbedTargetInfo {
            binary_path: None,
            installed_version: None,
        },
        ProbedTargetInfo {
            binary_path: None,
            installed_version: None,
        },
    ];
    &EMPTY
}

/// Error returned when parsing user-supplied target names in `lg auto-update`.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum TargetSelectionError {
    #[error(
        "specify at least one target (lg, agy, codex, claude, opencode, omp, pi, dsh) or pass `--all`"
    )]
    EmptySelection,

    #[error(
        "unknown auto-update target `{name}` (expected: lg, agy, codex, claude, opencode, omp, pi, dsh, or --all)"
    )]
    UnknownTarget { name: String },
}

/// Parses target names and `--all` into a deduplicated ordered target list.
pub fn parse_target_selection(
    raw_targets: &[String],
    all: bool,
) -> Result<Vec<AutoUpdateTarget>, TargetSelectionError> {
    if all {
        return Ok(AutoUpdateTarget::ALL.to_vec());
    }
    if raw_targets.is_empty() {
        return Err(TargetSelectionError::EmptySelection);
    }
    let mut out = Vec::with_capacity(raw_targets.len());
    for token in raw_targets {
        for part in token.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if part.eq_ignore_ascii_case("all") {
                return Ok(AutoUpdateTarget::ALL.to_vec());
            }
            let parsed = AutoUpdateTarget::from_slug(part).ok_or_else(|| {
                TargetSelectionError::UnknownTarget {
                    name: part.to_owned(),
                }
            })?;
            if !out.contains(&parsed) {
                out.push(parsed);
            }
        }
    }
    if out.is_empty() {
        return Err(TargetSelectionError::EmptySelection);
    }
    Ok(out)
}

/// Fixed index in the 8-element probe cache corresponding to `target`.
#[must_use]
pub const fn target_slot_index(target: AutoUpdateTarget) -> usize {
    match target {
        AutoUpdateTarget::Liftgate => 0,
        AutoUpdateTarget::Agy => 1,
        AutoUpdateTarget::Codex => 2,
        AutoUpdateTarget::Claude => 3,
        AutoUpdateTarget::Opencode => 4,
        AutoUpdateTarget::Omp => 5,
        AutoUpdateTarget::Pi => 6,
        AutoUpdateTarget::Dsh => 7,
    }
}

/// Updates the cached installed version for `target` after a successful upgrade.
pub fn update_probed_version(
    probed: &mut [ProbedTargetInfo; AutoUpdateTarget::ALL.len()],
    target: AutoUpdateTarget,
    new_version: String,
) {
    if let Some(slot) = probed.get_mut(target_slot_index(target)) {
        slot.installed_version = Some(new_version);
    }
}

/// Probes `lg`, `agy`, and all 6 coding harnesses concurrently.
pub async fn probe_all_targets_concurrently<F>(
    lg_info: ProbedTargetInfo,
    agy_fut: F,
    supervisor: &dyn ChildGroupSupervisor,
) -> [ProbedTargetInfo; AutoUpdateTarget::ALL.len()]
where
    F: Future<Output = ProbedTargetInfo>,
{
    let codex_fut = probe_harness_info(AutoUpdateTarget::Codex, supervisor);
    let claude_fut = probe_harness_info(AutoUpdateTarget::Claude, supervisor);
    let opencode_fut = probe_harness_info(AutoUpdateTarget::Opencode, supervisor);
    let omp_fut = probe_harness_info(AutoUpdateTarget::Omp, supervisor);
    let pi_fut = probe_harness_info(AutoUpdateTarget::Pi, supervisor);
    let dsh_fut = probe_harness_info(AutoUpdateTarget::Dsh, supervisor);

    let (agy_i, codex_i, claude_i, opencode_i, omp_i, pi_i, dsh_i) = tokio::join!(
        agy_fut,
        codex_fut,
        claude_fut,
        opencode_fut,
        omp_fut,
        pi_fut,
        dsh_fut
    );
    [
        lg_info, agy_i, codex_i, claude_i, opencode_i, omp_i, pi_i, dsh_i,
    ]
}

/// Host integration boundary implemented by `liftgate-core` so [`Fleet::sweep`] stays
/// decoupled from HTTP server, ACP session pool, and self-upgrade archive internals.
pub trait FleetUpdateBackend: Send + Sync {
    /// Path to `settings.json` watched for live toggle and interval edits.
    fn settings_file(&self) -> &Path;

    /// Path to `auto-update-state.json` watched and updated after each target check/apply.
    fn ledger_file(&self) -> &Path;

    /// Reads the latest auto-update switches and interval from disk.
    fn read_switches(&self) -> FleetSwitchSnapshot;

    /// Synchronizes the `agy` auto-update telemetry flag on the live ACP process handle.
    fn sync_agy_auto_update_flag(&self, enabled: bool);

    /// Evaluates whether **zero** sessions are active across HTTP turns, ACP streams,
    /// `SessionPool` leases, CLI harness wrappers, desktop GUI sessions, and quiet cooldown.
    fn evaluate_idle_gate(&self, opts: &FleetAutoUpdateOptions) -> IdleGateEvaluation;

    /// Publishes the latest [`AutoUpdateTelemetrySummary`] to the live SSE/HTTP telemetry hub.
    fn publish_summary(&self, summary: AutoUpdateTelemetrySummary);

    /// OS process-group / Win32 Job Object supervisor for third-party harness subprocesses.
    fn child_supervisor(&self) -> &dyn ChildGroupSupervisor;

    /// Probes `lg` and `agy` binary paths and installed versions.
    fn probe_lg_and_agy(
        &self,
        switches: FleetSwitchSnapshot,
    ) -> impl Future<Output = (ProbedTargetInfo, ProbedTargetInfo)> + Send;

    /// Runs an idle check-and-install pass for `lg` (`liftgate`), returning an optional path to
    /// the newly installed `liftgate` executable when a managed daemon respawn is required.
    fn run_idle_lg_pass(
        &self,
        opts: &FleetAutoUpdateOptions,
        stop_rx: &watch::Receiver<bool>,
    ) -> impl Future<Output = (SingleTargetRunResult, Option<PathBuf>)> + Send;

    /// Runs an idle check-and-hot-swap pass for `agy`.
    fn run_idle_agy_pass(
        &self,
        opts: &FleetAutoUpdateOptions,
    ) -> impl Future<Output = SingleTargetRunResult> + Send;

    /// Spawns `__daemon-respawn` on `new_liftgate_exe` and signals `stop_tx` so the retiring
    /// daemon shuts down cleanly.
    fn handoff_self_upgrade(
        &self,
        new_liftgate_exe: &Path,
        stop_tx: &watch::Sender<bool>,
    ) -> Result<(), String>;
}

/// Runs one idle-gated sweep at a time. The host owns every deadline and retry.
#[derive(Default)]
pub struct Fleet {
    probed: [ProbedTargetInfo; AutoUpdateTarget::ALL.len()],
    initialized: bool,
    /// Modification times of the settings file and ledger last seen by [`Fleet::refresh`].
    stamp: Option<(Option<SystemTime>, Option<SystemTime>)>,
    period_secs: u64,
}

impl Fleet {
    /// Picks up settings and ledger edits without probing any executable, and
    /// returns the configured sweep period in seconds.
    pub fn refresh<B: FleetUpdateBackend>(
        &mut self,
        backend: &B,
        overrides: AutoUpdateCliOverrides,
        opts: &FleetAutoUpdateOptions,
    ) -> u64 {
        let stamp = (
            file_mtime(backend.settings_file()),
            file_mtime(backend.ledger_file()),
        );
        if self.stamp != Some(stamp) {
            self.stamp = Some(stamp);
            let switches = backend.read_switches();
            self.period_secs = opts
                .interval_override
                .map_or(switches.interval_mins.as_secs(), |v| v.as_secs());
            backend.sync_agy_auto_update_flag(
                overrides.effective_enabled(AutoUpdateTarget::Agy, switches),
            );
            publish_backend_summary(
                backend,
                switches,
                &read_ledger_file(backend.ledger_file()).unwrap_or_default(),
                &self.probed,
                overrides,
                opts,
                false,
                None,
            );
        }
        self.period_secs
    }

    /// Checks and updates every enabled target in [`AutoUpdateTarget::SWEEP_ORDER`],
    /// re-checking the idle gate before each one and stopping at the first busy gate.
    /// `stop` cancels the sweep and receives the self-upgrade handoff.
    pub async fn sweep<B: FleetUpdateBackend>(
        &mut self,
        backend: &B,
        cli_overrides: AutoUpdateCliOverrides,
        stop: &watch::Sender<bool>,
        opts: &FleetAutoUpdateOptions,
    ) -> SweepReport {
        let mut report = SweepReport::default();
        let stop_rx = stop.subscribe();
        self.stamp = None;
        self.refresh(backend, cli_overrides, opts);
        let mut switches = backend.read_switches();
        let mut cached_ledger = read_ledger_file(backend.ledger_file()).unwrap_or_default();
        if *stop_rx.borrow() {
            report.status = SweepStatus::Cancelled;
            return report;
        }
        if !self.initialized {
            // Installed versions are read once, even while the gateway is busy, so the
            // dashboard shows them before the first idle sweep.
            let (lg, agy) = backend.probe_lg_and_agy(switches).await;
            self.probed =
                probe_all_targets_concurrently(lg, async { agy }, backend.child_supervisor()).await;
            self.initialized = true;
            publish_backend_summary(
                backend,
                switches,
                &cached_ledger,
                &self.probed,
                cli_overrides,
                opts,
                false,
                None,
            );
        }
        if !AutoUpdateTarget::ALL
            .into_iter()
            .any(|t| cli_overrides.effective_enabled(t, switches))
        {
            return report;
        }
        let gate = backend.evaluate_idle_gate(opts);
        if !gate.is_idle() {
            report.busy(gate.busy_reason());
            return report;
        }
        let probed = &mut self.probed;

        for target in AutoUpdateTarget::SWEEP_ORDER {
            if *stop_rx.borrow() {
                report.status = SweepStatus::Cancelled;
                break;
            }
            switches = backend.read_switches();
            if !cli_overrides.effective_enabled(target, switches) {
                continue;
            }

            let pre_gate = backend.evaluate_idle_gate(opts);
            if !pre_gate.is_idle() {
                report.busy(pre_gate.busy_reason());
                break;
            }

            publish_backend_summary(
                backend,
                switches,
                &cached_ledger,
                probed,
                cli_overrides,
                opts,
                true,
                Some(target),
            );

            let now_ms = current_unix_ms();
            let (result, respawn_exe) = match target {
                AutoUpdateTarget::Liftgate => backend.run_idle_lg_pass(opts, &stop_rx).await,
                AutoUpdateTarget::Agy => (backend.run_idle_agy_pass(opts).await, None),
                AutoUpdateTarget::Codex
                | AutoUpdateTarget::Claude
                | AutoUpdateTarget::Opencode
                | AutoUpdateTarget::Omp
                | AutoUpdateTarget::Pi
                | AutoUpdateTarget::Dsh => (
                    harness_runner::gated_pass(
                        target,
                        false,
                        backend.child_supervisor(),
                        &stop_rx,
                        || backend.evaluate_idle_gate(opts).is_idle(),
                    )
                    .await,
                    None,
                ),
            };

            if result.status == AutoUpdateLastOutcome::Updated
                && let Some(new_ver) = &result.current_version
            {
                update_probed_version(probed, target, new_ver.clone());
            }
            match persist_target_result_file(backend.ledger_file(), &result, now_ms) {
                Ok(updated_ledger) => cached_ledger = updated_ledger,
                Err(err) => {
                    let note = format!("could not save the update ledger: {err}");
                    report.push(target, TargetOutcome::LedgerFailed, &note);
                    report.status = SweepStatus::Target(TargetOutcome::Failed);
                }
            }
            let outcome = TargetOutcome::of(target, result.status);
            report.push(target, outcome, &result.note);
            if outcome == TargetOutcome::DeferredBusy {
                report.busy(backend.evaluate_idle_gate(opts).busy_reason());
                break;
            }

            if let Some(new_liftgate_exe) = respawn_exe {
                publish_backend_summary(
                    backend,
                    switches,
                    &cached_ledger,
                    probed,
                    cli_overrides,
                    opts,
                    false,
                    None,
                );
                match backend.handoff_self_upgrade(&new_liftgate_exe, stop) {
                    Ok(()) => return report,
                    Err(err) => {
                        report.status = SweepStatus::HandoffFailed;
                        report.reason =
                            Some(format!("the upgraded gateway could not take over: {err}"));
                        tracing::warn!(
                            error = %err,
                            "failed to spawn detached daemon respawn helper after self-upgrade"
                        );
                    }
                }
            }
        }

        publish_backend_summary(
            backend,
            switches,
            &cached_ledger,
            probed,
            cli_overrides,
            opts,
            false,
            None,
        );
        report
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "summary publisher combines live idle gate state with settings, ledger, and probed versions"
)]
fn publish_backend_summary<B: FleetUpdateBackend>(
    backend: &B,
    switches: FleetSwitchSnapshot,
    ledger: &AutoUpdateLedger,
    probed: &[ProbedTargetInfo; AutoUpdateTarget::ALL.len()],
    cli_overrides: AutoUpdateCliOverrides,
    opts: &FleetAutoUpdateOptions,
    sweep_in_progress: bool,
    active_target: Option<AutoUpdateTarget>,
) {
    let gate = backend.evaluate_idle_gate(opts);
    let summary = AutoUpdateTelemetrySummary {
        interval_mins: switches.interval_mins.get(),
        idle_ready: gate.is_idle(),
        busy_reason: gate.busy_reason().map(str::to_owned),
        sweep_in_progress,
        active_target,
        targets: build_target_telemetry_rows(switches, ledger, probed, cli_overrides),
    };
    backend.publish_summary(summary);
}

fn file_mtime(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).ok().and_then(|m| m.modified().ok())
}

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn env_u64_opt(key: &str) -> Option<u64> {
    std::env::var_os(OsStr::new(key))
        .and_then(|v| v.to_str().and_then(|s| s.trim().parse::<u64>().ok()))
}

fn env_duration_secs(key: &str, default_secs: u64) -> Duration {
    Duration::from_secs(env_u64_opt(key).unwrap_or(default_secs).max(1))
}

fn env_u64_ms(key: &str, default_ms: u64) -> u64 {
    env_u64_opt(key).unwrap_or(default_ms)
}

#[cfg(test)]
mod tests;
