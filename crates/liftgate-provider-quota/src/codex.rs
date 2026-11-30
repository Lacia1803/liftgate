//! `codex app-server` `account/read` + `account/rateLimits/read` (ChatGPT-plan windows).

use std::collections::BTreeMap;

use liftgate_types::quota::{
    MeterStatus, QuotaCredits, QuotaGroup, QuotaMeter, QuotaSnapshot, RemainingFraction,
};
use serde::Deserialize;
use serde_json::Value;

use crate::error::QuotaError;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountResponse {
    #[serde(default)]
    account: Option<Account>,
    #[serde(default)]
    requires_openai_auth: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Account {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    plan_type: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RateLimitsResponse {
    /// Whether the backend lets the account use its included plan usage; `null` is unknown.
    #[serde(default)]
    ordinary_usage_allowed: Option<bool>,
    #[serde(default)]
    rate_limits: Option<RateLimitSnapshot>,
    #[serde(default)]
    rate_limits_by_limit_id: Option<BTreeMap<String, RateLimitSnapshot>>,
    #[serde(default)]
    rate_limit_reset_credits: Option<ResetCredits>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RateLimitSnapshot {
    #[serde(default)]
    limit_id: Option<String>,
    #[serde(default)]
    limit_name: Option<String>,
    #[serde(default)]
    primary: Option<RateLimitWindow>,
    #[serde(default)]
    secondary: Option<RateLimitWindow>,
    #[serde(default)]
    credits: Option<Credits>,
    /// A spend limit the workspace set for this member.
    #[serde(default)]
    individual_limit: Option<SpendLimit>,
    /// The backend's own verdict on that spend control; `null` is unknown.
    #[serde(default)]
    spend_control_reached: Option<bool>,
    #[serde(default)]
    plan_type: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RateLimitWindow {
    used_percent: f64,
    #[serde(default)]
    window_duration_mins: Option<u64>,
    #[serde(default)]
    resets_at: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SpendLimit {
    #[serde(default)]
    remaining_percent: Option<f64>,
    #[serde(default)]
    resets_at: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Credits {
    #[serde(default)]
    has_credits: bool,
    #[serde(default)]
    unlimited: bool,
    #[serde(default)]
    balance: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResetCredits {
    #[serde(default)]
    available_count: i64,
}

/// Checks that the CLI is signed in to ChatGPT, the only login with plan windows (API keys,
/// Amazon Bedrock and Vertex AI bill per use); returns the plan tier.
pub fn parse_codex_account(result: Value) -> Result<Option<String>, QuotaError> {
    let parsed: AccountResponse = serde_json::from_value(result)
        .map_err(|e| QuotaError::malformed("`account/read` result", &e))?;
    match parsed.account {
        None if parsed.requires_openai_auth => Err(QuotaError::SignedOut),
        None => Err(QuotaError::Unsupported {
            reason: "this Codex setup has no OpenAI account",
        }),
        Some(account) if account.kind.eq_ignore_ascii_case("chatgpt") => Ok(account.plan_type),
        Some(account) if account.kind.eq_ignore_ascii_case("apiKey") => {
            Err(QuotaError::Unsupported {
                reason: "API-key logins have no plan quota",
            })
        }
        Some(_) => Err(QuotaError::Unsupported {
            reason: "this Codex login has no plan quota",
        }),
    }
}

/// Converts `account/rateLimits/read` into one group per metered limit id.
pub fn parse_codex_rate_limits(
    result: Value,
    plan: Option<String>,
) -> Result<QuotaSnapshot, QuotaError> {
    let parsed: RateLimitsResponse = serde_json::from_value(result)
        .map_err(|e| QuotaError::malformed("`account/rateLimits/read` result", &e))?;
    let snapshots: Vec<(String, RateLimitSnapshot)> = match parsed.rate_limits_by_limit_id {
        Some(by_id) if !by_id.is_empty() => by_id.into_iter().collect(),
        _ => parsed
            .rate_limits
            .map(|s| (s.limit_id.clone().unwrap_or_else(|| "codex".to_owned()), s))
            .into_iter()
            .collect(),
    };

    let plan = plan.or_else(|| snapshots.iter().find_map(|(_, s)| s.plan_type.clone()));
    // Only an explicit verdict blocks; a missing one says nothing either way.
    let blocked = parsed.ordinary_usage_allowed == Some(false)
        || snapshots
            .iter()
            .any(|(_, s)| s.spend_control_reached == Some(true));
    let mut credits = snapshots
        .iter()
        .filter_map(|(_, s)| s.credits.as_ref())
        .find(|c| c.has_credits || c.unlimited)
        .map(|c| QuotaCredits {
            balance: c.balance.clone().filter(|b| !b.trim().is_empty()),
            unlimited: c.unlimited,
            reset_credits: None,
        });
    if let Some(count) = parsed
        .rate_limit_reset_credits
        .and_then(|r| u32::try_from(r.available_count).ok())
        .filter(|&n| n > 0)
    {
        credits
            .get_or_insert_with(QuotaCredits::default)
            .reset_credits = Some(count);
    }

    let groups = snapshots
        .into_iter()
        .map(|(key, snap)| {
            let id = snap.limit_id.unwrap_or(key);
            let label = snap
                .limit_name
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| {
                    if id == "codex" {
                        "Codex".to_owned()
                    } else {
                        id.clone()
                    }
                });
            let meters = [("primary", snap.primary), ("secondary", snap.secondary)]
                .into_iter()
                .filter_map(|(slot, window)| window.map(|w| meter_from(slot, &w)))
                .chain(
                    snap.individual_limit
                        .as_ref()
                        .and_then(|limit| spend_meter(limit, snap.spend_control_reached)),
                )
                .collect();
            QuotaGroup {
                id,
                label,
                models: None,
                meters,
            }
        })
        .collect();

    Ok(QuotaSnapshot {
        plan,
        note: None,
        groups,
        credits,
        blocked,
    })
}

/// The member's spend limit: no fixed window, only a share left and a reset. Skipped when
/// the share is not reported; used up when the backend says the control is reached.
fn spend_meter(limit: &SpendLimit, reached: Option<bool>) -> Option<QuotaMeter> {
    let remaining = RemainingFraction::saturating(limit.remaining_percent? / 100.0);
    let exhausted = reached == Some(true) || remaining == Some(RemainingFraction::EMPTY);
    Some(QuotaMeter {
        id: "individual".to_owned(),
        label: Some("Individual limit".to_owned()),
        window_mins: None,
        remaining,
        resets_at_unix_ms: unix_ms(limit.resets_at),
        status: if exhausted {
            MeterStatus::Exhausted
        } else {
            MeterStatus::Active
        },
        note: None,
    })
}

/// Seconds since the epoch as unix ms; zero or negative means none.
fn unix_ms(seconds: Option<i64>) -> Option<u64> {
    seconds
        .filter(|&s| s > 0)
        .and_then(|s| u64::try_from(s).ok())
        .and_then(|s| s.checked_mul(1000))
}

fn meter_from(slot: &str, window: &RateLimitWindow) -> QuotaMeter {
    let remaining = RemainingFraction::from_used_percent(window.used_percent);
    QuotaMeter {
        id: slot.to_owned(),
        label: None,
        window_mins: window
            .window_duration_mins
            .and_then(|m| u32::try_from(m).ok())
            .filter(|&m| m > 0),
        remaining,
        resets_at_unix_ms: unix_ms(window.resets_at),
        status: if remaining == Some(RemainingFraction::EMPTY) {
            MeterStatus::Exhausted
        } else {
            MeterStatus::Active
        },
        note: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use liftgate_types::quota::QuotaFailureKind;
    use serde_json::json;

    #[test]
    fn account_gate() {
        let plan = parse_codex_account(
            json!({"account": {"type": "chatgpt", "email": "a@example.com", "planType": "pro"}, "requiresOpenaiAuth": true}),
        )
        .unwrap();
        assert_eq!(plan.as_deref(), Some("pro"));
        let signed_out =
            parse_codex_account(json!({"account": null, "requiresOpenaiAuth": true})).unwrap_err();
        assert_eq!(signed_out.kind(), QuotaFailureKind::SignedOut);
        for kind in ["apiKey", "amazonBedrock", "gcp"] {
            let err =
                parse_codex_account(json!({"account": {"type": kind}, "requiresOpenaiAuth": true}))
                    .unwrap_err();
            assert_eq!(err.kind(), QuotaFailureKind::Unsupported, "{kind}");
        }
    }

    #[test]
    fn reads_a_member_spend_limit_alone() {
        let snap = parse_codex_rate_limits(
            json!({"rateLimitsByLimitId": {"codex": {
                "limitId": "codex",
                "individualLimit": {"limit": "100", "used": "100", "remainingPercent": 0, "resetsAt": 1796116048}
            }}}),
            None,
        )
        .unwrap();
        let meter = &snap.groups[0].meters[0];
        assert_eq!(meter.id, "individual");
        assert_eq!(meter.window_mins, None);
        assert_eq!(meter.status, MeterStatus::Exhausted);
        assert_eq!(meter.resets_at_unix_ms, Some(1_796_116_048_000));
        assert!(!snap.blocked, "no verdict is no block");
    }

    #[test]
    fn explicit_blocks_are_kept_and_missing_ones_are_unknown() {
        // Plenty left in the window, yet the backend refuses ordinary usage.
        let window = json!({"primary": {"usedPercent": 10, "windowDurationMins": 300}});
        let blocked = parse_codex_rate_limits(
            json!({"ordinaryUsageAllowed": false, "rateLimits": window}),
            None,
        )
        .unwrap();
        assert!(blocked.blocked);
        let spend = parse_codex_rate_limits(
            json!({"rateLimitsByLimitId": {"codex": {
                "individualLimit": {"limit": "100", "used": "40", "remainingPercent": 60, "resetsAt": 1796116048},
                "spendControlReached": true
            }}}),
            None,
        )
        .unwrap();
        assert!(spend.blocked);
        assert_eq!(spend.groups[0].meters[0].status, MeterStatus::Exhausted);
        for unknown in [json!(null), json!(true)] {
            let open = parse_codex_rate_limits(
                json!({"ordinaryUsageAllowed": unknown, "rateLimits": window}),
                None,
            )
            .unwrap();
            assert!(!open.blocked);
        }
    }

    #[test]
    fn parses_windows_credits_and_reset_credits() {
        // Real `codex-cli 0.172.0` response shape.
        let snap = parse_codex_rate_limits(
            json!({
                "ordinaryUsageAllowed": false,
                "rateLimits": {"limitId": "codex", "primary": {"usedPercent": 100, "windowDurationMins": 10080, "resetsAt": 1796116048}},
                "rateLimitsByLimitId": {"codex": {
                    "limitId": "codex", "limitName": null,
                    "primary": {"usedPercent": 100, "windowDurationMins": 10080, "resetsAt": 1796116048},
                    "secondary": {"usedPercent": 25, "windowDurationMins": 300, "resetsAt": null},
                    "credits": {"hasCredits": true, "unlimited": false, "balance": "44242.03"},
                    "planType": "pro"
                }},
                "rateLimitResetCredits": {"availableCount": 2, "credits": null}
            }),
            None,
        )
        .unwrap();
        assert_eq!(snap.plan.as_deref(), Some("pro"));
        let group = &snap.groups[0];
        assert_eq!(group.label, "Codex");
        assert_eq!(group.meters[0].status, MeterStatus::Exhausted);
        assert_eq!(group.meters[0].resets_at_unix_ms, Some(1_796_116_048_000));
        assert_eq!(group.meters[1].window_mins, Some(300));
        assert!((group.meters[1].remaining.unwrap().get() - 0.75).abs() < 1e-9);
        let credits = snap.credits.unwrap();
        assert_eq!(credits.balance.as_deref(), Some("44242.03"));
        assert_eq!(credits.reset_credits, Some(2));
    }

    #[test]
    fn falls_back_to_the_single_bucket_view() {
        let snap = parse_codex_rate_limits(
            json!({"rateLimits": {"primary": {"usedPercent": 10}}}),
            Some("plus".to_owned()),
        )
        .unwrap();
        assert_eq!(snap.groups[0].id, "codex");
        assert_eq!(snap.plan.as_deref(), Some("plus"));
        assert!(snap.credits.is_none());
    }
}
