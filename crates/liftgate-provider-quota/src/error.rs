//! [`QuotaError`]: typed quota-read failures, mapped onto stable dashboard-safe kinds.
//!
//! No variant keeps text a CLI or its backend produced (stderr, JSON-RPC error messages, JSON
//! values): such text can carry tokens, proxy credentials or account ids, and neither the API
//! nor the log may repeat it. Variants keep only what the gateway itself knows: the program,
//! the exit status, the JSON-RPC method and code, and where decoding stopped.

use std::fmt;
use std::io;
use std::time::Duration;

use liftgate_provider_stateful::job::ProcessGroupError;
use liftgate_types::quota::{QuotaFailure, QuotaFailureKind};
use serde_json::error::Category;
use thiserror::Error;

/// Status values a CLI verdict (`agy` `status`) is reported with: the gRPC canonical codes and
/// the generic failure words. Anything else becomes `UNKNOWN`, because a free-form value can
/// be an account id or a token.
const KNOWN_STATUSES: [&str; 17] = [
    "ERROR",
    "FAILED",
    "FAILURE",
    "CANCELLED",
    "UNKNOWN",
    "INVALID_ARGUMENT",
    "DEADLINE_EXCEEDED",
    "NOT_FOUND",
    "ALREADY_EXISTS",
    "PERMISSION_DENIED",
    "RESOURCE_EXHAUSTED",
    "FAILED_PRECONDITION",
    "ABORTED",
    "OUT_OF_RANGE",
    "UNIMPLEMENTED",
    "INTERNAL",
    "UNAVAILABLE",
];

/// Why reading a provider's plan quota failed.
#[derive(Debug, Error)]
pub enum QuotaError {
    #[error("failed to start `{program}`")]
    Spawn {
        program: String,
        #[source]
        source: io::Error,
    },

    #[error("failed to place the quota probe in its own process group")]
    ProcessGroup(#[from] ProcessGroupError),

    #[error("the quota probe's {stream} pipe was not captured")]
    PipeUnavailable { stream: &'static str },

    #[error("failed to read the quota probe's output")]
    Io(#[source] io::Error),

    #[error("quota query timed out after {}s", after.as_secs())]
    Timeout { after: Duration },

    #[error("quota output exceeded {limit} bytes")]
    OutputTooLarge { limit: usize },

    #[error("`{program}` exited with status {code}")]
    Exit { program: String, code: i32 },

    #[error("`{program}` was terminated by a signal")]
    Killed { program: String },

    #[error("the provider CLI exited before answering")]
    ChannelClosed,

    #[error("`{method}` failed with JSON-RPC error {code}")]
    Rpc { method: &'static str, code: i64 },

    #[error("this CLI version has no `{method}` method")]
    MethodNotFound { method: &'static str },

    #[error("the provider CLI is not signed in")]
    SignedOut,

    #[error("{reason}")]
    Unsupported { reason: &'static str },

    #[error("{what} reported status {status}")]
    Reported {
        what: &'static str,
        /// One of the known status values, `UNKNOWN` for anything else.
        status: &'static str,
    },

    #[error("the CLI speaks ACP protocol version {version}, not {expected}")]
    ProtocolVersion { version: u32, expected: u32 },

    #[error("unexpected quota response: {what}")]
    Malformed {
        what: &'static str,
        #[source]
        fault: Option<JsonFault>,
    },

    #[error("the quota read stopped before it finished")]
    Stopped,
}

/// Where a CLI answer stopped decoding: the class and position only, never the offending value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JsonFault {
    pub category: Category,
    pub line: usize,
    pub column: usize,
}

impl JsonFault {
    pub(crate) fn of(err: &serde_json::Error) -> Self {
        Self {
            category: err.classify(),
            line: err.line(),
            column: err.column(),
        }
    }
}

impl fmt::Display for JsonFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let class = match self.category {
            Category::Io => "read error",
            Category::Syntax => "syntax error",
            Category::Data => "unexpected value",
            Category::Eof => "truncated answer",
        };
        write!(f, "{class} at line {}, column {}", self.line, self.column)
    }
}

impl std::error::Error for JsonFault {}

impl QuotaError {
    pub(crate) fn malformed(what: &'static str, err: &serde_json::Error) -> Self {
        Self::Malformed {
            what,
            fault: Some(JsonFault::of(err)),
        }
    }

    /// A CLI's own non-success verdict, kept only as one of the known status values
    /// (`UNAUTHENTICATED` means signed out); anything else becomes `UNKNOWN`.
    pub(crate) fn reported(what: &'static str, status: &str) -> Self {
        let status = status.trim();
        if status.eq_ignore_ascii_case("UNAUTHENTICATED") {
            return Self::SignedOut;
        }
        Self::Reported {
            what,
            status: KNOWN_STATUSES
                .into_iter()
                .find(|known| known.eq_ignore_ascii_case(status))
                .unwrap_or("UNKNOWN"),
        }
    }

    /// Stable tag for API clients.
    #[must_use]
    pub fn kind(&self) -> QuotaFailureKind {
        match self {
            Self::Spawn { source, .. } if source.kind() == io::ErrorKind::NotFound => {
                QuotaFailureKind::NotInstalled
            }
            Self::SignedOut => QuotaFailureKind::SignedOut,
            Self::Unsupported { .. } | Self::MethodNotFound { .. } => QuotaFailureKind::Unsupported,
            Self::Timeout { .. } => QuotaFailureKind::Timeout,
            Self::Malformed { .. } | Self::ProtocolVersion { .. } | Self::OutputTooLarge { .. } => {
                QuotaFailureKind::Malformed
            }
            Self::Spawn { .. }
            | Self::ProcessGroup(_)
            | Self::PipeUnavailable { .. }
            | Self::Io(_)
            | Self::Exit { .. }
            | Self::Killed { .. }
            | Self::ChannelClosed
            | Self::Rpc { .. }
            | Self::Reported { .. }
            | Self::Stopped => QuotaFailureKind::Upstream,
        }
    }

    /// Dashboard-safe summary: a stable kind plus an actionable message built only from what
    /// the gateway knows (see the module docs).
    #[must_use]
    pub fn to_failure(&self) -> QuotaFailure {
        let message = match self {
            Self::Spawn { program, source } if source.kind() == io::ErrorKind::NotFound => {
                format!("`{program}` is not installed or not on PATH")
            }
            Self::Spawn { program, source } => {
                format!("failed to start `{program}`: {}", source.kind())
            }
            Self::Malformed {
                what,
                fault: Some(fault),
            } => format!("unexpected quota response: {what} ({fault})"),
            other => other.to_string(),
        };
        QuotaFailure {
            kind: self.kind(),
            message,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_binary_is_reported_as_not_installed() {
        let err = QuotaError::Spawn {
            program: "agy".to_owned(),
            source: io::Error::from(io::ErrorKind::NotFound),
        };
        assert_eq!(err.kind(), QuotaFailureKind::NotInstalled);
        assert_eq!(
            err.to_failure().message,
            "`agy` is not installed or not on PATH"
        );
    }

    #[test]
    fn only_known_status_values_are_kept() {
        let err = QuotaError::reported("`agy /usage`", "error");
        assert_eq!(
            err.to_failure().message,
            "`agy /usage` reported status ERROR"
        );
        // Token-shaped and free-form values alike are never repeated.
        for raw in ["acct_8f3a2b", "sk-1", "token sk-1 expired for a@b.c"] {
            assert_eq!(
                QuotaError::reported("`agy /usage`", raw)
                    .to_failure()
                    .message,
                "`agy /usage` reported status UNKNOWN"
            );
        }
        assert_eq!(
            QuotaError::reported("`agy /usage`", "UNAUTHENTICATED").kind(),
            QuotaFailureKind::SignedOut
        );
    }

    #[test]
    fn decode_faults_keep_the_position_not_the_value() {
        let Err(source) = serde_json::from_str::<u32>(r#""secret@example.com""#) else {
            panic!("a string is not a u32");
        };
        let failure = QuotaError::malformed("`account/read` result", &source).to_failure();
        assert_eq!(failure.kind, QuotaFailureKind::Malformed);
        assert!(!failure.message.contains("secret"), "{}", failure.message);
        assert!(failure.message.contains("line 1"), "{}", failure.message);
    }
}
