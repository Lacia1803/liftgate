//! Download and installation progress for the gateway and its managed tools.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde::Serialize;

/// High-level lifecycle stage of an active Liftgate self-upgrade or `agy` install/update.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferStage {
    Checking,
    Downloading,
    Verifying,
    Extracting,
    Testing,
    Installing,
}

impl TransferStage {
    /// Short human-readable stage title.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Checking => "Checking",
            Self::Downloading => "Downloading",
            Self::Verifying => "Verifying",
            Self::Extracting => "Extracting",
            Self::Testing => "Testing",
            Self::Installing => "Installing",
        }
    }

    /// 1-based step index across the 6-stage upgrade lifecycle.
    #[must_use]
    pub const fn step_index(self) -> u8 {
        match self {
            Self::Checking => 1,
            Self::Downloading => 2,
            Self::Verifying => 3,
            Self::Extracting => 4,
            Self::Testing => 5,
            Self::Installing => 6,
        }
    }
}

/// Real-time progress snapshot emitted during verified downloads and binary installations.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TransferProgress {
    pub stage: TransferStage,
    pub message: String,
    pub asset_name: Option<String>,
    pub target_version: Option<String>,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub bytes_per_sec: f64,
    pub eta_secs: Option<u64>,
}

impl TransferProgress {
    /// Creates a checking-stage initial progress snapshot.
    #[must_use]
    pub fn checking(message: impl Into<String>) -> Self {
        Self {
            stage: TransferStage::Checking,
            message: message.into(),
            asset_name: None,
            target_version: None,
            downloaded_bytes: 0,
            total_bytes: None,
            bytes_per_sec: 0.0,
            eta_secs: None,
        }
    }

    /// Creates a non-download lifecycle stage snapshot carrying optional asset/version metadata.
    #[must_use]
    pub fn stage(
        stage: TransferStage,
        message: impl Into<String>,
        asset_name: Option<String>,
        target_version: Option<String>,
    ) -> Self {
        Self {
            stage,
            message: message.into(),
            asset_name,
            target_version,
            downloaded_bytes: 0,
            total_bytes: None,
            bytes_per_sec: 0.0,
            eta_secs: None,
        }
    }

    /// Returns download completion ratio in `0.0..=1.0` when total byte length is known.
    #[must_use]
    pub fn progress_fraction(&self) -> Option<f64> {
        let total = self.total_bytes.filter(|&t| t > 0)?;
        Some((self.downloaded_bytes as f64 / total as f64).clamp(0.0, 1.0))
    }
}

/// Estimates recent throughput from cumulative byte counts and monotonic sample times.
pub struct SpeedTracker {
    started_at: Instant,
    samples: VecDeque<(Instant, u64)>,
}

impl SpeedTracker {
    #[must_use]
    pub fn new(now: Instant) -> Self {
        let mut samples = VecDeque::with_capacity(32);
        samples.push_back((now, 0));
        Self {
            started_at: now,
            samples,
        }
    }

    pub fn record(&mut self, now: Instant, downloaded_bytes: u64) -> f64 {
        const WINDOW: Duration = Duration::from_secs(2);
        const MIN_SAMPLE_GAP: Duration = Duration::from_millis(80);

        let should_push = self
            .samples
            .back()
            .is_none_or(|(last_t, _)| now.duration_since(*last_t) >= MIN_SAMPLE_GAP);
        if should_push {
            self.samples.push_back((now, downloaded_bytes));
        }
        while self.samples.len() > 2
            && self
                .samples
                .front()
                .is_some_and(|(t, _)| now.duration_since(*t) > WINDOW)
        {
            let _ = self.samples.pop_front();
        }

        if let Some(&(oldest_t, oldest_b)) = self.samples.front() {
            let dt = now.duration_since(oldest_t).as_secs_f64();
            if dt >= 0.15 {
                return downloaded_bytes.saturating_sub(oldest_b) as f64 / dt;
            }
        }
        let elapsed = now.duration_since(self.started_at).as_secs_f64();
        if elapsed > 0.01 {
            downloaded_bytes as f64 / elapsed
        } else {
            0.0
        }
    }
}

/// Remaining transfer time, rounded up to whole seconds.
#[must_use]
pub fn estimate_eta_secs(downloaded: u64, total: Option<u64>, rate_bps: f64) -> Option<u64> {
    let total = total?;
    if downloaded >= total {
        return Some(0);
    }
    if !rate_bps.is_finite() || rate_bps < 1.0 {
        return None;
    }
    let remaining = total.saturating_sub(downloaded) as f64;
    let secs = (remaining / rate_bps).ceil();
    if secs.is_finite() && secs >= 0.0 {
        Some(secs.min(u64::MAX as f64) as u64)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_and_eta_follow_cumulative_samples() {
        let start = Instant::now();
        let mut tracker = SpeedTracker::new(start);
        assert_eq!(tracker.record(start, 0), 0.0);
        assert_eq!(tracker.record(start + Duration::from_secs(1), 10), 10.0);
        let rate = tracker.record(start + Duration::from_secs(3), 50);
        assert_eq!(rate, 20.0);
        assert_eq!(estimate_eta_secs(50, Some(101), rate), Some(3));
        assert_eq!(estimate_eta_secs(50, None, rate), None);
        assert_eq!(estimate_eta_secs(50, Some(101), 0.0), None);
        assert_eq!(estimate_eta_secs(50, Some(50), 0.0), Some(0));
    }
}
