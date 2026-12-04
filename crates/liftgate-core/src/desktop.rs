//! Cross-platform zero-pollution launchers for **Codex App** and **Claude Desktop**.
//!
//! # Architecture
//!
//! - **Codex App** (`Codex.app` / `OpenAI.Codex` MSIX / `codex-desktop`):
//!   - Reuses an isolated physical `CODEX_HOME` under `~/.liftgate/desktop/sessions/`
//!     containing `config.toml` (merged read-only from `~/.codex/config.toml` with
//!     `cli_auth_credentials_store = "file"`, `forced_login_method = "api"`, and inline
//!     `[model_providers.agy]` bearer routing), `agy-models.json`, and a dedicated API-key
//!     `auth.json` (`0o600`), never copying ChatGPT OAuth tokens or mutating `~/.codex`.
//!   - Launches with `--user-data-dir` scoped under `~/.liftgate/desktop/codex-app-isolated` (or a
//!     disposable session directory with `--ephemeral`) so native `%APPDATA%\Codex`,
//!     `~/Library/Application Support/Codex`, and `~/.config/Codex` remain untouched.
//!   - On Windows MSIX (`OpenAI.Codex`), invokes `conhost.exe --headless <liftgate> __desktop-msix-launch`
//!     inside `Invoke-CommandInDesktopPackage -PreventBreakaway` so `CODEX_HOME` and gateway env
//!     vars survive the out-of-process `IDesktopAppXActivator` COM boundary without console flashes.
//!   - Never alters `HOME`, `USERPROFILE`, `APPDATA`, or `LOCALAPPDATA`, keeping child developer
//!     shells (`git`, `cargo`, `ssh`, `npm`, `gh`) working identically to native terminals.
//!
//! - **Claude Desktop** (`Claude.app` / `Claude` MSIX & Squirrel / `claude-desktop`):
//!   - Uses Claude Desktop's official Third-Party Inference (`deploymentMode: "3p"`) profile
//!     library (`Claude-3p/configLibrary/<LIFTGATE_PROFILE_ID>.json`) pointed at Liftgate's
//!     `/claude-desktop` endpoint, grouping effort-suffixed models into single picker entries
//!     with native Effort/Thinking controls mapped onto canonical Claude Desktop 6.x slots.
//!   - Records an atomic rollback journal under `~/.liftgate/desktop-journals/` *before*
//!     touching any file, then monitors the GUI process lifetime (via a detached
//!     `__desktop-watch` reaper by default or synchronously under `--wait`) and surgically
//!     restores original `deploymentMode`, `_meta.json`, and newly created files on exit,
//!     preserving any `mcpServers` or preferences edited during the session.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use liftgate_executable_path::{canonicalize_clean, is_executable_file, split_expanded_path_var};
use liftgate_proxy_env::merge_endpoint_no_proxy;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::cli::{
    ClaudeDesktopArgs, CodexAppArgs, DesktopMsixLaunchArgs, DesktopWatchArgs, PLACEHOLDER_API_KEY,
    normalize_optional_api_key,
};
use crate::client::DiscoveredModel;
use crate::config_sync::{
    build_offline_codex_catalog_bytes_with_mode, merge_isolated_codex_app_config_toml,
};
use crate::daemon::{
    configure_detached_command, ensure_gateway_ready_for_provider_target, is_pid_alive,
};
use crate::error::{CliError, DesktopLaunchError};
use crate::harness::resolve_codex_command;
use crate::state::{StatePaths, now_unix_ms, user_home_dir, write_file_atomic};

/// Structured launch or session-restore outcome returned by desktop app launchers.
#[derive(Clone, Debug, Serialize)]
pub struct DesktopLaunchOutcome {
    pub kind: DesktopKind,
    pub headline: String,
    pub rows: Vec<(&'static str, String)>,
    pub restored_sessions: Option<usize>,
    pub waited_foreground: bool,
    pub watcher_fallback_warn: bool,
}

/// Discovery and running-process snapshot for a single desktop application.
#[derive(Clone, Debug, Serialize)]
pub struct DesktopAppInfo {
    pub installed: bool,
    pub display_label: Option<String>,
    pub running_pids: Vec<u32>,
}

/// Aggregated status of Codex App, Claude Desktop, and active Liftgate rollback journals.
#[derive(Clone, Debug, Serialize)]
pub struct DesktopAppsStatus {
    pub codex_app: DesktopAppInfo,
    pub claude_desktop: DesktopAppInfo,
    pub active_journals: usize,
}

/// Inspects installed paths, running PIDs, and active Liftgate session journals for desktop apps.
#[must_use]
pub fn inspect_desktop_apps(state_paths: &StatePaths) -> DesktopAppsStatus {
    let codex_bin = resolve_codex_app(None).ok();
    let claude_bin = resolve_claude_desktop(None).ok();
    let active_journals = fs::read_dir(state_paths.desktop_journals_dir())
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("json"))
                .count()
        })
        .unwrap_or(0);
    DesktopAppsStatus {
        codex_app: DesktopAppInfo {
            installed: codex_bin.is_some(),
            display_label: codex_bin.map(|b| b.display_label().to_owned()),
            running_pids: find_running_desktop_pids(DesktopKind::CodexApp, None),
        },
        claude_desktop: DesktopAppInfo {
            installed: claude_bin.is_some(),
            display_label: claude_bin.map(|b| b.display_label().to_owned()),
            running_pids: find_running_desktop_pids(DesktopKind::ClaudeDesktop, None),
        },
        active_journals,
    }
}

/// Deterministic UUID v4 reserved for Liftgate's temporary Claude Desktop 3P profile.
pub const LIFTGATE_CLAUDE_3P_PROFILE_ID: &str = "00000000-0000-4000-8000-000000878700";
/// Human-readable profile name shown in Claude Desktop while the Liftgate session is active.
pub const LIFTGATE_CLAUDE_3P_PROFILE_NAME: &str = "Liftgate (Antigravity ACP)";

use liftgate_launcher_history::DEFAULT_CODEX_PROFILE;
const CODEX_APP_ISOLATED_PROFILE_DIR: &str = "codex-app-isolated";
const LEGACY_V1_CODEX_APP_PROFILE_DIR: &str = "codex-app";
const CLAUDE_DESKTOP_CONFIG_FILENAME: &str = "claude_desktop_config.json";
const CLAUDE_CONFIG_LIBRARY_DIR: &str = "configLibrary";
const CLAUDE_META_FILENAME: &str = "_meta.json";
const MAX_DESKTOP_CONFIG_BYTES: u64 = 4 * 1024 * 1024;
const MAX_USER_DOC_COPY_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DesktopKind {
    CodexApp,
    ClaudeDesktop,
}

impl DesktopKind {
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::CodexApp => "Codex App",
            Self::ClaudeDesktop => "Claude Desktop",
        }
    }
}

/// Platform-specific launch descriptor for a discovered desktop GUI application.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DesktopAppBinary {
    Direct {
        executable: PathBuf,
        display_label: String,
    },
    #[cfg(windows)]
    WindowsMsix {
        package_family_name: String,
        app_id: String,
        executable_rel: String,
        executable_full: PathBuf,
        display_label: String,
    },
}

impl DesktopAppBinary {
    #[must_use]
    pub fn display_label(&self) -> &str {
        match self {
            Self::Direct { display_label, .. } => display_label,
            #[cfg(windows)]
            Self::WindowsMsix { display_label, .. } => display_label,
        }
    }
}

/// Resolved configuration paths for one Claude Desktop root (`Claude` + `Claude-3p`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeDesktopPathSet {
    pub normal_dir: PathBuf,
    pub threep_dir: PathBuf,
    pub normal_config_path: PathBuf,
    pub threep_config_path: PathBuf,
    pub config_library_dir: PathBuf,
    pub meta_path: PathBuf,
    pub profile_path: PathBuf,
}

impl ClaudeDesktopPathSet {
    #[must_use]
    pub fn from_dirs(normal_dir: PathBuf, threep_dir: PathBuf) -> Self {
        let config_library_dir = threep_dir.join(CLAUDE_CONFIG_LIBRARY_DIR);
        let meta_path = config_library_dir.join(CLAUDE_META_FILENAME);
        let profile_path = config_library_dir.join(format!("{LIFTGATE_CLAUDE_3P_PROFILE_ID}.json"));
        Self {
            normal_config_path: normal_dir.join(CLAUDE_DESKTOP_CONFIG_FILENAME),
            threep_config_path: threep_dir.join(CLAUDE_DESKTOP_CONFIG_FILENAME),
            normal_dir,
            threep_dir,
            config_library_dir,
            meta_path,
            profile_path,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ClaudePathSetBackup {
    paths: ClaudeDesktopPathSet,
    normal_dir_existed: bool,
    threep_dir_existed: bool,
    config_library_existed: bool,
    normal_config_existed: bool,
    prior_normal_deployment_mode: Option<Value>,
    threep_config_existed: bool,
    prior_threep_deployment_mode: Option<Value>,
    meta_existed: bool,
    prior_applied_id: Option<Value>,
    had_prior_liftgate_entry: bool,
    profile_existed: bool,
    prior_profile_bytes: Option<Vec<u8>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "session_type", rename_all = "kebab-case")]
enum DesktopSessionPayload {
    CodexApp {
        session_dir: PathBuf,
        user_data_dir: PathBuf,
        ephemeral_user_data: bool,
        #[serde(default)]
        disposable: bool,
    },
    // A distinct tag prevents older watchers from treating a persistent home as disposable.
    CodexProfile {
        session_dir: PathBuf,
        #[serde(default)]
        user_data_dir: Option<PathBuf>,
    },
    ClaudeDesktop {
        backups: Vec<ClaudePathSetBackup>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct DesktopSessionJournal {
    session_id: String,
    kind: DesktopKind,
    created_at_unix_ms: u64,
    launcher_pid: u32,
    #[serde(default)]
    watcher_pid: Option<u32>,
    #[serde(default)]
    tracked_pids: Vec<u32>,
    #[serde(default)]
    explicit_bin: Option<PathBuf>,
    payload: DesktopSessionPayload,
}

struct ForegroundJournalGuard {
    journal_path: PathBuf,
    journal: DesktopSessionJournal,
    armed: bool,
    reservation: Option<File>,
}

impl ForegroundJournalGuard {
    fn create(
        journal_path: PathBuf,
        journal: DesktopSessionJournal,
        reservation: Option<File>,
    ) -> Result<Self, CliError> {
        write_journal_file(&journal_path, &journal)?;
        Ok(Self {
            journal_path,
            journal,
            armed: true,
            reservation,
        })
    }

    fn record_processes(&mut self, pids: Vec<u32>) -> Result<(), CliError> {
        self.journal.tracked_pids = pids;
        write_journal_file(&self.journal_path, &self.journal)?;
        self.reservation.take();
        Ok(())
    }

    fn disarm(&mut self) {
        self.armed = false;
    }

    async fn finish(&mut self) -> Result<(), CliError> {
        finish_session_journal(&self.journal_path, &self.journal).await?;
        self.disarm();
        Ok(())
    }
}

impl Drop for ForegroundJournalGuard {
    fn drop(&mut self) {
        if self.armed {
            self.reservation.take();
            let _ = cleanup_session_journal(&self.journal_path, &self.journal);
        }
    }
}

/// Returns `true` when at least one `lg cxa` or `lg cd` desktop GUI session is still active.
#[must_use]
pub fn has_active_desktop_sessions(state_paths: &StatePaths) -> bool {
    let dir = state_paths.desktop_journals_dir();
    let Ok(entries) = fs::read_dir(&dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Ok(journal) = read_journal_file(&path) else {
            continue;
        };
        let watcher_alive = journal.watcher_pid.is_some_and(is_pid_alive);
        let launcher_alive = is_pid_alive(journal.launcher_pid);
        if watcher_alive || launcher_alive || is_journal_session_still_running(&journal) {
            return true;
        }
    }
    false
}

/// Replays and cleans up any orphaned desktop session journals left behind by crashed processes
/// or power loss once both the watcher and the target GUI application are no longer running.
pub fn sweep_stale_desktop_sessions(state_paths: &StatePaths) {
    let dir = state_paths.desktop_journals_dir();
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let Ok(journal) = read_journal_file(&path) else {
                continue;
            };
            let watcher_alive = journal.watcher_pid.is_some_and(is_pid_alive);
            let launcher_alive = is_pid_alive(journal.launcher_pid);
            if watcher_alive || launcher_alive {
                continue;
            }
            if is_journal_session_still_running(&journal) {
                continue;
            }
            let _ = cleanup_session_journal(&path, &journal);
        }
    }

    let legacy_codex_profile = state_paths
        .desktop_dir()
        .join(LEGACY_V1_CODEX_APP_PROFILE_DIR);
    if legacy_codex_profile.exists() && !is_electron_profile_locked(&legacy_codex_profile) {
        remove_dir_all_best_effort(&legacy_codex_profile);
    }
}

/// Retires any lingering Liftgate v0.1.8 Codex App session tied to the legacy `desktop/codex-app`
/// profile directory (which previously cached ChatGPT login cookies when `IDesktopAppXActivator`
/// dropped `CODEX_HOME`), never touching native `%APPDATA%\Codex` windows.
async fn retire_legacy_v1_codex_app_sessions(state_paths: &StatePaths) {
    let legacy_raw = state_paths
        .desktop_dir()
        .join(LEGACY_V1_CODEX_APP_PROFILE_DIR);
    let legacy_norm = normalize_match_path(&canonicalize_clean(&legacy_raw));

    if let Ok(entries) = fs::read_dir(state_paths.desktop_journals_dir()) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let Ok(journal) = read_journal_file(&path) else {
                continue;
            };
            let DesktopSessionPayload::CodexApp { user_data_dir, .. } = &journal.payload else {
                continue;
            };
            let journal_profile_norm = normalize_match_path(&canonicalize_clean(user_data_dir));
            if journal_profile_norm != legacy_norm {
                continue;
            }
            let mut pids_to_stop = journal.tracked_pids.clone();
            if let Some(watcher) = journal.watcher_pid {
                pids_to_stop.push(watcher);
            }
            terminate_specific_pids(&pids_to_stop).await;
            let _ = cleanup_session_journal(&path, &journal);
        }
    }

    if legacy_raw.exists() && !is_electron_profile_locked(&legacy_raw) {
        remove_dir_all_best_effort(&legacy_raw);
    }
}

#[cfg(test)]
mod tests;

mod launch;
pub use launch::*;

mod watch;
pub use watch::*;

mod codex_profile;
pub use codex_profile::*;

mod claude_profile;
pub use claude_profile::*;

mod journal_io;
use journal_io::*;

mod discovery;
pub use discovery::*;

mod platform_launch;
use platform_launch::*;

mod processes;
pub use processes::*;

mod storage;
pub(crate) use storage::launcher_storage;
