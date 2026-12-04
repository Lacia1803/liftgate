//! Self-upgrade command (`lg upgrade` / `liftgate upgrade`) backed by GitHub Releases.
//!
//! Security & reliability guarantees:
//! - Queries GitHub Releases REST API (`releases/latest` or `releases/tags/<tag>`) with
//!   automatic redirect fallback when unauthenticated REST API calls hit HTTP 403/429 rate limits.
//! - Strictly enforces `https://` for all non-loopback network traffic and passes any
//!   `GITHUB_TOKEN` / `GH_TOKEN` via `curl --config -` stdin so tokens never appear in `argv`.
//! - Verifies downloaded archives fail-closed against `SHA256SUMS` (and GitHub's native
//!   `sha256:` asset digest when present) before unpacking.
//! - Unpacks `.tar.gz` and `.zip` archives in pure safe Rust with strict per-file byte caps
//!   and filename-only matching (immune to `../` path traversal and symlink entries).
//! - Smoke-tests the staged binary (`--version`), gracefully stops & restarts any active
//!   managed background gateway daemon, and atomically replaces both `lg` and `liftgate`
//!   (with automatic rollback and Windows running-executable rename handling).

use std::cmp::Ordering;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tar::Archive;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, BufWriter};
use tokio::net::TcpStream;
use tokio::process::Command;
use tokio::sync::watch;
use tokio::time::timeout;
use uuid::Uuid;
use zip::ZipArchive;

use crate::cli::UpgradeArgs;
use crate::daemon;
use crate::error::{ArchiveError, CliError, TransferError, UpgradeInputError};
use crate::state::StatePaths;

const CURRENT_VERSION_RAW: &str = env!("CARGO_PKG_VERSION");
const COMPILE_TARGET: &str = env!("LIFTGATE_BUILD_TARGET");

const MAX_METADATA_BYTES: u64 = 2 * 1024 * 1024;
const MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_BINARY_EXTRACT_BYTES: u64 = 512 * 1024 * 1024;
const FETCH_METADATA_TIMEOUT: Duration = Duration::from_secs(25);
const FETCH_ARCHIVE_TIMEOUT: Duration = Duration::from_secs(600);
const BACKUP_MARKER: &str = ".old-upgrade";
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(60);
const MAX_CURL_STDERR_BYTES: usize = 64 * 1024;
const MAX_HTTP_HEADER_FILE_BYTES: u64 = 256 * 1024;

use liftgate_transfer_progress::{SpeedTracker, estimate_eta_secs};
pub use liftgate_transfer_progress::{TransferProgress, TransferStage};

pub(crate) struct DownloadProgressContext<'a> {
    pub tx: &'a watch::Sender<TransferProgress>,
    pub asset_name: String,
    pub target_version: Option<String>,
    pub known_total_bytes: Option<u64>,
}

pub(crate) fn emit_progress(tx: Option<&watch::Sender<TransferProgress>>, snap: TransferProgress) {
    if let Some(sender) = tx {
        let _ = sender.send_replace(snap);
    }
}

struct TempFileGuard {
    path: PathBuf,
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PreId {
    Numeric(u64),
    Alpha(String),
}

impl Ord for PreId {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Numeric(a), Self::Numeric(b)) => a.cmp(b),
            // Per SemVer 2.0.0 §11.4.3: numeric identifiers always have lower precedence than non-numeric.
            (Self::Numeric(_), Self::Alpha(_)) => Ordering::Less,
            (Self::Alpha(_), Self::Numeric(_)) => Ordering::Greater,
            (Self::Alpha(a), Self::Alpha(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreId {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Parsed SemVer 2.0.0 release version (`vMAJOR.MINOR.PATCH[-PRERELEASE][+BUILD]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pre: Vec<PreId>,
}

impl SemVer {
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let without_v = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
            .unwrap_or(trimmed);
        let without_build = without_v.split('+').next().unwrap_or(without_v);
        let (core, pre_raw) = match without_build.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (without_build, None),
        };
        let mut nums = core.split('.');
        let major = nums.next()?.parse::<u64>().ok()?;
        let minor = nums.next()?.parse::<u64>().ok()?;
        let patch = nums.next()?.parse::<u64>().ok()?;
        if nums.next().is_some() {
            return None;
        }
        let mut pre = Vec::new();
        if let Some(p) = pre_raw {
            if p.is_empty() {
                return None;
            }
            for part in p.split('.') {
                if part.is_empty() {
                    return None;
                }
                if part.bytes().all(|b| b.is_ascii_digit()) {
                    pre.push(PreId::Numeric(part.parse::<u64>().ok()?));
                } else {
                    pre.push(PreId::Alpha(part.to_owned()));
                }
            }
        }
        Some(Self {
            major,
            minor,
            patch,
            pre,
        })
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        match (
            self.major.cmp(&other.major),
            self.minor.cmp(&other.minor),
            self.patch.cmp(&other.patch),
        ) {
            (Ordering::Equal, Ordering::Equal, Ordering::Equal) => {
                match (self.pre.is_empty(), other.pre.is_empty()) {
                    (true, true) => Ordering::Equal,
                    // Final release has higher precedence than pre-release.
                    (true, false) => Ordering::Greater,
                    (false, true) => Ordering::Less,
                    (false, false) => self.pre.cmp(&other.pre),
                }
            }
            (Ordering::Equal, Ordering::Equal, p) => p,
            (Ordering::Equal, m, _) => m,
            (maj, _, _) => maj,
        }
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone, Debug, Deserialize)]
struct GithubReleaseResponse {
    tag_name: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

#[derive(Clone, Debug, Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    digest: Option<String>,
}

#[derive(Clone, Debug)]
struct ResolvedReleasePlan {
    repo: String,
    tag: String,
    release_title: String,
    release_url: String,
    published_at: Option<String>,
    prerelease: bool,
    notes_excerpt: Option<String>,
    target_triple: String,
    archive_name: String,
    archive_url: String,
    archive_size: Option<u64>,
    api_sha256: Option<String>,
    checksums_url: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct UpgradeOutcome {
    pub status: &'static str,
    pub current_version: String,
    pub target_version: String,
    pub tag: String,
    pub update_available: bool,
    pub upgraded: bool,
    pub target_triple: String,
    pub archive_name: String,
    pub archive_url: String,
    pub archive_size_bytes: Option<u64>,
    pub sha256: Option<String>,
    pub release_url: String,
    pub published_at: Option<String>,
    pub installed_binaries: Vec<String>,
    pub daemon_restarted: bool,
    #[serde(skip_serializing)]
    pub repo: String,
    #[serde(skip_serializing)]
    pub release_title: String,
    #[serde(skip_serializing)]
    pub prerelease: bool,
    #[serde(skip_serializing)]
    pub notes_excerpt: Option<String>,
}

struct StageDirGuard {
    path: PathBuf,
}

impl StageDirGuard {
    fn create(state_paths: &StatePaths) -> Result<Self, CliError> {
        let base = state_paths.ensure_ephemeral_dir()?;
        let path = base.join(format!(
            "upgrade-stage-{}-{}",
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

#[cfg(test)]
mod tests;

mod install;
pub use install::*;

mod release_plan;
pub use release_plan::*;

mod transfer;
pub(crate) use transfer::*;

mod loopback;
use loopback::*;

mod archive;
pub use archive::*;

mod replace;
pub use replace::*;
