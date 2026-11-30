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
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::{CancellationToken, DropGuard};
use tokio_util::task::TaskTracker;

use crate::{
    error::QuotaError,
    probe::{LoginSeen, QuotaProbe, QuotaSource, read_quota_until},
};

const DEFAULT_TTL: Duration = Duration::from_secs(60);
const DEFAULT_ERROR_TTL: Duration = Duration::from_secs(15);
const DEFAULT_MIN_REFRESH: Duration = Duration::from_secs(5);
/// How long past its deadline a caller still waits, so a read ending at that same deadline
/// answers it (with the last good answer, when it has one) rather than a bare timeout.
const ANSWER_GRACE: Duration = Duration::from_secs(1);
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
    /// When the read behind the answer started its CLI: the answer is at least this fresh.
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

/// What one read produced: its answer, and what its CLI said about the login on the way.
struct Fetched {
    result: Result<QuotaSnapshot, QuotaError>,
    login: LoginSeen,
}

impl From<Result<QuotaSnapshot, QuotaError>> for Fetched {
    fn from(result: Result<QuotaSnapshot, QuotaError>) -> Self {
        Self {
            result,
            login: LoginSeen::Unseen,
        }
    }
}

/// A read queued or in progress, shared by the callers of its probe.
struct Inflight {
    id: u64,
    fingerprint: u64,
    /// When it started its CLI; `None` while it waits for the permit.
    started: Option<Instant>,
    done: watch::Receiver<Option<QuotaReading>>,
}

struct Slot {
    /// Bumped when the provider is removed: reads still running for the removed provider
    /// answer their own callers but store nothing for one added back under the same id.
    generation: u64,
    entry: Option<Entry>,
    /// Reads queued or in progress, oldest first, each answering the callers of its own probe.
    reads: Vec<Inflight>,
    /// The read asked for last: only its answer replaces `entry`.
    newest: Option<u64>,
    /// One CLI per provider: a read holds it from before its CLI starts until after the CLI
    /// was killed, so a read for a changed profile queues behind the running one.
    permit: Arc<Semaphore>,
}

impl Default for Slot {
    fn default() -> Self {
        Self {
            generation: 0,
            entry: None,
            reads: Vec::new(),
            newest: None,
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
/// runs two CLIs at once: a read for a changed profile queues behind the running one, and its
/// deadline counts the time in the queue. Answers age from when their read started its CLI.
/// Dropping the cache stops every read.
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

    /// Forgets providers `keep` rejects (removed from `providers.json`): their answers, and
    /// their reads, which still answer their own callers but can no longer be joined or store
    /// anything. A provider with a read still running or queued keeps only its permit until the
    /// read is over, so one removed and added back still never runs two CLIs.
    pub fn retain(&self, keep: impl Fn(&str) -> bool) {
        lock(&self.slots).retain(|provider_id, slot| {
            if keep(provider_id) {
                return true;
            }
            slot.entry = None;
            slot.reads.clear();
            slot.newest = None;
            slot.generation = slot.generation.wrapping_add(1);
            // Every read task holds a clone of its slot's permit until it ends; a slot dropped
            // here has no read left that could store into a new one.
            Arc::strong_count(&slot.permit) > 1
        });
    }

    /// Reads `provider_id`'s quota through `source` within `probe.limits.timeout` from now: see
    /// [`Self::begin`].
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
        let deadline = Instant::now() + probe.limits.timeout;
        self.begin(provider_id, source, probe, force, deadline)
            .wait()
            .await
    }

    /// Hands `provider_id`'s quota read to the cache now, without waiting: a fresh cached answer
    /// while the source and probe are unchanged, a queued or running read of the same probe to
    /// join, or a new read. `force` skips the TTL: it takes only an answer, or joins only a
    /// read, that started less than `min_refresh` ago. `deadline` bounds the read, time in the queue
    /// included, and nothing starts past it.
    pub fn begin<S>(
        &self,
        provider_id: &str,
        source: S,
        probe: QuotaProbe,
        force: bool,
        deadline: Instant,
    ) -> PendingQuota
    where
        S: QuotaSource + Hash + Send + Sync + 'static,
    {
        let fingerprint = fingerprint(&source, &probe);
        self.begin_with(
            provider_id,
            fingerprint,
            force,
            deadline,
            move || async move {
                let mut login = LoginSeen::Unseen;
                let result = read_quota_until(&source, &probe, deadline, &mut login).await;
                Fetched { result, login }
            },
        )
    }

    fn begin_with<F, Fut>(
        &self,
        provider_id: &str,
        fingerprint: u64,
        force: bool,
        deadline: Instant,
        fetch: F,
    ) -> PendingQuota
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output: Into<Fetched>> + Send + 'static,
    {
        let min_refresh = self.config.min_refresh;
        let mut slots = lock(&self.slots);
        let slot = slots.entry(provider_id.to_owned()).or_default();
        // A forced read never settles for one that started before its throttle window.
        let joinable = |read: &&Inflight| {
            read.fingerprint == fingerprint
                && (!force || read.started.is_none_or(|at| at.elapsed() < min_refresh))
        };
        let answer = if let Some(read) = slot.reads.iter().rev().find(joinable) {
            // Asked for last, this probe's answer is the one to keep (a profile changed and
            // changed back is not read twice).
            slot.newest = Some(read.id);
            Answer::Waiting {
                done: read.done.clone(),
                deadline,
                since: Instant::now(),
            }
        } else if let Some(reading) = self.fresh(slot, fingerprint, force) {
            // This answer is what the provider shows now: a read asked earlier for another
            // profile must not replace it.
            let superseded = slot
                .reads
                .iter()
                .any(|read| Some(read.id) == slot.newest && read.fingerprint != fingerprint);
            if superseded {
                slot.newest = None;
            }
            Answer::Ready(reading)
        } else {
            Answer::Waiting {
                done: self.start(slot, provider_id, fingerprint, deadline, fetch()),
                deadline,
                since: Instant::now(),
            }
        };
        PendingQuota { answer }
    }

    #[cfg(test)]
    async fn read_with<F, Fut>(
        &self,
        provider_id: &str,
        fingerprint: u64,
        force: bool,
        deadline: Instant,
        fetch: F,
    ) -> QuotaReading
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output: Into<Fetched>> + Send + 'static,
    {
        self.begin_with(provider_id, fingerprint, force, deadline, fetch)
            .wait()
            .await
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

    /// Queues a read on the cache's own task and marks it as the provider's newest.
    fn start<Fut>(
        &self,
        slot: &mut Slot,
        provider_id: &str,
        fingerprint: u64,
        deadline: Instant,
        fetch: Fut,
    ) -> watch::Receiver<Option<QuotaReading>>
    where
        Fut: Future<Output: Into<Fetched>> + Send + 'static,
    {
        let id = self.next_read.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = watch::channel(None);
        slot.reads.push(Inflight {
            id,
            fingerprint,
            started: None,
            done: rx.clone(),
        });
        slot.newest = Some(id);
        let permit = Arc::clone(&slot.permit);
        let finish = Finish {
            slots: Arc::clone(&self.slots),
            provider_id: provider_id.to_owned(),
            generation: slot.generation,
            id,
            fingerprint,
        };
        let stop = self.stop.clone();
        let queued_at = Instant::now();
        self.reads.spawn(async move {
            // The permit is released when this task ends, after `fetch` (and with it the CLI's
            // process group) was dropped. When `stop` fires (the cache is gone: gateway
            // shutdown), dropping `fetch` kills the CLI and `finish` clears the slot.
            let queued = tokio::select! {
                biased;
                () = stop.cancelled() => return,
                permit = timeout_at(deadline, permit.acquire_owned()) => permit,
            };
            let permit = match queued {
                // `timeout_at` hands out a permit that turned free at the deadline too.
                Ok(Ok(permit)) if Instant::now() < deadline => Some(permit),
                Ok(Ok(_)) | Err(_) => None,
                // The slot owns the semaphore and never closes it.
                Ok(Err(_closed)) => return,
            };
            let (_permit, started, fetched) = match permit {
                Some(permit) => {
                    let started = finish.started();
                    let fetched: Fetched = tokio::select! {
                        biased;
                        () = stop.cancelled() => return,
                        fetched = fetch => fetched.into(),
                    };
                    (Some(permit), Some(started), fetched)
                }
                // Still queued at the deadline: the read times out without starting its CLI.
                None => {
                    let after = deadline.saturating_duration_since(queued_at);
                    (
                        None,
                        None,
                        Fetched::from(Err(QuotaError::Timeout { after })),
                    )
                }
            };
            let result = fetched.result.map_err(|err| {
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
            tx.send_replace(Some(finish.store(result, fetched.login, started)));
        });
        rx
    }
}

/// A quota read handed to the cache ([`QuotaCache::begin`]): answered already, or waiting for a
/// read. Dropping it leaves the read running for its other callers.
pub struct PendingQuota {
    answer: Answer,
}

enum Answer {
    Ready(QuotaReading),
    /// A read of this caller's probe: started for it, or another caller's that it joined.
    Waiting {
        done: watch::Receiver<Option<QuotaReading>>,
        /// This caller's own deadline.
        deadline: Instant,
        since: Instant,
    },
}

impl PendingQuota {
    /// The answer. Every caller gives up a second past its own deadline, even if the read it
    /// waits for is stuck; the read goes on for the rest.
    pub async fn wait(self) -> QuotaReading {
        match self.answer {
            Answer::Ready(reading) => reading,
            Answer::Waiting {
                done,
                deadline,
                since,
            } => timeout_at(deadline + ANSWER_GRACE, finished(done))
                .await
                .unwrap_or_else(|_elapsed| {
                    failed(QuotaError::Timeout {
                        after: deadline.saturating_duration_since(since),
                    })
                }),
        }
    }
}

/// The answer of a read. Cancel-safe: a caller dropped here leaves the read running.
async fn finished(mut done: watch::Receiver<Option<QuotaReading>>) -> QuotaReading {
    let answer = done
        .wait_for(Option::is_some)
        .await
        .ok()
        .and_then(|value| (*value).clone());
    // Only a dropped cache (gateway shutdown) ends a read without an answer.
    answer.unwrap_or_else(|| failed(QuotaError::Stopped))
}

/// A failure of this caller's own, with no earlier answer standing in.
fn failed(err: QuotaError) -> QuotaReading {
    QuotaReading {
        outcome: Err(QuotaFailed {
            failure: err.to_failure(),
            last_good: None,
        }),
        fetched_at_unix_ms: unix_now_ms(),
        cached: false,
    }
}

/// Owned by a read task: stores its answer, and clears the in-flight mark however the task
/// ends (finished, cancelled or panicked), so a dead read never blocks its provider.
struct Finish {
    slots: Slots,
    provider_id: String,
    /// The provider's generation when the read was queued.
    generation: u64,
    id: u64,
    fingerprint: u64,
}

impl Finish {
    /// Marks the read as started (its CLI is about to run) and returns when.
    fn started(&self) -> Instant {
        let now = Instant::now();
        if let Some(read) = lock(&self.slots)
            .get_mut(&self.provider_id)
            .and_then(|slot| slot.reads.iter_mut().find(|read| read.id == self.id))
        {
            read.started = Some(now);
        }
        now
    }

    /// Builds the reading for this read's callers, dated when its CLI started, and stores it
    /// when this read is the provider's newest, or when the cache holds an older answer of the
    /// same probe (a provider runs one CLI at a time, so a read that ran is newer than any
    /// answer its probe has). A passing failure keeps the probe's last good answer. Any other
    /// failure ends it: a lasting one (the CLI is gone, signed out or on an API key), or one
    /// after the CLI named a login it could not pin to that answer. Either way the answer it
    /// replaces is gone, so neither a cache hit nor a later failure brings it back. A read of a
    /// provider removed since it was queued only answers its own callers.
    fn store(
        &self,
        result: Result<QuotaSnapshot, QuotaFailure>,
        login: LoginSeen,
        started: Option<Instant>,
    ) -> QuotaReading {
        let mut slots = lock(&self.slots);
        let slot = slots
            .get_mut(&self.provider_id)
            .filter(|slot| slot.generation == self.generation);
        let ends_fallback = result
            .as_ref()
            .is_err_and(|failure| !is_transient(failure.kind) || login == LoginSeen::Unconfirmed);
        let outcome = result.map_err(|failure| {
            let last_good = slot
                .as_ref()
                .filter(|_| !ends_fallback)
                .and_then(|slot| slot.entry.as_ref())
                .filter(|entry| entry.fingerprint == self.fingerprint)
                .and_then(Entry::last_good);
            QuotaFailed { failure, last_good }
        });
        let fetched_at = started.unwrap_or_else(Instant::now);
        let reading = QuotaReading {
            outcome,
            fetched_at_unix_ms: unix_ms_at(fetched_at),
            cached: false,
        };
        if let Some(slot) = slot {
            slot.reads.retain(|read| read.id != self.id);
            // Nothing this probe stored is newer than this read: a provider runs one CLI at a
            // time, so a same-probe entry always predates it.
            let same_probe = slot
                .entry
                .as_ref()
                .is_some_and(|entry| entry.fingerprint == self.fingerprint);
            let entry = Entry {
                fingerprint: self.fingerprint,
                fetched_at,
                reading: reading.clone(),
            };
            if slot.newest == Some(self.id) {
                slot.newest = None;
                slot.entry = Some(entry);
            } else if same_probe {
                // A read that never started (it timed out in the queue) has nothing newer to say.
                if reading.outcome.is_ok() && started.is_some() {
                    slot.entry = Some(entry);
                } else if ends_fallback {
                    slot.entry = None;
                }
            }
        }
        reading
    }
}

impl Drop for Finish {
    fn drop(&mut self) {
        let mut slots = lock(&self.slots);
        if let Some(slot) = slots.get_mut(&self.provider_id) {
            slot.reads.retain(|read| read.id != self.id);
            if slot.newest == Some(self.id) {
                slot.newest = None;
            }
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

/// `instant` (in the past) as unix ms.
fn unix_ms_at(instant: Instant) -> u64 {
    let ago = u64::try_from(instant.elapsed().as_millis()).unwrap_or(u64::MAX);
    unix_now_ms().saturating_sub(ago)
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

    /// A deadline no test reaches.
    fn far() -> Instant {
        Instant::now() + Duration::from_secs(3600)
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

        assert!(
            !cache
                .read_with("agy", 1, false, far(), fetch())
                .await
                .cached
        );
        tokio::time::advance(Duration::from_secs(30)).await;
        let second = cache.read_with("agy", 1, false, far(), fetch()).await;
        assert!(second.cached);
        assert_eq!(plan(&second), Some("1"));

        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(
            plan(&cache.read_with("agy", 1, true, far(), fetch()).await),
            Some("2")
        );
        // Forced refreshes are throttled to one read per `min_refresh`.
        tokio::time::advance(Duration::from_secs(1)).await;
        let throttled = cache.read_with("agy", 1, true, far(), fetch()).await;
        assert!(throttled.cached);
        assert_eq!(plan(&throttled), Some("2"));
        // A reconfigured provider (new fingerprint) is read again right away.
        assert_eq!(
            plan(&cache.read_with("agy", 2, false, far(), fetch()).await),
            Some("3")
        );
        tokio::time::advance(Duration::from_secs(61)).await;
        assert_eq!(
            plan(&cache.read_with("agy", 2, false, far(), fetch()).await),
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
                .read_with("codex", 1, false, far(), timeout)
                .await
                .outcome
                .is_err()
        );
        tokio::time::advance(Duration::from_secs(10)).await;
        assert!(
            cache
                .read_with("codex", 1, false, far(), fetch())
                .await
                .cached
        );
        tokio::time::advance(Duration::from_secs(6)).await;
        assert!(
            cache
                .read_with("codex", 1, false, far(), fetch())
                .await
                .outcome
                .is_ok()
        );

        // Lasting failures keep the full TTL.
        let signed_out = || async { Err(QuotaError::SignedOut) };
        assert!(
            cache
                .read_with("grok", 1, false, far(), signed_out)
                .await
                .outcome
                .is_err()
        );
        tokio::time::advance(Duration::from_secs(30)).await;
        assert!(
            cache
                .read_with("grok", 1, false, far(), fetch())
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
            readers.spawn(async move { cache.read_with("grok", 7, true, far(), fetch).await });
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
            tokio::spawn(async move { cache.read_with("agy", 1, true, far(), fetch).await })
        };
        tokio::time::sleep(Duration::from_secs(1)).await;
        first.abort();
        assert!(first.await.is_err_and(|e| e.is_cancelled()));

        // A forced read right after joins the running read instead of spawning another CLI.
        let joined = cache
            .read_with("agy", 1, true, far(), counting(&calls, Duration::ZERO))
            .await;
        assert_eq!(plan(&joined), Some("1"));
        assert!(!joined.cached);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // Its answer is cached for the next caller too.
        let next = cache
            .read_with("agy", 1, false, far(), counting(&calls, Duration::ZERO))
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
        let reader = cache.read_with("agy", 1, false, far(), move || async move {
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
                cache
                    .read_with("codex", fingerprint, false, far(), fetch)
                    .await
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
            tokio::spawn(async move { cache.read_with("grok", 1, false, far(), fetch).await })
        };
        tokio::time::sleep(Duration::from_secs(1)).await;
        cache.retain(|_| false);
        let second = cache
            .read_with("grok", 2, false, far(), tracked(&seen, 2, Duration::ZERO))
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
            .read_with("agy", 1, false, far(), counting(&calls, Duration::ZERO))
            .await;
        tokio::time::advance(Duration::from_secs(61)).await;

        let failed = cache.read_with("agy", 1, false, far(), timeout).await;
        let Err(failed) = failed.outcome else {
            panic!("the read timed out");
        };
        let last_good = failed.last_good.expect("the good answer is kept");
        assert_eq!(last_good.snapshot.plan.as_deref(), Some("1"));
        assert_eq!(last_good.fetched_at_unix_ms, good.fetched_at_unix_ms);

        // Another passing failure still carries it; a lasting one drops it.
        tokio::time::advance(Duration::from_secs(16)).await;
        let again = cache.read_with("agy", 1, false, far(), timeout).await;
        assert!(again.outcome.is_err_and(|f| f.last_good.is_some()));
        tokio::time::advance(Duration::from_secs(16)).await;
        let signed_out = cache
            .read_with("agy", 1, false, far(), || async {
                Err(QuotaError::SignedOut)
            })
            .await;
        assert!(signed_out.outcome.is_err_and(|f| f.last_good.is_none()));

        // Another probe (a changed profile) never inherits it.
        cache
            .read_with("codex", 1, false, far(), counting(&calls, Duration::ZERO))
            .await;
        let other = cache.read_with("codex", 2, false, far(), timeout).await;
        assert!(other.outcome.is_err_and(|f| f.last_good.is_none()));
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_queued_past_its_deadline_times_out_without_starting() {
        let cache = Arc::new(QuotaCache::default());
        let calls = Arc::new(AtomicUsize::new(0));
        let first = {
            let (cache, fetch) = (
                Arc::clone(&cache),
                counting(&calls, Duration::from_secs(20)),
            );
            tokio::spawn(async move { cache.read_with("grok", 1, false, far(), fetch).await })
        };
        tokio::time::sleep(Duration::from_secs(1)).await;
        // A changed profile queues behind the running read; its deadline counts the wait.
        let deadline = Instant::now() + Duration::from_secs(5);
        let queued = cache
            .read_with("grok", 2, false, deadline, counting(&calls, Duration::ZERO))
            .await;
        let Err(failed) = queued.outcome else {
            panic!("the queued read answered");
        };
        assert_eq!(failed.failure.kind, QuotaFailureKind::Timeout);
        assert_eq!(Instant::now(), deadline, "it gave up at its deadline");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "its CLI never started");
        assert!(first.await.unwrap().outcome.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_profile_changed_back_joins_its_running_read() {
        let cache = Arc::new(QuotaCache::default());
        let calls = Arc::new(AtomicUsize::new(0));
        let ask = |fingerprint| {
            let (cache, fetch) = (Arc::clone(&cache), counting(&calls, Duration::from_secs(5)));
            tokio::spawn(async move {
                cache
                    .read_with("codex", fingerprint, false, far(), fetch)
                    .await
            })
        };
        // A, then B while A runs, then A again while B waits for A.
        let a = ask(1);
        tokio::time::sleep(Duration::from_secs(1)).await;
        let b = ask(2);
        tokio::time::sleep(Duration::from_secs(1)).await;
        let a_again = ask(1);
        let (a, b, a_again) = (a.await.unwrap(), b.await.unwrap(), a_again.await.unwrap());
        assert_eq!(calls.load(Ordering::SeqCst), 2, "A was read twice");
        assert_eq!(plan(&a), Some("1"));
        assert_eq!(plan(&a_again), Some("1"));
        assert_eq!(plan(&b), Some("2"));
        // A was asked for last, so its answer is the one cached.
        let cached = cache
            .read_with("codex", 1, false, far(), counting(&calls, Duration::ZERO))
            .await;
        assert!(cached.cached);
        assert_eq!(plan(&cached), Some("1"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_after_the_cli_named_its_login_keeps_no_answer() {
        let cache = QuotaCache::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let timed_out = |login: LoginSeen| {
            move || async move {
                Fetched {
                    result: Err(QuotaError::Timeout {
                        after: Duration::from_secs(30),
                    }),
                    login,
                }
            }
        };
        cache
            .read_with("codex", 1, false, far(), counting(&calls, Duration::ZERO))
            .await;
        // A hiccup before the CLI said anything about its login keeps the last good answer...
        tokio::time::advance(Duration::from_secs(61)).await;
        let early = cache
            .read_with("codex", 1, false, far(), timed_out(LoginSeen::Unseen))
            .await;
        assert!(early.outcome.is_err_and(|f| f.last_good.is_some()));
        // ...but once it named a login it cannot pin to that answer (another workspace, say),
        // nothing earlier stands in, now or after.
        for login in [LoginSeen::Unconfirmed, LoginSeen::Unseen] {
            tokio::time::advance(Duration::from_secs(16)).await;
            let failed = cache
                .read_with("codex", 1, false, far(), timed_out(login))
                .await;
            assert!(failed.outcome.is_err_and(|f| f.last_good.is_none()));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_permit_freed_at_the_deadline_starts_nothing() {
        let cache = Arc::new(QuotaCache::default());
        let calls = Arc::new(AtomicUsize::new(0));
        let first = {
            let (cache, fetch) = (Arc::clone(&cache), counting(&calls, Duration::from_secs(5)));
            tokio::spawn(async move { cache.read_with("grok", 1, false, far(), fetch).await })
        };
        tokio::task::yield_now().await;
        // The running read ends exactly at the queued one's deadline: permit and deadline are
        // ready together, and the queued read still must not start its CLI.
        let deadline = Instant::now() + Duration::from_secs(5);
        let queued = cache
            .read_with("grok", 2, false, deadline, counting(&calls, Duration::ZERO))
            .await;
        assert!(
            queued
                .outcome
                .is_err_and(|f| f.failure.kind == QuotaFailureKind::Timeout)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "its CLI started");
        assert!(first.await.unwrap().outcome.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_cached_answer_asked_for_last_is_kept() {
        let cache = Arc::new(QuotaCache::default());
        let calls = Arc::new(AtomicUsize::new(0));
        let a = cache
            .read_with("agy", 1, false, far(), counting(&calls, Duration::ZERO))
            .await;
        assert_eq!(plan(&a), Some("1"));
        // B starts, then A is asked for again and served from the cache while B runs.
        let b = {
            let (cache, fetch) = (Arc::clone(&cache), counting(&calls, Duration::from_secs(5)));
            tokio::spawn(async move { cache.read_with("agy", 2, false, far(), fetch).await })
        };
        tokio::time::sleep(Duration::from_secs(1)).await;
        let again = cache
            .read_with("agy", 1, false, far(), counting(&calls, Duration::ZERO))
            .await;
        assert!(again.cached);
        assert_eq!(plan(&b.await.unwrap()), Some("2"));
        // B's answer went to B's caller without evicting A, the profile asked for last.
        let after = cache
            .read_with("agy", 1, false, far(), counting(&calls, Duration::ZERO))
            .await;
        assert!(after.cached);
        assert_eq!(plan(&after), Some("1"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn forced_reads_count_age_from_the_read_start() {
        let cache = Arc::new(QuotaCache::default());
        let calls = Arc::new(AtomicUsize::new(0));
        // A slow read: started at 0 s, answered at 3 s, dated when it started.
        let slow = cache
            .read_with(
                "codex",
                1,
                false,
                far(),
                counting(&calls, Duration::from_secs(3)),
            )
            .await;
        assert!(unix_now_ms() - slow.fetched_at_unix_ms >= 3000);
        // 4 s after it answered but 7 s after it started, a forced read reads again.
        tokio::time::advance(Duration::from_secs(4)).await;
        let forced = cache
            .read_with("codex", 1, true, far(), counting(&calls, Duration::ZERO))
            .await;
        assert_eq!(plan(&forced), Some("2"));

        // Nor does a forced read join a read that started before its throttle window: it
        // queues its own behind it.
        tokio::time::advance(Duration::from_secs(61)).await;
        let running = {
            let (cache, fetch) = (
                Arc::clone(&cache),
                counting(&calls, Duration::from_secs(10)),
            );
            tokio::spawn(async move { cache.read_with("codex", 1, false, far(), fetch).await })
        };
        tokio::time::sleep(Duration::from_secs(6)).await;
        let fresh = cache
            .read_with("codex", 1, true, far(), counting(&calls, Duration::ZERO))
            .await;
        assert_eq!(plan(&running.await.unwrap()), Some("3"));
        assert_eq!(plan(&fresh), Some("4"));
    }

    #[tokio::test(start_paused = true)]
    async fn an_unpinned_failure_ends_the_fallback_even_when_not_newest() {
        let cache = Arc::new(QuotaCache::default());
        let calls = Arc::new(AtomicUsize::new(0));
        cache
            .read_with("codex", 1, false, far(), counting(&calls, Duration::ZERO))
            .await;
        tokio::time::advance(Duration::from_secs(61)).await;
        // A slow read names the login, then fails...
        let slow = {
            let cache = Arc::clone(&cache);
            tokio::spawn(async move {
                cache
                    .read_with("codex", 1, false, far(), || async {
                        tokio::time::sleep(Duration::from_secs(10)).await;
                        Fetched {
                            result: Err(QuotaError::Rpc {
                                method: "account/rateLimits/read",
                                code: -32603,
                            }),
                            login: LoginSeen::Unconfirmed,
                        }
                    })
                    .await
            })
        };
        // ...while a forced refresh queued behind it (the newest) fails before naming any.
        tokio::time::sleep(Duration::from_secs(6)).await;
        let forced = cache
            .read_with("codex", 1, true, far(), || async {
                Err::<QuotaSnapshot, _>(QuotaError::Timeout {
                    after: Duration::from_secs(30),
                })
            })
            .await;
        assert!(
            slow.await
                .unwrap()
                .outcome
                .is_err_and(|f| f.last_good.is_none())
        );
        assert!(
            forced.outcome.is_err_and(|f| f.last_good.is_none()),
            "the first workspace's numbers came back"
        );
        // A good answer stands in for hiccups again.
        tokio::time::advance(Duration::from_secs(6)).await;
        let good = cache
            .read_with("codex", 1, true, far(), counting(&calls, Duration::ZERO))
            .await;
        assert!(good.outcome.is_ok());
        tokio::time::advance(Duration::from_secs(61)).await;
        let hiccup = cache
            .read_with("codex", 1, false, far(), || async {
                Err::<QuotaSnapshot, _>(QuotaError::Timeout {
                    after: Duration::from_secs(30),
                })
            })
            .await;
        assert!(hiccup.outcome.is_err_and(|f| f.last_good.is_some()));
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_ending_the_fallback_drops_the_cached_answer_even_when_not_newest() {
        let cache = Arc::new(QuotaCache::default());
        let calls = Arc::new(AtomicUsize::new(0));
        cache
            .read_with("codex", 1, false, far(), counting(&calls, Duration::ZERO))
            .await;
        tokio::time::advance(Duration::from_secs(6)).await;
        // A forced read of the same profile names the login, then fails...
        let forced = {
            let cache = Arc::clone(&cache);
            tokio::spawn(async move {
                cache
                    .read_with("codex", 1, true, far(), || async {
                        tokio::time::sleep(Duration::from_secs(10)).await;
                        Fetched {
                            result: Err(QuotaError::Rpc {
                                method: "account/rateLimits/read",
                                code: -32603,
                            }),
                            login: LoginSeen::Unconfirmed,
                        }
                    })
                    .await
            })
        };
        // ...while a read for another profile, queued behind it, is the newest.
        tokio::time::sleep(Duration::from_secs(1)).await;
        let other = {
            let cache = Arc::clone(&cache);
            let fetch = counting(&calls, Duration::from_secs(10));
            tokio::spawn(async move { cache.read_with("codex", 2, false, far(), fetch).await })
        };
        assert!(forced.await.unwrap().outcome.is_err());
        // The first profile's cached numbers went with that failure: it is read again.
        let again = cache
            .read_with("codex", 1, false, far(), counting(&calls, Duration::ZERO))
            .await;
        assert!(
            !again.cached,
            "the old workspace's numbers were served from the cache"
        );
        assert_eq!(plan(&again), Some("3"));
        assert_eq!(plan(&other.await.unwrap()), Some("2"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_lasting_failure_ends_the_fallback_even_when_not_newest() {
        let cache = Arc::new(QuotaCache::default());
        let calls = Arc::new(AtomicUsize::new(0));
        cache
            .read_with("codex", 1, false, far(), counting(&calls, Duration::ZERO))
            .await;
        tokio::time::advance(Duration::from_secs(61)).await;
        // A slow read finds the CLI moved to an API key (before it named any login)...
        let slow = {
            let cache = Arc::clone(&cache);
            tokio::spawn(async move {
                cache
                    .read_with("codex", 1, false, far(), || async {
                        tokio::time::sleep(Duration::from_secs(10)).await;
                        Err::<QuotaSnapshot, _>(QuotaError::Unsupported {
                            reason: "API-key logins have no plan quota",
                        })
                    })
                    .await
            })
        };
        // ...while a forced refresh queued behind it (the newest) times out early.
        tokio::time::sleep(Duration::from_secs(6)).await;
        let forced = cache
            .read_with("codex", 1, true, far(), || async {
                Err::<QuotaSnapshot, _>(QuotaError::Timeout {
                    after: Duration::from_secs(30),
                })
            })
            .await;
        assert!(slow.await.unwrap().outcome.is_err());
        assert!(
            forced.outcome.is_err_and(|f| f.last_good.is_none()),
            "the ChatGPT login's numbers came back"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_provider_removed_and_added_back_shares_nothing_but_the_permit() {
        let cache = Arc::new(QuotaCache::default());
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(Concurrency::default());
        let first = {
            let (cache, fetch) = (
                Arc::clone(&cache),
                tracked(&seen, 1, Duration::from_secs(5)),
            );
            tokio::spawn(async move { cache.read_with("grok", 1, false, far(), fetch).await })
        };
        tokio::time::sleep(Duration::from_secs(1)).await;
        cache.retain(|_| false);
        // Same id, same probe: still a read of its own, queued behind the removed one's CLI.
        let again = cache
            .read_with("grok", 1, false, far(), tracked(&seen, 2, Duration::ZERO))
            .await;
        assert_eq!(plan(&again), Some("2"));
        assert_eq!(plan(&first.await.unwrap()), Some("1"));
        assert_eq!(seen.max.load(Ordering::SeqCst), 1, "two CLIs ran at once");
        // The removed provider's late answer was not stored for the new one.
        let cached = cache
            .read_with("grok", 1, false, far(), counting(&calls, Duration::ZERO))
            .await;
        assert!(cached.cached);
        assert_eq!(plan(&cached), Some("2"));
    }

    /// A fetch answering plan `n` after `delay`.
    fn answer(
        n: usize,
        delay: Duration,
    ) -> impl FnOnce() -> std::pin::Pin<
        Box<dyn Future<Output = Result<QuotaSnapshot, QuotaError>> + Send>,
    > + use<> {
        move || {
            Box::pin(async move {
                tokio::time::sleep(delay).await;
                Ok(snapshot(n))
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_newer_answer_replaces_the_same_probe_even_when_not_newest() {
        let cache = Arc::new(QuotaCache::default());
        cache
            .read_with("codex", 1, false, far(), answer(1, Duration::ZERO))
            .await;
        tokio::time::advance(Duration::from_secs(6)).await;
        let forced = {
            let cache = Arc::clone(&cache);
            let fetch = answer(2, Duration::from_secs(10));
            tokio::spawn(async move { cache.read_with("codex", 1, true, far(), fetch).await })
        };
        tokio::time::sleep(Duration::from_secs(1)).await;
        // Another profile's read, queued behind the forced one, is the newest.
        let other = {
            let cache = Arc::clone(&cache);
            let fetch = answer(3, Duration::from_secs(10));
            tokio::spawn(async move { cache.read_with("codex", 2, false, far(), fetch).await })
        };
        assert_eq!(plan(&forced.await.unwrap()), Some("2"));
        let cached = cache
            .read_with("codex", 1, false, far(), answer(9, Duration::ZERO))
            .await;
        assert!(cached.cached);
        assert_eq!(plan(&cached), Some("2"), "the older answer came back");
        assert_eq!(plan(&other.await.unwrap()), Some("3"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_joiner_gives_up_at_its_own_deadline() {
        let cache = Arc::new(QuotaCache::default());
        let first = {
            let cache = Arc::clone(&cache);
            let fetch = answer(1, Duration::from_secs(10));
            tokio::spawn(async move { cache.read_with("grok", 1, false, far(), fetch).await })
        };
        tokio::time::sleep(Duration::from_secs(1)).await;
        let soon = Instant::now() + Duration::from_secs(2);
        let joined = cache
            .read_with("grok", 1, false, soon, answer(9, Duration::ZERO))
            .await;
        assert!(Instant::now() <= soon + ANSWER_GRACE);
        assert!(
            joined
                .outcome
                .is_err_and(|f| f.failure.kind == QuotaFailureKind::Timeout)
        );
        // The read went on for its own caller and stored its answer.
        assert_eq!(plan(&first.await.unwrap()), Some("1"));
        let cached = cache
            .read_with("grok", 1, false, far(), answer(9, Duration::ZERO))
            .await;
        assert!(cached.cached);
        assert_eq!(plan(&cached), Some("1"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_removed_providers_late_answer_is_never_stored() {
        let cache = Arc::new(QuotaCache::default());
        let first = {
            let cache = Arc::clone(&cache);
            let fetch = answer(1, Duration::from_secs(5));
            tokio::spawn(async move { cache.read_with("grok", 1, false, far(), fetch).await })
        };
        tokio::time::sleep(Duration::from_secs(1)).await;
        cache.retain(|_| false);
        // Added back with the same probe: its read times out queued behind the removed CLI.
        let soon = Instant::now() + Duration::from_secs(1);
        let again = cache
            .read_with("grok", 1, false, soon, answer(9, Duration::ZERO))
            .await;
        assert!(again.outcome.is_err());
        assert_eq!(plan(&first.await.unwrap()), Some("1"));
        let next = cache
            .read_with("grok", 1, false, far(), answer(9, Duration::ZERO))
            .await;
        assert_ne!(
            plan(&next),
            Some("1"),
            "the removed provider's answer was stored"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_caller_gives_up_at_its_deadline_even_if_its_read_is_stuck() {
        let cache = QuotaCache::default();
        let deadline = Instant::now() + Duration::from_secs(30);
        // A read that ignores its deadline (say, a launch blocked on a hung file system).
        let stuck = cache
            .read_with(
                "codex",
                1,
                false,
                deadline,
                answer(1, Duration::from_secs(3600)),
            )
            .await;
        assert!(Instant::now() <= deadline + ANSWER_GRACE);
        assert!(
            stuck
                .outcome
                .is_err_and(|f| f.failure.kind == QuotaFailureKind::Timeout)
        );
    }
}
