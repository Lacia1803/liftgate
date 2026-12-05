//! Recurring jobs on a reference-counted timing wheel.
//!
//! Each registered job owns one `Arc<Task>`. Every placement clones that
//! `Arc` into a wheel bucket next to an `Occurrence` record, so renewing a
//! job never allocates. At the deadline the wheel moves its reference into the
//! record; dropping the record outside the agenda lock queues one run and
//! places the next occurrence. A record removed before its deadline never
//! receives the reference and stays silent.
//!
//! The scheduler only decides *when*. Executors take [`Run`]s from
//! [`Scheduler::advance`] and report each outcome through [`Scheduler::finish`].
#![forbid(unsafe_code)]

mod config;
pub use config::{Config, Edit, MAX_JITTER_SECS, PERIOD_SECS, Policy};

use indexmap::IndexMap;
use liftgate_timing_wheel::{Address, ReferenceWheel, Step, Ticket};
use serde::{Serialize, Serializer};
use std::{
    collections::{BTreeMap, VecDeque},
    hash::{BuildHasher, RandomState},
    num::NonZeroU64,
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
};

/// Events kept for the dashboard; older ones are dropped.
const HISTORY_LEN: usize = 128;

/// What the host wants scheduled under one job ID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Spec {
    pub group: String,
    /// Opaque version of the job's inputs. A change replaces the job and fences
    /// the result of any run still in flight.
    pub revision: String,
    /// Delay before the first run; `None` waits a full period.
    pub initial_secs: Option<u32>,
}

/// Longest reason kept with an outcome, in characters.
pub const REASON_CHARS: usize = 200;

/// Extra outcome data shown with a completion event.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Details {
    /// Per-target results, for example of one upgrade sweep.
    pub targets: Vec<Target>,
    /// Why the run failed or was deferred.
    pub reason: Option<String>,
}

/// One target's result within a run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Target {
    pub target: &'static str,
    pub outcome: &'static str,
    /// Why this target failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl Details {
    /// Details that only say why.
    #[must_use]
    pub fn because(reason: impl Into<String>) -> Self {
        Self {
            targets: Vec::new(),
            reason: Some(reason.into()),
        }
    }

    /// Every reason trimmed and cut to [`REASON_CHARS`], so the bounded history stays bounded.
    fn clipped(mut self) -> Self {
        let reasons = self.targets.iter_mut().filter_map(|t| t.reason.as_mut());
        for reason in reasons.chain(self.reason.as_mut()) {
            let mut chars = reason.trim().chars();
            let mut kept: String = chars.by_ref().take(REASON_CHARS).collect();
            if chars.next().is_some() {
                kept.push('…');
            }
            *reason = kept;
        }
        self
    }
}

/// What an executor reports for one [`Run`].
pub struct Completion {
    /// Stable outcome code, recorded as the event kind (`"ok"`, `"failed"`, …).
    pub status: &'static str,
    pub details: Option<Details>,
    /// Defer: replace the next regular deadline with a retry after this many
    /// seconds. A deferred attempt does not count as completed.
    pub retry_secs: Option<u32>,
}

impl From<&'static str> for Completion {
    fn from(status: &'static str) -> Self {
        Self {
            status,
            details: None,
            retry_secs: None,
        }
    }
}

impl Completion {
    /// A failed run and why.
    #[must_use]
    pub fn failed(reason: impl Into<String>) -> Self {
        Self {
            status: "failed",
            details: Some(Details::because(reason)),
            retry_secs: None,
        }
    }
}

/// One admitted execution. Hand it back to [`Scheduler::finish`].
#[derive(Debug)]
pub struct Run {
    pub group: Arc<str>,
    pub id: Arc<str>,
    pub revision: Arc<str>,
    token: u64,
    /// Policy version at dispatch; a retry request from an older one is ignored.
    epoch: u64,
}

/// Recurring jobs, their FIFO run queue and a bounded event history.
pub struct Scheduler {
    config: Arc<Config>,
    agenda: Arc<Mutex<Agenda>>,
    /// Expired occurrences, dropped after the agenda lock is released.
    expired: Vec<Occurrence>,
}

impl Scheduler {
    #[must_use]
    pub fn new(config: Config) -> Option<Self> {
        if !config.is_valid() {
            return None;
        }
        let timers = ReferenceWheel::new(config.slots, 0)?;
        let config = Arc::new(config);
        let agenda = Arc::new_cyclic(|this| {
            Mutex::new(Agenda {
                this: this.clone(),
                config: Arc::clone(&config),
                timers,
                jobs: IndexMap::new(),
                queue: VecDeque::new(),
                active: Vec::new(),
                history: History::default(),
                geometry_seq: 0,
                now: 0,
                tokens: 0,
                random: RandomState::new(),
            })
        });
        Some(Self {
            config,
            agenda,
            expired: Vec::new(),
        })
    }

    #[must_use]
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// The configuration after `edit`, or `None` for an invalid edit or an
    /// override of an unregistered job. Nothing changes until [`Self::configure`].
    #[must_use]
    pub fn edited_config(&self, edit: Edit) -> Option<Config> {
        let agenda = lock(&self.agenda);
        if let Edit::Task { id, .. } = &edit
            && !agenda.jobs.contains_key(id.as_str())
        {
            return None;
        }
        agenda.config.edited(edit)
    }

    /// Applies a new configuration at `now` (milliseconds). Jobs whose policy
    /// changed restart from `now`; a geometry change keeps every other deadline.
    pub fn configure(&mut self, config: Config, now: u64) {
        let mut agenda = lock(&self.agenda);
        agenda.configure(config, now);
        self.config = Arc::clone(&agenda.config);
    }

    /// Makes the registered jobs match `specs`. Unchanged jobs keep their deadlines.
    pub fn reconcile(&mut self, specs: BTreeMap<String, Spec>, now: u64) {
        lock(&self.agenda).reconcile(specs, now);
    }

    /// Advances the clock to `now` (milliseconds) and appends the runs that may start.
    pub fn advance(&mut self, now: u64, runs: &mut Vec<Run>) {
        lock(&self.agenda).tick(now, &mut self.expired);
        // Each drop re-locks the agenda to queue a run and place the next occurrence.
        self.expired.clear();
        lock(&self.agenda).dispatch(now, runs);
    }

    pub fn finish(&mut self, run: Run, result: impl Into<Completion>, now: u64) {
        lock(&self.agenda).finish(run, result.into(), now);
    }
}

impl Serialize for Scheduler {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        lock(&self.agenda).serialize(s)
    }
}

fn lock(agenda: &Mutex<Agenda>) -> MutexGuard<'_, Agenda> {
    agenda.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A registered job's identity, shared by all of its placements.
struct Task {
    name: Arc<str>,
    /// Weak, so pending placements never keep a dropped scheduler alive.
    agenda: Weak<Mutex<Agenda>>,
}

/// One placement of a task. Only expiry fills `expired`, which arms the drop.
struct Occurrence {
    token: u64,
    /// The wheel's reference and the bucket the placement left.
    expired: Option<(Arc<Task>, Option<Address>)>,
}

impl Drop for Occurrence {
    fn drop(&mut self) {
        if let Some((task, from)) = self.expired.take()
            && let Some(agenda) = task.agenda.upgrade()
        {
            lock(&agenda).expire(&task.name, self.token, from);
        }
    }
}

#[derive(Clone, Copy)]
enum Delay {
    Period,
    Initial(u32),
    Retry(u32),
}

#[derive(Serialize)]
struct Job {
    #[serde(skip)]
    task: Arc<Task>,
    #[serde(skip)]
    ticket: Option<Ticket>,
    /// Token of the pending occurrence; a stale record never delivers.
    #[serde(skip)]
    token: u64,
    /// Policy version, bumped by edits.
    #[serde(skip)]
    epoch: u64,
    #[serde(skip)]
    revision: Arc<str>,
    #[serde(skip)]
    initial_secs: Option<u32>,
    /// Requested deadline in milliseconds; `due` is the tick boundary that serves it.
    #[serde(skip)]
    deadline: Option<u64>,
    group: Arc<str>,
    policy: Policy,
    /// Base delay of the pending deadline (period, first run or retry).
    delay_secs: u32,
    jitter: u32,
    initial: bool,
    retry: bool,
    due: Option<NonZeroU64>,
    bucket: Option<Address>,
    queued: bool,
    /// Token of the run in flight.
    running: Option<NonZeroU64>,
    last: Option<&'static str>,
    /// When `last` arrived, in scheduler milliseconds.
    last_at: Option<u64>,
    completed: u64,
    details: Option<Arc<Details>>,
}

impl Job {
    fn new(task: Arc<Task>, spec: &Spec, policy: Policy) -> Self {
        Self {
            task,
            ticket: None,
            token: 0,
            epoch: 0,
            revision: spec.revision.as_str().into(),
            initial_secs: spec.initial_secs,
            deadline: None,
            group: spec.group.as_str().into(),
            policy,
            delay_secs: 0,
            jitter: 0,
            initial: false,
            retry: false,
            due: None,
            bucket: None,
            queued: false,
            running: None,
            last: None,
            last_at: None,
            completed: 0,
            details: None,
        }
    }

    fn matches(&self, spec: &Spec) -> bool {
        *self.group == *spec.group
            && *self.revision == *spec.revision
            && self.initial_secs == spec.initial_secs
    }
}

/// Lifecycle steps, plus the outcome codes executors report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EventKind {
    Added,
    Scheduled,
    /// Scheduled as a retry, replacing the regular deadline.
    Retry,
    /// Moved to a finer bucket without running.
    Cascade,
    Queued,
    /// Expired while already queued or running; coalesced.
    Skipped,
    Running,
    Finished(&'static str),
    Paused,
    Removed,
    Configured,
}

impl EventKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Added => "added",
            Self::Scheduled => "scheduled",
            Self::Retry => "retry",
            Self::Cascade => "cascade",
            Self::Queued => "queued",
            Self::Skipped => "skipped",
            Self::Running => "running",
            Self::Finished(status) => status,
            Self::Paused => "paused",
            Self::Removed => "removed",
            Self::Configured => "configured",
        }
    }
}

impl Serialize for EventKind {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

#[derive(Serialize)]
struct Event {
    seq: u64,
    at: u64,
    id: Arc<str>,
    kind: EventKind,
    initial: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    from: Option<Address>,
    #[serde(skip_serializing_if = "Option::is_none")]
    to: Option<Address>,
    due: Option<NonZeroU64>,
    jitter: u32,
    details: Option<Arc<Details>>,
}

#[derive(Default)]
struct History {
    events: VecDeque<Event>,
    seq: u64,
}

impl History {
    /// Appends an event about `job` and returns it for the caller to add bucket
    /// addresses or details.
    fn record(&mut self, kind: EventKind, job: &Job, at: u64) -> &mut Event {
        let event = self.push(kind, Arc::clone(&job.task.name), at);
        event.initial = matches!(kind, EventKind::Scheduled | EventKind::Queued) && job.initial;
        event.due = job.due;
        event.jitter = job.jitter;
        event
    }

    fn push(&mut self, kind: EventKind, id: Arc<str>, at: u64) -> &mut Event {
        self.seq += 1;
        if self.events.len() == HISTORY_LEN {
            self.events.pop_front();
        }
        self.events.push_back_mut(Event {
            seq: self.seq,
            at,
            id,
            kind,
            initial: false,
            from: None,
            to: None,
            due: None,
            jitter: 0,
            details: None,
        })
    }
}

struct Active {
    token: u64,
    name: Arc<str>,
}

struct Agenda {
    this: Weak<Mutex<Agenda>>,
    config: Arc<Config>,
    timers: ReferenceWheel<Task, Occurrence>,
    jobs: IndexMap<Arc<str>, Job>,
    queue: VecDeque<Arc<str>>,
    /// Runs in flight, including those of jobs removed since dispatch.
    active: Vec<Active>,
    history: History,
    /// First event sequence number recorded under the current wheel geometry.
    geometry_seq: u64,
    /// Latest clock reading, used when an occurrence is delivered.
    now: u64,
    /// Source of occurrence and run tokens.
    tokens: u64,
    random: RandomState,
}

impl Serialize for Agenda {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Snapshot<'a> {
            config: &'a Config,
            cursor: u64,
            levels: u8,
            geometry_seq: u64,
            jobs: &'a IndexMap<Arc<str>, Job>,
            events: &'a VecDeque<Event>,
        }
        Snapshot {
            config: &self.config,
            cursor: self.timers.cursor(),
            levels: self.timers.levels(),
            geometry_seq: self.geometry_seq,
            jobs: &self.jobs,
            events: &self.history.events,
        }
        .serialize(s)
    }
}

impl Agenda {
    fn next_token(&mut self) -> u64 {
        self.tokens += 1;
        self.tokens
    }

    fn reconcile(&mut self, specs: BTreeMap<String, Spec>, now: u64) {
        let before = self.jobs.len();
        self.jobs.retain(|name, job| {
            if specs.get(&**name).is_some_and(|spec| job.matches(spec)) {
                return true;
            }
            if let Some(ticket) = job.ticket.take() {
                self.timers.remove(&ticket);
            }
            self.history.record(EventKind::Removed, job, now).from = job.bucket;
            false
        });
        if self.jobs.len() != before {
            self.queue.retain(|name| self.jobs.contains_key(name));
        }
        if self.jobs.is_empty() {
            self.jobs.reserve_exact(specs.len());
        }
        for (name, spec) in specs {
            if self.jobs.contains_key(name.as_str()) {
                continue;
            }
            let Some(policy) = self.config.policy(&name, &spec.group) else {
                continue;
            };
            let task = Arc::new(Task {
                name: name.into(),
                agenda: self.this.clone(),
            });
            let job = Job::new(task, &spec, policy);
            self.history.record(EventKind::Added, &job, now);
            let (index, _) = self.jobs.insert_full(Arc::clone(&job.task.name), job);
            let delay = spec.initial_secs.map_or(Delay::Period, Delay::Initial);
            self.schedule(index, now, delay);
        }
    }

    /// Re-buckets pending deadlines on a geometry change and restarts jobs whose
    /// policy changed. Superseded occurrences never fire.
    fn configure(&mut self, config: Config, now: u64) {
        if !config.is_valid() || !config.defaults.keys().eq(self.config.defaults.keys()) {
            return;
        }
        let mut previous = None;
        if config.slots != self.config.slots || config.tick_ms != self.config.tick_ms {
            let Some(timers) = ReferenceWheel::new(config.slots, now / config.tick_ms) else {
                return;
            };
            previous = Some(std::mem::replace(&mut self.timers, timers));
            self.geometry_seq = self.history.seq + 1;
            for job in self.jobs.values_mut() {
                job.bucket = None;
            }
        }
        self.config = Arc::new(config);
        self.history.push(EventKind::Configured, Arc::from(""), now);
        for index in 0..self.jobs.len() {
            let Some((_, job)) = self.jobs.get_index_mut(index) else {
                continue;
            };
            let Some(policy) = self.config.policy(&job.task.name, &job.group) else {
                continue;
            };
            if policy != job.policy {
                // Resuming a paused job honours its first-run delay again.
                let delay = match job.initial_secs {
                    Some(secs) if !job.policy.enabled => Delay::Initial(secs),
                    _ => Delay::Period,
                };
                job.epoch += 1;
                job.policy = policy;
                job.queued = false;
                self.schedule(index, now, delay);
            } else if let Some(old) = previous.as_mut()
                && let Some(deadline) = job.deadline
                && let Some((occurrence, _)) = job.ticket.take().and_then(|t| old.remove(&t))
            {
                self.place(index, deadline, now, occurrence);
            }
        }
        self.queue
            .retain(|name| self.jobs.get(name).is_some_and(|job| job.queued));
    }

    /// Replaces the job's pending occurrence with one after `delay` plus jitter.
    fn schedule(&mut self, index: usize, now: u64, delay: Delay) {
        let token = self.next_token();
        let Some((_, job)) = self.jobs.get_index_mut(index) else {
            return;
        };
        if let Some(ticket) = job.ticket.take() {
            self.timers.remove(&ticket);
        }
        job.token = token;
        let enabled = job.policy.enabled;
        job.initial = enabled && matches!(delay, Delay::Initial(_));
        job.retry = enabled && matches!(delay, Delay::Retry(_));
        if !enabled {
            job.deadline = None;
            job.due = None;
            job.jitter = 0;
            let from = job.bucket.take();
            self.history.record(EventKind::Paused, job, now).from = from;
            return;
        }
        let secs = match delay {
            Delay::Period => job.policy.period_secs,
            Delay::Initial(secs) | Delay::Retry(secs) => secs,
        };
        let max_jitter = job.policy.jitter_secs.min(secs);
        job.delay_secs = secs;
        job.jitter = match max_jitter {
            0 => 0,
            max => {
                let draw = self.random.hash_one(token) % (u64::from(max) + 1);
                u32::try_from(draw).unwrap_or(max)
            }
        };
        let deadline = now.saturating_add(1_000 * (u64::from(secs) + u64::from(job.jitter)));
        let occurrence = Occurrence {
            token,
            expired: None,
        };
        self.place(index, deadline, now, occurrence);
    }

    /// Puts `occurrence` in the bucket serving `deadline` (milliseconds): rounded
    /// up to a tick boundary so it never fires early, and at least one tick ahead.
    fn place(&mut self, index: usize, deadline: u64, now: u64, occurrence: Occurrence) {
        let tick_ms = self.config.tick_ms;
        let tick = deadline.div_ceil(tick_ms).max(self.timers.cursor() + 1);
        let Some((_, job)) = self.jobs.get_index_mut(index) else {
            return;
        };
        let Some((ticket, bucket)) = self.timers.insert_at(tick, occurrence, &job.task) else {
            return;
        };
        job.ticket = Some(ticket);
        job.bucket = Some(bucket);
        job.deadline = Some(deadline);
        job.due = NonZeroU64::new(tick.saturating_mul(tick_ms));
        let kind = if job.retry {
            EventKind::Retry
        } else {
            EventKind::Scheduled
        };
        self.history.record(kind, job, now).to = Some(bucket);
    }

    /// Moves the wheel to `now`. Expired occurrences go to `expired` for the
    /// caller to drop once this agenda is unlocked.
    fn tick(&mut self, now: u64, expired: &mut Vec<Occurrence>) {
        self.now = self.now.max(now);
        let Self {
            timers,
            jobs,
            history,
            config,
            ..
        } = self;
        timers.advance(now / config.tick_ms, |step| match step {
            Step::Cascade { entry, to, .. } => {
                if let Some(job) = jobs.get_mut(&entry.name) {
                    let from = job.bucket.replace(to);
                    let event = history.record(EventKind::Cascade, job, now);
                    event.from = from;
                    event.to = Some(to);
                }
            }
            Step::Expire { mut tag, entry } => {
                let from = jobs
                    .get_mut(&entry.name)
                    .filter(|job| Arc::ptr_eq(&job.task, &entry))
                    .and_then(|job| {
                        job.ticket = None;
                        job.deadline = None;
                        job.due = None;
                        job.bucket.take()
                    });
                tag.expired = Some((entry, from));
                expired.push(tag);
            }
        });
    }

    /// Delivers an expired occurrence: queue one run unless the job is already
    /// queued or running (missed periods coalesce), then place the next period.
    fn expire(&mut self, name: &str, token: u64, from: Option<Address>) {
        let Some((index, _, job)) = self.jobs.get_full_mut(name) else {
            return;
        };
        if job.token != token {
            return;
        }
        let kind = if job.queued || job.running.is_some() {
            EventKind::Skipped
        } else {
            job.queued = true;
            self.queue.push_back(Arc::clone(&job.task.name));
            EventKind::Queued
        };
        self.history.record(kind, job, self.now).from = from;
        self.schedule(index, self.now, Delay::Period);
    }

    /// Starts queued jobs in FIFO order while workers are free. A job whose
    /// replaced revision is still running waits at the back of the queue.
    fn dispatch(&mut self, now: u64, runs: &mut Vec<Run>) {
        let free = self.config.concurrency.saturating_sub(self.active.len());
        runs.reserve(free.min(self.queue.len()));
        for _ in 0..self.queue.len() {
            if self.active.len() >= self.config.concurrency {
                break;
            }
            let Some(name) = self.queue.pop_front() else {
                break;
            };
            if self.active.iter().any(|run| run.name == name) {
                self.queue.push_back(name);
                continue;
            }
            let token = self.next_token();
            let Some(job) = self.jobs.get_mut(&name) else {
                continue;
            };
            job.queued = false;
            job.running = NonZeroU64::new(token);
            self.history.record(EventKind::Running, job, now);
            runs.push(Run {
                group: Arc::clone(&job.group),
                id: Arc::clone(&name),
                revision: Arc::clone(&job.revision),
                token,
                epoch: job.epoch,
            });
            self.active.push(Active { token, name });
        }
    }

    /// Frees the worker and records the outcome. A result for a removed or
    /// replaced job only frees the worker.
    fn finish(&mut self, run: Run, result: Completion, now: u64) {
        let Some(position) = self.active.iter().position(|a| a.token == run.token) else {
            return;
        };
        self.active.swap_remove(position);
        let Some((index, _, job)) = self.jobs.get_full_mut(&run.id) else {
            return;
        };
        if job.running != NonZeroU64::new(run.token) {
            return;
        }
        job.running = None;
        job.last = Some(result.status);
        job.last_at = Some(now);
        let details = result.details.map(|details| Arc::new(details.clipped()));
        job.details.clone_from(&details);
        if result.retry_secs.is_none() {
            job.completed += 1;
        }
        self.history
            .record(EventKind::Finished(result.status), job, now)
            .details = details;
        // An edit during the run already placed a deadline under the new policy.
        if let Some(secs) = result.retry_secs
            && job.policy.enabled
            && job.epoch == run.epoch
        {
            self.schedule(index, now, Delay::Retry(secs));
        }
    }
}

#[cfg(test)]
mod tests;
