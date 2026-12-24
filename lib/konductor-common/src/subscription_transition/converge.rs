use std::time::Duration;

use crate::backoff::{transition_retry_delay, UuidJitter};
use crate::error::ControlPlaneError;
use crate::streams::StreamStatus;

use super::command_time::CommandTime;
use super::commit::{self, CommitKind, Snapshot};
use super::coverage::{read_coverage, Coverage};
use super::{RemainingTime, Rematerializer, SweepReport, TransitionContext, TransitionOutcome};

const MAX_ATTEMPTS: u32 = 8;
const RESERVED_SLICE: Duration = Duration::from_secs(16);
const FAIL_CLOSED_HEADROOM: Duration = Duration::from_secs(4);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Producer {
    Update,
    Revocation,
    Sweep,
}

impl Producer {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Update => "update",
            Self::Revocation => "revocation",
            Self::Sweep => "sweep",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct UpdateIntent {
    pub requested: bool,
    pub command_time: CommandTime,
}

mod log;
mod rematerialization;
mod rules;

pub(super) use log::{log_outcome, log_source_error};
use rematerialization::rematerialize_failed;
use rules::{converge_rules, fail_closed_disable};

pub(super) fn deadline(ctx: &TransitionContext<'_>) -> ControlPlaneError {
    ControlPlaneError::DeadlineExceeded {
        environment: ctx.environment.to_string(),
    }
}

pub(super) fn conflict(ctx: &TransitionContext<'_>, attempts: u32) -> ControlPlaneError {
    ControlPlaneError::SubscriptionTransitionConflict {
        environment: ctx.environment.to_string(),
        attempts,
    }
}

pub(super) async fn backoff(attempt: u32) {
    tokio::time::sleep(transition_retry_delay(&UuidJitter, attempt)).await;
}

fn set_committed_value(
    snapshot: &mut Snapshot,
    environment: &str,
    kind: CommitKind,
    update: Option<UpdateIntent>,
) {
    if kind != CommitKind::Committed {
        return;
    }
    if let Some(entry) = snapshot.stream.environments.get_mut(environment) {
        entry.enabled = update.is_some_and(|intent| intent.requested);
    }
}

pub(super) fn effective_state(
    ctx: &TransitionContext<'_>,
    producer: Producer,
    snapshot: &Snapshot,
    coverage: Coverage,
) -> bool {
    let Some(environment) = snapshot.stream.environments.get(ctx.environment) else {
        return false;
    };
    if coverage == Coverage::Uncovered
        || (producer != Producer::Update && snapshot.stream.status != StreamStatus::Active)
    {
        return false;
    }
    if environment.status == StreamStatus::Failed {
        return false;
    }
    environment.enabled
}

pub(super) fn successful_outcome(kind: CommitKind, enabled: bool) -> TransitionOutcome {
    match kind {
        CommitKind::Superseded => TransitionOutcome::Superseded { enabled },
        CommitKind::NotEntitled => TransitionOutcome::NotEntitled { enabled },
        CommitKind::Committed | CommitKind::AlreadyDesired => {
            TransitionOutcome::Converged { enabled }
        }
    }
}

#[allow(clippy::too_many_lines)]
pub(super) async fn reconcile<R: Rematerializer>(
    ctx: &TransitionContext<'_>,
    producer: Producer,
    update: Option<UpdateIntent>,
    rematerializer: &R,
    mut initial_coverage: Option<Coverage>,
    remaining: RemainingTime<'_>,
) -> Result<SweepReport, ControlPlaneError> {
    let mut attempts = 0;
    let (mut snapshot, coverage, kind) = loop {
        let snapshot = commit::read_snapshot(
            ctx,
            producer,
            update,
            attempts,
            producer == Producer::Update,
        )
        .await?;
        let coverage = match match initial_coverage.take() {
            Some(coverage) => Ok(coverage),
            None => read_coverage(ctx, producer, update, attempts, &snapshot.stream).await,
        } {
            Ok(coverage) => coverage,
            Err(error) if producer == Producer::Revocation => {
                if let Some(environment) = snapshot.stream.environments.get(ctx.environment) {
                    if commit::has_rule(environment.status) && remaining() >= FAIL_CLOSED_HEADROOM {
                        fail_closed_disable(
                            ctx,
                            &environment.rule_name,
                            producer,
                            attempts,
                            update,
                        )
                        .await?;
                        log_outcome(
                            ctx,
                            producer,
                            attempts,
                            "fail_closed_disabled",
                            update,
                            Some(&snapshot),
                        );
                    }
                }
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        match commit::commit(ctx, update, &snapshot, coverage).await {
            Ok(kind) => break (snapshot, coverage, kind),
            Err(ControlPlaneError::SubscriptionTransitionConflict { .. }) => {
                attempts += 1;
                if attempts >= MAX_ATTEMPTS {
                    return Err(conflict(ctx, attempts));
                }
                backoff(attempts).await;
            }
            Err(error) => return Err(error),
        }
    };
    log_outcome(
        ctx,
        producer,
        attempts,
        match kind {
            CommitKind::Superseded => "superseded",
            CommitKind::NotEntitled => "not_entitled",
            CommitKind::Committed | CommitKind::AlreadyDesired => "recorded",
        },
        update,
        Some(&snapshot),
    );
    let intent_disabled = producer == Producer::Sweep
        && kind == CommitKind::Committed
        && coverage == Coverage::Uncovered;
    set_committed_value(&mut snapshot, ctx.environment, kind, update);
    let environment = snapshot
        .stream
        .environments
        .get(ctx.environment)
        .ok_or_else(|| commit::stream_read_failed(ctx))?;
    if matches!(
        environment.status,
        StreamStatus::Pending | StreamStatus::AwaitingPromotion
    ) {
        if matches!(kind, CommitKind::Committed | CommitKind::AlreadyDesired) {
            let mut report = SweepReport::new(TransitionOutcome::Recorded {
                enabled: environment.enabled,
            });
            report.intent_disabled = intent_disabled;
            return Ok(report);
        }
        let mut report = SweepReport::new(successful_outcome(kind, environment.enabled));
        report.intent_disabled = intent_disabled;
        return Ok(report);
    }
    if !commit::has_rule(environment.status) {
        let mut report = SweepReport::new(successful_outcome(kind, environment.enabled));
        report.intent_disabled = intent_disabled;
        return Ok(report);
    }
    if environment.status == StreamStatus::Failed
        && update.is_some_and(|intent| intent.requested)
        && matches!(kind, CommitKind::Committed | CommitKind::AlreadyDesired)
    {
        return rematerialize_failed(
            ctx,
            rematerializer,
            update,
            snapshot,
            kind,
            attempts,
            remaining,
        )
        .await;
    }
    let mut report = converge_rules(
        ctx, producer, update, snapshot, coverage, kind, attempts, remaining,
    )
    .await?;
    report.intent_disabled = intent_disabled;
    Ok(report)
}
#[cfg(test)]
mod tests;
