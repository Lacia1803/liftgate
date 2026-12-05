//! Persisted scheduling settings (`scheduler.json`) and the edits the dashboard applies.
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, ops::RangeInclusive};

/// Accepted base periods, in seconds.
pub const PERIOD_SECS: RangeInclusive<u32> = 15..=86_400;
/// Largest random delay, in seconds. A delay also never exceeds its period.
pub const MAX_JITTER_SECS: u32 = 3_600;
const TICK_MS: RangeInclusive<u64> = 250..=5_000;
const SLOTS: [u64; 4] = [32, 64, 128, 256];
const CONCURRENCY: RangeInclusive<usize> = 1..=8;
const MAX_OVERRIDES: usize = 1_024;
const MAX_ID_LEN: usize = 256;

/// Run every `period_secs`, plus a random `0..=jitter_secs` drawn for each deadline.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub enabled: bool,
    pub period_secs: u32,
    pub jitter_secs: u32,
}

impl Policy {
    #[must_use]
    pub const fn every(period_secs: u32, jitter_secs: u32) -> Self {
        Self {
            enabled: true,
            period_secs,
            jitter_secs,
        }
    }

    fn is_valid(self) -> bool {
        PERIOD_SECS.contains(&self.period_secs)
            && self.jitter_secs <= self.period_secs.min(MAX_JITTER_SECS)
    }
}

/// Wheel geometry, worker limit, a policy per job group and optional per-job overrides.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub tick_ms: u64,
    /// Slots of the finest ring.
    pub slots: u64,
    /// Jobs allowed to run at once.
    pub concurrency: usize,
    pub defaults: BTreeMap<String, Policy>,
    pub overrides: BTreeMap<String, Policy>,
}

impl Config {
    /// One-second ticks, 64 slots and three workers.
    #[must_use]
    pub fn new(defaults: BTreeMap<String, Policy>) -> Self {
        Self {
            tick_ms: 1_000,
            slots: 64,
            concurrency: 3,
            defaults,
            overrides: BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn is_valid(&self) -> bool {
        TICK_MS.contains(&self.tick_ms)
            && SLOTS.contains(&self.slots)
            && CONCURRENCY.contains(&self.concurrency)
            && self.overrides.len() <= MAX_OVERRIDES
            && self
                .defaults
                .iter()
                .chain(&self.overrides)
                .all(|(id, policy)| id.len() <= MAX_ID_LEN && policy.is_valid())
    }

    /// The job's override, else its group's default.
    #[must_use]
    pub fn policy(&self, id: &str, group: &str) -> Option<Policy> {
        self.overrides
            .get(id)
            .or_else(|| self.defaults.get(group))
            .copied()
    }

    /// This configuration with `edit` applied, or `None` when the edit names an
    /// unknown group, resets a missing override or leaves a setting out of range.
    /// Task overrides are not checked against registered jobs here.
    #[must_use]
    pub fn edited(&self, edit: Edit) -> Option<Self> {
        let mut next = self.clone();
        match edit {
            Edit::Wheel {
                tick_ms,
                slots,
                concurrency,
            } => {
                next.tick_ms = tick_ms;
                next.slots = slots;
                next.concurrency = concurrency;
            }
            Edit::Group { id, policy } => *next.defaults.get_mut(&id)? = policy,
            Edit::Task { id, policy } => {
                next.overrides.insert(id, policy);
            }
            Edit::Reset { id } => {
                next.overrides.remove(&id)?;
            }
        }
        next.is_valid().then_some(next)
    }
}

/// One dashboard change, tagged by `type`.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Edit {
    Wheel {
        tick_ms: u64,
        slots: u64,
        concurrency: usize,
    },
    /// Replace a group's default policy.
    Group { id: String, policy: Policy },
    /// Override one registered job.
    Task { id: String, policy: Policy },
    /// Drop a job's override so it follows its group again.
    Reset { id: String },
}
