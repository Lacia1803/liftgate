use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use uuid::Uuid;

use super::*;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Result<Self, std::io::Error> {
        let path = std::env::temp_dir().join(format!("liftgate-au-crate-{}", Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn default_switches_enable_lg_and_agy_while_harnesses_remain_disabled() {
    let switches = FleetSwitchSnapshot::default();
    assert!(switches.is_enabled(AutoUpdateTarget::Liftgate));
    assert!(switches.is_enabled(AutoUpdateTarget::Agy));
    assert!(!switches.is_enabled(AutoUpdateTarget::Codex));
    assert!(!switches.is_enabled(AutoUpdateTarget::Claude));
    assert!(!switches.is_enabled(AutoUpdateTarget::Opencode));
    assert!(!switches.is_enabled(AutoUpdateTarget::Omp));
    assert_eq!(switches.interval_mins.get(), 30);
}

#[test]
fn extract_clean_version_token_handles_all_supported_cli_formats() {
    assert_eq!(
        extract_clean_version_token("2.1.326 (Claude Code)").as_deref(),
        Some("2.1.326")
    );
    assert_eq!(
        extract_clean_version_token("codex-cli 0.171.0").as_deref(),
        Some("0.171.0")
    );
    assert_eq!(
        extract_clean_version_token("omp/19.2.1").as_deref(),
        Some("19.2.1")
    );
    assert_eq!(
        extract_clean_version_token("opencode v2.3.1\n").as_deref(),
        Some("2.3.1")
    );
}

#[test]
fn parse_target_selection_resolves_aliases_and_rejects_unknown_names() {
    let parsed = parse_target_selection(
        &[
            "lg".to_owned(),
            "cx".to_owned(),
            "omp".to_owned(),
            "pi-agent".to_owned(),
            "deepseek-harness".to_owned(),
        ],
        false,
    )
    .unwrap();
    assert_eq!(
        parsed,
        vec![
            AutoUpdateTarget::Liftgate,
            AutoUpdateTarget::Codex,
            AutoUpdateTarget::Omp,
            AutoUpdateTarget::Pi,
            AutoUpdateTarget::Dsh,
        ]
    );
    let all = parse_target_selection(&[], true).unwrap();
    assert_eq!(all.len(), 8);
    assert!(parse_target_selection(&["nonexistent".to_owned()], false).is_err());
    assert_eq!(
        parse_target_selection(&[], false),
        Err(TargetSelectionError::EmptySelection)
    );
}

#[test]
fn ledger_roundtrip_persists_updated_versions_and_notes() {
    let tmp = TempDir::new().unwrap();
    let ledger_path = tmp.path().join("auto-update-state.json");
    let res = SingleTargetRunResult {
        target: AutoUpdateTarget::Liftgate,
        status: AutoUpdateLastOutcome::Updated,
        previous_version: Some("0.2.22".to_owned()),
        current_version: Some("0.2.23".to_owned()),
        latest_version: Some("0.2.23".to_owned()),
        note: "auto-updated v0.2.22 -> v0.2.23".to_owned(),
    };
    let written = persist_target_result_file(&ledger_path, &res, 1_700_000_000_000).unwrap();
    assert_eq!(
        written
            .targets
            .get(&AutoUpdateTarget::Liftgate)
            .and_then(|r| r.last_updated_to.as_deref()),
        Some("0.2.23")
    );
    let reloaded = read_ledger_file(&ledger_path).unwrap();
    assert_eq!(reloaded.targets, written.targets);
}

#[cfg(unix)]
#[tokio::test]
async fn supervised_harness_command_captures_version_upgrade() {
    use liftgate_harness::ResolvedCommand;
    use std::os::unix::fs::PermissionsExt as _;

    let tmp = TempDir::new().unwrap();
    let ver_file = tmp.path().join("ver.txt");
    fs::write(&ver_file, "0.9.1\n").unwrap();
    let mock_bin = tmp.path().join("mock-codex");
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then\n  printf 'codex-cli %s\\n' \"$(cat '{}')\"\n  exit 0\nfi\nif [ \"$1\" = \"update\" ]; then\n  printf '0.9.2\\n' > '{}'\n  printf 'Updated mock-codex to 0.9.2\\n'\n  exit 0\nfi\nexit 1\n",
        ver_file.display(),
        ver_file.display()
    );
    fs::write(&mock_bin, script).unwrap();
    let mut perms = fs::metadata(&mock_bin).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&mock_bin, perms).unwrap();

    let resolved = ResolvedCommand {
        program: mock_bin,
        prefix_args: Vec::new(),
    };
    let sup = DefaultChildSupervisor;
    let (_stop_tx, stop_rx) = watch::channel(false);
    let v1 = probe_resolved_command_version(&resolved, &sup).await;
    assert_eq!(v1.as_deref(), Some("0.9.1"));

    let out = run_supervised_resolved_command(
        &resolved,
        &["update"],
        Duration::from_secs(10),
        &sup,
        &stop_rx,
    )
    .await
    .unwrap();
    assert!(out.contains("0.9.2"));

    let v2 = probe_resolved_command_version(&resolved, &sup).await;
    assert_eq!(v2.as_deref(), Some("0.9.2"));
}

struct MockBackend {
    settings_path: PathBuf,
    ledger_path: PathBuf,
    busy: AtomicBool,
    interrupt: AtomicBool,
    lg_checks: AtomicUsize,
    agy_checks: AtomicUsize,
    handoffs: AtomicUsize,
    summaries: Mutex<Vec<AutoUpdateTelemetrySummary>>,
}

impl FleetUpdateBackend for MockBackend {
    fn settings_file(&self) -> &Path {
        &self.settings_path
    }

    fn ledger_file(&self) -> &Path {
        &self.ledger_path
    }

    fn read_switches(&self) -> FleetSwitchSnapshot {
        FleetSwitchSnapshot::default()
    }

    fn sync_agy_auto_update_flag(&self, _enabled: bool) {}

    fn evaluate_idle_gate(&self, _opts: &FleetAutoUpdateOptions) -> IdleGateEvaluation {
        if self.busy.load(Ordering::SeqCst) {
            IdleGateEvaluation::Busy("1 active HTTP turn(s) in flight".to_owned())
        } else {
            IdleGateEvaluation::Idle
        }
    }

    fn publish_summary(&self, summary: AutoUpdateTelemetrySummary) {
        if let Ok(mut guard) = self.summaries.lock() {
            guard.push(summary);
        }
    }

    fn child_supervisor(&self) -> &dyn ChildGroupSupervisor {
        &DefaultChildSupervisor
    }

    async fn probe_lg_and_agy(
        &self,
        _switches: FleetSwitchSnapshot,
    ) -> (ProbedTargetInfo, ProbedTargetInfo) {
        (
            ProbedTargetInfo {
                binary_path: Some("/usr/local/bin/lg".to_owned()),
                installed_version: Some("0.2.22".to_owned()),
            },
            ProbedTargetInfo {
                binary_path: Some("/usr/local/bin/agy".to_owned()),
                installed_version: Some("1.0.0".to_owned()),
            },
        )
    }

    async fn run_idle_lg_pass(
        &self,
        _opts: &FleetAutoUpdateOptions,
        _stop_rx: &watch::Receiver<bool>,
    ) -> (SingleTargetRunResult, Option<PathBuf>) {
        self.lg_checks.fetch_add(1, Ordering::SeqCst);
        (
            SingleTargetRunResult {
                target: AutoUpdateTarget::Liftgate,
                status: AutoUpdateLastOutcome::Updated,
                previous_version: Some("0.2.22".to_owned()),
                current_version: Some("0.2.23".to_owned()),
                latest_version: Some("0.2.23".to_owned()),
                note: "auto-updated v0.2.22 -> v0.2.23 (daemon respawned)".to_owned(),
            },
            Some(PathBuf::from("/usr/local/bin/liftgate")),
        )
    }

    async fn run_idle_agy_pass(&self, _opts: &FleetAutoUpdateOptions) -> SingleTargetRunResult {
        self.agy_checks.fetch_add(1, Ordering::SeqCst);
        if self.interrupt.swap(false, Ordering::SeqCst) {
            self.busy.store(true, Ordering::SeqCst);
        }
        SingleTargetRunResult {
            target: AutoUpdateTarget::Agy,
            status: AutoUpdateLastOutcome::UpToDate,
            previous_version: Some("1.0.0".to_owned()),
            current_version: Some("1.0.0".to_owned()),
            latest_version: Some("1.0.0".to_owned()),
            note: "up to date".to_owned(),
        }
    }

    fn handoff_self_upgrade(
        &self,
        _new_liftgate_exe: &Path,
        stop_tx: &watch::Sender<bool>,
    ) -> Result<(), String> {
        self.handoffs.fetch_add(1, Ordering::SeqCst);
        let _ = stop_tx.send(true);
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn scheduler_strictly_skips_checks_while_busy_then_sweeps_and_respawns_when_idle() {
    let tmp = TempDir::new().unwrap();
    let backend = MockBackend {
        settings_path: tmp.path().join("settings.json"),
        ledger_path: tmp.path().join("auto-update-state.json"),
        busy: AtomicBool::new(true),
        interrupt: AtomicBool::new(true),
        lg_checks: AtomicUsize::new(0),
        agy_checks: AtomicUsize::new(0),
        handoffs: AtomicUsize::new(0),
        summaries: Mutex::new(Vec::new()),
    };
    let opts = FleetAutoUpdateOptions {
        initial_delay: Duration::from_secs(10),
        interval_override: Some(Duration::from_secs(30)),
        defer_retry: Duration::from_secs(15),
        empty_pool_cooldown_ms: 0,
        warm_pool_cooldown_ms: 0,
        agy_manifest_base_url: None,
    };
    let (stop, _) = watch::channel(false);
    let overrides = AutoUpdateCliOverrides::default();

    let mut fleet = Fleet::default();
    let busy = fleet.sweep(&backend, overrides, &stop, &opts).await;
    assert_eq!(busy.status, SweepStatus::DeferredBusy);
    assert!(busy.reason.is_some());
    assert!(
        fleet.initialized,
        "the first sweep reads versions even while busy"
    );
    assert_eq!(backend.agy_checks.load(Ordering::SeqCst), 0);
    assert_eq!(backend.lg_checks.load(Ordering::SeqCst), 0);
    assert_eq!(backend.handoffs.load(Ordering::SeqCst), 0);

    // A new session after AGY prevents the LG upgrade and handoff.
    backend.busy.store(false, Ordering::SeqCst);
    let partial = fleet.sweep(&backend, overrides, &stop, &opts).await;
    assert_eq!(partial.status, SweepStatus::DeferredBusy);
    let outcomes: Vec<_> = partial
        .targets
        .iter()
        .map(|t| (t.target, t.outcome))
        .collect();
    assert_eq!(outcomes, [(AutoUpdateTarget::Agy, TargetOutcome::UpToDate)]);
    assert_eq!(backend.lg_checks.load(Ordering::SeqCst), 0);
    assert_eq!(backend.handoffs.load(Ordering::SeqCst), 0);
    backend.busy.store(false, Ordering::SeqCst);
    let result = fleet.sweep(&backend, overrides, &stop, &opts).await;
    assert_eq!(result.status, SweepStatus::Target(TargetOutcome::Updated));
    assert_eq!(result.targets.len(), 2);
    assert_eq!(backend.agy_checks.load(Ordering::SeqCst), 2);
    assert_eq!(backend.lg_checks.load(Ordering::SeqCst), 1);
    assert_eq!(backend.handoffs.load(Ordering::SeqCst), 1);

    let ledger = read_ledger_file(&backend.ledger_path).unwrap();
    assert_eq!(
        ledger
            .targets
            .get(&AutoUpdateTarget::Liftgate)
            .map(|r| r.last_status),
        Some(AutoUpdateLastOutcome::Updated)
    );
}

#[test]
fn a_sweep_keeps_the_updater_note_only_for_failures() {
    let mut report = SweepReport::default();
    report.push(AutoUpdateTarget::Agy, TargetOutcome::UpToDate, "up to date");
    report.push(
        AutoUpdateTarget::Codex,
        TargetOutcome::Failed,
        "npm exited with status 1",
    );
    assert_eq!(report.status, SweepStatus::Target(TargetOutcome::Failed));
    let notes: Vec<_> = report.targets.iter().map(|t| t.note.as_deref()).collect();
    assert_eq!(notes, [None, Some("npm exited with status 1")]);
}
