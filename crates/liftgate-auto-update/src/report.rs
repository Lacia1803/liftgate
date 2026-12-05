//! What one fleet sweep did, as stable codes for the scheduler's event log.
use liftgate_types::{config::AutoUpdateTarget, telemetry::AutoUpdateLastOutcome};

/// One target's result within a sweep.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetOutcome {
    Updated,
    UpToDate,
    Available,
    Missing,
    /// `lg` installs that only the installer can upgrade.
    InstallerRequired,
    /// `agy` on a platform without an official updater.
    UnsupportedPlatform,
    Skipped,
    DeferredBusy,
    Failed,
    /// The result could not be written to the ledger.
    LedgerFailed,
}

impl TargetOutcome {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Updated => "updated",
            Self::UpToDate => "up_to_date",
            Self::Available => "available",
            Self::Missing => "missing",
            Self::InstallerRequired => "installer_required",
            Self::UnsupportedPlatform => "unsupported_platform",
            Self::Skipped => "update_skipped",
            Self::DeferredBusy => "deferred_busy",
            Self::Failed => "failed",
            Self::LedgerFailed => "ledger_failed",
        }
    }

    pub(crate) fn of(target: AutoUpdateTarget, status: AutoUpdateLastOutcome) -> Self {
        match status {
            AutoUpdateLastOutcome::Updated => Self::Updated,
            AutoUpdateLastOutcome::UpToDate => Self::UpToDate,
            AutoUpdateLastOutcome::UpdateAvailable => Self::Available,
            AutoUpdateLastOutcome::NotInstalled => Self::Missing,
            AutoUpdateLastOutcome::DeferredBusy => Self::DeferredBusy,
            AutoUpdateLastOutcome::Skipped => match target {
                AutoUpdateTarget::Liftgate => Self::InstallerRequired,
                AutoUpdateTarget::Agy => Self::UnsupportedPlatform,
                AutoUpdateTarget::Codex
                | AutoUpdateTarget::Claude
                | AutoUpdateTarget::Opencode
                | AutoUpdateTarget::Omp
                | AutoUpdateTarget::Pi
                | AutoUpdateTarget::Dsh => Self::Skipped,
            },
            AutoUpdateLastOutcome::Failed
            | AutoUpdateLastOutcome::NeverChecked
            | AutoUpdateLastOutcome::Unknown => Self::Failed,
        }
    }
}

/// The sweep as a whole: why it stopped early, or its most significant target outcome.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SweepStatus {
    /// No target is enabled.
    #[default]
    Disabled,
    Cancelled,
    /// The idle gate closed; the host should retry soon.
    DeferredBusy,
    HandoffFailed,
    Target(TargetOutcome),
}

impl SweepStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Cancelled => "cancelled",
            Self::DeferredBusy => "deferred_busy",
            Self::HandoffFailed => "handoff_failed",
            Self::Target(outcome) => outcome.as_str(),
        }
    }

    /// Failed beats updated, which beats any other result, which beats up to date.
    /// Among equals the first one stays.
    fn weight(self) -> u8 {
        match self {
            Self::Disabled => 0,
            Self::Target(TargetOutcome::UpToDate) => 1,
            Self::Target(TargetOutcome::Updated) => 3,
            Self::Target(TargetOutcome::Failed) => 4,
            Self::Cancelled
            | Self::DeferredBusy
            | Self::HandoffFailed
            | Self::Target(
                TargetOutcome::Available
                | TargetOutcome::Missing
                | TargetOutcome::InstallerRequired
                | TargetOutcome::UnsupportedPlatform
                | TargetOutcome::Skipped
                | TargetOutcome::DeferredBusy
                | TargetOutcome::LedgerFailed,
            ) => 2,
        }
    }
}

/// One target's result in a sweep.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TargetReport {
    pub target: AutoUpdateTarget,
    pub outcome: TargetOutcome,
    /// The updater's note when the target failed; `None` for any other outcome.
    pub note: Option<String>,
}

#[derive(Debug, Default)]
pub struct SweepReport {
    pub status: SweepStatus,
    /// Targets in sweep order. A target whose ledger write failed appears twice.
    pub targets: Vec<TargetReport>,
    /// Why the sweep stopped early: why the idle gate was closed (at most 160
    /// characters), or why the upgraded gateway could not take over.
    pub reason: Option<String>,
}

impl SweepReport {
    /// Records one target; `note` is kept only for a failure.
    pub(crate) fn push(&mut self, target: AutoUpdateTarget, outcome: TargetOutcome, note: &str) {
        let failed = matches!(outcome, TargetOutcome::Failed | TargetOutcome::LedgerFailed);
        self.targets.push(TargetReport {
            target,
            outcome,
            note: failed.then(|| note.to_owned()),
        });
        let status = SweepStatus::Target(outcome);
        if status.weight() > self.status.weight() {
            self.status = status;
        }
    }

    pub(crate) fn busy(&mut self, reason: Option<&str>) {
        self.status = SweepStatus::DeferredBusy;
        self.reason = reason.map(|reason| reason.chars().take(160).collect());
    }
}
