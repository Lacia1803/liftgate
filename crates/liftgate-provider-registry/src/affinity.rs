//! Caller session → provider pins, so changing the active provider never hijacks a running session.
//!
//! Keys are caller-owned identifiers (`sess:id:…` session headers, `sess:thread:…` Codex threads,
//! Claude Code `metadata.user_id`, `resp:…` response ids and `conv:…` first-exchange anchors).

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;

use liftgate_types::config::ModelId;
use liftgate_types::provider::{OptimizationPolicy, ProviderId};
use liftgate_types::route::RouteId;
use serde::{Deserialize, Serialize};

use crate::persist::read_json_lenient;

/// Maximum number of pinned session keys kept in memory and on disk.
pub const MAX_SESSION_AFFINITY_ENTRIES: usize = 2_048;
/// Pins unused for longer than this (7 days) expire.
pub const SESSION_AFFINITY_TTL_SECS: u64 = 7 * 24 * 60 * 60;
/// Longest accepted affinity key, prefix included.
const MAX_AFFINITY_KEY_BYTES: usize = 320;

/// Persisted provider/route/model binding for a caller session key.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SessionAffinityEntry {
    key: String,
    provider_id: ProviderId,
    optimization: OptimizationPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    route_id: Option<RouteId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<ModelId>,
    updated_at_secs: u64,
}

/// Live session affinity binding returned by [`SessionAffinityStore::lookup`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SessionAffinityBinding {
    pub(crate) provider_id: ProviderId,
    pub(crate) optimization: OptimizationPolicy,
    pub(crate) route_id: Option<RouteId>,
    pub(crate) model: Option<ModelId>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct StoredSessionAffinityFile {
    #[serde(default)]
    entries: Vec<SessionAffinityEntry>,
}

/// Bounded LRU of session pins with TTL expiry.
#[derive(Debug, Default)]
pub(crate) struct SessionAffinityStore {
    order: VecDeque<String>,
    entries: HashMap<String, SessionAffinityEntry>,
    disk_path: Option<PathBuf>,
}

impl SessionAffinityStore {
    pub(crate) fn load_from_path(path: PathBuf) -> Self {
        let mut store = Self {
            order: VecDeque::new(),
            entries: HashMap::new(),
            disk_path: Some(path.clone()),
        };
        let now = unix_now_secs();
        if let Some(stored) = read_json_lenient::<StoredSessionAffinityFile>(&path) {
            for entry in stored.entries {
                if entry.key.is_empty()
                    || now.saturating_sub(entry.updated_at_secs) > SESSION_AFFINITY_TTL_SECS
                {
                    continue;
                }
                store.insert_in_memory(entry, true);
            }
        }
        store
    }

    /// Returns the first live pin among `keys` (refreshing its LRU position and TTL).
    pub(crate) fn lookup(&mut self, keys: &[String]) -> Option<SessionAffinityBinding> {
        let now = unix_now_secs();
        for key in keys {
            let expired = self
                .entries
                .get(key)
                .is_some_and(|e| now.saturating_sub(e.updated_at_secs) > SESSION_AFFINITY_TTL_SECS);
            if expired {
                self.entries.remove(key);
                self.order.retain(|k| k != key);
                continue;
            }
            if let Some(entry) = self.entries.get_mut(key) {
                entry.updated_at_secs = now;
                let out = SessionAffinityBinding {
                    provider_id: entry.provider_id.clone(),
                    optimization: entry.optimization.clone(),
                    route_id: entry.route_id.clone(),
                    model: entry.model.clone(),
                };
                self.order.retain(|k| k != key);
                self.order.push_back(key.clone());
                return Some(out);
            }
        }
        None
    }

    /// Pins `keys`; returns the snapshot to persist when anything changed.
    pub(crate) fn bind_keys(
        &mut self,
        keys: &[String],
        provider_id: &ProviderId,
        optimization: &OptimizationPolicy,
        route_id: Option<&RouteId>,
        model: Option<&ModelId>,
        overwrite_existing: bool,
    ) -> Option<(PathBuf, StoredSessionAffinityFile)> {
        let now = unix_now_secs();
        let mut mutated = false;
        for key in keys {
            if key.is_empty() || key.len() > MAX_AFFINITY_KEY_BYTES {
                continue;
            }
            if !overwrite_existing && let Some(existing) = self.entries.get_mut(key) {
                existing.updated_at_secs = now;
                continue;
            }
            let changed = self.entries.get(key).is_none_or(|prev| {
                &prev.provider_id != provider_id
                    || &prev.optimization != optimization
                    || prev.route_id.as_ref() != route_id
                    || prev.model.as_ref() != model
            });
            self.insert_in_memory(
                SessionAffinityEntry {
                    key: key.clone(),
                    provider_id: provider_id.clone(),
                    optimization: optimization.clone(),
                    route_id: route_id.cloned(),
                    model: model.cloned(),
                    updated_at_secs: now,
                },
                overwrite_existing,
            );
            mutated |= changed;
        }
        if !mutated {
            return None;
        }
        let path = self.disk_path.clone()?;
        let entries = self
            .order
            .iter()
            .filter_map(|key| self.entries.get(key).cloned())
            .collect();
        Some((path, StoredSessionAffinityFile { entries }))
    }

    fn insert_in_memory(&mut self, entry: SessionAffinityEntry, overwrite_existing: bool) {
        if self.entries.contains_key(&entry.key) {
            if !overwrite_existing {
                return;
            }
            self.order.retain(|k| k != &entry.key);
        } else if self.entries.len() >= MAX_SESSION_AFFINITY_ENTRIES
            && let Some(oldest) = self.order.pop_front()
        {
            self.entries.remove(&oldest);
        }
        self.order.push_back(entry.key.clone());
        self.entries.insert(entry.key.clone(), entry);
    }
}

/// Appends `prefix + raw` to `out` when `raw` is a plausible caller id (4–256 bytes, no control
/// characters) and not already present.
pub fn push_affinity_key(out: &mut Vec<String>, prefix: &str, raw: &str) {
    let trimmed = raw.trim();
    if trimmed.len() < 4 || trimmed.len() > 256 || trimmed.chars().any(char::is_control) {
        return;
    }
    let key = format!("{prefix}{trimmed}");
    if !out.contains(&key) {
        out.push(key);
    }
}

pub(crate) fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pins_are_sticky_unless_overwritten_and_bounded() {
        let mut store = SessionAffinityStore::default();
        let keys = vec!["sess:id:abcd".to_owned()];
        let opt = OptimizationPolicy::optimized();
        let route_id = RouteId::try_new("coding").unwrap();
        let model = ModelId::try_new("gpt-5.4").unwrap();
        assert!(store.lookup(&keys).is_none());
        store.bind_keys(
            &keys,
            &ProviderId::openai(),
            &opt,
            Some(&route_id),
            Some(&model),
            false,
        );
        store.bind_keys(&keys, &ProviderId::anthropic(), &opt, None, None, false);
        assert_eq!(
            store.lookup(&keys),
            Some(SessionAffinityBinding {
                provider_id: ProviderId::openai(),
                optimization: opt.clone(),
                route_id: Some(route_id),
                model: Some(model),
            })
        );
        store.bind_keys(&keys, &ProviderId::anthropic(), &opt, None, None, true);
        assert_eq!(
            store.lookup(&keys).map(|b| b.provider_id),
            Some(ProviderId::anthropic())
        );

        for i in 0..(MAX_SESSION_AFFINITY_ENTRIES + 10) {
            store.bind_keys(
                &[format!("k{i}")],
                &ProviderId::agy(),
                &opt,
                None,
                None,
                false,
            );
        }
        assert_eq!(store.entries.len(), MAX_SESSION_AFFINITY_ENTRIES);
        assert_eq!(store.order.len(), MAX_SESSION_AFFINITY_ENTRIES);
    }

    #[test]
    fn legacy_affinity_file_without_route_or_model_loads_cleanly() {
        let dir = std::env::temp_dir().join(format!("lg-affinity-legacy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session-affinity.json");
        let now = unix_now_secs();
        let opt_json = serde_json::to_string(&OptimizationPolicy::optimized()).unwrap();
        let legacy_json = format!(
            r#"{{
                "entries": [
                    {{
                        "key": "sess:id:legacy-1",
                        "provider_id": "openai",
                        "optimization": {opt_json},
                        "updated_at_secs": {now}
                    }}
                ]
            }}"#
        );
        std::fs::write(&path, legacy_json).unwrap();

        let mut store = SessionAffinityStore::load_from_path(path);
        let binding = store
            .lookup(&["sess:id:legacy-1".to_owned()])
            .expect("legacy entry should load");
        assert_eq!(binding.provider_id, ProviderId::openai());
        assert_eq!(binding.optimization, OptimizationPolicy::optimized());
        assert_eq!(binding.route_id, None);
        assert_eq!(binding.model, None);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn affinity_keys_reject_noise() {
        let mut out = Vec::new();
        push_affinity_key(&mut out, "sess:id:", "ab");
        push_affinity_key(&mut out, "sess:id:", "bad\u{7}id");
        push_affinity_key(&mut out, "sess:id:", " good-id ");
        push_affinity_key(&mut out, "sess:id:", "good-id");
        assert_eq!(out, vec!["sess:id:good-id".to_owned()]);
    }
}
