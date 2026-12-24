use std::time::Duration;

use anyhow::anyhow;
use lambda_runtime::Error;

use konductor_common::error::ControlPlaneError;

#[derive(Debug)]
pub struct RunFailure {
    pub reason: SweepStopReason,
    pub source: anyhow::Error,
}

impl RunFailure {
    pub fn scan_failed(source: anyhow::Error) -> Self {
        Self {
            reason: SweepStopReason::ScanFailed,
            source,
        }
    }

    pub fn abort(error: ControlPlaneError) -> Self {
        let reason = match &error {
            ControlPlaneError::EntitlementReadFailed { .. } => {
                SweepStopReason::EntitlementReadFailed
            }
            ControlPlaneError::FailClosedIncomplete { .. } => SweepStopReason::FailClosedIncomplete,
            ControlPlaneError::DeadlineExceeded { .. } => SweepStopReason::Deadline,
            _ => SweepStopReason::ScanFailed,
        };
        Self {
            reason,
            source: anyhow!(error),
        }
    }
}

impl From<RunFailure> for Error {
    fn from(failure: RunFailure) -> Self {
        failure.source.into()
    }
}

#[derive(Debug, Clone, Copy)]
pub enum SweepStopReason {
    Completed,
    CandidateFailures,
    EntitlementReadFailed,
    FailClosedIncomplete,
    Deadline,
    ScanFailed,
}

impl SweepStopReason {
    pub fn after_scan(failed: u64) -> Self {
        if failed == 0 {
            Self::Completed
        } else {
            Self::CandidateFailures
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::CandidateFailures => "candidate_failures",
            Self::EntitlementReadFailed => "entitlement_read_failed",
            Self::FailClosedIncomplete => "fail_closed_incomplete",
            Self::Deadline => "deadline",
            Self::ScanFailed => "scan_failed",
        }
    }

    fn outcome(self) -> &'static str {
        match self {
            Self::Completed => "ok",
            _ => "error",
        }
    }

    fn scan_complete(self) -> bool {
        matches!(self, Self::Completed | Self::CandidateFailures)
    }
}

#[derive(Default)]
pub struct SweepSummary {
    pub scanned: u64,
    pub checked: u64,
    pub intent_disabled: u64,
    pub rule_repairs: u64,
    pub rule_missing: u64,
    pub failed: u64,
}

impl SweepSummary {
    pub fn log(&self, reason: SweepStopReason, duration: Duration) {
        let duration_ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        tracing::info!(
            outcome = reason.outcome(),
            reason = reason.as_str(),
            scanComplete = reason.scan_complete(),
            durationMs = duration_ms,
            scanned = self.scanned,
            checked = self.checked,
            intentDisabled = self.intent_disabled,
            ruleRepairs = self.rule_repairs,
            ruleMissing = self.rule_missing,
            failed = self.failed,
            "coverage sweep finished"
        );
    }
}
