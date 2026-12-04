use super::*;

// Keep the lock files at stable paths. Removing one while a process still has it open
// would let a second process lock a different file at the same path.
pub(crate) const INITIALIZATION_TIMEOUT: Duration = Duration::from_secs(120);

const CONTROL: &str = "daemon-control.lock";
const OWNER: &str = "daemon-owner.lock";

fn try_lock(paths: &StatePaths, name: &str) -> Result<Option<File>, CliError> {
    paths.ensure_root_dir()?;
    let path = paths.root().join(name);
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|source| CliError::StateIo {
            path: path.clone(),
            source,
        })?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(source)) => Err(CliError::StateIo { path, source }),
    }
}

pub(crate) async fn control_lock(paths: &StatePaths) -> Result<File, CliError> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(lock) = try_lock(paths, CONTROL)? {
            return Ok(lock);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(CliError::DaemonLockBusy {
                path: paths.root().join(CONTROL),
            });
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

pub(crate) fn try_control_lock(paths: &StatePaths) -> Result<Option<File>, CliError> {
    try_lock(paths, CONTROL)
}

/// Called under the control lock. A pending child must take it before claiming OWNER.
/// Older daemons predate the owner lease and keep their existing PID checks.
pub(super) fn owns_process(paths: &StatePaths, state: &DaemonState) -> Result<bool, CliError> {
    Ok(is_pid_alive(state.pid)
        && (state.phase == DaemonPhase::Legacy || try_lock(paths, OWNER)?.is_none()))
}

pub(super) fn active_or_launching(
    paths: &StatePaths,
    state: &DaemonState,
) -> Result<bool, CliError> {
    // A newly reserved child may not have reached claim() yet. An abandoned
    // reservation must not keep a subsequently recycled PID in STARTING forever.
    let pending = state.phase == DaemonPhase::Launching
        && Duration::from_millis(now_unix_ms().saturating_sub(state.started_at_unix_ms))
            < INITIALIZATION_TIMEOUT;
    if pending {
        return Ok(is_pid_alive(state.pid));
    }
    owns_process(paths, state)
}

pub(crate) struct ManagedLaunch {
    pub(crate) state: DaemonState,
    _owner: File,
}

impl ManagedLaunch {
    pub(crate) async fn claim(paths: &StatePaths) -> Result<Self, CliError> {
        let _control = control_lock(paths).await?;
        let token =
            std::env::var(ENV_SHUTDOWN_TOKEN).map_err(|_| CliError::DaemonLaunchCancelled)?;
        let state = paths
            .read_daemon()?
            .filter(|d| {
                d.phase == DaemonPhase::Launching
                    && d.pid == std::process::id()
                    && d.shutdown_token == token
            })
            .ok_or(CliError::DaemonLaunchCancelled)?;
        let owner = try_lock(paths, OWNER)?.ok_or_else(|| CliError::DaemonLockBusy {
            path: paths.root().join(OWNER),
        })?;
        Ok(Self {
            state,
            _owner: owner,
        })
    }

    pub(crate) fn publish(
        &mut self,
        paths: &StatePaths,
        phase: DaemonPhase,
    ) -> Result<(), CliError> {
        self.state.phase = phase;
        paths.write_daemon(&self.state)
    }
}
