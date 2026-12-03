use std::borrow::Cow;
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};

use crate::acp::AcpUsage;
use crate::canonical::{
    CanonicalMessage, CanonicalPart, CanonicalRole, CanonicalToolKind, CanonicalToolSpec,
    NormalizedTurnRequest, ProtocolDeveloperSlot, ProtocolDeveloperSlotKind, ReasoningEffort,
    detect_auxiliary_task,
};
use crate::error::ProtocolError;
use crate::provider::OptimizationPolicy;
use crate::session_key::{
    MaterializedSystemSlot, materialize_system_prompt_into_messages_with_slot_and_options,
    strip_billing_noise, wrap_developer_instructions_block_with_options,
};

pub const ANTHROPIC_THOUGHT_SIGNATURE: &str = "agy-acp-thought-v1";

/// Incoming `POST /v1/messages` request body.
#[derive(Debug, Deserialize)]
pub struct AnthropicMessagesRequest {
    pub model: String,
    #[serde(default)]
    pub max_tokens: Option<u64>,
    #[serde(default)]
    pub system: Option<AnthropicSystemPrompt>,
    #[serde(default)]
    pub messages: Vec<AnthropicMessage>,
    #[serde(default)]
    pub tools: Vec<AnthropicToolSpec>,
    #[serde(default)]
    pub tool_choice: Option<Value>,
    #[serde(default)]
    pub thinking: Option<AnthropicThinkingConfig>,
    #[serde(default)]
    pub output_config: Option<AnthropicOutputConfig>,
    #[serde(default)]
    pub container: Option<Value>,
    #[serde(default)]
    pub stream: Option<bool>,
    #[serde(default)]
    pub metadata: Option<BTreeMap<String, Value>>,
}

/// Extracts ordered, sanitized client session keys from an Anthropic `/v1/messages` body
/// across Claude Code CLI (`metadata.user_id`), OpenCode, Oh My Pi (`omp`), and SDK callers.
#[must_use]
pub fn extract_anthropic_body_session_keys(req: &AnthropicMessagesRequest) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(meta) = &req.metadata {
        for field in [
            "session_id",
            "sessionId",
            "conversation_id",
            "thread_id",
            "opencode_session_id",
            "omp_session_id",
        ] {
            if let Some(raw) = meta.get(field).and_then(Value::as_str) {
                crate::openai::push_clean_session_key(&mut out, "sess:id:", raw);
            }
        }
        if let Some(uid_val) = meta.get("user_id") {
            crate::openai::push_user_id_session_key(&mut out, uid_val);
        }
    }
    out
}

#[derive(Debug, Deserialize)]
pub struct AnthropicOutputConfig {
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub format: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum AnthropicSystemPrompt {
    Text(String),
    Blocks(Vec<AnthropicSystemBlock>),
}

impl AnthropicSystemPrompt {
    #[must_use]
    pub fn cleaned_segments(&self) -> Vec<String> {
        match self {
            Self::Text(s) => sanitize_system_segment(s).into_iter().collect(),
            Self::Blocks(blocks) => blocks
                .iter()
                .filter_map(|b| b.text.as_deref().and_then(sanitize_system_segment))
                .collect(),
        }
    }

    #[must_use]
    pub fn into_cleaned_segments(self) -> Vec<String> {
        self.into_segments_with_options(true)
    }

    #[must_use]
    pub fn into_segments_with_options(self, strip_billing: bool) -> Vec<String> {
        match self {
            Self::Text(s) => sanitize_system_segment_with_options(&s, strip_billing)
                .into_iter()
                .collect(),
            Self::Blocks(blocks) => blocks
                .into_iter()
                .filter_map(|b| {
                    b.text
                        .and_then(|t| sanitize_system_segment_with_options(&t, strip_billing))
                })
                .collect(),
        }
    }

    #[must_use]
    pub fn into_joined_text(self) -> String {
        self.into_cleaned_segments().join("\n\n")
    }
}

fn sanitize_system_segment(raw: &str) -> Option<String> {
    sanitize_system_segment_with_options(raw, true)
}

fn sanitize_system_segment_with_options(raw: &str, strip_billing: bool) -> Option<String> {
    if !strip_billing {
        let trimmed = raw.trim();
        return (!trimmed.is_empty()).then(|| raw.to_owned());
    }
    let cleaned = strip_billing_noise(raw);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(cleaned)
}

fn strip_claude_banner(segment: String) -> Option<String> {
    let trimmed = segment.trim();
    let norm = trimmed.trim_end_matches('.');
    if crate::harness_prompt::is_claude_persona_banner(norm) {
        return None;
    }
    for prefix in [
        "The assistant is Claude, created by Anthropic.",
        "You are Claude, created by Anthropic.",
    ] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            let rest_trimmed = rest.trim();
            return (!rest_trimmed.is_empty()).then(|| rest_trimmed.to_owned());
        }
    }
    Some(segment)
}

#[derive(Debug, Deserialize)]
pub struct AnthropicSystemBlock {
    #[serde(rename = "type", default)]
    pub block_type: String,
    #[serde(default)]
    pub text: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct AnthropicMessage {
    pub role: String,
    pub content: AnthropicMessageContent,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum AnthropicMessageContent {
    Text(String),
    Blocks(Vec<AnthropicInputBlock>),
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AnthropicInputBlock {
    Text {
        text: String,
    },
    Image {
        source: AnthropicImageSource,
    },
    Thinking {
        #[serde(default)]
        thinking: String,
        #[serde(default)]
        signature: Option<String>,
    },
    RedactedThinking {
        #[serde(default)]
        data: String,
    },
    ToolUse {
        id: String,
        name: String,
        #[serde(default)]
        input: Value,
        #[serde(default)]
        caller: Option<Value>,
    },
    ToolResult {
        tool_use_id: String,
        #[serde(default)]
        content: Option<AnthropicToolResultContent>,
        #[serde(default)]
        is_error: Option<bool>,
    },
    ServerToolUse {
        #[serde(default)]
        id: String,
        #[serde(default)]
        name: String,
        #[serde(default)]
        input: Value,
    },
    WebSearchToolResult {
        #[serde(default)]
        tool_use_id: String,
        #[serde(default)]
        content: Value,
    },
    WebFetchToolResult {
        #[serde(default)]
        tool_use_id: String,
        #[serde(default)]
        content: Value,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Deserialize)]
pub struct AnthropicImageSource {
    #[serde(rename = "type")]
    pub source_type: String,
    #[serde(default)]
    pub media_type: String,
    #[serde(default)]
    pub data: String,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum AnthropicToolResultContent {
    Text(String),
    Blocks(Vec<AnthropicToolResultBlock>),
}

impl AnthropicToolResultContent {
    #[must_use]
    pub fn to_plain_string(&self) -> String {
        match self {
            Self::Text(s) => s.clone(),
            Self::Blocks(blocks) => blocks
                .iter()
                .filter_map(|b| b.text.as_deref())
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct AnthropicToolResultBlock {
    #[serde(rename = "type", default)]
    pub block_type: String,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub source: Option<AnthropicImageSource>,
}

#[derive(Debug, Deserialize)]
pub struct AnthropicToolSpec {
    #[serde(rename = "type", default)]
    pub tool_type: Option<String>,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub input_schema: Option<Box<RawValue>>,
    #[serde(default)]
    pub max_uses: Option<u32>,
    #[serde(default)]
    pub allowed_domains: Vec<String>,
    #[serde(default)]
    pub blocked_domains: Vec<String>,
    #[serde(default)]
    pub allowed_callers: Vec<String>,
    #[serde(default)]
    pub defer_loading: Option<bool>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl AnthropicToolSpec {
    fn into_hosted_limits(self) -> crate::canonical::HostedWebLimits {
        let mut options = self.extra;
        if !self.allowed_callers.is_empty() {
            options.insert(
                "allowed_callers".to_owned(),
                serde_json::json!(self.allowed_callers),
            );
        }
        crate::canonical::HostedWebLimits {
            max_uses: self.max_uses,
            allowed_domains: self.allowed_domains,
            blocked_domains: self.blocked_domains,
            options,
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct AnthropicThinkingConfig {
    #[serde(rename = "type")]
    pub thinking_type: String,
    #[serde(default)]
    pub budget_tokens: Option<u64>,
    #[serde(default)]
    pub display: Option<String>,
}

// ============================================================================
// Outgoing Anthropic `/v1/messages` Wire Objects
// ============================================================================

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AnthropicMessagesResponse {
    pub id: String,
    #[serde(rename = "type")]
    pub object_type: Cow<'static, str>,
    pub role: Cow<'static, str>,
    pub model: String,
    pub content: Vec<AnthropicOutputBlock>,
    pub stop_reason: Option<Cow<'static, str>>,
    pub stop_sequence: Option<String>,
    pub usage: AnthropicUsage,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AnthropicWebSearchResultItem {
    #[serde(rename = "type")]
    pub item_type: Cow<'static, str>,
    pub title: String,
    pub url: String,
    pub encrypted_content: String,
    pub page_age: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AnthropicOutputBlock {
    Thinking {
        thinking: String,
        signature: String,
    },
    RedactedThinking {
        data: String,
    },
    ServerToolUse {
        id: String,
        name: String,
        input: Value,
    },
    WebSearchToolResult {
        tool_use_id: String,
        content: Vec<AnthropicWebSearchResultItem>,
    },
    WebFetchToolResult {
        tool_use_id: String,
        content: Value,
    },
    Text {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct AnthropicServerToolUsage {
    pub web_search_requests: u64,
    #[serde(default)]
    pub web_fetch_requests: u64,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct AnthropicUsage {
    pub input_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub cache_read_input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_tool_use: Option<AnthropicServerToolUsage>,
}

impl From<AcpUsage> for AnthropicUsage {
    fn from(u: AcpUsage) -> Self {
        Self {
            input_tokens: u.input_tokens,
            cache_creation_input_tokens: u.cached_write_tokens,
            cache_read_input_tokens: u.cached_read_tokens,
            output_tokens: u.output_tokens,
            server_tool_use: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct AnthropicCountTokensResponse {
    pub input_tokens: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct AnthropicErrorEnvelope {
    #[serde(rename = "type")]
    pub envelope_type: &'static str,
    pub error: AnthropicErrorBody,
}

#[derive(Clone, Debug, Serialize)]
pub struct AnthropicErrorBody {
    #[serde(rename = "type")]
    pub error_type: &'static str,
    pub message: String,
}

#[cfg(test)]
mod tests;

mod normalize;
pub use normalize::*;
