//! Account quota fetcher (`agy -p "/usage" --output-format json`) with bounded subprocess I/O
//! and an in-memory TTL cache so dashboard refreshes do not repeatedly spawn `agy`.

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use liftgate_types::{
    config::ProxyUrl,
    telemetry::{AccountQuotaBucket, AccountQuotaGroup, AccountQuotaSnapshot},
};
use serde::Deserialize;
use serde_json::Value;
use thiserror::Error;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::{
    job::{ProcessGroupGuard, configure_command_group},
    platform::configure_acp_child_env,
    telemetry::unix_timestamp_ms,
};

/// Default TTL for cached account quota snapshots.
pub const DEFAULT_QUOTA_CACHE_TTL: Duration = Duration::from_secs(60);

/// Overall deadline for a single `agy -p "/usage" --output-format json` invocation.
pub const DEFAULT_QUOTA_TIMEOUT: Duration = Duration::from_secs(30);

const MAX_QUOTA_STDOUT_BYTES: usize = 1024 * 1024;
const MAX_QUOTA_STDERR_BYTES: usize = 64 * 1024;

/// Failure querying Antigravity account quota via `agy`.
#[derive(Debug, Error)]
pub enum AccountQuotaError {
    #[error("account quota inspection is not supported by this backend")]
    Unsupported,

    #[error("failed to spawn `{}` for quota query", path.display())]
    Spawn {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("`agy /usage` timed out after {timeout_secs}s")]
    Timeout { timeout_secs: u64 },

    #[error("`agy /usage` exited with status {status:?}: {stderr}")]
    NonZeroExit { status: Option<i32>, stderr: String },

    #[error("`agy /usage` stdout exceeded {max_bytes} bytes")]
    OutputTooLarge { max_bytes: usize },

    #[error("failed to read `agy /usage` output")]
    Io(#[from] io::Error),

    #[error("`agy /usage` returned an error: {message}")]
    CommandError { message: String },

    #[error("`agy /usage` output did not contain quota `groups`")]
    MissingGroups,
}

#[derive(Clone, Debug)]
struct CachedQuota {
    fetched_at: Instant,
    snapshot: AccountQuotaSnapshot,
}

/// Coalescing TTL cache for `GET /api/telemetry/quota`.
pub struct AccountQuotaCache {
    ttl: Duration,
    entry: Mutex<Option<CachedQuota>>,
}

impl Default for AccountQuotaCache {
    fn default() -> Self {
        Self::new(DEFAULT_QUOTA_CACHE_TTL)
    }
}

impl AccountQuotaCache {
    /// Creates a new empty quota cache with the given `ttl`.
    #[must_use]
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            entry: Mutex::new(None),
        }
    }

    /// Returns a cached snapshot when fresh (and `!force_refresh`), otherwise queries `agy`.
    pub async fn get_or_fetch(
        &self,
        binary_path: &Path,
        session_cwd: &Path,
        agy_proxy: Option<&ProxyUrl>,
        force_refresh: bool,
    ) -> Result<AccountQuotaSnapshot, AccountQuotaError> {
        let ttl_secs = self.ttl.as_secs();
        self.get_or_fetch_with(force_refresh, || async {
            fetch_account_quota_once(binary_path, session_cwd, agy_proxy, ttl_secs).await
        })
        .await
    }

    async fn get_or_fetch_with<F, Fut>(
        &self,
        force_refresh: bool,
        fetcher: F,
    ) -> Result<AccountQuotaSnapshot, AccountQuotaError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<AccountQuotaSnapshot, AccountQuotaError>>,
    {
        let mut guard = self.entry.lock().await;
        if !force_refresh
            && let Some(cached) = guard.as_ref()
            && cached.fetched_at.elapsed() < self.ttl
        {
            let mut snap = cached.snapshot.clone();
            snap.cached = true;
            return Ok(snap);
        }

        let mut fresh = fetcher().await?;
        fresh.cached = false;
        fresh.cache_ttl_secs = self.ttl.as_secs();
        *guard = Some(CachedQuota {
            fetched_at: Instant::now(),
            snapshot: fresh.clone(),
        });
        Ok(fresh)
    }
}

/// Runs `agy -p "/usage" --output-format json` once under process-group supervision and parses
/// the returned quota groups.
pub async fn fetch_account_quota_once(
    binary_path: &Path,
    session_cwd: &Path,
    agy_proxy: Option<&ProxyUrl>,
    cache_ttl_secs: u64,
) -> Result<AccountQuotaSnapshot, AccountQuotaError> {
    let mut cmd = Command::new(binary_path);
    cmd.args(["-p", "/usage", "--output-format", "json"])
        .current_dir(session_cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("MSYS_NO_PATHCONV", "1");
    configure_command_group(&mut cmd);
    configure_acp_child_env(&mut cmd, agy_proxy);

    let mut child = cmd.spawn().map_err(|source| AccountQuotaError::Spawn {
        path: binary_path.to_path_buf(),
        source,
    })?;
    let _job_guard = ProcessGroupGuard::attach(&child).ok();

    let Some(stdout) = child.stdout.take() else {
        return Err(AccountQuotaError::Io(io::Error::other(
            "child stdout pipe unavailable",
        )));
    };
    let Some(stderr) = child.stderr.take() else {
        return Err(AccountQuotaError::Io(io::Error::other(
            "child stderr pipe unavailable",
        )));
    };

    let io_and_wait = async {
        let stdout_fut = read_bounded(stdout, MAX_QUOTA_STDOUT_BYTES);
        let stderr_fut = read_bounded(stderr, MAX_QUOTA_STDERR_BYTES);
        let (stdout_res, stderr_res) = tokio::join!(stdout_fut, stderr_fut);
        let status = child.wait().await?;
        Ok::<_, AccountQuotaError>((stdout_res?, stderr_res?, status))
    };

    let ((stdout_bytes, stdout_truncated), (stderr_bytes, _), status) =
        tokio::time::timeout(DEFAULT_QUOTA_TIMEOUT, io_and_wait)
            .await
            .map_err(|_| AccountQuotaError::Timeout {
                timeout_secs: DEFAULT_QUOTA_TIMEOUT.as_secs(),
            })??;

    if stdout_truncated {
        return Err(AccountQuotaError::OutputTooLarge {
            max_bytes: MAX_QUOTA_STDOUT_BYTES,
        });
    }

    let stdout_str = String::from_utf8_lossy(&stdout_bytes);
    if !status.success() {
        let stderr_str = String::from_utf8_lossy(&stderr_bytes).trim().to_owned();
        let detail = if stderr_str.is_empty() {
            stdout_str.trim().to_owned()
        } else {
            stderr_str
        };
        return Err(AccountQuotaError::NonZeroExit {
            status: status.code(),
            stderr: detail,
        });
    }

    parse_usage_output(&stdout_str, unix_timestamp_ms(), cache_ttl_secs)
}

async fn read_bounded<R: tokio::io::AsyncRead + Unpin>(
    reader: R,
    max_bytes: usize,
) -> io::Result<(Vec<u8>, bool)> {
    let limit = u64::try_from(max_bytes)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let mut buf = Vec::new();
    reader.take(limit).read_to_end(&mut buf).await?;
    let truncated = buf.len() > max_bytes;
    if truncated {
        buf.truncate(max_bytes);
    }
    Ok((buf, truncated))
}

#[derive(Deserialize)]
struct RawGroupsPayload {
    #[serde(default)]
    description: Option<String>,
    groups: Vec<RawQuotaGroup>,
}

#[derive(Deserialize)]
struct RawQuotaGroup {
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    buckets: Vec<RawQuotaBucket>,
}

#[derive(Deserialize)]
struct RawQuotaBucket {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    window: String,
    #[serde(default)]
    remaining_fraction: f64,
    #[serde(default)]
    reset_time: Option<String>,
}

/// Parses a single JSON object or newline-delimited JSON stream produced by
/// `agy -p "/usage" --output-format json` into an [`AccountQuotaSnapshot`].
pub fn parse_usage_output(
    raw: &str,
    fetched_at_unix_ms: u64,
    cache_ttl_secs: u64,
) -> Result<AccountQuotaSnapshot, AccountQuotaError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AccountQuotaError::MissingGroups);
    }

    if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
        if let Some(container) = find_groups_container(&parsed) {
            return decode_groups_container(container, fetched_at_unix_ms, cache_ttl_secs);
        }
        if let Some(err_msg) = extract_error_message(&parsed) {
            return Err(AccountQuotaError::CommandError { message: err_msg });
        }
    }

    let mut last_error: Option<String> = None;
    for line in trimmed.lines() {
        let line = line.trim();
        if !(line.starts_with('{') || line.starts_with('[')) {
            continue;
        }
        if let Ok(parsed) = serde_json::from_str::<Value>(line) {
            if let Some(container) = find_groups_container(&parsed) {
                return decode_groups_container(container, fetched_at_unix_ms, cache_ttl_secs);
            }
            if let Some(err_msg) = extract_error_message(&parsed) {
                last_error = Some(err_msg);
            }
        }
    }

    if let Some(message) = last_error {
        return Err(AccountQuotaError::CommandError { message });
    }
    Err(AccountQuotaError::MissingGroups)
}

fn find_groups_container(value: &Value) -> Option<&Value> {
    match value {
        Value::Object(map) => {
            if map.get("groups").is_some_and(Value::is_array) {
                return Some(value);
            }
            for child in map.values() {
                if let Some(found) = find_groups_container(child) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => items.iter().find_map(find_groups_container),
        _ => None,
    }
}

fn extract_error_message(value: &Value) -> Option<String> {
    let obj = value.as_object()?;
    let status = obj.get("status").and_then(Value::as_str)?;
    if !status.eq_ignore_ascii_case("error") {
        return None;
    }
    obj.get("error")
        .and_then(Value::as_str)
        .or_else(|| obj.get("response").and_then(Value::as_str))
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn decode_groups_container(
    container: &Value,
    fetched_at_unix_ms: u64,
    cache_ttl_secs: u64,
) -> Result<AccountQuotaSnapshot, AccountQuotaError> {
    let raw: RawGroupsPayload =
        serde_json::from_value(container.clone()).map_err(|_| AccountQuotaError::MissingGroups)?;

    let groups = raw
        .groups
        .into_iter()
        .map(|group| AccountQuotaGroup {
            name: group.name,
            description: normalize_opt_string(group.description),
            buckets: group
                .buckets
                .into_iter()
                .map(|bucket| AccountQuotaBucket {
                    id: bucket.id,
                    name: bucket.name,
                    description: normalize_opt_string(bucket.description),
                    window: bucket.window,
                    remaining_fraction: clamp_fraction(bucket.remaining_fraction),
                    reset_time: normalize_reset_time(bucket.reset_time),
                })
                .collect(),
        })
        .collect();

    Ok(AccountQuotaSnapshot {
        description: normalize_opt_string(raw.description),
        groups,
        fetched_at_unix_ms,
        cached: false,
        cache_ttl_secs,
    })
}

fn normalize_opt_string(input: Option<String>) -> Option<String> {
    input.and_then(|s| {
        let trimmed = s.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

fn clamp_fraction(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn normalize_reset_time(input: Option<String>) -> Option<String> {
    let trimmed = input?.trim().to_owned();
    if trimmed.is_empty() || trimmed.starts_with("1970-01-01") {
        return None;
    }
    Some(trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const SAMPLE_AGY_USAGE_JSON: &str = r#"{
        "conversation_id": "",
        "status": "SUCCESS",
        "command": {
            "name": "usage",
            "data": {
                "description": "Within each group, models share a weekly limit and a 5-hour limit.",
                "groups": [
                    {
                        "name": "Gemini Models",
                        "description": "Gemini 4 Neon, Gemini 4 Carbon",
                        "buckets": [
                            {
                                "id": "gemini-weekly",
                                "name": "Weekly Limit Remaining",
                                "window": "weekly",
                                "remaining_fraction": 0.95035,
                                "reset_time": "2026-12-05T20:13:10Z"
                            },
                            {
                                "id": "gemini-5h",
                                "name": "Five Hour Limit Remaining",
                                "window": "5h",
                                "remaining_fraction": 0.8014,
                                "reset_time": "2026-11-29T01:13:10Z"
                            }
                        ]
                    },
                    {
                        "name": "Claude and GPT models",
                        "buckets": [
                            {
                                "id": "3p-weekly",
                                "name": "Weekly Limit Remaining",
                                "window": "weekly",
                                "remaining_fraction": 1.2,
                                "reset_time": "1970-01-01T00:00:00Z"
                            }
                        ]
                    }
                ]
            }
        }
    }"#;

    #[test]
    fn parses_nested_agy_usage_json_and_normalizes_epoch_and_bounds() {
        let snap = parse_usage_output(SAMPLE_AGY_USAGE_JSON, 1_700_000_000_000, 60).unwrap();
        assert_eq!(snap.fetched_at_unix_ms, 1_700_000_000_000);
        assert_eq!(snap.cache_ttl_secs, 60);
        assert!(!snap.cached);
        assert_eq!(snap.groups.len(), 2);

        let gemini = &snap.groups[0];
        assert_eq!(gemini.name, "Gemini Models");
        assert_eq!(gemini.buckets.len(), 2);
        assert!((gemini.buckets[0].remaining_fraction - 0.95035).abs() < 1e-9);
        assert_eq!(
            gemini.buckets[0].reset_time.as_deref(),
            Some("2026-12-05T20:13:10Z")
        );

        let third_party = &snap.groups[1];
        assert_eq!(third_party.buckets.len(), 1);
        assert!((third_party.buckets[0].remaining_fraction - 1.0).abs() < 1e-9);
        assert_eq!(third_party.buckets[0].reset_time, None);
    }

    #[test]
    fn parses_ndjson_stream_with_leading_noise() {
        let stream = format!(
            "{{\"type\":\"init\"}}\nnot-json-line\n{}\n",
            SAMPLE_AGY_USAGE_JSON.replace('\n', " ")
        );
        let snap = parse_usage_output(&stream, 42, 60).unwrap();
        assert_eq!(snap.groups.len(), 2);
        assert_eq!(snap.groups[0].buckets[1].window, "5h");
    }

    #[test]
    fn rejects_missing_groups_and_reports_command_errors() {
        let missing = parse_usage_output(r#"{"status":"SUCCESS","response":"ok"}"#, 1, 60);
        assert!(matches!(missing, Err(AccountQuotaError::MissingGroups)));

        let failed = parse_usage_output(r#"{"status":"ERROR","error":"sign-in required"}"#, 1, 60);
        assert!(matches!(
            failed,
            Err(AccountQuotaError::CommandError { message }) if message == "sign-in required"
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn cache_reuses_fresh_entry_and_respects_ttl_and_force_refresh() {
        let cache = AccountQuotaCache::new(Duration::from_secs(60));
        let calls = AtomicUsize::new(0);

        let make_snap = |n: usize| AccountQuotaSnapshot {
            description: None,
            groups: vec![AccountQuotaGroup {
                name: format!("Group {n}"),
                description: None,
                buckets: Vec::new(),
            }],
            fetched_at_unix_ms: n as u64,
            cached: false,
            cache_ttl_secs: 60,
        };

        let first = cache
            .get_or_fetch_with(false, || async {
                let n = calls.fetch_add(1, Ordering::Relaxed) + 1;
                Ok(make_snap(n))
            })
            .await
            .unwrap();
        assert!(!first.cached);
        assert_eq!(first.fetched_at_unix_ms, 1);
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        // Within TTL -> returns cached snapshot without invoking fetcher.
        tokio::time::advance(Duration::from_secs(30)).await;
        let second = cache
            .get_or_fetch_with(false, || async {
                let n = calls.fetch_add(1, Ordering::Relaxed) + 1;
                Ok(make_snap(n))
            })
            .await
            .unwrap();
        assert!(second.cached);
        assert_eq!(second.fetched_at_unix_ms, 1);
        assert_eq!(calls.load(Ordering::Relaxed), 1);

        // Forced refresh bypasses TTL.
        let third = cache
            .get_or_fetch_with(true, || async {
                let n = calls.fetch_add(1, Ordering::Relaxed) + 1;
                Ok(make_snap(n))
            })
            .await
            .unwrap();
        assert!(!third.cached);
        assert_eq!(third.fetched_at_unix_ms, 2);
        assert_eq!(calls.load(Ordering::Relaxed), 2);

        // After TTL expires -> refetches automatically.
        tokio::time::advance(Duration::from_secs(61)).await;
        let fourth = cache
            .get_or_fetch_with(false, || async {
                let n = calls.fetch_add(1, Ordering::Relaxed) + 1;
                Ok(make_snap(n))
            })
            .await
            .unwrap();
        assert!(!fourth.cached);
        assert_eq!(fourth.fetched_at_unix_ms, 3);
        assert_eq!(calls.load(Ordering::Relaxed), 3);
    }
}
