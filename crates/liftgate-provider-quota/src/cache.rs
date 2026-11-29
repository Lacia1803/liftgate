//! Single-flight TTL cache so dashboard polls never spawn one CLI per viewer.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use liftgate_types::quota::{QuotaFailure, QuotaFailureKind, QuotaSnapshot};
use tokio::sync::watch;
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
    /// Hash of the source and probe that produced the answer; a changed profile misses.
    fingerprint: u64,
    /// Id of the read that produced it.
    read: u64,
    fetched_at: Instant,
    reading: QuotaReading,
}

/// A read in progress, shared by every caller that asks for the same fingerprint meanwhile.
struct Inflight {
    /// Increases with every read, so a superseding read always has a larger id.
    id: u64,
    fingerprint: u64,
    done: watch::Receiver<Option<QuotaReading>>,
    /// Stops this read (its CLI dies with it) once a changed profile supersedes it.
    cancel: CancellationToken,
}

#[derive(Default)]
struct Slot {
    entry: Option<Entry>,
    inflight: Option<Inflight>,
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
/// second one. A provider never runs two CLIs at once: a read for a changed profile stops the
/// previous one and starts only after it is gone. Each read is bounded by its probe deadline,
/// and dropping the cache stops them all.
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

    /// Drops entries of providers `keep` rejects (removed from `providers.json`) and stops their
    /// running reads.
    pub fn retain(&self, keep: impl Fn(&str) -> bool) {
        lock(&self.slots).retain(|provider_id, slot| {
            let kept = keep(provider_id);
            if !kept && let Some(inflight) = &slot.inflight {
                inflight.cancel.cancel();
            }
            kept
        });
    }

    /// Reads `provider_id`'s quota through `source`, serving a fresh cached answer while the
    /// source and probe are unchanged. `force` skips the TTL (down to `min_refresh`); a caller
    /// arriving while a read runs joins it instead of starting another, and a caller whose read
    /// is superseded by a changed profile gets the replacement's answer.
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
        let (mut id, mut done) = {
            let mut slots = lock(&self.slots);
            let slot = slots.entry(provider_id.to_owned()).or_default();
            if let Some(reading) = self.fresh(slot, fingerprint, force) {
                return reading;
            }
            match &slot.inflight {
                Some(inflight) if inflight.fingerprint == fingerprint => {
                    (inflight.id, inflight.done.clone())
                }
                Some(_) | None => self.start(slot, provider_id, fingerprint, fetch()),
            }
        };
        loop {
            // Cancel-safe: a caller dropped here leaves the read running for the next one.
            let finished = done
                .wait_for(Option::is_some)
                .await
                .ok()
                .and_then(|value| (*value).clone());
            if let Some(reading) = finished {
                return reading;
            }
            // The read ended without an answer. If a read for the provider's current profile
            // superseded it, answer with that one, running or already done; ids only grow, so
            // this loop ends.
            let slots = lock(&self.slots);
            let slot = slots.get(provider_id);
            if let Some(next) = slot
                .and_then(|slot| slot.inflight.as_ref())
                .filter(|inflight| inflight.id > id)
            {
                (id, done) = (next.id, next.done.clone());
            } else if let Some(entry) = slot
                .and_then(|slot| slot.entry.as_ref())
                .filter(|entry| entry.read > id)
            {
                return entry.reading.clone();
            } else {
                return QuotaReading {
                    outcome: Err(QuotaError::Stopped.to_failure()),
                    fetched_at_unix_ms: unix_now_ms(),
                    cached: false,
                };
            }
        }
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
                Err(failure) if is_transient(failure.kind) => self.config.error_ttl,
                Ok(_) | Err(_) => self.config.ttl,
            }
        };
        (entry.fetched_at.elapsed() < max_age).then(|| QuotaReading {
            cached: true,
            ..entry.reading.clone()
        })
    }

    /// Starts a read on the cache's own task and marks it in flight on `slot`, stopping the read
    /// it supersedes.
    fn start<Fut>(
        &self,
        slot: &mut Slot,
        provider_id: &str,
        fingerprint: u64,
        fetch: Fut,
    ) -> (u64, watch::Receiver<Option<QuotaReading>>)
    where
        Fut: Future<Output = Result<QuotaSnapshot, QuotaError>> + Send + 'static,
    {
        let id = self.next_read.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = watch::channel(None);
        // Cancelled when superseded, removed, or when the cache is dropped.
        let cancel = self.stop.child_token();
        // A read for an older profile is useless now: stop it.
        let superseded = slot.inflight.take().map(|old| {
            old.cancel.cancel();
            old.done
        });
        slot.inflight = Some(Inflight {
            id,
            fingerprint,
            done: rx.clone(),
            cancel: cancel.clone(),
        });
        let finish = Finish {
            slots: Arc::clone(&self.slots),
            provider_id: provider_id.to_owned(),
            id,
            fingerprint,
        };
        self.reads.spawn(async move {
            let read = async move {
                if let Some(mut old) = superseded {
                    // The old task drops its sender only after its CLI was killed, so the
                    // provider never runs two CLIs at once.
                    while old.changed().await.is_ok() {}
                }
                fetch.await
            };
            let outcome = tokio::select! {
                biased;
                // Superseded, removed, or the cache is gone (gateway shutdown): dropping `read`
                // kills the CLI, and `finish` clears the slot.
                () = cancel.cancelled() => return,
                outcome = read => outcome,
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
            let reading = QuotaReading {
                outcome,
                fetched_at_unix_ms: unix_now_ms(),
                cached: false,
            };
            // Stored before callers wake, so one that refreshes right away finds it.
            finish.store(&reading);
            tx.send_replace(Some(reading));
        });
        (id, rx)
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
    fn store(&self, reading: &QuotaReading) {
        let mut slots = lock(&self.slots);
        if let Some(slot) = slots.get_mut(&self.provider_id)
            && slot.inflight.as_ref().is_some_and(|f| f.id == self.id)
        {
            slot.inflight = None;
            slot.entry = Some(Entry {
                fingerprint: self.fingerprint,
                read: self.id,
                fetched_at: Instant::now(),
                reading: reading.clone(),
            });
        }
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

    /// A read that never answers and sets `dropped` once it is stopped.
    fn hanging(
        dropped: &Arc<AtomicBool>,
    ) -> impl FnOnce() -> std::pin::Pin<
        Box<dyn Future<Output = Result<QuotaSnapshot, QuotaError>> + Send>,
    > + use<> {
        let flag = DropFlag(Arc::clone(dropped));
        move || {
            Box::pin(async move {
                let _flag = flag;
                std::future::pending().await
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_changed_profile_stops_the_old_read_before_starting_the_new_one() {
        let cache = Arc::new(QuotaCache::default());
        let dropped = Arc::new(AtomicBool::new(false));
        let first = {
            let (cache, fetch) = (Arc::clone(&cache), hanging(&dropped));
            tokio::spawn(async move { cache.read_with("agy", 1, false, fetch).await })
        };
        tokio::time::sleep(Duration::from_secs(1)).await;

        let (old_gone, saw_old_gone) = (Arc::clone(&dropped), Arc::new(AtomicBool::new(false)));
        let saw = Arc::clone(&saw_old_gone);
        let second = cache
            .read_with("agy", 2, false, move || async move {
                saw.store(old_gone.load(Ordering::SeqCst), Ordering::SeqCst);
                Ok(snapshot(2))
            })
            .await;
        assert_eq!(plan(&second), Some("2"));
        assert!(
            saw_old_gone.load(Ordering::SeqCst),
            "the replacement started while the superseded read still ran"
        );
        // The superseded read's caller gets the replacement's answer.
        assert_eq!(plan(&first.await.unwrap()), Some("2"));
    }

    #[tokio::test(start_paused = true)]
    async fn removing_a_provider_stops_its_read() {
        let cache = Arc::new(QuotaCache::default());
        let dropped = Arc::new(AtomicBool::new(false));
        let reader = {
            let (cache, fetch) = (Arc::clone(&cache), hanging(&dropped));
            tokio::spawn(async move { cache.read_with("grok", 1, false, fetch).await })
        };
        tokio::time::sleep(Duration::from_secs(1)).await;
        cache.retain(|_| false);
        let reading = reader.await.unwrap();
        assert_eq!(
            reading.outcome.map(|_| ()).map_err(|f| f.kind),
            Err(QuotaFailureKind::Upstream)
        );
        assert!(dropped.load(Ordering::SeqCst));
    }
}
