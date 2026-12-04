//! Model orchestration route configuration, fallback condition, and runtime telemetry types.
//!
//! This module contains zero async runtime, HTTP, or I/O dependencies. Routes compose multiple
//! provider/model members behind a single `route:<id>` selector with weighted or priority
//! selection, passive cooldowns, and configurable fallback triggers.

use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::ModelId;
use crate::provider::{OptimizationPolicy, ProviderId};

/// URL and header prefix that selects an orchestrated route instead of a single provider.
pub const ROUTE_SPEC_PREFIX: &str = "route:";

/// Maximum length in ASCII bytes of a validated [`RouteId`].
pub const MAX_ROUTE_ID_BYTES: usize = 64;

/// Default passive cooldown duration (5 minutes) applied to a failed route member.
pub use liftgate_config_defaults::DEFAULT_ROUTE_COOLDOWN_SECS;

/// Current schema version for [`RouteRegistryConfig`].
pub const DEFAULT_ROUTE_REGISTRY_VERSION: u32 = 1;

/// Syntax failure when parsing or constructing a [`RouteId`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum RouteIdError {
    #[error("route identifier must not be empty")]
    Empty,

    #[error("route identifier exceeds maximum length of {MAX_ROUTE_ID_BYTES} characters")]
    TooLong,

    #[error(
        "route identifier must start with [a-z0-9] and contain only lowercase ASCII letters, digits, '-' or '_'"
    )]
    InvalidCharacters,
}

/// Validated lowercase ASCII route identifier (`^[a-z0-9][a-z0-9_-]{0,63}$`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RouteId(Arc<str>);

impl RouteId {
    /// Normalizes case and validates slug syntax (`^[a-z0-9][a-z0-9_-]{0,63}$`).
    pub fn try_new(raw: impl AsRef<str>) -> Result<Self, RouteIdError> {
        let trimmed = raw.as_ref().trim();
        if trimmed.is_empty() {
            return Err(RouteIdError::Empty);
        }
        let normalized = trimmed.to_ascii_lowercase();
        if normalized.len() > MAX_ROUTE_ID_BYTES {
            return Err(RouteIdError::TooLong);
        }
        let mut bytes = normalized.bytes();
        let Some(first) = bytes.next() else {
            return Err(RouteIdError::Empty);
        };
        if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
            return Err(RouteIdError::InvalidCharacters);
        }
        if !bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_') {
            return Err(RouteIdError::InvalidCharacters);
        }
        Ok(Self(Arc::from(normalized.as_str())))
    }

    /// Returns the validated lowercase route slug.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Parses a prefixed route selector (`route:<id>`, case-insensitive prefix).
    #[must_use]
    pub fn parse_prefixed(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let (prefix, rest) = trimmed.split_at_checked(ROUTE_SPEC_PREFIX.len())?;
        if !prefix.eq_ignore_ascii_case(ROUTE_SPEC_PREFIX) {
            return None;
        }
        if rest.is_empty() || rest.bytes().next().is_some_and(|b| b.is_ascii_whitespace()) {
            return None;
        }
        Self::try_new(rest).ok()
    }

    /// Formats the route identifier in canonical `route:<id>` wire syntax.
    #[must_use]
    pub fn to_prefixed(&self) -> String {
        format!("{ROUTE_SPEC_PREFIX}{}", self.0)
    }
}

impl fmt::Display for RouteId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for RouteId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl TryFrom<String> for RouteId {
    type Error = RouteIdError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl From<RouteId> for String {
    fn from(value: RouteId) -> Self {
        value.0.to_string()
    }
}

/// Strategy used to pick among eligible [`RouteMemberRole::Primary`] members of a route.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteStrategy {
    /// Distribute new sessions across eligible primary members proportionally to their weights.
    #[default]
    Weighted,
    /// Pick the first eligible primary member in configuration order.
    Priority,
}

impl RouteStrategy {
    /// Canonical lowercase snake_case slug.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Weighted => "weighted",
            Self::Priority => "priority",
        }
    }

    /// Parses a strategy slug case-insensitively.
    #[must_use]
    pub fn from_slug(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "weighted" => Some(Self::Weighted),
            "priority" => Some(Self::Priority),
            _ => None,
        }
    }
}

impl fmt::Display for RouteStrategy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Tier of a member inside a [`RouteConfig`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteMemberRole {
    /// Selected first according to [`RouteConfig::strategy`].
    #[default]
    Primary,
    /// Used in configuration order when no primary member is ready and uncooled.
    Fallback,
}

impl RouteMemberRole {
    /// Canonical lowercase snake_case slug.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Fallback => "fallback",
        }
    }

    /// Parses a member role slug case-insensitively.
    #[must_use]
    pub fn from_slug(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "primary" => Some(Self::Primary),
            "fallback" => Some(Self::Fallback),
            _ => None,
        }
    }
}

impl fmt::Display for RouteMemberRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Failure or limit condition that can trigger a route fallback.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FallbackCondition {
    /// Upstream plan or account quota is exhausted.
    QuotaExhausted,
    /// Configured spend budget for the route member has been reached.
    BudgetExceeded,
    /// Upstream returned HTTP 429 / capacity rate limiting.
    RateLimited,
}

impl FallbackCondition {
    /// Canonical lowercase snake_case slug.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::QuotaExhausted => "quota_exhausted",
            Self::BudgetExceeded => "budget_exceeded",
            Self::RateLimited => "rate_limited",
        }
    }

    /// Parses a fallback condition slug case-insensitively (accepting `_` or `-` separators).
    #[must_use]
    pub fn from_slug(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "quota_exhausted" | "quota-exhausted" => Some(Self::QuotaExhausted),
            "budget_exceeded" | "budget-exceeded" => Some(Self::BudgetExceeded),
            "rate_limited" | "rate-limited" => Some(Self::RateLimited),
            _ => None,
        }
    }
}

impl fmt::Display for FallbackCondition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Optional spend budget caps for a route member (schema placeholder for budget enforcement).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RouteMemberBudget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monthly_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rolling_24h_usd: Option<f64>,
}

const fn default_member_weight() -> u32 {
    1
}

/// One provider (and optional model pin) participating in a [`RouteConfig`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RouteMemberConfig {
    pub provider: ProviderId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelId>,
    #[serde(default = "default_member_weight")]
    pub weight: u32,
    #[serde(default)]
    pub role: RouteMemberRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<RouteMemberBudget>,
}

fn default_fallback_conditions() -> Vec<FallbackCondition> {
    vec![
        FallbackCondition::QuotaExhausted,
        FallbackCondition::BudgetExceeded,
    ]
}

const fn default_cooldown_secs() -> u64 {
    DEFAULT_ROUTE_COOLDOWN_SECS
}

const fn default_route_enabled() -> bool {
    true
}

/// Configuration for one named model orchestration route (`route:<id>`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RouteConfig {
    pub id: RouteId,
    #[serde(default)]
    pub strategy: RouteStrategy,
    #[serde(default)]
    pub members: Vec<RouteMemberConfig>,
    #[serde(default = "default_fallback_conditions")]
    pub fallback_on: Vec<FallbackCondition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub optimization: Option<OptimizationPolicy>,
    #[serde(default = "default_cooldown_secs")]
    pub cooldown_secs: u64,
    #[serde(default = "default_route_enabled")]
    pub enabled: bool,
}

impl RouteConfig {
    /// Returns `true` when this route permits falling back on `reason`.
    #[must_use]
    pub fn allows_fallback(&self, reason: FallbackCondition) -> bool {
        self.fallback_on.contains(&reason)
    }

    /// Finds a route member matching `provider` and (when `model` is `Some`) preferring an exact
    /// model match before falling back to the first member configured for `provider`.
    #[must_use]
    pub fn find_member(
        &self,
        provider: &ProviderId,
        model: Option<&ModelId>,
    ) -> Option<&RouteMemberConfig> {
        if let Some(target_model) = model
            && let Some(exact) = self
                .members
                .iter()
                .find(|m| &m.provider == provider && m.model.as_ref() == Some(target_model))
        {
            return Some(exact);
        }
        self.members.iter().find(|m| &m.provider == provider)
    }
}

const fn default_route_registry_version() -> u32 {
    DEFAULT_ROUTE_REGISTRY_VERSION
}

/// Top-level persisted collection of model orchestration routes (`routes.json`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RouteRegistryConfig {
    #[serde(default = "default_route_registry_version")]
    pub version: u32,
    #[serde(default)]
    pub routes: Vec<RouteConfig>,
}

impl Default for RouteRegistryConfig {
    fn default() -> Self {
        Self {
            version: default_route_registry_version(),
            routes: Vec::new(),
        }
    }
}

impl RouteRegistryConfig {
    /// Looks up a route by its validated [`RouteId`].
    #[must_use]
    pub fn get(&self, id: &RouteId) -> Option<&RouteConfig> {
        self.routes.iter().find(|r| &r.id == id)
    }

    /// Mutably looks up a route by its validated [`RouteId`].
    pub fn get_mut(&mut self, id: &RouteId) -> Option<&mut RouteConfig> {
        self.routes.iter_mut().find(|r| &r.id == id)
    }

    /// Inserts `route` or replaces an existing entry with the same [`RouteId`].
    pub fn upsert(&mut self, route: RouteConfig) {
        if let Some(existing) = self.get_mut(&route.id) {
            *existing = route;
        } else {
            self.routes.push(route);
        }
    }

    /// Removes the route with `id`, returning `true` when an entry was deleted.
    pub fn remove(&mut self, id: &RouteId) -> bool {
        let before = self.routes.len();
        self.routes.retain(|r| &r.id != id);
        self.routes.len() != before
    }

    /// Normalizes schema version, deduplicates route identifiers in order, and deduplicates each
    /// route's `fallback_on` condition list.
    #[must_use]
    pub fn normalized(mut self) -> Self {
        if self.version == 0 {
            self.version = default_route_registry_version();
        }
        let mut seen_routes = HashSet::with_capacity(self.routes.len());
        self.routes.retain(|r| seen_routes.insert(r.id.clone()));
        for route in &mut self.routes {
            let mut seen_conditions = HashSet::with_capacity(route.fallback_on.len());
            route
                .fallback_on
                .retain(|cond| seen_conditions.insert(*cond));
        }
        self
    }
}

/// Telemetry record emitted when an orchestrated session falls back from one member to another.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteFallbackEvent {
    pub timestamp_secs: u64,
    pub session_key: String,
    pub route_id: RouteId,
    pub from_provider: ProviderId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_model: Option<ModelId>,
    pub to_provider: ProviderId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_model: Option<ModelId>,
    pub reason: FallbackCondition,
}

/// Point-in-time snapshot of one active passive cooldown entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteCooldownSnapshot {
    pub provider: ProviderId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelId>,
    pub reason: FallbackCondition,
    pub expires_at_secs: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_id_validates_normalizes_and_formats() {
        let id = RouteId::try_new("Coding-Team_1").unwrap();
        assert_eq!(id.as_str(), "coding-team_1");
        assert_eq!(id.as_ref(), "coding-team_1");
        assert_eq!(id.to_string(), "coding-team_1");
        assert_eq!(id.to_prefixed(), "route:coding-team_1");

        assert_eq!(RouteId::try_new(""), Err(RouteIdError::Empty));
        assert_eq!(RouteId::try_new("   "), Err(RouteIdError::Empty));
        assert_eq!(
            RouteId::try_new("-leading-dash"),
            Err(RouteIdError::InvalidCharacters)
        );
        assert_eq!(
            RouteId::try_new("_leading_underscore"),
            Err(RouteIdError::InvalidCharacters)
        );
        assert_eq!(
            RouteId::try_new("has space"),
            Err(RouteIdError::InvalidCharacters)
        );
        assert_eq!(
            RouteId::try_new("has:colon"),
            Err(RouteIdError::InvalidCharacters)
        );

        let max_len = "a".repeat(MAX_ROUTE_ID_BYTES);
        assert!(RouteId::try_new(&max_len).is_ok());
        let too_long = "a".repeat(MAX_ROUTE_ID_BYTES + 1);
        assert_eq!(RouteId::try_new(&too_long), Err(RouteIdError::TooLong));
    }

    #[test]
    fn route_id_parse_prefixed_handles_case_and_rejects_bad_inputs() {
        assert_eq!(
            RouteId::parse_prefixed("route:coding").unwrap().as_str(),
            "coding"
        );
        assert_eq!(
            RouteId::parse_prefixed("  ROUTE:Fast_Lane-2  ")
                .unwrap()
                .as_str(),
            "fast_lane-2"
        );
        assert!(RouteId::parse_prefixed("coding").is_none());
        assert!(RouteId::parse_prefixed("route:").is_none());
        assert!(RouteId::parse_prefixed("route: coding").is_none());
        assert!(RouteId::parse_prefixed("route:-bad").is_none());
        assert!(RouteId::parse_prefixed("route:bad/path").is_none());
    }

    #[test]
    fn route_id_serde_round_trip_validates() {
        let json = serde_json::to_string(&RouteId::try_new("coding").unwrap()).unwrap();
        assert_eq!(json, r#""coding""#);
        let parsed: RouteId = serde_json::from_str(r#""Coding_2""#).unwrap();
        assert_eq!(parsed.as_str(), "coding_2");
        assert!(serde_json::from_str::<RouteId>(r#""-bad""#).is_err());
    }

    #[test]
    fn strategy_role_and_condition_slugs_round_trip() {
        for strategy in [RouteStrategy::Weighted, RouteStrategy::Priority] {
            assert_eq!(RouteStrategy::from_slug(strategy.as_str()), Some(strategy));
            let val = serde_json::to_value(strategy).unwrap();
            assert_eq!(val.as_str(), Some(strategy.as_str()));
        }
        assert_eq!(RouteStrategy::from_slug("unknown"), None);

        for role in [RouteMemberRole::Primary, RouteMemberRole::Fallback] {
            assert_eq!(RouteMemberRole::from_slug(role.as_str()), Some(role));
            let val = serde_json::to_value(role).unwrap();
            assert_eq!(val.as_str(), Some(role.as_str()));
        }

        for cond in [
            FallbackCondition::QuotaExhausted,
            FallbackCondition::BudgetExceeded,
            FallbackCondition::RateLimited,
        ] {
            assert_eq!(FallbackCondition::from_slug(cond.as_str()), Some(cond));
            let val = serde_json::to_value(cond).unwrap();
            assert_eq!(val.as_str(), Some(cond.as_str()));
        }
        assert_eq!(
            FallbackCondition::from_slug("rate-limited"),
            Some(FallbackCondition::RateLimited)
        );
        assert_eq!(FallbackCondition::from_slug("timeout"), None);
    }

    #[test]
    fn route_config_defaults_and_member_lookup() {
        let raw = r#"{
            "id": "coding",
            "members": [
                { "provider": "openai", "model": "gpt-5.4" },
                { "provider": "openai", "model": "gpt-5.4-mini" },
                { "provider": "anthropic" }
            ]
        }"#;
        let cfg: RouteConfig = serde_json::from_str(raw).unwrap();
        assert_eq!(cfg.strategy, RouteStrategy::Weighted);
        assert_eq!(cfg.cooldown_secs, DEFAULT_ROUTE_COOLDOWN_SECS);
        assert!(cfg.enabled);
        assert!(cfg.allows_fallback(FallbackCondition::QuotaExhausted));
        assert!(cfg.allows_fallback(FallbackCondition::BudgetExceeded));
        assert!(!cfg.allows_fallback(FallbackCondition::RateLimited));
        assert_eq!(cfg.members[0].weight, 1);
        assert_eq!(cfg.members[0].role, RouteMemberRole::Primary);

        let mini = ModelId::try_new("gpt-5.4-mini").unwrap();
        let other = ModelId::try_new("o3").unwrap();
        let exact = cfg.find_member(&ProviderId::openai(), Some(&mini)).unwrap();
        assert_eq!(exact.model.as_ref(), Some(&mini));

        // Unmatched model falls back to first member for that provider.
        let fallback_first = cfg
            .find_member(&ProviderId::openai(), Some(&other))
            .unwrap();
        assert_eq!(
            fallback_first.model.as_ref().map(ModelId::as_str),
            Some("gpt-5.4")
        );

        let none_model = cfg.find_member(&ProviderId::anthropic(), None).unwrap();
        assert_eq!(none_model.model, None);
        assert!(cfg.find_member(&ProviderId::gemini(), None).is_none());
    }

    #[test]
    fn route_registry_crud_and_normalize() {
        let mut reg = RouteRegistryConfig {
            version: 0,
            routes: vec![],
        };
        let coding_id = RouteId::try_new("coding").unwrap();
        let fast_id = RouteId::try_new("fast").unwrap();

        reg.upsert(RouteConfig {
            id: coding_id.clone(),
            strategy: RouteStrategy::Weighted,
            members: vec![],
            fallback_on: vec![
                FallbackCondition::QuotaExhausted,
                FallbackCondition::QuotaExhausted,
            ],
            optimization: None,
            cooldown_secs: DEFAULT_ROUTE_COOLDOWN_SECS,
            enabled: true,
        });
        reg.routes.push(RouteConfig {
            id: coding_id.clone(),
            strategy: RouteStrategy::Priority,
            members: vec![],
            fallback_on: vec![],
            optimization: None,
            cooldown_secs: 60,
            enabled: false,
        });
        reg.upsert(RouteConfig {
            id: fast_id.clone(),
            strategy: RouteStrategy::Priority,
            members: vec![],
            fallback_on: vec![FallbackCondition::RateLimited],
            optimization: None,
            cooldown_secs: 120,
            enabled: true,
        });

        let mut norm = reg.normalized();
        assert_eq!(norm.version, DEFAULT_ROUTE_REGISTRY_VERSION);
        assert_eq!(norm.routes.len(), 2);
        assert_eq!(
            norm.get(&coding_id).unwrap().fallback_on,
            vec![FallbackCondition::QuotaExhausted]
        );
        assert!(norm.remove(&fast_id));
        assert!(!norm.remove(&fast_id));
        assert!(norm.get(&fast_id).is_none());
    }
}
