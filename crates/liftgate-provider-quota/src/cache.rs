//! Single-flight TTL cache so dashboard polls never spawn one CLI per viewer.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use liftgate_types::quota::{QuotaFailure, QuotaFailureKind, QuotaSnapshot};
use tokio::time::Instant;

use crate::{
    error::QuotaError,
    probe::{QuotaProbe, QuotaSource, read_quota},
};

const DEFAULT_TTL: Duration = Duration::from_secs(60);
const DEFAULT_ERROR_TTL: Duration = Duration::from_secs(15);
const DEFAULT_MIN_REFRESH: Duration = Duration::from_secs(5);
const _: () = assert!(
    DEFAULT_MIN_REFRESH.as_secs() < DEFAULT_ERROR_TTL.as_secs()
        && DEFAULT_ERROR_TTL.as_secs() <= DEFAULT_TTL.as_secs(),
    "forced refreshes must be throttled below the shortest TTL, and a transient failure must not outlive a good answer"
);

/// How long answers stay fresh.
#[derive(Clone, Copy, Debug)]
pub struct QuotaCacheConfig {
    /// Good answers and lasting failures (not installed, signed out, unsupported).
    pub ttl: Duration,
    /// Transient failures (timeouts, upstream errors) are retried sooner.
    pub error_ttl: Duration,
    /// A forced refresh still reuses an answer younger than this, so repeated clicks (or a
    /// page hammering `?refresh=1`) cannot spawn a CLI per request.
    pub min_refresh: Duration,
}

impl Default for QuotaCacheConfig {
    fn default() -> Self {
        Self {
            ttl: DEFAULT_TTL,
            error_ttl: DEFAULT_ERROR_TTL,
            min_refresh: DEFAULT_MIN_REFRESH,
        }
    }
}

/// True when a failure should be retried sooner than a good answer is refreshed.
const fn is_transient(kind: QuotaFailureKind) -> bool {
    match kind {
        QuotaFailureKind::Timeout | QuotaFailureKind::Upstream | QuotaFailureKind::Unknown => true,
        QuotaFailureKind::NotInstalled
        | QuotaFailureKind::SignedOut
        | QuotaFailureKind::Unsupported
        | QuotaFailureKind::Malformed => false,
    }
}

/// One provider's quota answer.
#[derive(Clone, Debug)]
pub struct QuotaReading {
    pub outcome: Result<QuotaSnapshot, QuotaFailure>,
    pub fetched_at_unix_ms: u64,
    /// Served from the cache rather than read for this request.
    pub cached: bool,
}

struct Entry {
    /// Hash of the driver and probe that produced the answer; a changed profile misses.
    fingerprint: u64,
    fetched_at: Instant,
    reading: QuotaReading,
}

type Slot = Arc<tokio::sync::Mutex<Option<Entry>>>;

/// Per-provider cache; concurrent readers of one provider share a single in-flight read.
#[derive(Default)]
pub struct QuotaCache {
    config: QuotaCacheConfig,
    slots: Mutex<HashMap<String, Slot>>,
}

impl QuotaCache {
    #[must_use]
    pub fn new(config: QuotaCacheConfig) -> Self {
        Self {
            config,
            slots: Mutex::new(HashMap::new()),
        }
    }

    fn slot(&self, provider_id: &str) -> Slot {
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(slot) = slots.get(provider_id) {
            return Arc::clone(slot);
        }
        let slot = Slot::default();
        slots.insert(provider_id.to_owned(), Arc::clone(&slot));
        slot
    }

    /// Drops entries of providers `keep` rejects (removed from `providers.json`).
    pub fn retain(&self, keep: impl Fn(&str) -> bool) {
        self.slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|provider_id, _| keep(provider_id));
    }

    /// Reads `provider_id`'s quota through `source`, serving a fresh cached answer while the
    /// source and probe are unchanged. `force` skips the TTL (down to `min_refresh`), and a
    /// read that finished while this caller waited for the slot is reused, not repeated.
    pub async fn read<S: QuotaSource + Hash + Sync>(
        &self,
        provider_id: &str,
        source: &S,
        probe: &QuotaProbe,
        force: bool,
    ) -> QuotaReading {
        let fingerprint = fingerprint(source, probe);
        self.read_with(provider_id, fingerprint, force, || {
            read_quota(source, probe)
        })
        .await
    }

    async fn read_with<F, Fut>(
        &self,
        provider_id: &str,
        fingerprint: u64,
        force: bool,
        fetch: F,
    ) -> QuotaReading
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<QuotaSnapshot, QuotaError>>,
    {
        let requested_at = Instant::now();
        let slot = self.slot(provider_id);
        let mut entry = slot.lock().await;
        if let Some(existing) = entry.as_ref().filter(|e| e.fingerprint == fingerprint) {
            let ttl = match &existing.reading.outcome {
                Err(failure) if is_transient(failure.kind) => self.config.error_ttl,
                Ok(_) | Err(_) => self.config.ttl,
            };
            let just_read = existing.fetched_at >= requested_at;
            let age = existing.fetched_at.elapsed();
            let fresh = if force {
                age < self.config.min_refresh
            } else {
                age < ttl
            };
            if just_read || fresh {
                return QuotaReading {
                    cached: !just_read,
                    ..existing.reading.clone()
                };
            }
        }

        let outcome = fetch().await.map_err(|err| {
            tracing::warn!(provider = provider_id, error = ?err, "provider quota read failed");
            err.to_failure()
        });
        let reading = QuotaReading {
            outcome,
            fetched_at_unix_ms: unix_now_ms(),
            cached: false,
        };
        *entry = Some(Entry {
            fingerprint,
            fetched_at: Instant::now(),
            reading: reading.clone(),
        });
        reading
    }
}

fn fingerprint<S: Hash>(source: &S, probe: &QuotaProbe) -> u64 {
    let mut hasher = DefaultHasher::new();
    source.hash(&mut hasher);
    probe.hash(&mut hasher);
    hasher.finish()
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn snapshot(n: usize) -> QuotaSnapshot {
        QuotaSnapshot {
            plan: Some(n.to_string()),
            ..QuotaSnapshot::default()
        }
    }

    fn plan(reading: &QuotaReading) -> Option<&str> {
        reading
            .outcome
            .as_ref()
            .ok()
            .and_then(|s| s.plan.as_deref())
    }

    #[tokio::test(start_paused = true)]
    async fn ttl_force_fingerprint_and_error_ttls() {
        let cache = QuotaCache::default();
        let calls = AtomicUsize::new(0);
        let fetch = || async {
            let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(snapshot(n))
        };

        assert!(!cache.read_with("agy", 1, false, fetch).await.cached);
        tokio::time::advance(Duration::from_secs(30)).await;
        let second = cache.read_with("agy", 1, false, fetch).await;
        assert!(second.cached);
        assert_eq!(plan(&second), Some("1"));

        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(
            plan(&cache.read_with("agy", 1, true, fetch).await),
            Some("2")
        );
        // Forced refreshes are throttled to one read per `min_refresh`.
        tokio::time::advance(Duration::from_secs(1)).await;
        let throttled = cache.read_with("agy", 1, true, fetch).await;
        assert!(throttled.cached);
        assert_eq!(plan(&throttled), Some("2"));
        // A reconfigured provider (new fingerprint) is read again right away.
        assert_eq!(
            plan(&cache.read_with("agy", 2, false, fetch).await),
            Some("3")
        );
        tokio::time::advance(Duration::from_secs(61)).await;
        assert_eq!(
            plan(&cache.read_with("agy", 2, false, fetch).await),
            Some("4")
        );

        // Transient failures expire after `error_ttl`.
        let timeout = || async {
            Err(QuotaError::Timeout {
                after: Duration::from_secs(1),
            })
        };
        assert!(
            cache
                .read_with("codex", 1, false, timeout)
                .await
                .outcome
                .is_err()
        );
        tokio::time::advance(Duration::from_secs(10)).await;
        assert!(cache.read_with("codex", 1, false, fetch).await.cached);
        tokio::time::advance(Duration::from_secs(6)).await;
        assert!(
            cache
                .read_with("codex", 1, false, fetch)
                .await
                .outcome
                .is_ok()
        );

        // Lasting failures keep the full TTL.
        let signed_out = || async { Err(QuotaError::SignedOut) };
        assert!(
            cache
                .read_with("grok", 1, false, signed_out)
                .await
                .outcome
                .is_err()
        );
        tokio::time::advance(Duration::from_secs(30)).await;
        assert!(
            cache
                .read_with("grok", 1, false, fetch)
                .await
                .outcome
                .is_err()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_forced_reads_share_one_fetch() {
        let cache = Arc::new(QuotaCache::default());
        let calls = Arc::new(AtomicUsize::new(0));
        let mut readers = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let (cache, calls) = (Arc::clone(&cache), Arc::clone(&calls));
            readers.spawn(async move {
                cache
                    .read_with("grok", 7, true, || async {
                        calls.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        Ok(snapshot(0))
                    })
                    .await
            });
        }
        while let Some(done) = readers.join_next().await {
            assert!(done.unwrap().outcome.is_ok());
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn retain_drops_removed_providers() {
        let cache = QuotaCache::default();
        drop(cache.slot("a"));
        drop(cache.slot("b"));
        cache.retain(|k| k == "a");
        assert_eq!(cache.slots.lock().unwrap().len(), 1);
    }
}
