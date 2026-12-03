use liftgate_types::config::ModelId;
use liftgate_types::provider::{OptimizationPolicy, ProviderId};
use liftgate_types::route::{
    DEFAULT_ROUTE_COOLDOWN_SECS, FallbackCondition, RouteConfig, RouteFallbackEvent, RouteId,
    RouteMemberConfig, RouteMemberRole, RouteStrategy,
};

use super::*;

fn route_id(slug: &str) -> RouteId {
    RouteId::try_new(slug).unwrap()
}

fn model_id(slug: &str) -> ModelId {
    ModelId::try_new(slug).unwrap()
}

fn member(
    provider: ProviderId,
    model: Option<&str>,
    weight: u32,
    role: RouteMemberRole,
) -> RouteMemberConfig {
    RouteMemberConfig {
        provider,
        model: model.map(model_id),
        weight,
        role,
        budget: None,
    }
}

fn coding_route(strategy: RouteStrategy, members: Vec<RouteMemberConfig>) -> RouteConfig {
    RouteConfig {
        id: route_id("coding"),
        strategy,
        members,
        fallback_on: vec![
            FallbackCondition::QuotaExhausted,
            FallbackCondition::BudgetExceeded,
        ],
        optimization: Some(OptimizationPolicy::passthrough()),
        cooldown_secs: DEFAULT_ROUTE_COOLDOWN_SECS,
        enabled: true,
    }
}

#[test]
fn orchestrator_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<RouteOrchestrator>();
}

#[test]
fn disabled_route_is_rejected() {
    let orch = RouteOrchestrator::new();
    let mut route = coding_route(
        RouteStrategy::Priority,
        vec![member(
            ProviderId::openai(),
            None,
            1,
            RouteMemberRole::Primary,
        )],
    );
    route.enabled = false;

    assert_eq!(
        orch.select_initial(&route, 1_000, |_| true),
        Err(RouteOrchestratorError::RouteDisabled {
            route_id: route.id.clone(),
        })
    );
    assert_eq!(
        orch.select_fallback(
            &route,
            &ProviderId::openai(),
            None,
            FallbackCondition::QuotaExhausted,
            &[],
            1_000,
            |_| true,
        ),
        Err(RouteOrchestratorError::RouteDisabled {
            route_id: route.id.clone(),
        })
    );
}

#[test]
fn weighted_selection_respects_deterministic_rolls_and_skips_zero_weight() {
    let orch = RouteOrchestrator::new();
    let route = coding_route(
        RouteStrategy::Weighted,
        vec![
            member(
                ProviderId::openai(),
                Some("gpt-5.4"),
                70,
                RouteMemberRole::Primary,
            ),
            member(
                ProviderId::anthropic(),
                Some("claude-sonnet-4"),
                30,
                RouteMemberRole::Primary,
            ),
            member(
                ProviderId::gemini(),
                Some("gemini-2.5-pro"),
                0,
                RouteMemberRole::Primary,
            ),
            member(ProviderId::agy(), None, 1, RouteMemberRole::Fallback),
        ],
    );

    let mut openai_hits = 0usize;
    let mut anthropic_hits = 0usize;
    for roll in 0..100u64 {
        let selected = orch
            .select_initial_with_roll(&route, 1_000, roll, |_| true)
            .unwrap();
        assert_eq!(selected.route_id, route.id);
        assert_eq!(selected.role, RouteMemberRole::Primary);
        assert_eq!(selected.optimization, route.optimization);
        if selected.provider == ProviderId::openai() {
            openai_hits += 1;
        } else if selected.provider == ProviderId::anthropic() {
            anthropic_hits += 1;
        } else {
            panic!("unexpected provider selected: {}", selected.provider);
        }
    }
    assert_eq!(openai_hits, 70);
    assert_eq!(anthropic_hits, 30);

    // Live PRNG selection also picks one of the positive-weight primaries.
    let live = orch.select_initial(&route, 1_000, |_| true).unwrap();
    assert!(live.provider == ProviderId::openai() || live.provider == ProviderId::anthropic());
}

#[test]
fn priority_selection_follows_config_order_and_skips_unready() {
    let orch = RouteOrchestrator::new();
    let route = coding_route(
        RouteStrategy::Priority,
        vec![
            member(ProviderId::openai(), None, 1, RouteMemberRole::Primary),
            member(ProviderId::anthropic(), None, 1, RouteMemberRole::Primary),
            member(ProviderId::gemini(), None, 1, RouteMemberRole::Fallback),
        ],
    );

    let first = orch.select_initial(&route, 1_000, |_| true).unwrap();
    assert_eq!(first.provider, ProviderId::openai());
    assert_eq!(first.role, RouteMemberRole::Primary);

    // When openai is not ready, priority falls through to the second primary.
    let second = orch
        .select_initial(&route, 1_000, |p| p != &ProviderId::openai())
        .unwrap();
    assert_eq!(second.provider, ProviderId::anthropic());
    assert_eq!(second.role, RouteMemberRole::Primary);

    // When all primaries are unready, fallback is selected.
    let fb = orch
        .select_initial(&route, 1_000, |p| p == &ProviderId::gemini())
        .unwrap();
    assert_eq!(fb.provider, ProviderId::gemini());
    assert_eq!(fb.role, RouteMemberRole::Fallback);

    // When no member is ready at all, return NoEligibleMember.
    assert_eq!(
        orch.select_initial(&route, 1_000, |_| false),
        Err(RouteOrchestratorError::NoEligibleMember {
            route_id: route.id.clone(),
        })
    );
}

#[test]
fn primary_cooldown_routes_to_fallback_and_expiry_restores_primary() {
    let orch = RouteOrchestrator::new();
    let route = coding_route(
        RouteStrategy::Priority,
        vec![
            member(
                ProviderId::openai(),
                Some("gpt-5.4"),
                1,
                RouteMemberRole::Primary,
            ),
            member(
                ProviderId::anthropic(),
                Some("claude-sonnet-4"),
                1,
                RouteMemberRole::Fallback,
            ),
            member(ProviderId::gemini(), None, 1, RouteMemberRole::Fallback),
        ],
    );
    let gpt = model_id("gpt-5.4");

    orch.mark_cooldown(
        &ProviderId::openai(),
        Some(&gpt),
        FallbackCondition::QuotaExhausted,
        1_000,
        300,
    );
    assert!(orch.is_in_cooldown(&ProviderId::openai(), Some(&gpt), 1_000));
    assert!(orch.is_in_cooldown(&ProviderId::openai(), Some(&gpt), 1_299));
    assert!(!orch.is_in_cooldown(&ProviderId::openai(), Some(&gpt), 1_300));

    // During cooldown, first non-cooled fallback is chosen.
    let during = orch.select_initial(&route, 1_100, |_| true).unwrap();
    assert_eq!(during.provider, ProviderId::anthropic());
    assert_eq!(during.role, RouteMemberRole::Fallback);

    // Once cooldown expires at t=1300, primary is eligible again and expired entries are pruned.
    let restored = orch.select_initial(&route, 1_300, |_| true).unwrap();
    assert_eq!(restored.provider, ProviderId::openai());
    assert_eq!(restored.role, RouteMemberRole::Primary);
    assert!(orch.active_cooldowns(1_300).is_empty());
}

#[test]
fn all_members_in_cooldown_picks_soonest_expiring_member() {
    let orch = RouteOrchestrator::new();
    let route = coding_route(
        RouteStrategy::Priority,
        vec![
            member(ProviderId::openai(), None, 1, RouteMemberRole::Primary),
            member(ProviderId::anthropic(), None, 1, RouteMemberRole::Fallback),
            member(ProviderId::gemini(), None, 1, RouteMemberRole::Fallback),
        ],
    );

    orch.mark_cooldown(
        &ProviderId::openai(),
        None,
        FallbackCondition::QuotaExhausted,
        1_000,
        500,
    );
    orch.mark_cooldown(
        &ProviderId::anthropic(),
        None,
        FallbackCondition::BudgetExceeded,
        1_000,
        200,
    );
    orch.mark_cooldown(
        &ProviderId::gemini(),
        None,
        FallbackCondition::QuotaExhausted,
        1_000,
        100,
    );

    // Gemini expires at 1100 (soonest), so graceful degradation picks Gemini.
    let degraded = orch.select_initial(&route, 1_050, |_| true).unwrap();
    assert_eq!(degraded.provider, ProviderId::gemini());

    // Clearing anthropic's cooldown makes it immediately preferred as the only uncooled fallback.
    orch.clear_cooldown(&ProviderId::anthropic(), None);
    let after_clear = orch.select_initial(&route, 1_050, |_| true).unwrap();
    assert_eq!(after_clear.provider, ProviderId::anthropic());
}

#[test]
fn provider_wide_cooldown_covers_model_specific_members() {
    let orch = RouteOrchestrator::new();
    let gpt = model_id("gpt-5.4");
    orch.mark_cooldown(
        &ProviderId::openai(),
        None,
        FallbackCondition::QuotaExhausted,
        1_000,
        120,
    );
    assert!(orch.is_in_cooldown(&ProviderId::openai(), None, 1_050));
    assert!(orch.is_in_cooldown(&ProviderId::openai(), Some(&gpt), 1_050));
}

#[test]
fn fallback_on_gating_rejects_rate_limited_by_default_and_allows_when_configured() {
    let orch = RouteOrchestrator::new();
    let mut route = coding_route(
        RouteStrategy::Priority,
        vec![
            member(ProviderId::openai(), None, 1, RouteMemberRole::Primary),
            member(ProviderId::anthropic(), None, 1, RouteMemberRole::Fallback),
        ],
    );

    // Default fallback_on is [QuotaExhausted, BudgetExceeded], so RateLimited is rejected.
    let err = orch
        .select_fallback(
            &route,
            &ProviderId::openai(),
            None,
            FallbackCondition::RateLimited,
            &[],
            1_000,
            |_| true,
        )
        .unwrap_err();
    assert_eq!(
        err,
        RouteOrchestratorError::FallbackNotAllowed {
            route_id: route.id.clone(),
            reason: FallbackCondition::RateLimited,
        }
    );
    // Disallowed fallback must not put the provider on cooldown.
    assert!(!orch.is_in_cooldown(&ProviderId::openai(), None, 1_000));

    // When RateLimited is explicitly allowed, fallback succeeds and records cooldown.
    route.fallback_on.push(FallbackCondition::RateLimited);
    let next = orch
        .select_fallback(
            &route,
            &ProviderId::openai(),
            None,
            FallbackCondition::RateLimited,
            &[],
            1_000,
            |_| true,
        )
        .unwrap();
    assert_eq!(next.provider, ProviderId::anthropic());
    assert!(orch.is_in_cooldown(&ProviderId::openai(), None, 1_000));
}

#[test]
fn fallback_loop_exhaustion_returns_no_eligible_member() {
    let orch = RouteOrchestrator::new();
    let route = coding_route(
        RouteStrategy::Priority,
        vec![
            member(ProviderId::openai(), None, 1, RouteMemberRole::Primary),
            member(ProviderId::anthropic(), None, 1, RouteMemberRole::Fallback),
            member(ProviderId::gemini(), None, 1, RouteMemberRole::Fallback),
        ],
    );

    let first_fb = orch
        .select_fallback(
            &route,
            &ProviderId::openai(),
            None,
            FallbackCondition::QuotaExhausted,
            &[],
            1_000,
            |_| true,
        )
        .unwrap();
    assert_eq!(first_fb.provider, ProviderId::anthropic());

    let second_fb = orch
        .select_fallback(
            &route,
            &ProviderId::anthropic(),
            None,
            FallbackCondition::QuotaExhausted,
            &[ProviderId::openai()],
            1_001,
            |_| true,
        )
        .unwrap();
    assert_eq!(second_fb.provider, ProviderId::gemini());

    let exhausted = orch
        .select_fallback(
            &route,
            &ProviderId::gemini(),
            None,
            FallbackCondition::QuotaExhausted,
            &[ProviderId::openai(), ProviderId::anthropic()],
            1_002,
            |_| true,
        )
        .unwrap_err();
    assert_eq!(
        exhausted,
        RouteOrchestratorError::NoEligibleMember {
            route_id: route.id.clone(),
        }
    );

    // All three providers have active cooldowns recorded.
    let active = orch.active_cooldowns(1_002);
    assert_eq!(active.len(), 3);
}

#[test]
fn fallback_history_is_bounded_and_returned_newest_first() {
    let orch = RouteOrchestrator::new();
    let total = MAX_FALLBACK_HISTORY + 17;
    for idx in 0..total {
        orch.record_fallback_event(RouteFallbackEvent {
            timestamp_secs: idx as u64,
            session_key: format!("sess-{idx}"),
            route_id: route_id("coding"),
            from_provider: ProviderId::openai(),
            from_model: None,
            to_provider: ProviderId::anthropic(),
            to_model: None,
            reason: FallbackCondition::QuotaExhausted,
        });
    }

    let events = orch.recent_fallback_events();
    assert_eq!(events.len(), MAX_FALLBACK_HISTORY);
    assert_eq!(events.first().unwrap().timestamp_secs, (total - 1) as u64);
    assert_eq!(
        events.last().unwrap().timestamp_secs,
        (total - MAX_FALLBACK_HISTORY) as u64
    );
}
