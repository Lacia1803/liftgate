//! `grok agent stdio` ACP extension `_x.ai/billing` (Grok Build plan period and spend cap).

use liftgate_types::quota::{
    MeterStatus, QuotaGroup, QuotaMeter, QuotaSnapshot, RemainingFraction,
};
use serde::Deserialize;
use serde_json::Value;

use crate::{error::QuotaError, rfc3339};

#[derive(Deserialize)]
struct BillingResponse {
    #[serde(default)]
    config: Option<BillingConfig>,
    #[serde(default)]
    subscription_tier: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BillingConfig {
    #[serde(default)]
    current_period: Option<UsagePeriod>,
    #[serde(default)]
    credit_usage_percent: Option<Value>,
    #[serde(default)]
    on_demand_cap: Option<Wrapped>,
    #[serde(default)]
    on_demand_used: Option<Wrapped>,
    #[serde(default)]
    billing_period_end: Option<String>,
}

#[derive(Deserialize)]
struct UsagePeriod {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    end: Option<String>,
}

/// Protobuf wrapper (`{"val": 0}`); int64 values may arrive as JSON strings.
#[derive(Deserialize)]
struct Wrapped {
    #[serde(default)]
    val: Option<Value>,
}

fn number(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        Value::Object(map) => number(map.get("val")),
        _ => None,
    }
}

/// A proto3 JSON scalar, which the backend omits when it is zero: absent (or `null`) is `0`,
/// while a present value that is not a number is `None`, never silently zero.
fn proto_scalar(value: Option<&Value>) -> Option<f64> {
    match value {
        None | Some(Value::Null) => Some(0.0),
        Some(value) => number(Some(value)),
    }
}

/// Converts `_x.ai/billing` into a plan-period meter plus an optional pay-as-you-go cap meter.
/// A usage value it cannot read leaves that meter's remaining share unknown.
pub fn parse_grok_billing(result: Value) -> Result<QuotaSnapshot, QuotaError> {
    let parsed: BillingResponse = serde_json::from_value(result)
        .map_err(|e| QuotaError::malformed("`_x.ai/billing` result", &e))?;
    let config = parsed.config.ok_or(QuotaError::Malformed {
        what: "`_x.ai/billing` returned no billing config",
        fault: None,
    })?;

    let mut meters = Vec::with_capacity(2);
    // An absent `creditUsagePercent` means 0% used, exactly as Grok's own `/usage` shows it.
    let period_remaining = proto_scalar(config.credit_usage_percent.as_ref())
        .and_then(RemainingFraction::from_used_percent);
    let period_kind = config
        .current_period
        .as_ref()
        .and_then(|p| p.kind.as_deref());
    // The plan window and the spend cap's billing period end on their own dates.
    let period_end = config
        .current_period
        .as_ref()
        .and_then(|p| p.end.as_deref())
        .and_then(rfc3339::parse_unix_ms);
    let billing_end = config
        .billing_period_end
        .as_deref()
        .and_then(rfc3339::parse_unix_ms);
    meters.push(QuotaMeter {
        id: "period".to_owned(),
        label: None,
        window_mins: period_kind.and_then(period_minutes),
        remaining: period_remaining,
        resets_at_unix_ms: period_end,
        status: status_of(period_remaining),
        note: None,
    });

    let cap = config
        .on_demand_cap
        .as_ref()
        .and_then(|w| number(w.val.as_ref()));
    if let Some(cap) = cap.filter(|&c| c > 0.0) {
        let used = config
            .on_demand_used
            .as_ref()
            .map_or(Some(0.0), |w| proto_scalar(w.val.as_ref()));
        let remaining = used.and_then(|used| RemainingFraction::saturating(1.0 - used / cap));
        meters.push(QuotaMeter {
            id: "on_demand".to_owned(),
            label: Some("Pay as you go".to_owned()),
            window_mins: None,
            remaining,
            resets_at_unix_ms: billing_end,
            status: status_of(remaining),
            note: None,
        });
    }

    Ok(QuotaSnapshot {
        plan: parsed.subscription_tier.filter(|t| !t.trim().is_empty()),
        note: None,
        groups: vec![QuotaGroup {
            id: "grok-build".to_owned(),
            label: "Grok Build".to_owned(),
            models: None,
            meters,
        }],
        credits: None,
        blocked: false,
    })
}

fn status_of(remaining: Option<RemainingFraction>) -> MeterStatus {
    if remaining == Some(RemainingFraction::EMPTY) {
        MeterStatus::Exhausted
    } else {
        MeterStatus::Active
    }
}

fn period_minutes(kind: &str) -> Option<u32> {
    match kind.trim_start_matches("USAGE_PERIOD_TYPE_") {
        "WEEKLY" => Some(7 * 24 * 60),
        "DAILY" => Some(24 * 60),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_absent_usage_percent_is_zero_used() {
        // Real `grok 1.0.92` response; its TUI shows it as "Weekly limit (SuperGrok Heavy) 0%".
        let snap = parse_grok_billing(json!({"config":{"currentPeriod":{"type":"USAGE_PERIOD_TYPE_WEEKLY","start":"2026-11-29T17:33:23.896707+00:00","end":"2026-12-06T17:33:23.896707+00:00"},"onDemandCap":{"val":0},"onDemandUsed":{"val":0},"prepaidBalance":{"val":0},"isUnifiedBillingUser":true},"subscription_tier":"SuperGrok Heavy"})).unwrap();
        assert_eq!(snap.plan.as_deref(), Some("SuperGrok Heavy"));
        let meters = &snap.groups[0].meters;
        assert_eq!(meters.len(), 1);
        assert_eq!(meters[0].window_mins, Some(10_080));
        assert_eq!(meters[0].remaining, Some(RemainingFraction::FULL));
        assert!(meters[0].resets_at_unix_ms.is_some());
    }

    #[test]
    fn reads_usage_percent_and_spend_cap() {
        let snap = parse_grok_billing(json!({"config":{"creditUsagePercent":40,"currentPeriod":{"type":"USAGE_PERIOD_TYPE_WEEKLY","end":"2026-12-06T17:33:23Z"},"onDemandCap":{"val":"2000"},"onDemandUsed":{"val":2000},"billingPeriodEnd":"2026-12-31T00:00:00Z"}})).unwrap();
        let meters = &snap.groups[0].meters;
        assert!((meters[0].remaining.unwrap().get() - 0.6).abs() < 1e-9);
        assert_eq!(meters[0].resets_at_unix_ms, Some(1_796_578_403_000));
        assert_eq!(meters[1].status, MeterStatus::Exhausted);
        assert_eq!(meters[1].resets_at_unix_ms, Some(1_798_675_200_000));
        assert!(parse_grok_billing(json!({"subscription_tier": "x"})).is_err());
    }

    #[test]
    fn an_unreadable_usage_value_is_unknown_not_unused() {
        let snap = parse_grok_billing(json!({"config":{"creditUsagePercent":"n/a","onDemandCap":{"val":100},"onDemandUsed":{"val":[1]}}})).unwrap();
        let meters = &snap.groups[0].meters;
        assert_eq!(meters[0].remaining, None);
        assert_eq!(meters[0].status, MeterStatus::Active);
        assert_eq!(meters[1].remaining, None);
        // An omitted wrapper value is proto3's zero.
        let snap =
            parse_grok_billing(json!({"config":{"onDemandCap":{"val":100},"onDemandUsed":{}}}))
                .unwrap();
        assert_eq!(
            snap.groups[0].meters[1].remaining,
            Some(RemainingFraction::FULL)
        );
    }
}
