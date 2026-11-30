//! `agy -p /usage --output-format json`: Antigravity's built-in quota command. It is answered
//! locally by the CLI (`num_turns: 0`, zero tokens), so reading it never consumes quota.

use liftgate_types::quota::{
    MeterStatus, QuotaGroup, QuotaMeter, QuotaSnapshot, RemainingFraction,
};
use serde::{Deserialize, Deserializer};
use serde_json::Value;

use crate::{
    error::{JsonFault, QuotaError},
    rfc3339,
};

/// Arguments that run the `/usage` slash command headlessly.
pub const AGY_USAGE_ARGS: [&str; 4] = ["-p", "/usage", "--output-format", "json"];

/// The verdict and the raw payload: the payload is decoded only once the verdict is a success.
#[derive(Deserialize)]
struct UsageEnvelope {
    /// `Some(Value::Null)` for an explicit `null`, which is no success, unlike a missing field.
    #[serde(default, deserialize_with = "present")]
    status: Option<Value>,
    #[serde(default)]
    command: Option<Value>,
}

/// Keeps a field that is present, even as `null`.
fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
struct UsageData {
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    groups: Vec<UsageGroup>,
}

#[derive(Deserialize)]
struct UsageGroup {
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    buckets: Vec<UsageBucket>,
}

#[derive(Deserialize)]
struct UsageBucket {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    window: String,
    #[serde(default)]
    remaining_fraction: Option<f64>,
    #[serde(default)]
    reset_time: Option<String>,
    #[serde(default)]
    disabled: bool,
}

/// Parses `agy /usage` JSON. The result object may follow log lines, so every line that starts
/// a JSON object is tried, last first. The last verdict is authoritative: a non-success status
/// fails the read even when data came with it, and keeps only a known status value (the CLI's
/// own wording can carry account details).
pub fn parse_agy_usage(stdout: &str) -> Result<QuotaSnapshot, QuotaError> {
    let trimmed = stdout.trim();
    let candidates = std::iter::once(trimmed).chain(
        trimmed
            .lines()
            .rev()
            .map(str::trim)
            .filter(|l| l.starts_with('{')),
    );
    let mut last_decode: Option<serde_json::Error> = None;
    for candidate in candidates {
        let envelope = match serde_json::from_str::<UsageEnvelope>(candidate) {
            Ok(envelope) => envelope,
            Err(err) => {
                last_decode = Some(err);
                continue;
            }
        };
        match &envelope.status {
            Some(Value::String(status)) if !status.trim().eq_ignore_ascii_case("success") => {
                return Err(QuotaError::reported("`agy /usage`", status));
            }
            Some(Value::String(_)) | None => {}
            // A verdict that is not even a string is no success either.
            Some(_) => return Err(QuotaError::reported("`agy /usage`", "")),
        }
        let data = envelope
            .command
            .and_then(|mut command| command.get_mut("data").map(Value::take))
            .filter(|data| !data.is_null());
        if let Some(data) = data {
            return serde_json::from_value::<UsageData>(data)
                .map(snapshot_from)
                .map_err(|err| QuotaError::malformed("`agy /usage` quota data", &err));
        }
    }
    Err(QuotaError::Malformed {
        what: "`agy /usage` printed no quota groups",
        fault: last_decode.as_ref().map(JsonFault::of),
    })
}

fn snapshot_from(data: UsageData) -> QuotaSnapshot {
    QuotaSnapshot {
        plan: None,
        note: non_empty(data.description),
        groups: data.groups.into_iter().map(group_from).collect(),
        credits: None,
        blocked: false,
    }
}

fn group_from(group: UsageGroup) -> QuotaGroup {
    let models = non_empty(group.description).map(|d| {
        d.strip_prefix("Models within this group:")
            .map_or_else(|| d.clone(), |rest| rest.trim().to_owned())
    });
    QuotaGroup {
        id: group.name.clone(),
        label: group.name,
        models,
        meters: group.buckets.into_iter().map(meter_from).collect(),
    }
}

fn meter_from(bucket: UsageBucket) -> QuotaMeter {
    let remaining = bucket
        .remaining_fraction
        .and_then(RemainingFraction::saturating);
    let status = if bucket.disabled {
        MeterStatus::Paused
    } else if remaining == Some(RemainingFraction::EMPTY) {
        MeterStatus::Exhausted
    } else {
        MeterStatus::Active
    };
    QuotaMeter {
        id: bucket.id,
        label: non_empty(bucket.name),
        window_mins: window_minutes(&bucket.window),
        // A paused meter's "remaining" is a placeholder (`1`), not an allowance.
        remaining: remaining.filter(|_| status != MeterStatus::Paused),
        resets_at_unix_ms: bucket
            .reset_time
            .as_deref()
            .and_then(rfc3339::parse_unix_ms)
            .filter(|&ms| ms > 0),
        status,
        note: non_empty(bucket.description),
    }
}

/// `5h` → 300, `weekly` → 10080; `None` for windows without a fixed length.
fn window_minutes(window: &str) -> Option<u32> {
    let w = window.trim().to_ascii_lowercase();
    match w.as_str() {
        "weekly" | "week" => return Some(7 * 24 * 60),
        "daily" | "day" => return Some(24 * 60),
        "hourly" | "hour" => return Some(60),
        _ => {}
    }
    let digits = w.bytes().take_while(u8::is_ascii_digit).count();
    let (count, unit) = w.split_at_checked(digits)?;
    let count: u32 = count.parse().ok()?;
    let per_unit = match unit {
        "m" | "min" | "mins" => 1,
        "h" | "hr" | "hrs" => 60,
        "d" | "day" | "days" => 24 * 60,
        "w" | "wk" => 7 * 24 * 60,
        _ => return None,
    };
    count.checked_mul(per_unit)
}

fn non_empty(text: Option<String>) -> Option<String> {
    text.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use liftgate_types::quota::QuotaFailureKind;

    /// Trimmed real output of `agy 1.5.20 -p /usage --output-format json`.
    const SAMPLE: &str = r#"{"conversation_id":"","status":"SUCCESS","response":"Gemini Models\tWeekly Limit Remaining\t1%\n","duration_seconds":0,"num_turns":0,"command":{"name":"usage","data":{"description":"Within each group, models share a weekly limit and a 5-hour limit.","groups":[{"name":"Gemini Models","description":"Models within this group: Gemini 4 Neon, Gemini 3.8 Flash","buckets":[{"id":"gemini-weekly","name":"Weekly Limit Remaining","description":"You have used some of your weekly limit.","window":"weekly","remaining_fraction":0.009941133670508862,"reset_time":"2026-12-03T12:31:37Z"},{"id":"gemini-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":1,"reset_time":"2026-11-29T23:36:09Z"}]},{"name":"Claude and GPT models","buckets":[{"id":"3p-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0,"reset_time":"2026-12-03T13:50:34Z"},{"id":"3p-5h","name":"Five Hour Limit Remaining","window":"5h","disabled":true,"remaining_fraction":1},{"id":"x","window":"weekly","remaining_fraction":1.2,"reset_time":"1970-01-01T00:00:00Z"}]}]}}}"#;

    #[test]
    fn parses_groups_windows_and_states() {
        let snap = parse_agy_usage(SAMPLE).unwrap();
        assert_eq!(snap.groups.len(), 2);
        let gemini = &snap.groups[0];
        assert_eq!(
            gemini.models.as_deref(),
            Some("Gemini 4 Neon, Gemini 3.8 Flash")
        );
        assert_eq!(gemini.meters[0].window_mins, Some(10_080));
        assert_eq!(gemini.meters[0].resets_at_unix_ms, Some(1_796_301_097_000));
        assert_eq!(gemini.meters[1].window_mins, Some(300));
        assert_eq!(gemini.meters[1].status, MeterStatus::Active);

        let third_party = &snap.groups[1];
        assert_eq!(third_party.meters[0].status, MeterStatus::Exhausted);
        assert_eq!(third_party.meters[1].status, MeterStatus::Paused);
        assert_eq!(third_party.meters[1].remaining, None);
        assert_eq!(
            third_party.meters[2].remaining,
            Some(RemainingFraction::FULL)
        );
        assert_eq!(third_party.meters[2].resets_at_unix_ms, None);
    }

    #[test]
    fn finds_the_result_after_log_lines() {
        let noisy = format!("warming up\n{{\"type\":\"init\"}}\n{SAMPLE}\n");
        assert_eq!(parse_agy_usage(&noisy).unwrap().groups.len(), 2);
    }

    #[test]
    fn reports_cli_errors_and_missing_data() {
        let err =
            parse_agy_usage(r#"{"status":"ERROR","error":"Please sign in as a@b.c"}"#).unwrap_err();
        assert_eq!(
            err.to_failure().message,
            "`agy /usage` reported status ERROR"
        );
        assert_eq!(err.kind(), QuotaFailureKind::Upstream);
        // A failure verdict wins over the data next to it.
        let err =
            parse_agy_usage(r#"{"status":"ERROR","command":{"data":{"groups":[]}}}"#).unwrap_err();
        assert_eq!(err.kind(), QuotaFailureKind::Upstream);
        let err = parse_agy_usage(r#"{"status":"UNAUTHENTICATED"}"#).unwrap_err();
        assert_eq!(err.kind(), QuotaFailureKind::SignedOut);
        // The verdict is read before the payload, whatever shape the payload has.
        let err =
            parse_agy_usage(r#"{"status":"UNAUTHENTICATED","command":{"data":{"groups":"?"}}}"#)
                .unwrap_err();
        assert_eq!(err.kind(), QuotaFailureKind::SignedOut);
        let err = parse_agy_usage(r#"{"status":"SUCCESS","command":{"data":{"groups":"?"}}}"#)
            .unwrap_err();
        assert_eq!(err.kind(), QuotaFailureKind::Malformed);
        let err = parse_agy_usage(r#"{"status":"SUCCESS","response":"ok"}"#).unwrap_err();
        assert_eq!(err.kind(), QuotaFailureKind::Malformed);
        // A verdict that is not a string (`null` included) is no success, and names no status.
        for status in ["42", "null"] {
            let err = parse_agy_usage(&format!(
                r#"{{"status":{status},"command":{{"data":{{"groups":[]}}}}}}"#
            ))
            .unwrap_err();
            assert_eq!(err.kind(), QuotaFailureKind::Upstream, "{status}");
            assert_eq!(
                err.to_failure().message,
                "`agy /usage` reported status UNKNOWN"
            );
        }
        assert_eq!(
            parse_agy_usage("").unwrap_err().kind(),
            QuotaFailureKind::Malformed
        );
    }

    #[test]
    fn window_lengths() {
        assert_eq!(window_minutes("5h"), Some(300));
        assert_eq!(window_minutes("30m"), Some(30));
        assert_eq!(window_minutes("7d"), Some(10_080));
        assert_eq!(window_minutes("monthly"), None);
    }
}
