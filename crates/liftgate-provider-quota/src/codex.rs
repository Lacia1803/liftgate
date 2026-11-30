//! `codex app-server` `account/read` + `account/rateLimits/read` (ChatGPT-plan windows).

use std::collections::BTreeMap;

use liftgate_types::quota::{
    MeterStatus, QuotaCredits, QuotaGroup, QuotaMeter, QuotaSnapshot, RemainingFraction,
};
use serde::Deserialize;
use serde_json::Value;

use crate::{error::QuotaError, probe::AccountTag};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountResponse {
    #[serde(default)]
    account: Option<Account>,
    #[serde(default)]
    requires_openai_auth: bool,
    #[serde(default)]
    user_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Account {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    plan_type: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    workspace_name: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RateLimitsResponse {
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

/// The ChatGPT sign-in `account/read` reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexAccount {
    /// Plan tier (`plus`, `pro`, …).
    pub plan: Option<String>,
    /// Which user, workspace and plan it is, when the CLI names them.
    pub tag: Option<AccountTag>,
}

/// Checks that the CLI is signed in to ChatGPT, the only login with plan windows (API keys,
/// Amazon Bedrock and Vertex AI bill per use).
pub fn parse_codex_account(result: Value) -> Result<CodexAccount, QuotaError> {
    let parsed: AccountResponse = serde_json::from_value(result)
        .map_err(|e| QuotaError::malformed("`account/read` result", &e))?;
    let account = match parsed.account {
        None if parsed.requires_openai_auth => return Err(QuotaError::SignedOut),
        None => {
            return Err(QuotaError::Unsupported {
                reason: "this Codex setup has no OpenAI account",
            });
        }
        Some(account) if account.kind.eq_ignore_ascii_case("chatgpt") => account,
        Some(account) if account.kind.eq_ignore_ascii_case("apiKey") => {
            return Err(QuotaError::Unsupported {
                reason: "API-key logins have no plan quota",
            });
        }
        Some(_) => {
            return Err(QuotaError::Unsupported {
                reason: "this Codex login has no plan quota",
            });
        }
    };
    let named = parsed.user_id.is_some() || account.email.is_some();
    let tag = named.then(|| {
        AccountTag::of((
            &parsed.user_id,
            &account.email,
            &account.workspace_name,
            &account.plan_type,
        ))
    });
    Ok(CodexAccount {
        plan: account.plan_type,
        tag,
    })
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
    })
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
        resets_at_unix_ms: window
            .resets_at
            .filter(|&s| s > 0)
            .and_then(|s| u64::try_from(s).ok())
            .and_then(|s| s.checked_mul(1000)),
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
        let account = parse_codex_account(
            json!({"account": {"type": "chatgpt", "planType": "pro"}, "requiresOpenaiAuth": true}),
        )
        .unwrap();
        assert_eq!(account.plan.as_deref(), Some("pro"));
        assert_eq!(account.tag, None, "an unnamed account has no tag");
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
    fn named_accounts_get_tags_that_tell_them_apart() {
        let tag = |user: &str, email: &str, workspace: Option<&str>| {
            parse_codex_account(json!({
                "account": {"type": "chatgpt", "email": email, "planType": "pro", "workspaceName": workspace},
                "requiresOpenaiAuth": true,
                "userId": user,
            }))
            .unwrap()
            .tag
            .unwrap()
        };
        let a = tag("user-a", "a@example.com", None);
        assert_eq!(a, tag("user-a", "a@example.com", None));
        assert_ne!(a, tag("user-b", "b@example.com", None));
        assert_ne!(a, tag("user-a", "a@example.com", Some("Team")));
        // The tag hides who it is.
        assert_eq!(format!("{a:?}"), "AccountTag(..)");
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
