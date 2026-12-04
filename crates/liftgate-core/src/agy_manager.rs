//! Antigravity CLI (`agy`) lifecycle, proxy injection, login delegation, cross-platform
//! installer, and background idle auto-updater.
//!
//! Legitimacy & security invariants:
//! - Uses ONLY official public Antigravity installer manifests (`install.sh` / `install.ps1`)
//!   and documented `agy` CLI subcommands (`agy --version`, `agy models`, `agy acp --login`,
//!   `agy install`, `agy mcp`, `agy plugin`, etc.).
//! - Never inspects internal credential stores or reverse-engineers closed binaries.
//! - Enforces SHA-512 verification fail-closed before staging or swapping any `agy` binary.
//! - Default proxy policy is strictly direct (`None`); configured proxies are forcibly injected
//!   exclusively into `agy` child processes and `agy` manifest/payload downloads.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use flate2::read::GzDecoder;
use liftgate_executable_path::{canonicalize_clean, split_expanded_path_var};
use liftgate_proxy_env::{OUTBOUND_PROXY_ENV_KEYS, merge_loopback_no_proxy};
use liftgate_server::{
    acp_client::{BinarySwapGuard, LiveAcpClient},
    platform::{CLIENT_ENV_VARS_TO_STRIP, configure_acp_child_env, detect_system_proxy_url},
    session_pool::SessionPool,
    telemetry::TelemetryHub,
};
use liftgate_types::config::{ProxyUrl, is_proxy_disable_keyword};
use liftgate_types::error::format_error_chain;
use liftgate_types::telemetry::GatewayTelemetrySnapshot;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha512};
use tar::Archive;
use thiserror::Error;
use tokio::io::AsyncReadExt as _;
use tokio::process::Command;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::timeout;
use uuid::Uuid;

use crate::cli::{
    AgyAutoUpdateArgs, AgyInstallArgs, AgyLoginArgs, AgyStatusArgs, AgyUpdateArgs,
    AutoUpdateToggle, ProxyArgs, RestartArgs,
};
use crate::client::GatewayClient;
use crate::daemon;
use crate::error::{ArchiveError, CliError};
use crate::state::{
    StatePaths, now_unix_ms, resolve_effective_agy_bin, resolve_effective_agy_proxy, user_home_dir,
};
use crate::terminal::{TerminalLaunchSpec, spawn_in_system_terminal};
use crate::upgrade::{
    DownloadProgressContext, SemVer, TransferProgress, TransferStage,
    download_url_with_policy_and_progress, emit_progress, fetch_bytes_with_policy,
};

pub const DEFAULT_AGY_MANIFEST_BASE_URL: &str =
    "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app";

const MAX_MANIFEST_BYTES: u64 = 256 * 1024;
const MAX_PAYLOAD_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_EXTRACTED_BINARY_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_CLI_CAPTURE_BYTES: usize = 128 * 1024;
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(15);
const PAYLOAD_TIMEOUT: Duration = Duration::from_secs(600);
const AGY_BACKUP_SUFFIX: &str = ".old-agy";

const DEFAULT_AUTO_UPDATE_INITIAL_DELAY_SECS: u64 = 45;
const DEFAULT_AUTO_UPDATE_CHECK_INTERVAL_SECS: u64 = 30 * 60;
const DEFAULT_AUTO_UPDATE_DEFER_RETRY_SECS: u64 = 60;
const DEFAULT_IDLE_QUIET_EMPTY_POOL_MS: u64 = 15_000;
const DEFAULT_IDLE_QUIET_WARM_POOL_MS: u64 = 5 * 60 * 1_000;

/// Official Antigravity CLI per-platform release manifest.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AgyManifest {
    pub version: String,
    pub url: String,
    pub sha512: String,
}

/// Authentication & reachability state of `agy` determined via official CLI/gateway probes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AgyAuthStatus {
    SignedIn {
        model_count: usize,
        source: &'static str,
    },
    NotSignedIn {
        detail: String,
    },
    NetworkError {
        detail: String,
    },
    NotInstalled,
    Skipped,
}

impl AgyAuthStatus {
    #[must_use]
    pub const fn status_slug(&self) -> &'static str {
        match self {
            Self::SignedIn { .. } => "signed_in",
            Self::NotSignedIn { .. } => "not_signed_in",
            Self::NetworkError { .. } => "network_error",
            Self::NotInstalled => "not_installed",
            Self::Skipped => "skipped",
        }
    }

    #[must_use]
    pub const fn is_signed_in(&self) -> bool {
        matches!(self, Self::SignedIn { .. })
    }
}

struct StageDirGuard {
    path: PathBuf,
}

impl StageDirGuard {
    fn create(state_paths: &StatePaths, prefix: &str) -> Result<Self, CliError> {
        let base = state_paths.ensure_ephemeral_dir()?;
        let path = base.join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&path).map_err(|source| CliError::StateIo {
            path: path.clone(),
            source,
        })?;
        Ok(Self { path })
    }
}

impl Drop for StageDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Best-effort startup sweep removing stale `.old-agy` backup binaries left by previous updates.
pub fn sweep_stale_agy_backups(state_paths: &StatePaths) {
    if let Ok(dir) = default_agy_install_dir() {
        sweep_agy_backups_in_dir(&dir);
    }
    if let Ok(settings) = state_paths.read_settings()
        && let Some(bin) = settings.agy_bin
        && let Some(parent) = bin.parent()
    {
        sweep_agy_backups_in_dir(parent);
    }
}

pub(crate) fn sweep_agy_backups_in_dir(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| name.ends_with(AGY_BACKUP_SUFFIX))
        {
            let _ = fs::remove_file(&path);
        }
    }
}

/// Maps the current OS and CPU architecture to Google's official Antigravity manifest slug.
pub fn detect_agy_platform_slug() -> Result<&'static str, CliError> {
    detect_agy_platform_for(
        std::env::consts::OS,
        std::env::consts::ARCH,
        is_linux_musl_host(),
    )
}

fn detect_agy_platform_for(
    os: &str,
    arch: &str,
    linux_musl: bool,
) -> Result<&'static str, CliError> {
    match (os, arch) {
        ("windows", "x86_64") => Ok("windows_amd64"),
        ("windows", "aarch64") => Ok("windows_arm64"),
        ("macos", "x86_64") => Ok("darwin_amd64"),
        ("macos", "aarch64") => Ok("darwin_arm64"),
        ("android", "aarch64") => Ok("android_arm64"),
        ("android", "x86_64") => Ok("android_amd64"),
        ("linux", "x86_64") => Ok(if linux_musl {
            "linux_amd64_musl"
        } else {
            "linux_amd64"
        }),
        ("linux", "aarch64") => Ok(if linux_musl {
            "linux_arm64_musl"
        } else {
            "linux_arm64"
        }),
        _ => Err(CliError::AgyPlatformUnsupported {
            os: os.to_owned(),
            arch: arch.to_owned(),
        }),
    }
}

fn is_linux_musl_host() -> bool {
    #[cfg(target_os = "linux")]
    {
        Path::new("/lib/libc.musl-x86_64.so.1").exists()
            || Path::new("/lib/libc.musl-aarch64.so.1").exists()
            || Path::new("/etc/alpine-release").exists()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Returns the default per-OS installation directory matching official `install.ps1` / `install.sh`.
pub fn default_agy_install_dir() -> Result<PathBuf, CliError> {
    #[cfg(windows)]
    {
        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA").filter(|s| !s.is_empty()) {
            return Ok(PathBuf::from(local_app_data).join("agy").join("bin"));
        }
    }
    Ok(user_home_dir()?.join(".local").join("bin"))
}

const fn agy_binary_filename() -> &'static str {
    if cfg!(windows) { "agy.exe" } else { "agy" }
}

fn suppress_windows_console(cmd: &mut Command) {
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

#[cfg(test)]
mod tests;

mod probe;
pub use probe::*;

mod distribution;
pub use distribution::*;

mod proxy;
pub use proxy::*;

mod install;
pub use install::*;

mod launcher;
pub use launcher::*;

mod idle_update;
pub use idle_update::*;
