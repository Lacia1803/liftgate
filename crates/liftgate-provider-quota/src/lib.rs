//! Plan-quota readers for Liftgate's stateful providers.
//!
//! Each provider is read only through its own official CLI and that CLI's login:
//!
//! | driver | source | interface |
//! | --- | --- | --- |
//! | `agy_acp` | [`AgyUsage`] | `agy -p /usage --output-format json` (answered locally, no model turn) |
//! | `codex_app_server` | [`CodexRateLimits`] | `codex app-server` JSON-RPC `account/read` + `account/rateLimits/read` |
//! | `grok_acp` | [`GrokBilling`] | `grok agent stdio` ACP extension `_x.ai/billing` |
//!
//! [`QuotaSource`] is the shared contract. Each source is a zero-sized type, and the
//! one-byte [`QuotaDriver`] enum dispatches to them with a `match` (no vtables, no boxing);
//! [`read_quota`] drives any source under one deadline. Parsers are pure functions over the
//! CLI output, and [`QuotaCache`] coalesces concurrent dashboard reads per provider.
//!
//! Failures ([`QuotaError`]) never keep text a CLI produced, so neither the API nor the log can
//! repeat a token or account id from it.

mod agy;
mod cache;
mod codex;
mod error;
mod grok;
mod probe;
mod rfc3339;
mod transport;

pub use agy::{AGY_USAGE_ARGS, parse_agy_usage};
pub use cache::{LastGood, QuotaCache, QuotaCacheConfig, QuotaFailed, QuotaReading};
pub use codex::{CodexAccount, parse_codex_account, parse_codex_rate_limits};
pub use error::{JsonFault, QuotaError};
pub use grok::parse_grok_billing;
pub use probe::{
    AccountTag, AgyUsage, CodexRateLimits, GrokBilling, ProbeLogin, QuotaDriver, QuotaLimits,
    QuotaProbe, QuotaSource, read_quota,
};
