use serde::{Deserialize, Serialize};

use crate::error::ValidationError;

/// Reasoning / thinking intensity requested by the API caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    Low,
    Medium,
    High,
    XHigh,
}

impl ReasoningEffort {
    #[must_use]
    pub const fn as_suffix(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
        }
    }

    #[must_use]
    pub fn from_effort_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "minimal" | "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" | "max" | "ultra" | "persistent" => Some(Self::XHigh),
            _ => None,
        }
    }

    #[must_use]
    pub const fn from_budget_tokens(budget: u64) -> Self {
        if budget >= 24_000 {
            Self::XHigh
        } else if budget >= 10_000 {
            Self::High
        } else if budget >= 3_000 {
            Self::Medium
        } else {
            Self::Low
        }
    }
}

/// Identifies lightweight harness background/classifier sub-requests (e.g. Claude Code Auto Mode
/// safety classifier, background away-recap, session title generator, or internal web-tool helpers)
/// so the gateway can select a model by task and close its one-shot
/// ACP session immediately without stealing or evicting interactive sessions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuxiliaryTaskKind {
    AutoModeClassifier,
    WebSearchSubrequest,
    WebFetchExtractor,
    SessionTitleOrTopic,
    AwayRecapOrSuggestion,
}

/// Canonical role across OpenAI Responses and Anthropic Messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CanonicalRole {
    User,
    Assistant,
}

/// Canonical content item within a normalized conversation message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CanonicalPart {
    Text(String),
    ImageBase64 {
        media_type: String,
        data: String,
    },
    Reasoning(String),
    SignedThinking {
        thinking: String,
        signature: String,
    },
    RedactedThinking {
        data: String,
    },
    ToolCall {
        call_id: String,
        name: String,
        arguments: String,
        is_custom: bool,
    },
    ToolResult {
        call_id: String,
        output: String,
        is_error: bool,
    },
}

impl CanonicalPart {
    /// Estimates heap bytes retained by this content part.
    #[must_use]
    pub fn estimated_heap_bytes(&self) -> usize {
        match self {
            Self::Text(s) | Self::Reasoning(s) => s.len(),
            Self::SignedThinking {
                thinking,
                signature,
            } => thinking.len().saturating_add(signature.len()),
            Self::RedactedThinking { data } => data.len(),
            Self::ImageBase64 { media_type, data } => media_type.len().saturating_add(data.len()),
            Self::ToolCall {
                call_id,
                name,
                arguments,
                is_custom: _,
            } => call_id
                .len()
                .saturating_add(name.len())
                .saturating_add(arguments.len()),
            Self::ToolResult {
                call_id,
                output,
                is_error: _,
            } => call_id.len().saturating_add(output.len()),
        }
    }
}

/// Single normalized conversation turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonicalMessage {
    pub role: CanonicalRole,
    pub parts: Vec<CanonicalPart>,
}

impl CanonicalMessage {
    /// Estimates structural plus heap bytes retained by this message.
    #[must_use]
    pub fn estimated_heap_bytes(&self) -> usize {
        let base = std::mem::size_of::<Self>().saturating_add(
            self.parts
                .len()
                .saturating_mul(std::mem::size_of::<CanonicalPart>()),
        );
        self.parts.iter().fold(base, |acc, part| {
            acc.saturating_add(part.estimated_heap_bytes())
        })
    }
}

/// Kind of client-declared tool.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CanonicalToolKind {
    Function { parameters_json: String },
    Custom { format_json: Option<String> },
}

/// Normalized client tool definition passed by the harness (e.g. Codex or Claude Code).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonicalToolSpec {
    pub name: String,
    pub description: Option<String>,
    pub kind: CanonicalToolKind,
}

impl CanonicalToolSpec {
    /// Estimates structural plus heap bytes retained by this tool specification.
    #[must_use]
    pub fn estimated_heap_bytes(&self) -> usize {
        let kind_bytes = match &self.kind {
            CanonicalToolKind::Function { parameters_json } => parameters_json.len(),
            CanonicalToolKind::Custom { format_json } => format_json.as_deref().map_or(0, str::len),
        };
        std::mem::size_of::<Self>()
            .saturating_add(self.name.len())
            .saturating_add(self.description.as_deref().map_or(0, str::len))
            .saturating_add(kind_bytes)
    }
}

/// Markdown hyperlink span extracted from grounded assistant text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarkdownLinkSpan {
    pub title: String,
    pub url: String,
    pub start_char: usize,
    pub end_char: usize,
}

/// Wire-protocol origin of a `<developer_instructions>` text part inside [`CanonicalMessage`].
///
/// Recording exact protocol slot coordinates ensures outbound prompt distillation transforms only
/// genuine top-level `instructions`/`system` and `role: "developer" | "system"` items — never
/// conversational `user` or `assistant` messages that quote literal `<developer_instructions>` text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProtocolDeveloperSlotKind {
    /// Primary top-level `instructions` / `system_instructions` slot.
    PrimaryBase,
    /// Ordered top-level Anthropic `system` blocks plus optional JSON-schema output directive.
    AnthropicSystem {
        segments: Vec<String>,
        json_schema_directive: Option<String>,
    },
    /// Individual `role: "developer" | "system"` message item inside `input` / `messages`.
    DeveloperItem { allow_standalone_base: bool },
}

/// Coordinates of a protocol-originated developer/system text part within
/// [`NormalizedTurnRequest::messages`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolDeveloperSlot {
    pub msg_index: usize,
    pub part_index: usize,
    pub kind: ProtocolDeveloperSlotKind,
}

impl ProtocolDeveloperSlot {
    /// Estimates structural plus heap bytes retained by this slot metadata.
    #[must_use]
    pub fn estimated_heap_bytes(&self) -> usize {
        let kind_bytes = match &self.kind {
            ProtocolDeveloperSlotKind::PrimaryBase
            | ProtocolDeveloperSlotKind::DeveloperItem { .. } => 0,
            ProtocolDeveloperSlotKind::AnthropicSystem {
                segments,
                json_schema_directive,
            } => segments
                .iter()
                .fold(0usize, |acc, s| acc.saturating_add(s.len()))
                .saturating_add(json_schema_directive.as_deref().map_or(0, str::len)),
        };
        std::mem::size_of::<Self>().saturating_add(kind_bytes)
    }
}

/// Per-tool caller restrictions. Never broaden these when translating to another provider.
#[derive(Clone, Default, Debug, PartialEq, Eq, serde::Serialize)]
pub struct HostedWebLimits {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_uses: Option<u32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allowed_domains: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub blocked_domains: Vec<String>,
    #[serde(flatten)]
    pub options: serde_json::Map<String, serde_json::Value>,
}

#[derive(Clone, Default, Debug)]
pub struct HostedWebPolicy {
    pub search: HostedWebLimits,
    pub fetch: HostedWebLimits,
    pub offline_only: bool,
    pub anthropic_search_version: Option<String>,
    pub anthropic_fetch_version: Option<String>,
}

impl HostedWebPolicy {
    /// A closed dialect must reject restrictions it cannot express rather than silently drop them.
    pub fn validate(
        &self,
        driver: crate::provider::ProviderDriverKind,
    ) -> Result<(), crate::error::ProtocolError> {
        use crate::provider::ProviderDriverKind as D;
        let empty = HostedWebLimits::default();
        let supported = match driver {
            D::AnthropicMessages => !self.offline_only,
            D::OpenAiResponses => {
                (self.search == empty || self.fetch == empty || self.search == self.fetch)
                    && [&self.search, &self.fetch]
                        .iter()
                        .all(|l| l.max_uses.is_none() && l.options.is_empty())
            }
            D::GoogleGemini | D::AgyAcp | D::CodexAppServer | D::GrokAcp => {
                !self.offline_only && self.fetch == empty && self.search == empty
            }
        };
        if supported {
            Ok(())
        } else {
            Err(crate::error::ProtocolError::UnsupportedWebPolicy {
                reason: "domain, use-count or offline restrictions are not representable on this route",
            })
        }
    }
}

/// Protocol-agnostic normalized turn request ready for ACP session routing.
#[derive(Clone, Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "explicit orthogonal protocol capability flags normalized from OpenAI & Anthropic wire formats"
)]
pub struct NormalizedTurnRequest {
    pub requested_model: Option<String>,
    pub system_instructions: Option<String>,
    pub messages: Vec<CanonicalMessage>,
    pub client_tools: Vec<CanonicalToolSpec>,
    pub enable_native_web_search: bool,
    pub force_native_web_search: bool,
    pub enable_native_web_fetch: bool,
    /// Web search / fetch were switched on by the gateway for a harness that declares no web
    /// tools of its own (Oh My Pi, OpenCode without `websearch`); the client never asked for
    /// hosted web items, so those specific items are not rendered back to it.
    pub gateway_web_search_injected: bool,
    pub gateway_web_fetch_injected: bool,
    pub force_native_web_fetch: bool,
    pub hosted_web_policy: HostedWebPolicy,
    pub auxiliary_task: Option<AuxiliaryTaskKind>,
    pub previous_response_id: Option<String>,
    pub retain_response_history: bool,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub include_thinking: bool,
    /// Caller explicitly sent `thinking: { "type": "disabled" }`.
    ///
    /// Kept separate from `reasoning_effort` so effort-suffixed model catalogs can select their
    /// lowest-thinking tier (`-low`) without synthesizing `Some(ReasoningEffort::Low)` for native
    /// providers (e.g. `AnthropicMessages`) that interpret `Some(effort)` as enabling extended
    /// thinking.
    pub thinking_disabled: bool,
    pub omit_thinking_text: bool,
    pub include_encrypted_reasoning: bool,
    pub stream: bool,
    pub detected_harness: Option<crate::harness_prompt::DetectedHarness>,
    pub allow_prompt_distillation: bool,
    pub developer_slots: Vec<ProtocolDeveloperSlot>,
    /// The caller is an interactive Codex UI (the TUI, the VS Code extension or the desktop
    /// app, not a sub-agent thread). Its working indicator comes back only after a
    /// `commentary` message completes, so only its turns may close text that pauses after a
    /// sentence as commentary before a tool call arrives. Every other client gets the turn's
    /// plain text as one `final_answer`.
    pub interactive_codex_ui: bool,
}

impl NormalizedTurnRequest {
    /// Effective effort tier for selecting among effort-suffixed catalog variants
    /// (e.g. `*-low` / `*-medium` / `*-high` / `*-xhigh`).
    ///
    /// Falls back to [`ReasoningEffort::Low`] when the caller explicitly requested
    /// `thinking: { "type": "disabled" }` without an explicit effort override, while keeping
    /// [`Self::reasoning_effort`] untouched for native providers.
    #[must_use]
    pub const fn model_selection_effort(&self) -> Option<ReasoningEffort> {
        match self.reasoning_effort {
            Some(eff) => Some(eff),
            None if self.thinking_disabled => Some(ReasoningEffort::Low),
            None => None,
        }
    }

    /// Clears web search / fetch flags that were injected by the gateway rather than requested
    /// by the caller (used when `OptimizationMode::Passthrough` is active).
    pub fn clear_injected_web_tools(&mut self) {
        if self.gateway_web_search_injected {
            self.enable_native_web_search = false;
            self.gateway_web_search_injected = false;
        }
        if self.gateway_web_fetch_injected {
            self.enable_native_web_fetch = false;
            self.gateway_web_fetch_injected = false;
        }
    }

    /// Enforces the canonical ACP gateway invariant across every protocol adapter (OpenAI,
    /// Anthropic, and future harnesses such as OpenCode): drains any caller `system_instructions`
    /// into `<developer_instructions>` blocks inside `messages` so `_meta.antigravity.systemPrompt.append`
    /// never carries caller system prompts while keeping `messages` raw and tool-invariant for
    /// deterministic `SessionPool` prefix hashing.
    pub fn materialize_system_instructions(&mut self) {
        if let Some(sys) = self.system_instructions.take() {
            let is_auxiliary = self.auxiliary_task.is_some()
                || detect_auxiliary_task(
                    Some(&sys),
                    &self.messages,
                    &self.client_tools,
                    self.enable_native_web_search && !self.gateway_web_search_injected,
                    self.enable_native_web_fetch && !self.gateway_web_fetch_injected,
                )
                .is_some();
            let is_compaction = crate::session_key::is_compaction_instructions_prompt(&sys)
                || crate::session_key::is_compaction_summarization_turn(
                    Some(&sys),
                    &self.messages,
                    &self.client_tools,
                );
            if is_auxiliary || is_compaction {
                self.allow_prompt_distillation = false;
            }
            if self.detected_harness.is_none() {
                self.detected_harness =
                    crate::harness_prompt::detect_harness_by_tools(&self.client_tools);
            }
            match crate::session_key::materialize_system_prompt_into_messages_with_slot(
                Some(&sys),
                self.previous_response_id.is_some(),
                &self.client_tools,
                &mut self.messages,
            ) {
                Some(crate::session_key::MaterializedSystemSlot::InsertedAtZero) => {
                    self.shift_developer_slots(1);
                    self.developer_slots.insert(
                        0,
                        ProtocolDeveloperSlot {
                            msg_index: 0,
                            part_index: 0,
                            kind: ProtocolDeveloperSlotKind::PrimaryBase,
                        },
                    );
                }
                Some(crate::session_key::MaterializedSystemSlot::AppendedCompaction) | None => {}
            }
        }
    }

    /// Shifts recorded protocol developer slot message indices when prior session history is
    /// prepended to `self.messages` (for example on a `previous_response_id` fallback).
    pub fn shift_developer_slots(&mut self, msg_offset: usize) {
        if msg_offset == 0 {
            return;
        }
        for slot in &mut self.developer_slots {
            slot.msg_index = slot.msg_index.saturating_add(msg_offset);
        }
    }

    /// Prepends cached conversation history and its protocol developer-slot provenance ahead of
    /// `self.messages`, shifting current-turn developer slot indices by `prior_messages.len()`.
    pub fn prepend_history_with_slots(
        &mut self,
        mut prior_messages: Vec<CanonicalMessage>,
        mut prior_slots: Vec<ProtocolDeveloperSlot>,
    ) {
        let saved_len = prior_messages.len();
        if saved_len == 0 {
            return;
        }
        self.shift_developer_slots(saved_len);
        prior_slots.append(&mut self.developer_slots);
        self.developer_slots = prior_slots;
        prior_messages.extend(std::mem::take(&mut self.messages));
        self.messages = prior_messages;
    }

    /// Renders `self.messages[range_start..]` for outbound ACP prompt delivery, distilling only
    /// recorded protocol-originated developer/system slots while keeping `self.messages` untouched
    /// for deterministic `SessionPool` prefix hashing and exact conversational fidelity.
    #[must_use]
    pub fn render_messages_for_outbound(
        &self,
        range_start: usize,
        harness_override: Option<crate::harness_prompt::DetectedHarness>,
    ) -> std::borrow::Cow<'_, [CanonicalMessage]> {
        self.render_message_slice_for_outbound(&self.messages, range_start, harness_override)
    }

    /// Like [`Self::render_messages_for_outbound`], operating on an externally owned `messages`
    /// slice (e.g. after `self.messages` was moved into turn state) without copying when no
    /// developer-slot distillation or skill-reminder compaction applies.
    #[must_use]
    pub fn render_message_slice_for_outbound<'a>(
        &'a self,
        messages: &'a [CanonicalMessage],
        range_start: usize,
        harness_override: Option<crate::harness_prompt::DetectedHarness>,
    ) -> std::borrow::Cow<'a, [CanonicalMessage]> {
        let Some(slice) = messages.get(range_start..) else {
            return std::borrow::Cow::Borrowed(&[]);
        };
        let Some(harness) = self.distillation_harness_with(harness_override) else {
            return std::borrow::Cow::Borrowed(slice);
        };
        if crate::harness_prompt::distilled_harness_system_prompt(harness).is_none() {
            return std::borrow::Cow::Borrowed(slice);
        }
        let has_dev_slots = self
            .developer_slots
            .iter()
            .any(|slot| slot.msg_index >= range_start);
        let has_reminder_skills = crate::harness_prompt::slice_has_system_reminder_skills(slice);
        if !has_dev_slots && !has_reminder_skills {
            return std::borrow::Cow::Borrowed(slice);
        }
        let mut rendered = slice.to_vec();
        if has_dev_slots {
            crate::harness_prompt::apply_developer_slots_to_slice(
                harness,
                &self.developer_slots,
                range_start,
                &mut rendered,
            );
        }
        if has_reminder_skills {
            crate::harness_prompt::compact_system_reminder_skills_in_slice(&mut rendered);
        }
        std::borrow::Cow::Owned(rendered)
    }

    /// Effective harness whose developer slots [`Self::render_messages_for_outbound`] distills
    /// under `harness_override`, or `None` when developer slots are forwarded verbatim.
    #[must_use]
    pub fn distillation_harness_with(
        &self,
        harness_override: Option<crate::harness_prompt::DetectedHarness>,
    ) -> Option<crate::harness_prompt::DetectedHarness> {
        if !self.allow_prompt_distillation || self.auxiliary_task.is_some() {
            return None;
        }
        harness_override.or(self.detected_harness)
    }

    /// Harness whose developer slots [`Self::render_messages_for_outbound`] distills, or `None`
    /// when this turn forwards every developer slot verbatim.
    #[must_use]
    pub fn distillation_harness(&self) -> Option<crate::harness_prompt::DetectedHarness> {
        self.distillation_harness_with(None)
    }
}

/// Detects whether an incoming normalized turn is a harness-internal classifier or background
/// utility call (such as Claude Code's Auto Mode Stage 1/2 safety classifier, `WebSearch` sub-call,
/// `WebFetch` HTML->Markdown extractor, away-summary recap, or session title generator).
#[must_use]
pub fn detect_auxiliary_task(
    system_instructions: Option<&str>,
    messages: &[CanonicalMessage],
    client_tools: &[CanonicalToolSpec],
    enable_native_web_search: bool,
    enable_native_web_fetch: bool,
) -> Option<AuxiliaryTaskKind> {
    let last_user_text = last_user_plain_text(messages).unwrap_or_default();
    let trimmed_user = last_user_text.trim();
    let sys = system_instructions.unwrap_or_default();
    let conv_len = count_conversational_messages(messages);

    // 1. Claude Code Auto Mode safety classifier (Stage 1 & Stage 2), startup recon,
    //    & permission classifiers. Checked unconditionally before tool checks so Stage 1,
    //    Stage 2, and startup recon use the fast auxiliary model.
    if is_auto_mode_classifier_prompt(sys, trimmed_user) {
        return Some(AuxiliaryTaskKind::AutoModeClassifier);
    }

    // 2. Forked background away-recap or speculative next-prompt suggestion
    //    (Checked before `client_tools` because Claude Code / Codex may attach session tools
    //    when forking the conversation history for background recaps.)
    if trimmed_user.starts_with("The user stepped away and is coming back. Recap in")
        || (trimmed_user.starts_with("<recap>") && trimmed_user.contains("User stepped away"))
        || trimmed_user.contains("<prompt_suggestion>")
        || sys.contains("Suggest what the user might")
        || sys.contains(
            "Summarize what was done in this conversation. Write like a pull request description.",
        )
        || sys.contains("Summarize conversation changes as a pull request description.")
        || sys.starts_with("You design the live status widget of a coding agent's background job")
        || sys.contains("Never restate the stated purpose or name the shell")
    {
        return Some(AuxiliaryTaskKind::AwayRecapOrSuggestion);
    }

    // 2b. Forked session/agent naming requests (Oh My Pi `title-fork.md` & `tan-name.md`),
    //     which branch off multi-turn conversations and may carry full session `client_tools`.
    if (trimmed_user.starts_with("<title-request>")
        && trimmed_user.contains("Session UI request, not from the user."))
        || sys.contains("Name the background agent that carries out the request in the final")
        || (client_tools.is_empty()
            && !enable_native_web_search
            && !enable_native_web_fetch
            && sys.contains("You name conversations so the user can find them later"))
    {
        return Some(AuxiliaryTaskKind::SessionTitleOrTopic);
    }

    // 3. Session title / topic / branch name generator (Claude Code, Codex, OpenCode & Oh My Pi)
    let has_active_app_connector_or_tool_history = client_tools
        .iter()
        .any(|t| t.name.starts_with("mcp__codex_apps__"))
        || messages.iter().any(|m| {
            m.parts
                .iter()
                .any(|p| matches!(p, CanonicalPart::ToolCall { .. }))
        });
    if conv_len <= 2
        && (trimmed_user.starts_with("Generate a concise, single-line task title")
            || sys.contains("Generate a concise, single-line task title")
            || (!has_active_app_connector_or_tool_history
                && (trimmed_user.contains("your job is to provide a short title for a task")
                    || sys.contains("your job is to provide a short title for a task")
                    || trimmed_user.contains("Generate a concise UI title (")
                    || sys.contains("Generate a concise UI title (")
                    || trimmed_user.starts_with("Generate a concise, 3-6 word title")
                    || sys.contains("Generate a concise, 3-6 word title")
                    || trimmed_user.starts_with("Generate a short, descriptive title")
                    || sys.contains("Generate a short, descriptive title")))
            || trimmed_user.contains("Write the title in the predominant language of the session")
            || sys.contains("Write the title in the predominant language of the session")
            || (client_tools.is_empty()
                && !has_active_app_connector_or_tool_history
                && (sys.starts_with("You write short session titles.")
                    || (trimmed_user.starts_with("You are coming up with a succinct title")
                        && trimmed_user.contains(
                            "Write the title in the predominant language of the description",
                        ))))
            || sys.contains("isNewTopic")
            || sys.contains("You name conversations so the user can find them later")
            || sys.contains("You name coding-agent sessions.")
            || sys.contains("You head coding-agent session titles with a small card.")
            || sys.contains("Name the plan in the next user message:")
            || sys.contains("NEVER echo header names or assignment structure.")
            || sys.contains("You are a title generator")
            || sys.contains("Create a concise title for an AI coding-assistant session")
            || sys.contains("Generate a short title for this conversation")
            || trimmed_user
                .starts_with("Generate the session title from this JSON array of human messages:")
            || trimmed_user.starts_with("Generate a short title for this conversation")
            || (trimmed_user.starts_with("<session>")
                && trimmed_user.contains("</session>")
                && trimmed_user.contains("title")))
    {
        return Some(AuxiliaryTaskKind::SessionTitleOrTopic);
    }

    if !client_tools.is_empty() || enable_native_web_fetch {
        return None;
    }

    // OpenCode built-in hidden `summary` agent (`PROMPT_SUMMARY`), which summarizes multi-turn
    // sessions (`conv_len > 2`) with `client_tools` denied (`*`: `deny`).
    if !enable_native_web_search
        && sys.starts_with(
            "Summarize what was done in this conversation. Write like a pull request description.",
        )
    {
        return Some(AuxiliaryTaskKind::AwayRecapOrSuggestion);
    }

    if enable_native_web_search {
        if conv_len <= 1
            && (trimmed_user.starts_with("Perform a web search for the query:")
                || trimmed_user.starts_with("Perform a web search for:"))
        {
            return Some(AuxiliaryTaskKind::WebSearchSubrequest);
        }
        return None;
    }

    // 4. Claude Code `WebFetch` HTML-to-Markdown / prompt extraction sub-request
    if conv_len <= 1
        && (trimmed_user.starts_with("Web page content:\n---\n")
            || trimmed_user.starts_with("Web page content:\r\n---\r\n"))
    {
        return Some(AuxiliaryTaskKind::WebFetchExtractor);
    }

    // 5. Oh My Pi (`omp`) one-shot startup skill routing-hint compressor, commit-message
    //    generator, and background memory extractor / consolidator (`client_tools` empty above).
    if conv_len <= 2
        && (trimmed_user.starts_with("Compress into one routing hint of at most 12 words:")
            || sys.starts_with("From provided diff, generate concise git commit message.")
            || sys.starts_with("You are a precise long-term memory extractor.")
            || sys.starts_with("Summarize memories in 1-3 concise sentences.")
            || sys.starts_with("Generate a concise commit message"))
    {
        return Some(AuxiliaryTaskKind::AwayRecapOrSuggestion);
    }

    None
}

/// Returns `true` when `text` is a synthetic harness wrapper (`<developer_instructions>`,
/// `<system-reminder>`, or DeepSeek Harness's per-step sampled clock block) rather than
/// human-authored conversational input.
#[must_use]
pub fn is_ephemeral_harness_context_text(text: &str) -> bool {
    let tr = text.trim();
    if tr.is_empty() {
        return true;
    }
    if (tr.starts_with("<developer_instructions>") && tr.ends_with("</developer_instructions>"))
        || (tr.starts_with("<system-reminder>") && tr.ends_with("</system-reminder>"))
    {
        return true;
    }
    is_dsh_sampled_time_block(tr)
}

/// Returns `true` when every non-empty line in `text` belongs to DeepSeek Harness's per-step
/// timestamp / timezone / elapsed-time preamble.
#[must_use]
pub fn is_dsh_sampled_time_block(text: &str) -> bool {
    let mut saw_sampled_line = false;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("Time sampled while preparing turn ") {
            saw_sampled_line = true;
        } else if line.starts_with("Browser time zone for this request:")
            || line.starts_with("Elapsed since the preceding model-visible message:")
        {
            // Companion line in the same sampled-time message.
        } else {
            return false;
        }
    }
    saw_sampled_line
}

fn count_conversational_messages(messages: &[CanonicalMessage]) -> usize {
    messages
        .iter()
        .filter(|m| {
            !m.parts.iter().all(
                |p| matches!(p, CanonicalPart::Text(t) if is_ephemeral_harness_context_text(t)),
            )
        })
        .count()
}

fn is_auto_mode_classifier_prompt(sys: &str, user_text: &str) -> bool {
    if user_text.starts_with("## Pre-gathered recon (mechanically collected")
        || user_text.contains("Err on the side of blocking.")
        || sys.contains("Err on the side of blocking.")
    {
        return true;
    }
    // Codex Guardian v2 / Code Mode & Node REPL recursive tool-call security classifier
    if (sys.contains("needs blocking security review")
        || user_text.contains("needs blocking security review"))
        && (sys.contains("Review nested calls")
            || user_text.contains("Review nested calls")
            || sys.contains("Predict whether the agent's")
            || user_text.contains("Predict whether the agent's"))
    {
        return true;
    }
    let has_block_tag = user_text.contains("<block>")
        || sys.contains("<block>")
        || user_text.contains("</block>")
        || sys.contains("</block>");
    if has_block_tag
        && (user_text.contains("Stage 1")
            || user_text.contains("Stage 2")
            || sys.contains("Stage 1")
            || sys.contains("Stage 2")
            || sys.contains("auto mode")
            || sys.contains("classifier"))
    {
        return true;
    }
    sys.contains("Transcript classifier") || sys.contains("auto mode classifier")
}

/// Extracts a clean search query hint from a dedicated web-search prompt (or short user message)
/// for populating `server_tool_use` / `web_search_call` metadata when Gemini grounds directly.
#[must_use]
pub fn extract_search_query_hint(messages: &[CanonicalMessage]) -> Option<String> {
    let raw = last_user_plain_text(messages)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    for prefix in [
        "Perform a web search for the query:",
        "Perform a web search for:",
    ] {
        if let Some(after) = trimmed.strip_prefix(prefix) {
            let first_line = after.lines().next().unwrap_or(after).trim();
            if !first_line.is_empty() {
                return Some(first_line.to_owned());
            }
        }
    }
    let single_line = trimmed.lines().next().unwrap_or(trimmed).trim();
    let bounded: String = single_line.chars().take(160).collect();
    (!bounded.is_empty()).then_some(bounded)
}

fn last_user_plain_text(messages: &[CanonicalMessage]) -> Option<String> {
    for skip_ephemeral in [true, false] {
        for msg in messages
            .iter()
            .rev()
            .filter(|m| m.role == CanonicalRole::User)
        {
            let parts: Vec<&str> = msg
                .parts
                .iter()
                .filter_map(|p| match p {
                    CanonicalPart::Text(t)
                        if !t.trim().is_empty()
                            && (!skip_ephemeral || !is_ephemeral_harness_context_text(t)) =>
                    {
                        Some(t.as_str())
                    }
                    _ => None,
                })
                .collect();
            if !parts.is_empty() {
                return Some(parts.join("\n"));
            }
            if !skip_ephemeral {
                break;
            }
        }
    }
    None
}

/// Extracts unique `[title](https://...)` markdown hyperlinks and their character offsets from `text`.
#[must_use]
pub fn extract_markdown_links(text: &str) -> Vec<MarkdownLinkSpan> {
    let mut results: Vec<MarkdownLinkSpan> = Vec::new();
    let mut rest = text;
    let mut char_cursor: usize = 0;

    while let Some(open_bracket) = rest.find('[') {
        let Some((before, from_bracket)) = rest.split_at_checked(open_bracket) else {
            break;
        };
        char_cursor = char_cursor.saturating_add(before.chars().count());
        let link_start_char = char_cursor;

        let Some((_, after_open_bracket)) = from_bracket.split_at_checked(1) else {
            break;
        };

        // Guard against image syntax `![alt](url)`
        if before.ends_with('!') {
            char_cursor = char_cursor.saturating_add(1);
            rest = after_open_bracket;
            continue;
        }

        if let Some(close_rel) = after_open_bracket.find("](") {
            let Some((raw_title, from_mid)) = after_open_bracket.split_at_checked(close_rel) else {
                break;
            };
            // Reject nested `[` or multi-line `[...]` spans
            if raw_title.contains('[') || raw_title.contains('\n') {
                char_cursor = char_cursor.saturating_add(1);
                rest = after_open_bracket;
                continue;
            }
            let Some((_, after_mid)) = from_mid.split_at_checked(2) else {
                break;
            };
            if let Some(close_paren) = after_mid.find(')') {
                let Some((raw_url_part, from_close_paren)) =
                    after_mid.split_at_checked(close_paren)
                else {
                    break;
                };
                let url = raw_url_part
                    .split_whitespace()
                    .next()
                    .unwrap_or_default()
                    .trim();
                let consumed_chars =
                    1 + raw_title.chars().count() + 2 + raw_url_part.chars().count() + 1;
                let link_end_char = link_start_char.saturating_add(consumed_chars);

                if (url.starts_with("https://") || url.starts_with("http://"))
                    && !url.contains('\n')
                {
                    let clean_title = if raw_title.trim().is_empty() {
                        url.to_owned()
                    } else {
                        raw_title.trim().to_owned()
                    };
                    results.push(MarkdownLinkSpan {
                        title: clean_title,
                        url: url.to_owned(),
                        start_char: link_start_char,
                        end_char: link_end_char,
                    });
                }

                char_cursor = link_end_char;
                let Some((_, after_close)) = from_close_paren.split_at_checked(1) else {
                    break;
                };
                rest = after_close;
                continue;
            }
        }

        char_cursor = char_cursor.saturating_add(1);
        rest = after_open_bracket;
    }

    results
}

/// Parses a `data:<mime>;base64,<payload>` URL into `(media_type, base64_data)`.
pub fn parse_base64_data_url(url: &str) -> Result<(String, String), ValidationError> {
    let rest = url
        .trim()
        .strip_prefix("data:")
        .ok_or(ValidationError::InvalidImageDataUrl)?;
    let (meta, data) = rest
        .split_once(',')
        .ok_or(ValidationError::InvalidImageDataUrl)?;
    let media_type = meta
        .strip_suffix(";base64")
        .ok_or(ValidationError::InvalidImageDataUrl)?
        .trim();
    let cleaned_data = data.trim();
    if media_type.is_empty() || cleaned_data.is_empty() {
        return Err(ValidationError::InvalidImageDataUrl);
    }
    Ok((media_type.to_owned(), cleaned_data.to_owned()))
}

/// Fill only missing provider web capabilities for harnesses without their own tools.
pub(crate) fn missing_hosted_web_tools(
    harness: Option<crate::harness_prompt::DetectedHarness>,
    tools: &[CanonicalToolSpec],
    eligible: bool,
    search: bool,
    fetch: bool,
) -> (bool, bool) {
    use crate::harness_prompt::DetectedHarness::{
        ClaudeCode, Codex, Dsh, Generic, Omp, OpenCode, Pi,
    };
    if !eligible {
        return (false, false);
    }
    let (caller_search, caller_fetch) = declared_web_tools(tools);
    match harness {
        Some(Omp | OpenCode | Pi) => (!search && !caller_search, !fetch && !caller_fetch),
        Some(Dsh) => {
            // DSH PTC already exposes `tools.web_fetch` inside `run_code`, while `web_search`
            // is omitted unless a search provider is configured in DSH.
            let has_ptc_web_fetch = tools
                .iter()
                .any(crate::session_key::is_dsh_run_code_orchestrator_tool);
            (
                !search && !caller_search,
                !fetch && !caller_fetch && !has_ptc_web_fetch,
            )
        }
        Some(Codex | ClaudeCode | Generic) | None => (false, false),
    }
}

/// Whether a harness declares its own web search and web fetch tools, as `(search, fetch)`.
#[must_use]
pub fn declared_web_tools(tools: &[CanonicalToolSpec]) -> (bool, bool) {
    let mut search = false;
    let mut fetch = false;
    for tool in tools {
        let name = tool.name.to_ascii_lowercase();
        search |= matches!(
            name.as_str(),
            "web_search" | "websearch" | "search_web" | "google_search" | "exa_search"
        );
        fetch |= matches!(
            name.as_str(),
            "web_fetch" | "webfetch" | "fetch" | "fetch_url" | "read_url" | "read_url_content"
        );
    }
    (search, fetch)
}

#[cfg(test)]
mod tests;
