//! [`QuotaError`]: typed quota-read failures, mapped onto stable dashboard-safe kinds.

use std::io;
use std::time::Duration;

use liftgate_provider_stateful::{job::ProcessGroupError, stdio_rpc::StatefulRpcError};
use liftgate_types::quota::{QuotaFailure, QuotaFailureKind};
use thiserror::Error;

/// Longest provider-supplied text kept in a failure message.
const MAX_DETAIL_CHARS: usize = 400;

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

    #[error("`{program}` exited with status {code:?}")]
    Exit {
        program: String,
        code: Option<i32>,
        /// Trimmed, bounded stderr (or stdout) of the CLI.
        detail: String,
    },

    #[error("quota RPC session failed")]
    Rpc(#[source] StatefulRpcError),

    #[error("the provider CLI is not signed in")]
    SignedOut,

    #[error("{reason}")]
    Unsupported { reason: &'static str },

    #[error("the provider reported an error")]
    Upstream {
        /// Bounded provider wording.
        message: String,
    },

    #[error("unexpected quota response: {what}")]
    Malformed {
        what: &'static str,
        #[source]
        source: Option<serde_json::Error>,
    },
}

impl QuotaError {
    pub(crate) fn malformed(what: &'static str, source: serde_json::Error) -> Self {
        Self::Malformed {
            what,
            source: Some(source),
        }
    }

    pub(crate) fn upstream(message: &str) -> Self {
        Self::Upstream {
            message: bounded(message),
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
            Self::Unsupported { .. } => QuotaFailureKind::Unsupported,
            Self::Timeout { .. } | Self::Rpc(StatefulRpcError::Timeout { .. }) => {
                QuotaFailureKind::Timeout
            }
            Self::Malformed { .. }
            | Self::OutputTooLarge { .. }
            | Self::Rpc(StatefulRpcError::Json(_)) => QuotaFailureKind::Malformed,
            Self::Spawn { .. }
            | Self::ProcessGroup(_)
            | Self::PipeUnavailable { .. }
            | Self::Io(_)
            | Self::Exit { .. }
            | Self::Upstream { .. }
            | Self::Rpc(
                StatefulRpcError::Spawn { .. }
                | StatefulRpcError::ProcessGroup(_)
                | StatefulRpcError::ChannelClosed
                | StatefulRpcError::RateLimited { .. }
                | StatefulRpcError::Rpc { .. },
            ) => QuotaFailureKind::Upstream,
        }
    }

    /// Dashboard-safe summary: a stable kind plus an actionable message. Provider wording is
    /// kept (it tells the user what to do); internal causes stay in the log.
    #[must_use]
    pub fn to_failure(&self) -> QuotaFailure {
        let message = match self {
            Self::Upstream { message } => message.clone(),
            Self::Rpc(StatefulRpcError::ChannelClosed) => {
                "the provider CLI exited before answering".to_owned()
            }
            Self::Exit { detail, code, .. } if !detail.is_empty() => match code {
                Some(code) => format!("exit status {code}: {detail}"),
                None => format!("terminated by a signal: {detail}"),
            },
            Self::Spawn { program, .. } if self.kind() == QuotaFailureKind::NotInstalled => {
                format!("`{program}` is not installed or not on PATH")
            }
            other => other.to_string(),
        };
        QuotaFailure {
            kind: self.kind(),
            message,
        }
    }
}

/// Trims provider text and caps it at [`MAX_DETAIL_CHARS`] characters.
pub(crate) fn bounded(text: &str) -> String {
    let trimmed = text.trim();
    match trimmed.char_indices().nth(MAX_DETAIL_CHARS) {
        Some((cut, _)) => format!("{}…", trimmed.get(..cut).unwrap_or(trimmed)),
        None => trimmed.to_owned(),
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
    fn provider_text_is_bounded_on_a_char_boundary() {
        let long = "é".repeat(MAX_DETAIL_CHARS + 10);
        let out = bounded(&long);
        assert_eq!(out.chars().count(), MAX_DETAIL_CHARS + 1);
        assert!(out.ends_with('…'));
    }
}
