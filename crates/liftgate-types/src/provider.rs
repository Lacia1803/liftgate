//! Provider identity, capability matrix, optimization policy, and multi-provider configuration models.
//!
//! This module contains zero async runtime, HTTP, or filesystem dependencies. It models both:
//! - **Camp A (`ProviderFamily::StatefulSession`)**: Stateful JSON-RPC `stdio` session protocols
//!   such as `agy acp`, `codex app-server`, and `grok acp`.
//! - **Camp B (`ProviderFamily::StatelessHttp`)**: Official stateless Platform HTTP/SSE APIs
//!   such as OpenAI Responses (`/v1/responses`), Anthropic Messages (`/v1/messages`), and
//!   Google Gemini (`streamGenerateContent`), as well as compatible custom endpoints.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::{ModelId, ProxyUrl};
use crate::session_key::{
    DSH_PTC_RUNTIME_GUIDANCE, MAX_ACP_PROMPT_TEXT_BYTES, McpOrchestratorContract,
};
use crate::telemetry::TaskProtocol;

/// Maximum length in ASCII bytes of a validated [`ProviderId`].
pub const MAX_PROVIDER_ID_BYTES: usize = 64;

/// Default single tool-result spill threshold (`9.6 KB`) calibrated for `agy acp` `~10 KiB` truncation wall.
pub const AGY_ACP_TOOL_RESULT_SPILL_BYTES: usize = 9_600;

/// Default eager wire tool budget (`34 KiB`) calibrated for `agy acp 1.5.18`.
pub const AGY_ACP_EAGER_TOOL_BUDGET_BYTES: usize = 34 * 1024;

/// Default eager wire tool budget (`96 KiB`) for native Platform HTTP APIs before engaging
/// unprefixed 3-tier tool virtualization on massive MCP plugin sessions.
pub const NATIVE_API_EAGER_TOOL_BUDGET_BYTES: usize = 96 * 1024;

const _: () = assert!(
    NATIVE_API_EAGER_TOOL_BUDGET_BYTES > AGY_ACP_EAGER_TOOL_BUDGET_BYTES,
    "native Platform API tool schema budget must exceed agy acp silent-drop budget"
);

/// Syntax failure when parsing or constructing a [`ProviderId`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum ProviderIdError {
    #[error("provider identifier must not be empty")]
    Empty,

    #[error("provider identifier exceeds maximum length of {MAX_PROVIDER_ID_BYTES} characters")]
    TooLong,

    #[error(
        "provider identifier must start with [a-z0-9] and contain only lowercase ASCII letters, digits, '-' or '_'"
    )]
    InvalidCharacters,
}

/// Validated lowercase ASCII provider identifier (`^[a-z0-9][a-z0-9_-]{0,63}$`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ProviderId(Arc<str>);

impl ProviderId {
    pub const AGY: &'static str = "agy";
    pub const OPENAI: &'static str = "openai";
    pub const ANTHROPIC: &'static str = "anthropic";
    pub const GEMINI: &'static str = "gemini";
    pub const CODEX_APP_SERVER: &'static str = "codex-app-server";
    pub const GROK_ACP: &'static str = "grok-acp";

    /// Normalizes common human aliases and validates slug syntax.
    pub fn try_new(raw: impl AsRef<str>) -> Result<Self, ProviderIdError> {
        let trimmed = raw.as_ref().trim();
        if trimmed.is_empty() {
            return Err(ProviderIdError::Empty);
        }
        let normalized = Self::normalize_builtin_alias(trimmed);
        if normalized.len() > MAX_PROVIDER_ID_BYTES {
            return Err(ProviderIdError::TooLong);
        }
        let mut bytes = normalized.bytes();
        let Some(first) = bytes.next() else {
            return Err(ProviderIdError::Empty);
        };
        if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
            return Err(ProviderIdError::InvalidCharacters);
        }
        if !bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_') {
            return Err(ProviderIdError::InvalidCharacters);
        }
        Ok(Self(Arc::from(normalized.as_str())))
    }

    #[must_use]
    pub fn normalize_builtin_alias(raw: &str) -> String {
        let lower = raw.trim().to_ascii_lowercase();
        match lower.as_str() {
            "antigravity" | "agy-acp" | "agy_acp" => Self::AGY.to_owned(),
            "openai-platform" | "openai_platform" => Self::OPENAI.to_owned(),
            "claude" | "claude-api" | "anthropic-platform" => Self::ANTHROPIC.to_owned(),
            "google" | "google-gemini" | "gemini-api" => Self::GEMINI.to_owned(),
            "codex" | "codex-acp" | "codex_app_server" => Self::CODEX_APP_SERVER.to_owned(),
            "grok" | "grok_acp" => Self::GROK_ACP.to_owned(),
            _ => lower,
        }
    }

    /// Returns `true` when `raw` matches any built-in provider ID or canonical alias.
    #[must_use]
    pub fn is_builtin_id_or_alias(raw: &str) -> bool {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "agy"
                | "antigravity"
                | "agy-acp"
                | "agy_acp"
                | "openai"
                | "openai-platform"
                | "openai_platform"
                | "anthropic"
                | "claude-api"
                | "anthropic-platform"
                | "gemini"
                | "google"
                | "google-gemini"
                | "gemini-api"
                | "codex-app-server"
                | "codex-acp"
                | "codex_app_server"
                | "grok-acp"
                | "grok"
                | "grok_acp"
        )
    }

    #[must_use]
    pub fn agy() -> Self {
        Self(Arc::from(Self::AGY))
    }

    #[must_use]
    pub fn openai() -> Self {
        Self(Arc::from(Self::OPENAI))
    }

    #[must_use]
    pub fn anthropic() -> Self {
        Self(Arc::from(Self::ANTHROPIC))
    }

    #[must_use]
    pub fn gemini() -> Self {
        Self(Arc::from(Self::GEMINI))
    }

    #[must_use]
    pub fn codex_app_server() -> Self {
        Self(Arc::from(Self::CODEX_APP_SERVER))
    }

    #[must_use]
    pub fn grok_acp() -> Self {
        Self(Arc::from(Self::GROK_ACP))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for ProviderId {
    fn default() -> Self {
        Self::agy()
    }
}

impl fmt::Display for ProviderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for ProviderId {
    type Error = ProviderIdError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl From<ProviderId> for String {
    fn from(value: ProviderId) -> Self {
        value.0.to_string()
    }
}

/// High-level execution camp of an upstream provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderFamily {
    /// Camp A: Stateful JSON-RPC `stdio` subprocess session (`SessionPool` + `job.rs`).
    StatefulSession,
    /// Camp B: Stateless native Platform HTTP/SSE API.
    StatelessHttp,
}

impl ProviderFamily {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::StatefulSession => "stateful_session",
            Self::StatelessHttp => "stateless_http",
        }
    }
}

/// Native upstream wire protocol spoken by a provider driver.
///
/// Serialized names match [`Self::as_str`] (`openai_responses`, never serde's `open_ai_responses`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpstreamWireProtocol {
    AcpSession,
    AppServerSession,
    #[serde(rename = "openai_responses", alias = "open_ai_responses")]
    OpenAiResponses,
    AnthropicMessages,
    GoogleGenerateContent,
}

impl UpstreamWireProtocol {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AcpSession => "acp_session",
            Self::AppServerSession => "app_server_session",
            Self::OpenAiResponses => "openai_responses",
            Self::AnthropicMessages => "anthropic_messages",
            Self::GoogleGenerateContent => "google_generate_content",
        }
    }
}

/// How client and virtualized tools are exposed to the upstream model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolWireMode {
    /// Mounted over Liftgate's loopback HTTP MCP server as `mcp_lg_*`.
    AcpLoopbackMcp,
    /// Passed natively in the HTTP API `tools` field without `mcp_lg_` prefix.
    NativeApiTools,
}

/// Tool call execution concurrency profile of the upstream provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolDispatchStyle {
    /// Tool round-trips execute sequentially with high per-hop latency; encourage compound batching.
    SerialHighCost,
    /// Upstream model and wire protocol natively emit parallel tool calls in a single turn.
    NativeParallel,
}

/// Upstream prompt cache accounting and breakpoint mechanism.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptCacheSemantics {
    /// Automatic prefix caching (`cached_tokens`, `cachedContentTokenCount`, or stateful session KV).
    ImplicitPrefix,
    /// Explicit cache breakpoint annotations (`cache_control: {"type": "ephemeral"}` on Anthropic).
    ExplicitBreakpoints,
}

/// Closed set of statically dispatched upstream provider protocol drivers.
///
/// Serialized names match [`Self::as_str`] (`openai_responses`, never serde's `open_ai_responses`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderDriverKind {
    #[default]
    AgyAcp,
    CodexAppServer,
    GrokAcp,
    #[serde(rename = "openai_responses", alias = "open_ai_responses")]
    OpenAiResponses,
    AnthropicMessages,
    GoogleGemini,
}

impl ProviderDriverKind {
    pub const ALL: [Self; 6] = [
        Self::AgyAcp,
        Self::OpenAiResponses,
        Self::AnthropicMessages,
        Self::GoogleGemini,
        Self::CodexAppServer,
        Self::GrokAcp,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AgyAcp => "agy_acp",
            Self::CodexAppServer => "codex_app_server",
            Self::GrokAcp => "grok_acp",
            Self::OpenAiResponses => "openai_responses",
            Self::AnthropicMessages => "anthropic_messages",
            Self::GoogleGemini => "google_gemini",
        }
    }

    #[must_use]
    pub fn from_slug(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "agy" | "agy_acp" | "agy-acp" | "antigravity" => Some(Self::AgyAcp),
            "codex" | "codex_app_server" | "codex-app-server" | "app-server" => {
                Some(Self::CodexAppServer)
            }
            "grok" | "grok_acp" | "grok-acp" => Some(Self::GrokAcp),
            "openai" | "openai_responses" | "openai-responses" => Some(Self::OpenAiResponses),
            "anthropic" | "anthropic_messages" | "anthropic-messages" | "claude" => {
                Some(Self::AnthropicMessages)
            }
            "gemini" | "google" | "google_gemini" | "google-gemini" => Some(Self::GoogleGemini),
            _ => None,
        }
    }

    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::AgyAcp => "Google Antigravity (agy acp)",
            Self::CodexAppServer => "OpenAI Codex App-Server (stdio)",
            Self::GrokAcp => "Grok ACP (stdio)",
            Self::OpenAiResponses => "OpenAI Platform (/v1/responses)",
            Self::AnthropicMessages => "Anthropic Platform (/v1/messages)",
            Self::GoogleGemini => "Google Gemini API (streamGenerateContent)",
        }
    }

    #[must_use]
    pub const fn family(self) -> ProviderFamily {
        match self {
            Self::AgyAcp | Self::CodexAppServer | Self::GrokAcp => ProviderFamily::StatefulSession,
            Self::OpenAiResponses | Self::AnthropicMessages | Self::GoogleGemini => {
                ProviderFamily::StatelessHttp
            }
        }
    }

    #[must_use]
    pub const fn wire_protocol(self) -> UpstreamWireProtocol {
        match self {
            Self::AgyAcp | Self::GrokAcp => UpstreamWireProtocol::AcpSession,
            Self::CodexAppServer => UpstreamWireProtocol::AppServerSession,
            Self::OpenAiResponses => UpstreamWireProtocol::OpenAiResponses,
            Self::AnthropicMessages => UpstreamWireProtocol::AnthropicMessages,
            Self::GoogleGemini => UpstreamWireProtocol::GoogleGenerateContent,
        }
    }

    #[must_use]
    pub const fn default_endpoint(self) -> Option<&'static str> {
        match self {
            Self::AgyAcp | Self::CodexAppServer | Self::GrokAcp => None,
            Self::OpenAiResponses => Some("https://api.openai.com/v1"),
            Self::AnthropicMessages => Some("https://api.anthropic.com"),
            Self::GoogleGemini => Some("https://generativelanguage.googleapis.com"),
        }
    }

    /// Environment variable a built-in profile reads its API key from. Stdio agents (`agy`,
    /// `codex`, `grok`) default to their CLI's own login instead.
    #[must_use]
    pub const fn default_api_key_env(self) -> Option<&'static str> {
        match self {
            Self::AgyAcp | Self::CodexAppServer | Self::GrokAcp => None,
            Self::OpenAiResponses => Some("OPENAI_API_KEY"),
            Self::AnthropicMessages => Some("ANTHROPIC_API_KEY"),
            Self::GoogleGemini => Some("GEMINI_API_KEY"),
        }
    }

    /// Environment variables through which a configured API key is handed to a stdio child.
    #[must_use]
    pub const fn child_api_key_envs(self) -> &'static [&'static str] {
        match self {
            Self::CodexAppServer => &["OPENAI_API_KEY", "CODEX_API_KEY"],
            Self::GrokAcp => &["XAI_API_KEY"],
            Self::AgyAcp | Self::OpenAiResponses | Self::AnthropicMessages | Self::GoogleGemini => {
                &[]
            }
        }
    }

    #[must_use]
    pub const fn default_binary_name(self) -> Option<&'static str> {
        match self {
            Self::AgyAcp => Some("agy"),
            Self::CodexAppServer => Some("codex"),
            Self::GrokAcp => Some("grok"),
            Self::OpenAiResponses | Self::AnthropicMessages | Self::GoogleGemini => None,
        }
    }

    #[must_use]
    pub const fn default_primary_model(self) -> &'static str {
        match self {
            Self::AgyAcp => "gemini-4-carbon-high",
            Self::CodexAppServer => "gpt-6.2-astra",
            Self::GrokAcp => "grok-4.7",
            Self::OpenAiResponses => "gpt-6.2-astra",
            Self::AnthropicMessages => "claude-opus-5-5",
            Self::GoogleGemini => "gemini-4-carbon",
        }
    }

    #[must_use]
    pub const fn default_fast_model(self) -> &'static str {
        match self {
            Self::AgyAcp => "gemini-4-hydrogen-low",
            Self::CodexAppServer => "gpt-6-luna",
            Self::GrokAcp => "grok-4.7-build-fast",
            Self::OpenAiResponses => "gpt-6-luna",
            Self::AnthropicMessages => "claude-haiku-5-5",
            Self::GoogleGemini => "gemini-3.5-flash-lite",
        }
    }

    #[must_use]
    pub const fn default_title_model(self) -> &'static str {
        self.default_fast_model()
    }

    #[must_use]
    pub const fn default_instance_id_prefix(self) -> &'static str {
        match self {
            Self::AgyAcp => ProviderId::AGY,
            Self::OpenAiResponses => ProviderId::OPENAI,
            Self::AnthropicMessages => ProviderId::ANTHROPIC,
            Self::GoogleGemini => ProviderId::GEMINI,
            Self::CodexAppServer => ProviderId::CODEX_APP_SERVER,
            Self::GrokAcp => ProviderId::GROK_ACP,
        }
    }

    #[must_use]
    pub const fn uses_isolated_state_dir(self) -> bool {
        matches!(self, Self::AgyAcp | Self::CodexAppServer | Self::GrokAcp)
    }

    #[must_use]
    pub fn next_default_instance_id<'a>(
        self,
        existing_ids: impl IntoIterator<Item = &'a str>,
    ) -> ProviderId {
        let taken: HashSet<String> = existing_ids
            .into_iter()
            .map(|id| id.trim().to_ascii_lowercase())
            .collect();
        let base = self.default_instance_id_prefix();
        if !taken.contains(base)
            && let Ok(id) = ProviderId::try_new(base)
        {
            return id;
        }
        let mut n = 2u32;
        loop {
            let candidate = format!("{base}-{n}");
            if !taken.contains(&candidate)
                && let Ok(id) = ProviderId::try_new(&candidate)
            {
                return id;
            }
            let Some(next) = n.checked_add(1) else {
                return ProviderId(Arc::from(base));
            };
            n = next;
        }
    }

    #[must_use]
    pub fn default_instance_display_name(self, id: &ProviderId) -> String {
        let base = self.default_instance_id_prefix();
        if id.as_str() == base {
            return self.display_name().to_owned();
        }
        if let Some(n) = id
            .as_str()
            .strip_prefix(base)
            .and_then(|s| s.strip_prefix('-'))
            .and_then(|n| n.parse::<u32>().ok())
        {
            return format!("{} #{n}", self.display_name());
        }
        format!("{} ({})", self.display_name(), id.as_str())
    }
}

/// Declarative capability profile governing how Liftgate optimizes and forwards turns to a provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCapabilities {
    pub family: ProviderFamily,
    pub wire_protocol: UpstreamWireProtocol,
    pub tool_wire_mode: ToolWireMode,
    pub tool_dispatch: ToolDispatchStyle,
    pub cache_semantics: PromptCacheSemantics,
    /// Hard single-turn prompt text ceiling (`Some(180_224)` on `agy acp`, `None` on native HTTP APIs).
    pub single_turn_input_limit_bytes: Option<NonZeroUsize>,
    /// Single tool-output truncation watermark (`Some(9_600)` on `agy acp`, `None` on native HTTP APIs).
    pub tool_result_spill_limit_bytes: Option<NonZeroUsize>,
    /// Serialized tool-definition byte budget before engaging 3-tier virtualization.
    pub eager_tool_wire_budget_bytes: Option<NonZeroUsize>,
    /// Whether upstream natively accepts freeform Custom Tools (`exec`, `apply_patch`).
    pub supports_custom_freeform_tools: bool,
    /// Whether upstream natively provides server-side web search grounding.
    pub supports_native_web_search: bool,
    /// Whether upstream natively accepts inline multimodal image inputs without vision offload.
    pub supports_vision_inline: bool,
    /// Default uncompacted context window size in tokens when not overridden per model.
    pub default_context_window_tokens: u64,
}

impl ProviderCapabilities {
    #[must_use]
    pub const fn for_driver(driver: ProviderDriverKind) -> Self {
        match driver {
            ProviderDriverKind::AgyAcp => Self {
                family: ProviderFamily::StatefulSession,
                wire_protocol: UpstreamWireProtocol::AcpSession,
                tool_wire_mode: ToolWireMode::AcpLoopbackMcp,
                tool_dispatch: ToolDispatchStyle::SerialHighCost,
                cache_semantics: PromptCacheSemantics::ImplicitPrefix,
                single_turn_input_limit_bytes: NonZeroUsize::new(MAX_ACP_PROMPT_TEXT_BYTES),
                tool_result_spill_limit_bytes: NonZeroUsize::new(AGY_ACP_TOOL_RESULT_SPILL_BYTES),
                eager_tool_wire_budget_bytes: NonZeroUsize::new(AGY_ACP_EAGER_TOOL_BUDGET_BYTES),
                supports_custom_freeform_tools: false,
                supports_native_web_search: true,
                supports_vision_inline: true,
                default_context_window_tokens: 500_000,
            },
            ProviderDriverKind::CodexAppServer => Self {
                family: ProviderFamily::StatefulSession,
                wire_protocol: UpstreamWireProtocol::AppServerSession,
                tool_wire_mode: ToolWireMode::NativeApiTools,
                tool_dispatch: ToolDispatchStyle::NativeParallel,
                cache_semantics: PromptCacheSemantics::ImplicitPrefix,
                single_turn_input_limit_bytes: None,
                tool_result_spill_limit_bytes: None,
                eager_tool_wire_budget_bytes: NonZeroUsize::new(NATIVE_API_EAGER_TOOL_BUDGET_BYTES),
                supports_custom_freeform_tools: true,
                supports_native_web_search: true,
                supports_vision_inline: true,
                default_context_window_tokens: 1_048_576,
            },
            ProviderDriverKind::GrokAcp => Self {
                family: ProviderFamily::StatefulSession,
                wire_protocol: UpstreamWireProtocol::AcpSession,
                tool_wire_mode: ToolWireMode::AcpLoopbackMcp,
                tool_dispatch: ToolDispatchStyle::NativeParallel,
                cache_semantics: PromptCacheSemantics::ImplicitPrefix,
                single_turn_input_limit_bytes: None,
                tool_result_spill_limit_bytes: None,
                eager_tool_wire_budget_bytes: NonZeroUsize::new(NATIVE_API_EAGER_TOOL_BUDGET_BYTES),
                supports_custom_freeform_tools: false,
                supports_native_web_search: true,
                supports_vision_inline: true,
                default_context_window_tokens: 500_000,
            },
            ProviderDriverKind::OpenAiResponses => Self {
                family: ProviderFamily::StatelessHttp,
                wire_protocol: UpstreamWireProtocol::OpenAiResponses,
                tool_wire_mode: ToolWireMode::NativeApiTools,
                tool_dispatch: ToolDispatchStyle::NativeParallel,
                cache_semantics: PromptCacheSemantics::ImplicitPrefix,
                single_turn_input_limit_bytes: None,
                tool_result_spill_limit_bytes: None,
                eager_tool_wire_budget_bytes: NonZeroUsize::new(NATIVE_API_EAGER_TOOL_BUDGET_BYTES),
                supports_custom_freeform_tools: true,
                supports_native_web_search: true,
                supports_vision_inline: true,
                default_context_window_tokens: 400_000,
            },
            ProviderDriverKind::AnthropicMessages => Self {
                family: ProviderFamily::StatelessHttp,
                wire_protocol: UpstreamWireProtocol::AnthropicMessages,
                tool_wire_mode: ToolWireMode::NativeApiTools,
                tool_dispatch: ToolDispatchStyle::NativeParallel,
                cache_semantics: PromptCacheSemantics::ExplicitBreakpoints,
                single_turn_input_limit_bytes: None,
                tool_result_spill_limit_bytes: None,
                eager_tool_wire_budget_bytes: NonZeroUsize::new(NATIVE_API_EAGER_TOOL_BUDGET_BYTES),
                supports_custom_freeform_tools: false,
                supports_native_web_search: true,
                supports_vision_inline: true,
                default_context_window_tokens: 200_000,
            },
            ProviderDriverKind::GoogleGemini => Self {
                family: ProviderFamily::StatelessHttp,
                wire_protocol: UpstreamWireProtocol::GoogleGenerateContent,
                tool_wire_mode: ToolWireMode::NativeApiTools,
                tool_dispatch: ToolDispatchStyle::NativeParallel,
                cache_semantics: PromptCacheSemantics::ImplicitPrefix,
                single_turn_input_limit_bytes: None,
                // Bound repeated tool output on long stateless conversations.
                tool_result_spill_limit_bytes: NonZeroUsize::new(16 * 1024),
                eager_tool_wire_budget_bytes: NonZeroUsize::new(NATIVE_API_EAGER_TOOL_BUDGET_BYTES),
                supports_custom_freeform_tools: false,
                supports_native_web_search: true,
                supports_vision_inline: true,
                default_context_window_tokens: 1_048_576,
            },
        }
    }

    /// Returns `true` when the ingress wire protocol matches the upstream native protocol.
    #[must_use]
    pub const fn is_isomorphic_ingress(&self, ingress: TaskProtocol) -> bool {
        matches!(
            (ingress, self.wire_protocol),
            (
                TaskProtocol::OpenaiResponses,
                UpstreamWireProtocol::OpenAiResponses
            ) | (
                TaskProtocol::AnthropicMessages,
                UpstreamWireProtocol::AnthropicMessages
            )
        )
    }

    /// Effective tool-result spill byte threshold after applying `policy`.
    #[must_use]
    pub const fn effective_spill_limit(&self, policy: &OptimizationPolicy) -> Option<NonZeroUsize> {
        match policy.spill_truncation {
            Some(false) => None,
            Some(true) => match self.tool_result_spill_limit_bytes {
                Some(limit) => Some(limit),
                None => NonZeroUsize::new(AGY_ACP_TOOL_RESULT_SPILL_BYTES),
            },
            None => {
                if matches!(policy.mode(), OptimizationMode::Passthrough) {
                    None
                } else {
                    self.tool_result_spill_limit_bytes
                }
            }
        }
    }
}

/// High-level optimization preset for Harness context & tool transformations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OptimizationMode {
    /// Full provider-aware optimization (prompt distillation + adaptive tool virtualization + Code Mode self-heal).
    #[default]
    Optimized,
    /// Pure observe-only passthrough: zero prompt distillation and zero tool virtualization while capturing full telemetry.
    Passthrough,
    /// Granular custom combination of individual optimization stages.
    Custom,
}

impl OptimizationMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Optimized => "optimized",
            Self::Passthrough => "passthrough",
            Self::Custom => "custom",
        }
    }

    #[must_use]
    pub fn from_slug(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "optimized" | "opt" | "full" | "default" => Some(Self::Optimized),
            "passthrough" | "observe" | "observe-only" | "observe_only" | "raw" | "off" => {
                Some(Self::Passthrough)
            }
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }
}

const fn default_true() -> bool {
    true
}

/// Fine-grained optimization switches governing prompt distillation, tool virtualization, and Code Mode.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "RawOptimizationPolicy")]
pub struct OptimizationPolicy {
    pub prompt_distillation: bool,
    pub tool_virtualization: bool,
    pub code_mode_enhancements: bool,
    pub strip_billing_noise: bool,
    /// `None` = follow `ProviderCapabilities` (`Some` on `agy acp`, `None` on native Platform APIs).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spill_truncation: Option<bool>,
    /// Forward only the most recent images (and other media) of a conversation; older ones are
    /// replaced by a short text note in the outbound copy.
    pub media_retention: bool,
}

/// Wire form of [`OptimizationPolicy`]: every switch is optional so older files and clients load.
#[derive(Deserialize)]
struct RawOptimizationPolicy {
    #[serde(default = "default_true")]
    prompt_distillation: bool,
    #[serde(default = "default_true")]
    tool_virtualization: bool,
    #[serde(default = "default_true")]
    code_mode_enhancements: bool,
    #[serde(default = "default_true")]
    strip_billing_noise: bool,
    #[serde(default)]
    spill_truncation: Option<bool>,
    #[serde(default)]
    media_retention: Option<bool>,
}

impl From<RawOptimizationPolicy> for OptimizationPolicy {
    fn from(raw: RawOptimizationPolicy) -> Self {
        let RawOptimizationPolicy {
            prompt_distillation,
            tool_virtualization,
            code_mode_enhancements,
            strip_billing_noise,
            spill_truncation,
            media_retention,
        } = raw;
        // A policy saved before `media_retention` existed keeps its mode: a passthrough policy
        // stays passthrough, every other one gets the new default (on).
        let legacy_passthrough = !prompt_distillation
            && !tool_virtualization
            && !code_mode_enhancements
            && !strip_billing_noise;
        Self {
            prompt_distillation,
            tool_virtualization,
            code_mode_enhancements,
            strip_billing_noise,
            spill_truncation,
            media_retention: media_retention.unwrap_or(!legacy_passthrough),
        }
    }
}

impl Default for OptimizationPolicy {
    fn default() -> Self {
        Self::optimized()
    }
}

impl OptimizationPolicy {
    #[must_use]
    pub const fn optimized() -> Self {
        Self {
            prompt_distillation: true,
            tool_virtualization: true,
            code_mode_enhancements: true,
            strip_billing_noise: true,
            spill_truncation: None,
            media_retention: true,
        }
    }

    #[must_use]
    pub const fn passthrough() -> Self {
        Self {
            prompt_distillation: false,
            tool_virtualization: false,
            code_mode_enhancements: false,
            strip_billing_noise: false,
            spill_truncation: Some(false),
            media_retention: false,
        }
    }

    #[must_use]
    pub fn from_mode(mode: OptimizationMode) -> Self {
        match mode {
            OptimizationMode::Optimized | OptimizationMode::Custom => Self::optimized(),
            OptimizationMode::Passthrough => Self::passthrough(),
        }
    }

    #[must_use]
    pub fn from_slug(raw: &str) -> Option<Self> {
        match OptimizationMode::from_slug(raw)? {
            OptimizationMode::Optimized => Some(Self::optimized()),
            OptimizationMode::Passthrough => Some(Self::passthrough()),
            OptimizationMode::Custom => None,
        }
    }

    #[must_use]
    pub const fn mode(&self) -> OptimizationMode {
        if self.prompt_distillation
            && self.tool_virtualization
            && self.code_mode_enhancements
            && self.strip_billing_noise
            && self.spill_truncation.is_none()
            && self.media_retention
        {
            OptimizationMode::Optimized
        } else if !self.prompt_distillation
            && !self.tool_virtualization
            && !self.code_mode_enhancements
            && !self.strip_billing_noise
            && matches!(self.spill_truncation, Some(false) | None)
            && !self.media_retention
        {
            OptimizationMode::Passthrough
        } else {
            OptimizationMode::Custom
        }
    }
}

/// Credential binding policy for a provider profile (never embeds plaintext keys in `providers.json`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ApiKeySource {
    /// Uses CLI session auth (e.g. `agy login` or `codex login`) or unauthenticated local endpoint.
    #[default]
    None,
    /// Reads API key at request time from the named environment variable.
    Env { var: String },
    /// Reads API key from Liftgate's mode-0600 `credentials.json` vault keyed by `ProviderId`.
    Stored,
}

impl ApiKeySource {
    #[must_use]
    pub fn summary_label(&self) -> String {
        match self {
            Self::None => "cli/none".to_owned(),
            Self::Env { var } => format!("env:{var}"),
            Self::Stored => "stored:vault".to_owned(),
        }
    }
}

#[cfg(test)]
mod tests;

mod model_catalog;
pub use model_catalog::*;

mod profiles;
pub use profiles::*;

mod context_limits;
pub use context_limits::*;

mod routing;
pub use routing::*;
