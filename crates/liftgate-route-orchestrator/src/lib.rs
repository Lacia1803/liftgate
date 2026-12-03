//! Pure synchronous model route orchestrator for Liftgate.
//!
//! Coordinates weighted or priority member selection, passive per-member cooldown tracking, and
//! bounded fallback history for `route:<id>` configurations without any async runtime, HTTP, or
//! filesystem dependencies.

#![forbid(unsafe_code)]

use std::collections::hash_map::RandomState;
use std::collections::{HashMap, VecDeque};
use std::hash::{BuildHasher, Hasher};
use std::sync::{Mutex, MutexGuard};

use liftgate_types::config::ModelId;
use liftgate_types::provider::{OptimizationPolicy, ProviderId};
use liftgate_types::route::{
    FallbackCondition, RouteConfig, RouteCooldownSnapshot, RouteFallbackEvent, RouteId,
    RouteMemberConfig, RouteMemberRole, RouteStrategy,
};
use thiserror::Error;

/// Maximum number of recent [`RouteFallbackEvent`] entries retained in memory.
pub const MAX_FALLBACK_HISTORY: usize = 256;

/// Errors returned by [`RouteOrchestrator`] selection and fallback methods.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum RouteOrchestratorError {
    #[error("no eligible member available in route '{route_id}'")]
    NoEligibleMember { route_id: RouteId },

    #[error("route '{route_id}' is disabled")]
    RouteDisabled { route_id: RouteId },

    #[error("route '{route_id}' does not allow fallback on {reason}")]
    FallbackNotAllowed {
        route_id: RouteId,
        reason: FallbackCondition,
    },
}

/// Concrete provider/model target selected by [`RouteOrchestrator`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectedRouteMember {
    pub route_id: RouteId,
    pub provider: ProviderId,
    pub model: Option<ModelId>,
    pub role: RouteMemberRole,
    pub optimization: Option<OptimizationPolicy>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CooldownKey {
    provider: ProviderId,
    model: Option<ModelId>,
}

impl CooldownKey {
    fn new(provider: &ProviderId, model: Option<&ModelId>) -> Self {
        Self {
            provider: provider.clone(),
            model: model.cloned(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CooldownEntry {
    reason: FallbackCondition,
    expires_at_secs: u64,
}

#[derive(Debug)]
struct OrchestratorState {
    cooldowns: HashMap<CooldownKey, CooldownEntry>,
    fallback_history: VecDeque<RouteFallbackEvent>,
    rng_state: u64,
}

impl OrchestratorState {
    fn new() -> Self {
        Self {
            cooldowns: HashMap::new(),
            fallback_history: VecDeque::new(),
            rng_state: seed_from_random_state(),
        }
    }

    fn prune_expired_cooldowns(&mut self, now_secs: u64) {
        self.cooldowns
            .retain(|_, entry| entry.expires_at_secs > now_secs);
    }

    fn active_cooldown_expiry(
        &self,
        provider: &ProviderId,
        model: Option<&ModelId>,
        now_secs: u64,
    ) -> Option<u64> {
        let exact = self
            .cooldowns
            .get(&CooldownKey::new(provider, model))
            .filter(|e| e.expires_at_secs > now_secs)
            .map(|e| e.expires_at_secs);
        if model.is_none() {
            return exact;
        }
        let provider_wide = self
            .cooldowns
            .get(&CooldownKey::new(provider, None))
            .filter(|e| e.expires_at_secs > now_secs)
            .map(|e| e.expires_at_secs);
        match (exact, provider_wide) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    fn record_cooldown(
        &mut self,
        provider: &ProviderId,
        model: Option<&ModelId>,
        reason: FallbackCondition,
        now_secs: u64,
        cooldown_secs: u64,
    ) {
        self.prune_expired_cooldowns(now_secs);
        let key = CooldownKey::new(provider, model);
        if cooldown_secs == 0 {
            self.cooldowns.remove(&key);
            return;
        }
        self.cooldowns.insert(
            key,
            CooldownEntry {
                reason,
                expires_at_secs: now_secs.saturating_add(cooldown_secs),
            },
        );
    }

    fn next_roll_u64(&mut self) -> u64 {
        next_splitmix64(&mut self.rng_state)
    }
}

/// Thread-safe, interior-mutable route orchestrator tracking passive cooldowns and fallback events.
#[derive(Debug)]
pub struct RouteOrchestrator {
    state: Mutex<OrchestratorState>,
}

impl Default for RouteOrchestrator {
    fn default() -> Self {
        Self::new()
    }
}

impl RouteOrchestrator {
    /// Creates an empty orchestrator with a freshly seeded internal PRNG.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Mutex::new(OrchestratorState::new()),
        }
    }

    /// Selects an initial route member for a new session using the route's configured strategy.
    ///
    /// Preference order among members where `is_ready(&member.provider)` returns `true`:
    /// 1. Non-cooled [`RouteMemberRole::Primary`] members (weighted random for
    ///    [`RouteStrategy::Weighted`] with `weight > 0`, or config order for
    ///    [`RouteStrategy::Priority`]).
    /// 2. Non-cooled [`RouteMemberRole::Fallback`] members in config order.
    /// 3. The eligible ready member whose cooldown expires soonest (graceful degradation).
    pub fn select_initial(
        &self,
        route: &RouteConfig,
        now_secs: u64,
        is_ready: impl Fn(&ProviderId) -> bool,
    ) -> Result<SelectedRouteMember, RouteOrchestratorError> {
        self.select_from_route(route, now_secs, None, is_ready)
    }

    /// Deterministic variant of [`Self::select_initial`] that uses `roll_u64` instead of the
    /// internal PRNG when [`RouteStrategy::Weighted`] picks among multiple primary members.
    pub fn select_initial_with_roll(
        &self,
        route: &RouteConfig,
        now_secs: u64,
        roll_u64: u64,
        is_ready: impl Fn(&ProviderId) -> bool,
    ) -> Result<SelectedRouteMember, RouteOrchestratorError> {
        self.select_from_route(route, now_secs, Some(roll_u64), is_ready)
    }

    /// Records a passive cooldown on `(provider, model)` until `now_secs + cooldown_secs`.
    pub fn mark_cooldown(
        &self,
        provider: &ProviderId,
        model: Option<&ModelId>,
        reason: FallbackCondition,
        now_secs: u64,
        cooldown_secs: u64,
    ) {
        let mut guard = lock(&self.state);
        guard.record_cooldown(provider, model, reason, now_secs, cooldown_secs);
    }

    /// Returns `true` if `(provider, model)` (or a provider-wide `(provider, None)` entry) has an
    /// active cooldown at `now_secs`.
    #[must_use]
    pub fn is_in_cooldown(
        &self,
        provider: &ProviderId,
        model: Option<&ModelId>,
        now_secs: u64,
    ) -> bool {
        let guard = lock(&self.state);
        guard
            .active_cooldown_expiry(provider, model, now_secs)
            .is_some()
    }

    /// Attempts to fall back to another eligible route member after `failed_provider` fails with
    /// `reason`.
    ///
    /// Rejects with [`RouteOrchestratorError::RouteDisabled`] if `route.enabled` is `false`, or
    /// [`RouteOrchestratorError::FallbackNotAllowed`] if `route.allows_fallback(reason)` is
    /// `false`. Otherwise records a passive cooldown on `(failed_provider, failed_model)` for
    /// `route.cooldown_secs` and selects the next eligible member excluding `failed_provider` and
    /// `excluded_providers`.
    #[expect(
        clippy::too_many_arguments,
        reason = "fallback selection accepts route, failed provider/model, reason, exclusions, clock, and readiness predicate"
    )]
    pub fn select_fallback(
        &self,
        route: &RouteConfig,
        failed_provider: &ProviderId,
        failed_model: Option<&ModelId>,
        reason: FallbackCondition,
        excluded_providers: &[ProviderId],
        now_secs: u64,
        is_ready: impl Fn(&ProviderId) -> bool,
    ) -> Result<SelectedRouteMember, RouteOrchestratorError> {
        if !route.enabled {
            return Err(RouteOrchestratorError::RouteDisabled {
                route_id: route.id.clone(),
            });
        }
        if !route.allows_fallback(reason) {
            return Err(RouteOrchestratorError::FallbackNotAllowed {
                route_id: route.id.clone(),
                reason,
            });
        }

        // Evaluate caller readiness outside the state mutex to avoid lock-ordering hazards.
        let ready_members: Vec<&RouteMemberConfig> = route
            .members
            .iter()
            .filter(|m| {
                &m.provider != failed_provider
                    && !excluded_providers.contains(&m.provider)
                    && is_ready(&m.provider)
            })
            .collect();

        let mut guard = lock(&self.state);
        guard.record_cooldown(
            failed_provider,
            failed_model,
            reason,
            now_secs,
            route.cooldown_secs,
        );
        pick_candidate(route, &ready_members, &mut guard, now_secs, None)
    }

    /// Appends a fallback telemetry event, evicting the oldest entry if the bounded ring exceeds
    /// [`MAX_FALLBACK_HISTORY`].
    pub fn record_fallback_event(&self, event: RouteFallbackEvent) {
        let mut guard = lock(&self.state);
        guard.fallback_history.push_back(event);
        while guard.fallback_history.len() > MAX_FALLBACK_HISTORY {
            guard.fallback_history.pop_front();
        }
    }

    /// Returns recorded fallback events ordered newest first.
    #[must_use]
    pub fn recent_fallback_events(&self) -> Vec<RouteFallbackEvent> {
        let guard = lock(&self.state);
        guard.fallback_history.iter().rev().cloned().collect()
    }

    /// Prunes expired cooldown entries at `now_secs` and returns active cooldown snapshots sorted
    /// by soonest expiry first.
    #[must_use]
    pub fn active_cooldowns(&self, now_secs: u64) -> Vec<RouteCooldownSnapshot> {
        let mut guard = lock(&self.state);
        guard.prune_expired_cooldowns(now_secs);
        let mut snapshots: Vec<RouteCooldownSnapshot> = guard
            .cooldowns
            .iter()
            .map(|(key, entry)| RouteCooldownSnapshot {
                provider: key.provider.clone(),
                model: key.model.clone(),
                reason: entry.reason,
                expires_at_secs: entry.expires_at_secs,
            })
            .collect();
        snapshots.sort_by(|a, b| {
            a.expires_at_secs
                .cmp(&b.expires_at_secs)
                .then_with(|| a.provider.cmp(&b.provider))
                .then_with(|| {
                    a.model
                        .as_ref()
                        .map(ModelId::as_str)
                        .cmp(&b.model.as_ref().map(ModelId::as_str))
                })
        });
        snapshots
    }

    /// Clears any passive cooldown recorded for the exact `(provider, model)` key.
    pub fn clear_cooldown(&self, provider: &ProviderId, model: Option<&ModelId>) {
        let mut guard = lock(&self.state);
        guard.cooldowns.remove(&CooldownKey::new(provider, model));
    }

    fn select_from_route(
        &self,
        route: &RouteConfig,
        now_secs: u64,
        explicit_roll: Option<u64>,
        is_ready: impl Fn(&ProviderId) -> bool,
    ) -> Result<SelectedRouteMember, RouteOrchestratorError> {
        if !route.enabled {
            return Err(RouteOrchestratorError::RouteDisabled {
                route_id: route.id.clone(),
            });
        }
        let ready_members: Vec<&RouteMemberConfig> = route
            .members
            .iter()
            .filter(|m| is_ready(&m.provider))
            .collect();
        let mut guard = lock(&self.state);
        pick_candidate(route, &ready_members, &mut guard, now_secs, explicit_roll)
    }
}

fn pick_candidate(
    route: &RouteConfig,
    ready_members: &[&RouteMemberConfig],
    state: &mut OrchestratorState,
    now_secs: u64,
    explicit_roll: Option<u64>,
) -> Result<SelectedRouteMember, RouteOrchestratorError> {
    state.prune_expired_cooldowns(now_secs);

    let mut primaries: Vec<&RouteMemberConfig> = Vec::new();
    let mut fallbacks: Vec<&RouteMemberConfig> = Vec::new();
    for member in ready_members {
        match member.role {
            RouteMemberRole::Primary => {
                if route.strategy != RouteStrategy::Weighted || member.weight > 0 {
                    primaries.push(member);
                }
            }
            RouteMemberRole::Fallback => fallbacks.push(member),
        }
    }

    let uncooled_primaries: Vec<&RouteMemberConfig> = primaries
        .iter()
        .copied()
        .filter(|m| {
            state
                .active_cooldown_expiry(&m.provider, m.model.as_ref(), now_secs)
                .is_none()
        })
        .collect();

    if !uncooled_primaries.is_empty() {
        let chosen = match route.strategy {
            RouteStrategy::Priority => uncooled_primaries.first().copied(),
            RouteStrategy::Weighted => {
                let roll = explicit_roll.unwrap_or_else(|| state.next_roll_u64());
                pick_weighted(&uncooled_primaries, roll)
            }
        };
        if let Some(member) = chosen {
            return Ok(to_selected(route, member));
        }
    }

    if let Some(member) = fallbacks.iter().copied().find(|m| {
        state
            .active_cooldown_expiry(&m.provider, m.model.as_ref(), now_secs)
            .is_none()
    }) {
        return Ok(to_selected(route, member));
    }

    // All eligible ready members are currently cooling down: degrade gracefully to the one whose
    // cooldown expires soonest (breaking ties toward primaries and config order).
    let soonest = primaries
        .iter()
        .chain(fallbacks.iter())
        .copied()
        .min_by_key(|m| {
            state
                .active_cooldown_expiry(&m.provider, m.model.as_ref(), now_secs)
                .unwrap_or(u64::MAX)
        });

    soonest
        .map(|member| to_selected(route, member))
        .ok_or_else(|| RouteOrchestratorError::NoEligibleMember {
            route_id: route.id.clone(),
        })
}

fn to_selected(route: &RouteConfig, member: &RouteMemberConfig) -> SelectedRouteMember {
    SelectedRouteMember {
        route_id: route.id.clone(),
        provider: member.provider.clone(),
        model: member.model.clone(),
        role: member.role,
        optimization: route.optimization.clone(),
    }
}

fn pick_weighted<'a>(
    candidates: &[&'a RouteMemberConfig],
    roll_u64: u64,
) -> Option<&'a RouteMemberConfig> {
    let total_weight: u64 = candidates
        .iter()
        .fold(0u64, |acc, m| acc.saturating_add(u64::from(m.weight)));
    if total_weight == 0 {
        return None;
    }
    let mut target = roll_u64 % total_weight;
    for &member in candidates {
        let weight = u64::from(member.weight);
        if target < weight {
            return Some(member);
        }
        target -= weight;
    }
    candidates.last().copied()
}

fn seed_from_random_state() -> u64 {
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(0x9e37_79b9_7f4a_7c15);
    let seed = hasher.finish();
    if seed == 0 {
        0x243f_6a88_85a3_08d3
    } else {
        seed
    }
}

fn next_splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests;
