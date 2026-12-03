//! Answers a Codex turn's context-window overflow so Codex compacts and samples again.
//!
//! Codex (`codex-rs` 0.172) ends the turn when a sampling request fails with
//! `context_length_exceeded`. Its next pre-turn check then reads a zeroed "last usage"
//! (`TokenUsageInfo::fill_to_context_window`), so it never compacts on its own and every
//! later turn overflows again. Codex does compact mid-turn when a response completes with
//! `end_turn: false` and a usage that fills its context window. For a Codex caller the
//! gateway answers an overflow that way, except where compacting cannot help: compaction
//! requests (Codex trims its oldest item when those overflow), requests sent right after a
//! compaction, and a second overflow of the identical request.

use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};

use axum::http::HeaderMap;
use liftgate_types::{
    canonical::NormalizedTurnRequest,
    openai::{InputTokensDetails, OutputTokensDetails, ResponsesUsage},
    provider::ModelContextLimits,
    session_key::{
        ConversationHash, ends_with_codex_compaction_summary, is_compaction_summarization_turn,
        request_resend_fingerprint,
    },
};

use crate::error::GatewayError;

/// Synthetic rollovers remembered to recognize an identical resend.
const MAX_REMEMBERED_ROLLOVERS: usize = 64;

/// A Codex turn whose context overflow may be answered with an `end_turn: false` completion.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CodexRollover {
    fingerprint: ConversationHash,
    window_tokens: u64,
}

impl CodexRollover {
    /// Returns `Some` for a Codex sampling request whose overflow a compaction can fix.
    /// `conversation` scopes the resend check to one thread (Codex's `prompt_cache_key`);
    /// `limits` is evaluated only for such requests.
    pub(crate) fn plan(
        headers: &HeaderMap,
        request: &NormalizedTurnRequest,
        conversation: Option<&str>,
        limits: impl FnOnce() -> ModelContextLimits,
    ) -> Option<Self> {
        if !is_codex_originator(headers) || request.auxiliary_task.is_some() {
            return None;
        }
        // Codex compaction requests may declare tools, so judge them by their prompt alone.
        if is_compaction_summarization_turn(
            request.system_instructions.as_deref(),
            &request.messages,
            &[],
        ) || ends_with_codex_compaction_summary(&request.messages)
        {
            return None;
        }
        let limits = limits();
        Some(Self {
            fingerprint: request_resend_fingerprint(
                conversation,
                request.requested_model.as_deref(),
                &request.messages,
            ),
            window_tokens: limits.context_window.max(limits.harness_context_window),
        })
    }

    /// Returns the usage to report instead of `err`, or `None` to keep the error: `err` is not
    /// a context overflow, or this identical request already got a rollover (Codex with
    /// auto-compaction off would otherwise resend it forever).
    pub(crate) fn claim(
        &self,
        err: &GatewayError,
        ledger: &RolloverLedger,
    ) -> Option<ResponsesUsage> {
        let (used_tokens, _) = err.context_overflow_tokens()?;
        if !ledger.claim(self.fingerprint) {
            return None;
        }
        // Codex compacts once usage reaches 95% of the window it knows (the harness window,
        // or up to the provider window when configured), so report more than either.
        let input_tokens = self.window_tokens.saturating_add(1).max(used_tokens);
        Some(ResponsesUsage {
            input_tokens,
            input_tokens_details: InputTokensDetails::default(),
            output_tokens: 0,
            output_tokens_details: OutputTokensDetails {
                reasoning_tokens: 0,
            },
            total_tokens: input_tokens,
        })
    }
}

/// Codex names itself in an `originator` header on every model request: `codex_cli_rs`,
/// `codex-tui`, `codex_exec`, `codex_vscode`, `codex_sdk_*` or `Codex Desktop`.
fn is_codex_originator(headers: &HeaderMap) -> bool {
    headers
        .get("originator")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|originator| {
            originator.starts_with("codex") || originator.starts_with("Codex ")
        })
}

/// Bounded memory of the requests that recently got a rollover.
#[derive(Debug, Default)]
pub(crate) struct RolloverLedger {
    recent: Mutex<VecDeque<ConversationHash>>,
}

impl RolloverLedger {
    /// Records a rollover for `fingerprint` and returns `true`, or forgets it and returns
    /// `false` when the same request already got one.
    fn claim(&self, fingerprint: ConversationHash) -> bool {
        let mut recent = self.recent.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(pos) = recent.iter().position(|seen| *seen == fingerprint) {
            recent.remove(pos);
            return false;
        }
        if recent.len() >= MAX_REMEMBERED_ROLLOVERS {
            recent.pop_front();
        }
        recent.push_back(fingerprint);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use liftgate_types::canonical::{CanonicalMessage, CanonicalPart, CanonicalRole};
    use liftgate_types::session_key::CODEX_COMPACTION_SUMMARY_PREFIX;

    fn limits(window: u64) -> ModelContextLimits {
        ModelContextLimits {
            context_window: window,
            auto_compact_token_limit: window / 2,
            max_output_tokens: 1_000,
            harness_context_window: window / 2,
            harness_auto_compact_token_limit: window / 4,
        }
    }

    fn user(text: &str) -> CanonicalMessage {
        CanonicalMessage {
            role: CanonicalRole::User,
            parts: vec![CanonicalPart::Text(text.to_owned())],
        }
    }

    fn request(messages: Vec<CanonicalMessage>) -> NormalizedTurnRequest {
        let mut req = liftgate_types::openai::normalize_responses_request(
            &serde_json::from_value(serde_json::json!({
                "model": "claude-opus-5-5",
                "input": "hi",
                "stream": true,
            }))
            .expect("request parses"),
        )
        .expect("request normalizes");
        req.messages = messages;
        req
    }

    fn codex_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("originator", HeaderValue::from_static("codex-tui"));
        headers
    }

    fn overflow() -> GatewayError {
        GatewayError::Acp {
            source: crate::error::AcpError::ContextLengthExceeded {
                model: "claude-opus-5-5".to_owned(),
                detail: "Prompt is too long".to_owned(),
            },
        }
    }

    #[test]
    fn plans_only_codex_sampling_requests() {
        let req = request(vec![user("fix the bug")]);
        assert!(CodexRollover::plan(&HeaderMap::new(), &req, None, || limits(1_000)).is_none());
        let mut opencode = HeaderMap::new();
        opencode.insert("originator", HeaderValue::from_static("opencode"));
        assert!(CodexRollover::plan(&opencode, &req, None, || limits(1_000)).is_none());
        for originator in [
            "codex_cli_rs",
            "codex_exec",
            "codex_vscode",
            "Codex Desktop",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert("originator", HeaderValue::from_static(originator));
            assert!(CodexRollover::plan(&headers, &req, None, || limits(1_000)).is_some());
        }

        let compaction = request(vec![
            user("fix the bug"),
            user(
                "You are performing a CONTEXT CHECKPOINT COMPACTION. Create a handoff summary for another LLM that will resume the task.",
            ),
        ]);
        assert!(
            CodexRollover::plan(&codex_headers(), &compaction, None, || limits(1_000)).is_none()
        );

        let after_compaction = request(vec![
            user("fix the bug"),
            user(&format!(
                "{CODEX_COMPACTION_SUMMARY_PREFIX}\nFixed half of it."
            )),
        ]);
        assert!(
            CodexRollover::plan(&codex_headers(), &after_compaction, None, || limits(1_000))
                .is_none()
        );
    }

    #[test]
    fn claim_reports_a_full_window_once_per_identical_request() {
        let req = request(vec![user("fix the bug")]);
        let ledger = RolloverLedger::default();
        let rollover = CodexRollover::plan(&codex_headers(), &req, None, || limits(1_000_000))
            .expect("codex request plans a rollover");

        let not_overflow = GatewayError::Unauthorized;
        assert!(rollover.claim(&not_overflow, &ledger).is_none());

        let usage = rollover
            .claim(&overflow(), &ledger)
            .expect("first overflow rolls over");
        assert!(usage.input_tokens > 1_000_000);
        assert_eq!(usage.total_tokens, usage.input_tokens);

        // The identical resend gets the real error, and the one after that rolls over again.
        assert!(rollover.claim(&overflow(), &ledger).is_none());
        assert!(rollover.claim(&overflow(), &ledger).is_some());

        let grown = request(vec![user("fix the bug"), user("and the test")]);
        let other = CodexRollover::plan(&codex_headers(), &grown, None, || limits(1_000_000))
            .expect("codex request plans a rollover");
        assert!(other.claim(&overflow(), &ledger).is_some());

        // Another thread sending the same opening request is not a resend.
        let thread_a = CodexRollover::plan(&codex_headers(), &req, Some("sess:pck:a"), || {
            limits(1_000_000)
        })
        .expect("codex request plans a rollover");
        let thread_b = CodexRollover::plan(&codex_headers(), &req, Some("sess:pck:b"), || {
            limits(1_000_000)
        })
        .expect("codex request plans a rollover");
        assert!(thread_a.claim(&overflow(), &ledger).is_some());
        assert!(thread_b.claim(&overflow(), &ledger).is_some());
    }

    #[test]
    fn ledger_stays_bounded() {
        let ledger = RolloverLedger::default();
        for n in 0..(MAX_REMEMBERED_ROLLOVERS * 2) {
            let mut fingerprint = [0u8; 32];
            for (slot, byte) in fingerprint.iter_mut().zip(n.to_le_bytes()) {
                *slot = byte;
            }
            assert!(ledger.claim(fingerprint));
        }
        let len = ledger
            .recent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        assert_eq!(len, MAX_REMEMBERED_ROLLOVERS);
    }
}
