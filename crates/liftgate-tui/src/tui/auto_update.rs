use super::*;

// ============================================================================
// Dedicated Auto-Update Manager TUI (lg auto-update / Cockpit [v] / Top [u])
// ============================================================================

#[derive(Clone)]
struct CoreAutoUpdateTuiController {
    pub(super) state_paths: StatePaths,
}

impl liftgate_auto_update_tui::AutoUpdateTuiController for CoreAutoUpdateTuiController {
    fn initial_view(&self) -> liftgate_auto_update_tui::AutoUpdateInitialView {
        let settings = self.state_paths.read_settings().unwrap_or_default();
        let ledger = self
            .state_paths
            .read_auto_update_ledger()
            .unwrap_or_default();
        let daemon = self
            .state_paths
            .read_daemon()
            .ok()
            .flatten()
            .filter(|d| is_pid_alive(d.pid));
        let local_idle = liftgate_core::auto_update::evaluate_local_client_idle(&self.state_paths);
        liftgate_auto_update_tui::AutoUpdateInitialView {
            switches: settings.auto_update_switches(),
            ledger,
            daemon_running: daemon.is_some(),
            daemon_pid: daemon.map(|d| d.pid),
            local_idle,
            lg_version: env!("CARGO_PKG_VERSION").to_owned(),
        }
    }

    fn current_switches(&self) -> liftgate_auto_update::FleetSwitchSnapshot {
        self.state_paths
            .read_settings()
            .unwrap_or_default()
            .auto_update_switches()
    }

    fn toggle_target(
        &self,
        target: AutoUpdateTarget,
    ) -> Result<(liftgate_auto_update::FleetSwitchSnapshot, bool), String> {
        let mut settings = self
            .state_paths
            .read_settings()
            .map_err(|e| e.display_chain())?;
        let next_val = !settings.is_auto_update_enabled(target);
        settings.set_auto_update_enabled(target, next_val);
        self.state_paths
            .write_settings(&settings)
            .map_err(|e| e.display_chain())?;
        liftgate_core::auto_update::sync_daemon_state_toggles(&self.state_paths, &settings);
        Ok((settings.auto_update_switches(), next_val))
    }

    fn step_interval(
        &self,
        forward: bool,
    ) -> Result<liftgate_auto_update::FleetSwitchSnapshot, String> {
        let mut settings = self
            .state_paths
            .read_settings()
            .map_err(|e| e.display_chain())?;
        settings.auto_update_interval_mins = if forward {
            settings.auto_update_interval_mins.step_next()
        } else {
            settings.auto_update_interval_mins.step_prev()
        };
        self.state_paths
            .write_settings(&settings)
            .map_err(|e| e.display_chain())?;
        Ok(settings.auto_update_switches())
    }

    fn enable_all(&self) -> Result<liftgate_auto_update::FleetSwitchSnapshot, String> {
        let mut settings = self
            .state_paths
            .read_settings()
            .map_err(|e| e.display_chain())?;
        for t in AutoUpdateTarget::ALL {
            settings.set_auto_update_enabled(t, true);
        }
        self.state_paths
            .write_settings(&settings)
            .map_err(|e| e.display_chain())?;
        liftgate_core::auto_update::sync_daemon_state_toggles(&self.state_paths, &settings);
        Ok(settings.auto_update_switches())
    }

    fn reset_defaults(&self) -> Result<liftgate_auto_update::FleetSwitchSnapshot, String> {
        liftgate_core::auto_update::reset_to_defaults(&self.state_paths)
            .map_err(|e| e.display_chain())?;
        let settings = self
            .state_paths
            .read_settings()
            .map_err(|e| e.display_chain())?;
        Ok(settings.auto_update_switches())
    }

    async fn inspect_cached(
        &self,
        cache: &mut liftgate_auto_update::AutoUpdateProbeCache,
        force_reprobe: bool,
    ) -> Result<liftgate_auto_update::AutoUpdateStatusReport, String> {
        liftgate_core::auto_update::inspect_auto_update_status_cached(
            &self.state_paths,
            cache,
            force_reprobe,
        )
        .await
        .map_err(|e| e.display_chain())
    }

    async fn run_single_target(
        &self,
        target: AutoUpdateTarget,
        check_only: bool,
    ) -> liftgate_auto_update::SingleTargetRunResult {
        let settings = self.state_paths.read_settings().unwrap_or_default();
        liftgate_core::auto_update::run_manual_single_target(
            &self.state_paths,
            &settings,
            target,
            check_only,
        )
        .await
    }

    async fn run_all_enabled(
        &self,
    ) -> Result<Vec<liftgate_auto_update::SingleTargetRunResult>, String> {
        let run_args = liftgate_cli_args::AutoUpdateRunArgs::default();
        liftgate_core::auto_update::execute_manual_auto_update_run(&self.state_paths, &run_args)
            .await
            .map_err(|e| e.display_chain())
    }
}

/// Opens the full-screen dedicated Auto-Update Manager TUI.
pub async fn run_auto_update_manager(state_paths: &StatePaths) -> Result<(), CliError> {
    let mut session = TerminalSession::enter("auto-update manager")?;
    let res = run_auto_update_loop(&mut session, state_paths).await;
    drop(session);
    res
}

pub(super) async fn run_auto_update_loop(
    session: &mut TerminalSession,
    state_paths: &StatePaths,
) -> Result<(), CliError> {
    let controller = CoreAutoUpdateTuiController {
        state_paths: state_paths.clone(),
    };
    liftgate_auto_update_tui::run_auto_update_loop(&mut session.terminal, controller)
        .await
        .map_err(|source| CliError::TuiIo { source })
}
