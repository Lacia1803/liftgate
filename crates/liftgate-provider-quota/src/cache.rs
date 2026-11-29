//! Single-flight TTL cache so dashboard polls never spawn one CLI per viewer.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use liftgate_types::quota::{QuotaFailure, QuotaFailureKind, QuotaSnapshot};
use tokio::sync::{Semaphore, watch};
use tokio::time::Instant;
use tokio_util::sync::{CancellationToken, DropGuard};
use tokio_util::task::TaskTracker;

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

/// True when a failure should be retried sooner than a good answer is refreshed, and does not
/// invalidate the last good answer.
const fn is_transient(kind: QuotaFailureKind) -> bool {
    match kind {
        QuotaFailureKind::Timeout | QuotaFailureKind::Upstream | QuotaFailureKind::Unknown => true,
        QuotaFailureKind::NotInstalled
        | QuotaFailureKind::SignedOut
        | QuotaFailureKind::Unsupported
        | QuotaFailureKind::Malformed => false,
    }
}

/// A probe's last good answer.
#[derive(Clone, Debug)]
pub struct LastGood {
    pub snapshot: QuotaSnapshot,
    pub fetched_at_unix_ms: u64,
}

/// A failed read.
#[derive(Clone, Debug)]
pub struct QuotaFailed {
    pub failure: QuotaFailure,
    /// After a passing failure (timeout, upstream error), the last good answer of the same
    /// probe, so a hiccup does not blank what is known. Never another probe's answer, and
    /// never after a lasting failure (signed out, not installed, unsupported, malformed).
    pub last_good: Option<LastGood>,
}

/// One provider's quota answer.
#[derive(Clone, Debug)]
pub struct QuotaReading {
    pub outcome: Result<QuotaSnapshot, QuotaFailed>,
    /// When `outcome` was read.
    pub fetched_at_unix_ms: u64,
    /// Served from the cache rather than read for this request.
    pub cached: bool,
}

struct Entry {
    /// Hash of the source and probe that produced the answer; a changed profile misses.
    fingerprint: u64,
    fetched_at: Instant,
    reading: QuotaReading,
}

impl Entry {
    fn last_good(&self) -> Option<LastGood> {
        match &self.reading.outcome {
            Ok(snapshot) => Some(LastGood {
                snapshot: snapshot.clone(),
                fetched_at_unix_ms: self.reading.fetched_at_unix_ms,
            }),
            Err(failed) => failed.last_good.clone(),
        }
    }
}

/// A read in progress, shared by every caller that asks for the same fingerprint meanwhile.
struct Inflight {
    id: u64,
    fingerprint: u64,
    done: watch::Receiver<Option<QuotaReading>>,
}

struct Slot {
    entry: Option<Entry>,
    /// The newest read; an older one, for a profile since changed, still runs for its callers.
    inflight: Option<Inflight>,
    /// One CLI per provider: a read holds it from before its CLI starts until after the CLI
    /// was killed, so a read for a changed profile queues behind the running one.
    permit: Arc<Semaphore>,
}

impl Default for Slot {
    fn default() -> Self {
        Self {
            entry: None,
            inflight: None,
            permit: Arc::new(Semaphore::new(1)),
        }
    }
}

/// Per-provider slots. A plain mutex: it is never held across an `.await`.
type Slots = Arc<Mutex<HashMap<String, Slot>>>;

fn lock(slots: &Slots) -> MutexGuard<'_, HashMap<String, Slot>> {
    slots.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Per-provider cache; concurrent readers of one provider share a single read.
///
/// Reads run on the cache's own tasks rather than the caller's, so a caller that goes away (a
/// closed tab, a dropped request) neither kills the CLI halfway nor lets the next caller start a
/// second one. Every read answers the callers that asked for its probe, and a provider never
/// runs two CLIs at once: a read for a changed profile waits for the running one (bounded by its
/// deadline). Dropping the cache stops every read.
pub struct QuotaCache {
    config: QuotaCacheConfig,
    slots: Slots,
    next_read: AtomicU64,
    reads: TaskTracker,
    stop: CancellationToken,
    _stop_on_drop: DropGuard,
}

impl Default for QuotaCache {
    fn default() -> Self {
        Self::new(QuotaCacheConfig::default())
    }
}

impl QuotaCache {
    #[must_use]
    pub fn new(config: QuotaCacheConfig) -> Self {
        let stop = CancellationToken::new();
        Self {
            config,
            slots: Slots::default(),
            next_read: AtomicU64::new(0),
            reads: TaskTracker::new(),
            _stop_on_drop: stop.clone().drop_guard(),
            stop,
        }
    }

    /// Drops entries of providers `keep` rejects (removed from `providers.json`). A provider
    /// with a read still running or queued keeps its slot (and with it the permit) until the
    /// read is over, so one removed and added back still never runs two CLIs.
    pub fn retain(&self, keep: impl Fn(&str) -> bool) {
        // Every read task holds a clone of its slot's permit until it ends.
        lock(&self.slots)
            .retain(|provider_id, slot| keep(provider_id) || Arc::strong_count(&slot.permit) > 1);
    }

    /// Reads `provider_id`'s quota through `source`, serving a fresh cached answer while the
    /// source and probe are unchanged. `force` skips the TTL (down to `min_refresh`); a caller
    /// arriving while a read of the same probe runs joins it instead of starting another.
    pub async fn read<S>(
        &self,
        provider_id: &str,
        source: S,
        probe: QuotaProbe,
        force: bool,
    ) -> QuotaReading
    where
        S: QuotaSource + Hash + Send + Sync + 'static,
    {
        let fingerprint = fingerprint(&source, &probe);
        self.read_with(provider_id, fingerprint, force, move || async move {
            read_quota(&source, &probe).await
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
        Fut: Future<Output = Result<QuotaSnapshot, QuotaError>> + Send + 'static,
    {
        let mut done = {
            let mut slots = lock(&self.slots);
            let slot = slots.entry(provider_id.to_owned()).or_default();
            if let Some(reading) = self.fresh(slot, fingerprint, force) {
                return reading;
            }
            match &slot.inflight {
                Some(inflight) if inflight.fingerprint == fingerprint => inflight.done.clone(),
                Some(_) | None => self.start(slot, provider_id, fingerprint, fetch()),
            }
        };
        // Cancel-safe: a caller dropped here leaves the read running for the next one.
        let finished = done
            .wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|value| (*value).clone());
        // Only a dropped cache (gateway shutdown) ends a read without an answer.
        finished.unwrap_or_else(|| QuotaReading {
            outcome: Err(QuotaFailed {
                failure: QuotaError::Stopped.to_failure(),
                last_good: None,
            }),
            fetched_at_unix_ms: unix_now_ms(),
            cached: false,
        })
    }

    fn fresh(&self, slot: &Slot, fingerprint: u64, force: bool) -> Option<QuotaReading> {
        let entry = slot
            .entry
            .as_ref()
            .filter(|e| e.fingerprint == fingerprint)?;
        let max_age = if force {
            self.config.min_refresh
        } else {
            match &entry.reading.outcome {
                Err(failed) if is_transient(failed.failure.kind) => self.config.error_ttl,
                Ok(_) | Err(_) => self.config.ttl,
            }
        };
        (entry.fetched_at.elapsed() < max_age).then(|| QuotaReading {
            cached: true,
            ..entry.reading.clone()
        })
    }

    /// Starts a read on the cache's own task and marks it as the provider's newest.
    fn start<Fut>(
        &self,
        slot: &mut Slot,
        provider_id: &str,
        fingerprint: u64,
        fetch: Fut,
    ) -> watch::Receiver<Option<QuotaReading>>
    where
        Fut: Future<Output = Result<QuotaSnapshot, QuotaError>> + Send + 'static,
    {
        let id = self.next_read.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = watch::channel(None);
        slot.inflight = Some(Inflight {
            id,
            fingerprint,
            done: rx.clone(),
        });
        let permit = Arc::clone(&slot.permit);
        let finish = Finish {
            slots: Arc::clone(&self.slots),
            provider_id: provider_id.to_owned(),
            id,
            fingerprint,
        };
        let stop = self.stop.clone();
        self.reads.spawn(async move {
            // Released when this task ends, after `fetch` (and with it the CLI's process
            // group) was dropped. The cache is gone (gateway shutdown) when `stop` fires:
            // dropping `fetch` kills the CLI, and `finish` clears the slot.
            let _permit = tokio::select! {
                biased;
                () = stop.cancelled() => return,
                permit = permit.acquire_owned() => match permit {
                    Ok(permit) => permit,
                    Err(_closed) => return,
                },
            };
            let outcome = tokio::select! {
                biased;
                () = stop.cancelled() => return,
                outcome = fetch => outcome,
            };
            let outcome = outcome.map_err(|err| {
                let failure = err.to_failure();
                tracing::warn!(
                    provider = %finish.provider_id,
                    kind = ?failure.kind,
                    error = ?err,
                    "provider quota read failed"
                );
                failure
            });
            // Stored before callers wake, so one that refreshes right away finds it.
            tx.send_replace(Some(finish.store(outcome)));
        });
        rx
    }
}

/// Owned by a read task: stores its answer, and clears the in-flight mark however the task
/// ends (finished, cancelled or panicked), so a dead read never blocks its provider.
struct Finish {
    slots: Slots,
    provider_id: String,
    id: u64,
    fingerprint: u64,
}

impl Finish {
    /// Builds the reading for this read's callers (a passing failure keeps the probe's last good
    /// answer) and stores it unless a read for a changed profile has started since.
    fn store(&self, outcome: Result<QuotaSnapshot, QuotaFailure>) -> QuotaReading {
        let mut slots = lock(&self.slots);
        let slot = slots.get_mut(&self.provider_id);
        let outcome = outcome.map_err(|failure| QuotaFailed {
            last_good: is_transient(failure.kind)
                .then(|| {
                    slot.as_ref()
                        .and_then(|slot| slot.entry.as_ref())
                        .filter(|entry| entry.fingerprint == self.fingerprint)
                        .and_then(Entry::last_good)
                })
                .flatten(),
            failure,
        });
        let reading = QuotaReading {
            outcome,
            fetched_at_unix_ms: unix_now_ms(),
            cached: false,
        };
        if let Some(slot) = slot
            && slot.inflight.as_ref().is_some_and(|f| f.id == self.id)
        {
            slot.inflight = None;
            slot.entry = Some(Entry {
                fingerprint: self.fingerprint,
                fetched_at: Instant::now(),
                reading: reading.clone(),
            });
        }
        reading
    }
}

impl Drop for Finish {
    fn drop(&mut self) {
        let mut slots = lock(&self.slots);
        if let Some(slot) = slots.get_mut(&self.provider_id)
            && slot.inflight.as_ref().is_some_and(|f| f.id == self.id)
        {
            slot.inflight = None;
        }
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
    use std::sync::atomic::{AtomicBool, AtomicUsize};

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

    /// A fetch that counts its calls, optionally taking `delay` to answer.
    fn counting(
        calls: &Arc<AtomicUsize>,
        delay: Duration,
    ) -> impl FnOnce() -> std::pin::Pin<
        Box<dyn Future<Output = Result<QuotaSnapshot, QuotaError>> + Send>,
    > + use<> {
        let calls = Arc::clone(calls);
        move || {
            Box::pin(async move {
                let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                tokio::time::sleep(delay).await;
                Ok(snapshot(n))
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn ttl_force_fingerprint_and_error_ttls() {
        let cache = QuotaCache::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let fetch = || counting(&calls, Duration::ZERO);

        assert!(!cache.read_with("agy", 1, false, fetch()).await.cached);
        tokio::time::advance(Duration::from_secs(30)).await;
        let second = cache.read_with("agy", 1, false, fetch()).await;
        assert!(second.cached);
        assert_eq!(plan(&second), Some("1"));

        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(
            plan(&cache.read_with("agy", 1, true, fetch()).await),
            Some("2")
        );
        // Forced refreshes are throttled to one read per `min_refresh`.
        tokio::time::advance(Duration::from_secs(1)).await;
        let throttled = cache.read_with("agy", 1, true, fetch()).await;
        assert!(throttled.cached);
        assert_eq!(plan(&throttled), Some("2"));
        // A reconfigured provider (new fingerprint) is read again right away.
        assert_eq!(
            plan(&cache.read_with("agy", 2, false, fetch()).await),
            Some("3")
        );
        tokio::time::advance(Duration::from_secs(61)).await;
        assert_eq!(
            plan(&cache.read_with("agy", 2, false, fetch()).await),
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
        assert!(cache.read_with("codex", 1, false, fetch()).await.cached);
        tokio::time::advance(Duration::from_secs(6)).await;
        assert!(
            cache
                .read_with("codex", 1, false, fetch())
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
                .read_with("grok", 1, false, fetch())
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
            let cache = Arc::clone(&cache);
            let fetch = counting(&calls, Duration::from_secs(1));
            readers.spawn(async move { cache.read_with("grok", 7, true, fetch).await });
        }
        while let Some(done) = readers.join_next().await {
            assert!(done.unwrap().outcome.is_ok());
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_caller_neither_kills_nor_repeats_the_read() {
        let cache = Arc::new(QuotaCache::default());
        let calls = Arc::new(AtomicUsize::new(0));
        let first = {
            let (cache, fetch) = (
                Arc::clone(&cache),
                counting(&calls, Duration::from_secs(10)),
            );
            tokio::spawn(async move { cache.read_with("agy", 1, true, fetch).await })
        };
        tokio::time::sleep(Duration::from_secs(1)).await;
        first.abort();
        assert!(first.await.is_err_and(|e| e.is_cancelled()));

        // A forced read right after joins the running read instead of spawning another CLI.
        let joined = cache
            .read_with("agy", 1, true, counting(&calls, Duration::ZERO))
            .await;
        assert_eq!(plan(&joined), Some("1"));
        assert!(!joined.cached);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // Its answer is cached for the next caller too.
        let next = cache
            .read_with("agy", 1, false, counting(&calls, Duration::ZERO))
            .await;
        assert!(next.cached);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    /// Sets its flag when dropped, i.e. when the read holding it is cancelled.
    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_the_cache_stops_running_reads() {
        let cache = QuotaCache::default();
        let dropped = Arc::new(AtomicBool::new(false));
        let flag = DropFlag(Arc::clone(&dropped));
        let reader = cache.read_with("agy", 1, false, move || async move {
            let _flag = flag;
            std::future::pending::<Result<QuotaSnapshot, QuotaError>>().await
        });
        // Start the read, then give up on it and drop the cache.
        assert!(
            tokio::time::timeout(Duration::from_secs(1), reader)
                .await
                .is_err()
        );
        let reads = cache.reads.clone();
        drop(cache);
        reads.close();
        reads.wait().await;
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[test]
    fn retain_drops_removed_providers() {
        let cache = QuotaCache::default();
        for id in ["a", "b"] {
            lock(&cache.slots).insert(id.to_owned(), Slot::default());
        }
        cache.retain(|k| k == "a");
        assert_eq!(lock(&cache.slots).len(), 1);
    }

    /// Counts reads running at once and remembers the most ever seen.
    #[derive(Default)]
    struct Concurrency {
        now: AtomicUsize,
        max: AtomicUsize,
    }

    /// A running read; leaving (finished or dropped) counts it out.
    struct Running(Arc<Concurrency>);

    impl Running {
        fn enter(seen: &Arc<Concurrency>) -> Self {
            let now = seen.now.fetch_add(1, Ordering::SeqCst) + 1;
            seen.max.fetch_max(now, Ordering::SeqCst);
            Self(Arc::clone(seen))
        }
    }

    impl Drop for Running {
        fn drop(&mut self) {
            self.0.now.fetch_sub(1, Ordering::SeqCst);
        }
    }

    type BoxedFetch =
        std::pin::Pin<Box<dyn Future<Output = Result<QuotaSnapshot, QuotaError>> + Send>>;

    /// A read that answers `snapshot(n)` after `delay`, counted in `seen` while it runs.
    fn tracked(
        seen: &Arc<Concurrency>,
        n: usize,
        delay: Duration,
    ) -> impl FnOnce() -> BoxedFetch + use<> {
        let seen = Arc::clone(seen);
        move || {
            Box::pin(async move {
                let _running = Running::enter(&seen);
                tokio::time::sleep(delay).await;
                Ok(snapshot(n))
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn changed_profiles_queue_behind_the_running_read_and_keep_their_own_answers() {
        let cache = Arc::new(QuotaCache::default());
        let seen = Arc::new(Concurrency::default());
        let mut callers = Vec::new();
        // Three versions of one provider's profile, each asked while the previous one runs.
        for (n, fingerprint) in [(1, 10), (2, 20), (3, 30)] {
            let (cache, fetch) = (
                Arc::clone(&cache),
                tracked(&seen, n, Duration::from_secs(5)),
            );
            callers.push(tokio::spawn(async move {
                cache.read_with("codex", fingerprint, false, fetch).await
            }));
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        for (n, caller) in callers.into_iter().enumerate() {
            let expected = (n + 1).to_string();
            assert_eq!(plan(&caller.await.unwrap()), Some(expected.as_str()));
        }
        assert_eq!(seen.max.load(Ordering::SeqCst), 1, "two CLIs ran at once");
    }

    #[tokio::test(start_paused = true)]
    async fn a_provider_removed_and_added_back_still_runs_one_cli() {
        let cache = Arc::new(QuotaCache::default());
        let seen = Arc::new(Concurrency::default());
        let first = {
            let (cache, fetch) = (
                Arc::clone(&cache),
                tracked(&seen, 1, Duration::from_secs(5)),
            );
            tokio::spawn(async move { cache.read_with("grok", 1, false, fetch).await })
        };
        tokio::time::sleep(Duration::from_secs(1)).await;
        cache.retain(|_| false);
        let second = cache
            .read_with("grok", 2, false, tracked(&seen, 2, Duration::ZERO))
            .await;
        assert_eq!(plan(&second), Some("2"));
        assert_eq!(plan(&first.await.unwrap()), Some("1"));
        assert_eq!(seen.max.load(Ordering::SeqCst), 1, "two CLIs ran at once");
        // Once nothing runs, the removed provider's slot goes.
        cache.retain(|_| false);
        assert!(lock(&cache.slots).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_passing_failure_keeps_the_last_good_answer_of_the_same_probe() {
        let cache = QuotaCache::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let timeout = || async {
            Err(QuotaError::Timeout {
                after: Duration::from_secs(30),
            })
        };
        let good = cache
            .read_with("agy", 1, false, counting(&calls, Duration::ZERO))
            .await;
        tokio::time::advance(Duration::from_secs(61)).await;

        let failed = cache.read_with("agy", 1, false, timeout).await;
        let Err(failed) = failed.outcome else {
            panic!("the read timed out");
        };
        let last_good = failed.last_good.expect("the good answer is kept");
        assert_eq!(last_good.snapshot.plan.as_deref(), Some("1"));
        assert_eq!(last_good.fetched_at_unix_ms, good.fetched_at_unix_ms);

        // Another passing failure still carries it; a lasting one drops it.
        tokio::time::advance(Duration::from_secs(16)).await;
        let again = cache.read_with("agy", 1, false, timeout).await;
        assert!(again.outcome.is_err_and(|f| f.last_good.is_some()));
        tokio::time::advance(Duration::from_secs(16)).await;
        let signed_out = cache
            .read_with("agy", 1, false, || async { Err(QuotaError::SignedOut) })
            .await;
        assert!(signed_out.outcome.is_err_and(|f| f.last_good.is_none()));

        // Another probe (a changed profile) never inherits it.
        cache
            .read_with("codex", 1, false, counting(&calls, Duration::ZERO))
            .await;
        let other = cache.read_with("codex", 2, false, timeout).await;
        assert!(other.outcome.is_err_and(|f| f.last_good.is_none()));
    }
}
