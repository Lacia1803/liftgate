//! Single-flight TTL cache so dashboard polls never spawn one CLI per viewer.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, VecDeque};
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

/// Good answers and lasting failures (not installed, signed out, unsupported) stay fresh this
/// long.
const TTL: Duration = Duration::from_secs(60);
/// Transient failures (timeouts, upstream errors) are retried sooner.
const ERROR_TTL: Duration = Duration::from_secs(15);
/// A forced refresh still takes an answer, or joins a read, younger than this, so repeated
/// clicks (or a page hammering `?refresh=1`) cannot spawn a CLI per request.
const MIN_REFRESH: Duration = Duration::from_secs(5);
/// How long past its deadline a caller still waits, so a read ending at that same deadline
/// answers it (with the last good answer, when it has one) rather than a bare timeout.
const ANSWER_GRACE: Duration = Duration::from_secs(1);
/// Answers kept per provider, one per probe (a profile edited back and forth).
const MAX_ENTRIES: usize = 4;
const _: () = assert!(
    MIN_REFRESH.as_secs() < ERROR_TTL.as_secs() && ERROR_TTL.as_secs() <= TTL.as_secs(),
    "forced refreshes must be throttled below the shortest TTL, and a transient failure must not outlive a good answer"
);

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
    /// Hash of the source and probe that produced the answer.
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
    /// The newest answer of each probe read lately, oldest first.
    entries: VecDeque<Entry>,
    /// Reads queued or in progress, each answering the callers of its own probe.
    reads: Vec<Inflight>,
    /// One CLI per provider: a read holds it from before its CLI starts until after the CLI
    /// was killed, so a read for a changed profile queues behind the running one. Reads of one
    /// probe therefore store in the order they started.
    permit: Arc<Semaphore>,
}

impl Default for Slot {
    fn default() -> Self {
        Self {
            generation: 0,
            entries: VecDeque::new(),
            reads: Vec::new(),
            permit: Arc::new(Semaphore::new(1)),
        }
    }
}

impl Slot {
    fn entry(&self, fingerprint: u64) -> Option<&Entry> {
        self.entries
            .iter()
            .find(|entry| entry.fingerprint == fingerprint)
    }

    fn put(&mut self, entry: Entry) {
        self.entries
            .retain(|old| old.fingerprint != entry.fingerprint);
        if self.entries.len() >= MAX_ENTRIES {
            self.entries.pop_front();
        }
        self.entries.push_back(entry);
    }

    /// The probe's answer while it is fresh: a forced read takes only one younger than
    /// [`MIN_REFRESH`].
    fn fresh(&self, fingerprint: u64, force: bool) -> Option<QuotaReading> {
        let entry = self.entry(fingerprint)?;
        let max_age = match &entry.reading.outcome {
            _ if force => MIN_REFRESH,
            Err(failed) if is_transient(failed.failure.kind) => ERROR_TTL,
            Ok(_) | Err(_) => TTL,
        };
        (entry.fetched_at.elapsed() < max_age).then(|| QuotaReading {
            cached: true,
            ..entry.reading.clone()
        })
    }
}

/// Per-provider slots. A plain mutex: it is never held across an `.await`.
type Slots = Arc<Mutex<HashMap<String, Slot>>>;

fn lock(slots: &Slots) -> MutexGuard<'_, HashMap<String, Slot>> {
    slots.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Per-provider cache; concurrent readers of one probe share a single read.
///
/// Reads run on the cache's own tasks rather than the caller's, so a caller that goes away (a
/// closed tab, a dropped request) neither kills the CLI halfway nor lets the next caller start a
/// second one. A provider never runs two CLIs at once: a read for a changed profile queues
/// behind the running one, and its deadline counts the time in the queue. Each probe keeps its
/// own newest answer, which ages from when its read started the CLI. Dropping the cache stops
/// every read.
pub struct QuotaCache {
    slots: Slots,
    next_read: AtomicU64,
    reads: TaskTracker,
    stop: CancellationToken,
    _stop_on_drop: DropGuard,
}

impl Default for QuotaCache {
    fn default() -> Self {
        let stop = CancellationToken::new();
        Self {
            slots: Slots::default(),
            next_read: AtomicU64::new(0),
            reads: TaskTracker::new(),
            _stop_on_drop: stop.clone().drop_guard(),
            stop,
        }
    }
}

impl QuotaCache {
    /// Forgets providers `keep` rejects (removed from `providers.json`): their answers, and
    /// their reads, which still answer their own callers but can no longer be joined or store
    /// anything. A provider with a read still running or queued keeps only its permit until the
    /// read is over, so one removed and added back still never runs two CLIs.
    pub fn retain(&self, keep: impl Fn(&str) -> bool) {
        lock(&self.slots).retain(|provider_id, slot| {
            if keep(provider_id) {
                return true;
            }
            slot.entries.clear();
            slot.reads.clear();
            slot.generation = slot.generation.wrapping_add(1);
            // Every read task holds a clone of its slot's permit until it ends; a slot dropped
            // here has no read left that could store into a new one.
            Arc::strong_count(&slot.permit) > 1
        });
    }

    /// Last completed answer for exactly this probe, even while a replacement is running.
    /// A cache-only dashboard poll never starts a CLI or waits for one.
    pub fn cached<S: Hash>(
        &self,
        id: &str,
        source: &S,
        probe: &QuotaProbe,
    ) -> Option<PendingQuota> {
        let key = fingerprint(source, probe);
        let slots = lock(&self.slots);
        let entry = slots.get(id)?.entry(key)?;
        Some(PendingQuota {
            answer: Answer::Ready(QuotaReading {
                cached: true,
                ..entry.reading.clone()
            }),
        })
    }

    /// Hands `provider_id`'s quota read to the cache now, without waiting: a fresh cached answer
    /// while the source and probe are unchanged, a queued or running read of the same probe to
    /// join, or a new read. `force` skips the TTL: it takes only an answer, or joins only a
    /// read, that started less than 5 s ago. `deadline` bounds the read, time in the queue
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
        let mut slots = lock(&self.slots);
        let slot = slots.entry(provider_id.to_owned()).or_default();
        if let Some(reading) = slot.fresh(fingerprint, force) {
            return PendingQuota {
                answer: Answer::Ready(reading),
            };
        }
        // A forced read never settles for one that started before its throttle window.
        let joinable = slot.reads.iter().find(|read| {
            read.fingerprint == fingerprint
                && (!force || read.started.is_none_or(|at| at.elapsed() < MIN_REFRESH))
        });
        let done = match joinable {
            Some(read) => read.done.clone(),
            None => self.start(slot, provider_id, fingerprint, deadline, fetch()),
        };
        PendingQuota {
            answer: Answer::Waiting {
                done,
                deadline,
                since: Instant::now(),
            },
        }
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

    /// Queues a read on the cache's own task.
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

    /// Builds the reading for this read's callers, dated when its CLI started, and stores it as
    /// its probe's answer. A passing failure keeps the probe's last good answer. Any other
    /// failure (a lasting one, or one after the CLI named a login it could not pin to that
    /// answer) replaces it, so neither a cache hit nor a later failure brings it back. A read
    /// that never started its CLI (it timed out in the queue) stores nothing, and neither does
    /// a read of a provider removed since it was queued.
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
        let outcome = result.map_err(|failure| {
            let keeps_last_good = is_transient(failure.kind) && login == LoginSeen::Unseen;
            let last_good = slot
                .as_deref()
                .filter(|_| keeps_last_good)
                .and_then(|slot| slot.entry(self.fingerprint))
                .and_then(Entry::last_good);
            QuotaFailed { failure, last_good }
        });
        let fetched_at = started.unwrap_or_else(Instant::now);
        let reading = QuotaReading {
            outcome,
            fetched_at_unix_ms: unix_ms_at(fetched_at),
            cached: false,
        };
        if let (Some(slot), Some(_)) = (slot, started) {
            slot.put(Entry {
                fingerprint: self.fingerprint,
                fetched_at,
                reading: reading.clone(),
            });
        }
        reading
    }
}

impl Drop for Finish {
    fn drop(&mut self) {
        if let Some(slot) = lock(&self.slots).get_mut(&self.provider_id) {
            slot.reads.retain(|read| read.id != self.id);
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
mod tests;
