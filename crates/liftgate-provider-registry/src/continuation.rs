//! State that native (stateless HTTP) and stateful-dialect providers need across HTTP turns:
//! `previous_response_id` history, Gemini thought signatures, and Anthropic signed thinking.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;

use liftgate_types::canonical::{
    CanonicalMessage, CanonicalPart, CanonicalRole, CanonicalToolSpec, ProtocolDeveloperSlot,
};
use liftgate_types::harness_prompt::DetectedHarness;
use serde::{Deserialize, Serialize};

use crate::persist::read_json_lenient;
use crate::registry::SignatureScope;

/// Continuations kept in memory.
pub const MAX_CACHED_CONTINUATIONS: usize = 256;
/// Newest continuations written to `continuations.json`.
pub const MAX_PERSISTED_CONTINUATIONS: usize = 64;
/// Byte budget of `continuations.json` (the newest entry is always kept).
pub const MAX_PERSISTED_CONTINUATIONS_BYTES: usize = 8 * 1024 * 1024;
/// Inline images larger than this are replaced by a text marker on disk.
pub const MAX_PERSISTED_IMAGE_BASE64_BYTES: usize = 256 * 1024;
/// Gemini thought signatures / Anthropic thinking blocks kept per cache.
pub const MAX_CACHED_THOUGHT_SIGNATURES: usize = 2_048;

const _: () = assert!(
    MAX_PERSISTED_CONTINUATIONS <= MAX_CACHED_CONTINUATIONS,
    "only cached continuations can be persisted"
);

/// Conversation state of a completed response, restored when a client continues it with
/// `previous_response_id` and only sends the new turn.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StoredResponseContinuation {
    pub messages: Vec<CanonicalMessage>,
    #[serde(default)]
    pub developer_slots: Vec<ProtocolDeveloperSlot>,
    #[serde(default)]
    pub client_tools: Vec<CanonicalToolSpec>,
    #[serde(default)]
    pub detected_harness: Option<DetectedHarness>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct PersistedContinuationRecord {
    response_id: String,
    entry: StoredResponseContinuation,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct StoredContinuationsFile {
    #[serde(default)]
    entries: Vec<PersistedContinuationRecord>,
}

fn scrub_continuation_for_disk(entry: &StoredResponseContinuation) -> StoredResponseContinuation {
    let messages = entry
        .messages
        .iter()
        .map(|msg| CanonicalMessage {
            role: msg.role,
            parts: msg
                .parts
                .iter()
                .map(|part| match part {
                    CanonicalPart::ImageBase64 { media_type, data }
                        if data.len() > MAX_PERSISTED_IMAGE_BASE64_BYTES =>
                    {
                        CanonicalPart::Text(format!(
                            "[omitted persisted image ({media_type}, {} bytes)]",
                            data.len()
                        ))
                    }
                    other => other.clone(),
                })
                .collect(),
        })
        .collect();
    StoredResponseContinuation {
        messages,
        developer_slots: entry.developer_slots.clone(),
        client_tools: entry.client_tools.clone(),
        detected_harness: entry.detected_harness,
    }
}

fn estimate_continuation_disk_bytes(entry: &StoredResponseContinuation) -> usize {
    let msg_bytes: usize = entry
        .messages
        .iter()
        .flat_map(|m| m.parts.iter())
        .map(|p| match p {
            CanonicalPart::Text(t) | CanonicalPart::Reasoning(t) => t.len(),
            CanonicalPart::SignedThinking {
                thinking,
                signature,
            } => thinking.len().saturating_add(signature.len()),
            CanonicalPart::RedactedThinking { data } => data.len(),
            CanonicalPart::ImageBase64 { media_type, data } => {
                media_type.len().saturating_add(data.len())
            }
            CanonicalPart::ToolCall {
                call_id,
                name,
                arguments,
                ..
            } => call_id
                .len()
                .saturating_add(name.len())
                .saturating_add(arguments.len()),
            CanonicalPart::ToolResult {
                call_id, output, ..
            } => call_id.len().saturating_add(output.len()),
        })
        .sum();
    let slot_bytes: usize = entry
        .developer_slots
        .iter()
        .map(ProtocolDeveloperSlot::estimated_heap_bytes)
        .sum();
    msg_bytes.saturating_add(slot_bytes).saturating_add(256)
}

/// Returns `true` when `messages` already carry the assistant turn(s) that every tool result
/// answers, i.e. the client resent its full history and no stored continuation is needed.
#[must_use]
pub fn is_self_contained_continuation(messages: &[CanonicalMessage]) -> bool {
    let mut has_assistant_turn = false;
    let mut assistant_call_stems = HashSet::new();
    for msg in messages
        .iter()
        .filter(|m| m.role == CanonicalRole::Assistant)
    {
        has_assistant_turn = true;
        for part in &msg.parts {
            if let CanonicalPart::ToolCall { call_id, .. } = part {
                assistant_call_stems.insert(normalize_tool_call_stem(call_id));
            }
        }
    }
    has_assistant_turn
        && messages.iter().flat_map(|m| m.parts.iter()).all(|part| {
            !matches!(part, CanonicalPart::ToolResult { call_id, .. }
                if !assistant_call_stems.contains(normalize_tool_call_stem(call_id)))
        })
}

/// Bounded response-id → conversation store, persisted newest-first within a byte budget.
#[derive(Debug, Default)]
pub(crate) struct ResponseContinuationStore {
    order: VecDeque<String>,
    by_id: HashMap<String, StoredResponseContinuation>,
    persist_path: Option<PathBuf>,
}

impl ResponseContinuationStore {
    pub(crate) fn load_from_path(path: PathBuf) -> Self {
        let mut store = Self {
            order: VecDeque::new(),
            by_id: HashMap::new(),
            persist_path: Some(path.clone()),
        };
        if let Some(stored) = read_json_lenient::<StoredContinuationsFile>(&path) {
            for rec in stored.entries {
                if !rec.response_id.is_empty() {
                    store.insert_in_memory(rec.response_id, rec.entry);
                }
            }
        }
        store
    }

    /// Inserts `entry` and returns the on-disk snapshot to write (outside any lock).
    pub(crate) fn insert(
        &mut self,
        response_id: String,
        entry: StoredResponseContinuation,
    ) -> Option<(PathBuf, StoredContinuationsFile)> {
        self.insert_in_memory(response_id, entry);
        let path = self.persist_path.clone()?;
        Some((path, self.disk_snapshot()))
    }

    fn insert_in_memory(&mut self, response_id: String, entry: StoredResponseContinuation) {
        if self.by_id.contains_key(&response_id) {
            self.order.retain(|existing| existing != &response_id);
        } else if self.order.len() >= MAX_CACHED_CONTINUATIONS
            && let Some(evicted) = self.order.pop_front()
        {
            self.by_id.remove(&evicted);
        }
        self.order.push_back(response_id.clone());
        self.by_id.insert(response_id, entry);
    }

    fn disk_snapshot(&self) -> StoredContinuationsFile {
        let mut kept_rev = Vec::with_capacity(self.order.len().min(MAX_PERSISTED_CONTINUATIONS));
        let mut total_bytes = 0usize;
        for resp_id in self.order.iter().rev() {
            if kept_rev.len() >= MAX_PERSISTED_CONTINUATIONS {
                break;
            }
            let Some(entry) = self.by_id.get(resp_id) else {
                continue;
            };
            let scrubbed = scrub_continuation_for_disk(entry);
            let est = estimate_continuation_disk_bytes(&scrubbed).saturating_add(resp_id.len());
            if !kept_rev.is_empty()
                && total_bytes.saturating_add(est) > MAX_PERSISTED_CONTINUATIONS_BYTES
            {
                break;
            }
            total_bytes = total_bytes.saturating_add(est);
            kept_rev.push(PersistedContinuationRecord {
                response_id: resp_id.clone(),
                entry: scrubbed,
            });
        }
        kept_rev.reverse();
        StoredContinuationsFile { entries: kept_rev }
    }

    pub(crate) fn get(&self, response_id: &str) -> Option<StoredResponseContinuation> {
        self.by_id.get(response_id).cloned()
    }
}

/// Strips the `toolu_` / `call_` prefix harnesses add when rewriting provider call ids.
#[must_use]
pub fn normalize_tool_call_stem(call_id: &str) -> &str {
    call_id
        .strip_prefix("toolu_")
        .or_else(|| call_id.strip_prefix("call_"))
        .unwrap_or(call_id)
}

/// Looks `call_id` up verbatim, then by stem, then under either harness prefix.
#[must_use]
pub fn lookup_by_call_id_or_stem<'a, V>(
    map: &'a HashMap<String, V>,
    call_id: &str,
) -> Option<&'a V> {
    if let Some(v) = map.get(call_id) {
        return Some(v);
    }
    let stem = normalize_tool_call_stem(call_id);
    map.get(stem)
        .or_else(|| map.get(&format!("call_{stem}")))
        .or_else(|| map.get(&format!("toolu_{stem}")))
}

/// Bounded FIFO map keyed by provider tool-call id.
#[derive(Debug)]
pub(crate) struct CallIdCache<V> {
    order: VecDeque<(SignatureScope, String)>,
    scopes: HashMap<SignatureScope, HashMap<String, V>>,
}

impl<V> Default for CallIdCache<V> {
    fn default() -> Self {
        Self {
            order: VecDeque::new(),
            scopes: HashMap::new(),
        }
    }
}

impl<V> CallIdCache<V> {
    pub(crate) fn insert(&mut self, scope: SignatureScope, call_id: String, value: V) {
        if call_id.is_empty() {
            return;
        }
        if let Some(existing) = self
            .scopes
            .get_mut(&scope)
            .and_then(|calls| calls.get_mut(&call_id))
        {
            *existing = value;
            return;
        }
        if self.order.len() >= MAX_CACHED_THOUGHT_SIGNATURES
            && let Some((old_scope, oldest)) = self.order.pop_front()
            && let Some(calls) = self.scopes.get_mut(&old_scope)
        {
            calls.remove(&oldest);
            if calls.is_empty() {
                self.scopes.remove(&old_scope);
            }
        }
        self.order.push_back((scope, call_id.clone()));
        self.scopes.entry(scope).or_default().insert(call_id, value);
    }

    fn lookup(&self, scope: SignatureScope, call_id: &str) -> Option<&V> {
        lookup_by_call_id_or_stem(self.scopes.get(&scope)?, call_id)
    }
}

pub(crate) type ThoughtSignatureCache = CallIdCache<String>;

/// Collects the cached signature of every tool call in `messages`.
pub(crate) fn collect_signatures_for(
    cache: &ThoughtSignatureCache,
    scope: SignatureScope,
    messages: &[CanonicalMessage],
) -> HashMap<String, String> {
    messages
        .iter()
        .flat_map(|msg| msg.parts.iter())
        .filter_map(|part| match part {
            CanonicalPart::ToolCall { call_id, .. } => cache
                .lookup(scope, call_id)
                .map(|sig| (call_id.clone(), sig.clone())),
            _ => None,
        })
        .collect()
}

/// Anthropic signed / redacted thinking blocks keyed by the first tool call of their turn.
pub(crate) type AnthropicThinkingCache = CallIdCache<Vec<CanonicalPart>>;

/// Re-inserts cached signed thinking ahead of assistant tool calls that lost it.
pub(crate) fn restore_thinking_into(
    cache: &AnthropicThinkingCache,
    scope: SignatureScope,
    messages: &mut [CanonicalMessage],
) {
    for msg in messages
        .iter_mut()
        .filter(|m| m.role == CanonicalRole::Assistant)
    {
        let already_signed = msg.parts.iter().any(|p| {
            matches!(
                p,
                CanonicalPart::SignedThinking { .. } | CanonicalPart::RedactedThinking { .. }
            )
        });
        if already_signed {
            continue;
        }
        let found = msg.parts.iter().find_map(|p| match p {
            CanonicalPart::ToolCall { call_id, .. } => cache.lookup(scope, call_id).cloned(),
            _ => None,
        });
        if let Some(mut blocks) = found {
            blocks.append(&mut msg.parts);
            msg.parts = blocks;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(id: &str) -> CanonicalPart {
        CanonicalPart::ToolCall {
            call_id: id.to_owned(),
            name: "Read".to_owned(),
            arguments: "{}".to_owned(),
            is_custom: false,
        }
    }

    #[test]
    fn self_contained_requires_matching_assistant_calls() {
        let user = CanonicalMessage {
            role: CanonicalRole::User,
            parts: vec![CanonicalPart::ToolResult {
                call_id: "toolu_abc".to_owned(),
                output: "ok".to_owned(),
                is_error: false,
            }],
        };
        assert!(!is_self_contained_continuation(std::slice::from_ref(&user)));
        let assistant = CanonicalMessage {
            role: CanonicalRole::Assistant,
            parts: vec![call("call_abc")],
        };
        assert!(is_self_contained_continuation(&[assistant, user]));
    }

    #[test]
    fn thought_signatures_match_across_harness_prefix_rewrites() {
        let mut cache = ThoughtSignatureCache::default();
        let scope = SignatureScope(1);
        cache.insert(scope, "call_xyz".to_owned(), "prefixed".to_owned());
        let msgs = vec![CanonicalMessage {
            role: CanonicalRole::Assistant,
            parts: vec![call("toolu_xyz")],
        }];
        assert!(collect_signatures_for(&cache, SignatureScope(2), &msgs).is_empty());
        assert_eq!(
            cache.lookup(scope, "toolu_xyz").map(String::as_str),
            Some("prefixed")
        );
        cache.insert(scope, "xyz".to_owned(), "bare".to_owned());
        assert_eq!(
            cache.lookup(scope, "call_xyz").map(String::as_str),
            Some("prefixed")
        );
        assert_eq!(cache.lookup(scope, "xyz").map(String::as_str), Some("bare"));
    }

    #[test]
    fn continuation_store_is_bounded() {
        let mut store = ResponseContinuationStore::default();
        for i in 0..(MAX_CACHED_CONTINUATIONS + 5) {
            let snapshot = store.insert(
                format!("resp_{i}"),
                StoredResponseContinuation {
                    messages: Vec::new(),
                    developer_slots: Vec::new(),
                    client_tools: Vec::new(),
                    detected_harness: None,
                },
            );
            assert!(snapshot.is_none(), "in-memory store has no disk path");
        }
        assert_eq!(store.by_id.len(), MAX_CACHED_CONTINUATIONS);
        assert!(store.get("resp_0").is_none());
        assert!(
            store
                .get(&format!("resp_{MAX_CACHED_CONTINUATIONS}"))
                .is_some()
        );
    }
}
