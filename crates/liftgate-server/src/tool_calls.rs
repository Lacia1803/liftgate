//! Bounded ring buffer of per-call tool I/O served at `/api/telemetry/tool-calls`.
//!
//! Every tool call the gateway sees is recorded here: suspended MCP round-trips, XML calls,
//! hub and dispatcher unwrapping, gateway-local 0-RTT replies, and gateway-hosted tools. The
//! buffer is independent of full-context capture: it never retains conversation history, each
//! stored field is clipped to a per-field cap, and the whole buffer is bounded by record count
//! and total bytes, evicting the oldest records first.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;

pub use liftgate_tool_failures::{
    PendingLedgerFlush, ToolFailureEntry, ToolFailureInput, ToolFailureLedger,
    ToolFailureLedgerLimits, classify_client_tool_output, looks_like_exception,
    reports_apply_patch_failure, reports_command_launch_or_rejection, reports_script_failure,
    reports_silent_orchestrator_subprocess_error,
};
use liftgate_tool_virtualizer::{LocalReplyKind, strip_call_prefix};
use liftgate_types::{
    canonical::{CanonicalMessage, CanonicalPart, CanonicalRole},
    session_key::{scrub_terminal_control_noise, strip_billing_noise, truncate_head_tail_lines},
    telemetry::{
        ToolCallDetail, ToolCallErrorKind, ToolCallRecord, ToolCallRoute, ToolCallStatus,
        ToolCallTelemetrySummary, ToolCallsResponse, ToolOutputBlock,
    },
};

/// Telemetry for tools answered by the gateway, shared by native HTTP and ACP.
pub(crate) fn local_reply_classification(
    kind: LocalReplyKind,
    is_error: bool,
) -> (ToolCallRoute, ToolCallStatus, Option<ToolCallErrorKind>) {
    let route = match kind {
        LocalReplyKind::Search => ToolCallRoute::ZeroRttSearch,
        LocalReplyKind::SpillRead => ToolCallRoute::ZeroRttSpillRead,
        LocalReplyKind::PreflightError | LocalReplyKind::DisabledTool => {
            let reason = if kind == LocalReplyKind::DisabledTool {
                ToolCallErrorKind::DisabledTool
            } else {
                ToolCallErrorKind::PreflightRejected
            };
            return (
                ToolCallRoute::ZeroRttPreflight,
                ToolCallStatus::PreflightRejected,
                Some(reason),
            );
        }
    };
    if is_error {
        (
            route,
            ToolCallStatus::Error,
            Some(ToolCallErrorKind::ToolError),
        )
    } else {
        (route, ToolCallStatus::Ok, None)
    }
}

/// Default number of retained tool calls.
pub const DEFAULT_MAX_TOOL_CALL_RECORDS: usize = 2_000;
/// Default cap applied separately to stored arguments and output text of one call.
pub const DEFAULT_MAX_TOOL_CALL_FIELD_BYTES: usize = 128 * 1024;
/// Default cap on the bytes retained across the whole buffer.
pub const DEFAULT_MAX_TOOL_CALL_TOTAL_BYTES: usize = 64 * 1024 * 1024;
/// A call still pending after this long is reported as abandoned.
pub const PENDING_TOOL_CALL_TTL_MS: u64 = 30 * 60 * 1000;

const PREVIEW_CHARS: usize = 240;
/// Cap on each id, name and MIME type kept per call. These come from peers (model-emitted tool
/// names, client-chosen model ids), so they are bounded like every other retained field.
const MAX_LABEL_BYTES: usize = 256;
/// Fixed per-record bookkeeping charged against the total byte budget.
const RECORD_OVERHEAD_BYTES: usize = 512;
/// Base64 prefix decoded when probing image dimensions (enough for JPEG SOF markers).
const IMAGE_PROBE_BASE64_CHARS: usize = 96 * 1024;
/// Largest base64 tool-result image retained as an inline dashboard preview.
pub const MAX_TOOL_IMAGE_PREVIEW_BASE64_BYTES: usize = 384 * 1024;
/// Raster formats safe to render back as `data:` URL previews (no SVG / scriptable formats).
const PREVIEWABLE_IMAGE_TYPES: [&str; 5] = [
    "image/png",
    "image/jpeg",
    "image/jpg",
    "image/gif",
    "image/webp",
];

/// Returns a copy of `data` when it is a raster image small enough to keep as a preview.
///
/// Rejects non-raster media types, empty or oversized payloads, and anything outside the
/// base64 alphabet so the dashboard can safely embed it in a `data:` URL.
#[must_use]
pub fn previewable_image_data(media_type: &str, data: &str, max_bytes: usize) -> Option<String> {
    let media_type = media_type.trim();
    let raster = PREVIEWABLE_IMAGE_TYPES
        .iter()
        .any(|known| media_type.eq_ignore_ascii_case(known));
    if !raster || data.is_empty() || data.len() > max_bytes {
        return None;
    }
    let base64 = data
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'\r' | b'\n'));
    base64.then(|| data.to_owned())
}

const _: () = assert!(
    DEFAULT_MAX_TOOL_CALL_FIELD_BYTES * 4 < DEFAULT_MAX_TOOL_CALL_TOTAL_BYTES,
    "a single record must never exceed the total tool-call budget"
);

/// Caller-settable bounds for [`ToolCallStore`]; `max_records == 0` disables recording.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolCallLimits {
    pub max_records: usize,
    pub max_field_bytes: usize,
    pub max_total_bytes: usize,
}

impl Default for ToolCallLimits {
    fn default() -> Self {
        Self {
            max_records: DEFAULT_MAX_TOOL_CALL_RECORDS,
            max_field_bytes: DEFAULT_MAX_TOOL_CALL_FIELD_BYTES,
            max_total_bytes: DEFAULT_MAX_TOOL_CALL_TOTAL_BYTES,
        }
    }
}

/// Task-level attribution shared by every call a turn emits.
#[derive(Clone, Debug, Default)]
pub struct ToolCallTaskContext {
    pub task_id: String,
    pub provider_id: String,
    pub session_id: Option<String>,
    pub model_id: String,
    pub harness_profile: &'static str,
    pub orchestrator_mode: Option<&'static str>,
    pub turn_index: u64,
}

/// Everything known about a call when the model emits it.
#[derive(Clone, Debug)]
pub struct ToolCallStart {
    pub call_id: String,
    pub route: ToolCallRoute,
    pub wire_tool_name: String,
    pub client_tool_name: Option<String>,
    pub is_orchestrator: bool,
    pub code_language: Option<String>,
    pub wire_arguments: String,
    /// Arguments forwarded to the client when they differ from `wire_arguments`.
    pub client_arguments: Option<String>,
    pub v4a_auto_repaired: bool,
}

/// Image attached to a tool result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolOutputImage {
    pub mime_type: String,
    pub base64_bytes: usize,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// Bounded base64 preview (see [`previewable_image_data`]).
    pub data: Option<String>,
}

impl ToolOutputImage {
    /// Describes a base64 image block, probing PNG / GIF / JPEG / WebP headers for its size.
    #[must_use]
    pub fn probe(mime_type: &str, base64_data: &str) -> Self {
        let dims = image_dimensions(base64_data);
        Self {
            mime_type: capped_label(mime_type),
            base64_bytes: base64_data.len(),
            width: dims.map(|(w, _)| w),
            height: dims.map(|(_, h)| h),
            data: previewable_image_data(
                mime_type,
                base64_data,
                MAX_TOOL_IMAGE_PREVIEW_BASE64_BYTES,
            ),
        }
    }
}

/// How a call ended.
#[derive(Clone, Debug)]
pub struct ToolCallOutcome {
    pub status: ToolCallStatus,
    pub error_kind: Option<ToolCallErrorKind>,
    /// Readable output (billing noise and terminal control sequences removed).
    pub text: String,
    /// Bytes of the output exactly as produced.
    pub raw_bytes: usize,
    pub sanitized: bool,
    pub spilled: bool,
    /// Exact text handed back to the model when the gateway spilled or annotated the output.
    pub forwarded_output: Option<String>,
    pub images: Vec<ToolOutputImage>,
}

impl ToolCallOutcome {
    /// Outcome of a client round-trip, classifying script failures the client did not flag.
    /// Errors of CodeMode orchestrators are refined to script exceptions when completed.
    #[must_use]
    pub fn from_client(raw: &str, is_error: bool) -> Self {
        let (text, sanitized) = readable_output(raw);
        let (status, error_kind) = classify_client_tool_output(&text, is_error, false);
        Self {
            status,
            error_kind,
            text,
            raw_bytes: raw.len(),
            sanitized,
            spilled: false,
            forwarded_output: None,
            images: Vec::new(),
        }
    }

    /// Outcome of a reply produced inside the gateway.
    #[must_use]
    pub fn local(
        text: String,
        status: ToolCallStatus,
        error_kind: Option<ToolCallErrorKind>,
    ) -> Self {
        Self {
            status,
            error_kind,
            raw_bytes: text.len(),
            text,
            sanitized: false,
            spilled: false,
            forwarded_output: None,
            images: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests;

mod diagnostics;
pub use diagnostics::*;

mod store;
pub use store::*;

mod previews;
pub use previews::*;
