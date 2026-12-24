use std::time::Duration;

use crate::error::ControlPlaneError;
use crate::streams::StreamStatus;
use crate::subscription_transition::commit::{self, CommitKind, Snapshot};
use crate::subscription_transition::coverage::{read_coverage, Coverage};
use crate::subscription_transition::{
    RemainingTime, RematerializeRequest, RematerializedStatus, Rematerializer, SweepReport,
    TransitionContext, TransitionOutcome,
};

use super::log::{log_outcome, log_source_error};
use super::rules::converge_rules;
use super::{deadline, successful_outcome, Producer, UpdateIntent, RESERVED_SLICE};

const REMATERIALIZE_HEADROOM: Duration = Duration::from_secs(19);

pub(super) async fn rematerialize_failed<R: Rematerializer>(
    ctx: &TransitionContext<'_>,
    rematerializer: &R,
    update: Option<UpdateIntent>,
    snapshot: Snapshot,
    kind: CommitKind,
    attempts: u32,
    remaining: RemainingTime<'_>,
) -> Result<SweepReport, ControlPlaneError> {
    let available = remaining();
    if available < REMATERIALIZE_HEADROOM {
        return Err(deadline(ctx));
    }
    let timeout = available.saturating_sub(RESERVED_SLICE);
    let environment = snapshot
        .stream
        .environments
        .get(ctx.environment)
        .ok_or_else(|| ControlPlaneError::RematerializationFailed {
            environment: ctx.environment.to_string(),
        })?;
    let request = RematerializeRequest {
        producer_domain: snapshot.stream.producer_domain.clone(),
        consumer_domain: snapshot.stream.consumer_domain.clone(),
        source: snapshot.stream.source.clone(),
        detail_type: snapshot.stream.detail_type.clone(),
        schema_name: snapshot.stream.schema_name.clone(),
        rule_name: environment.rule_name.clone(),
        environment: ctx.environment.to_string(),
        enabled: false,
        trigger_id: ctx.trigger_id.to_string(),
        deadline_epoch_ms: chrono::Utc::now()
            .timestamp_millis()
            .saturating_add(i64::try_from(timeout.as_millis()).unwrap_or(i64::MAX)),
    };
    if let Err(source) = rematerializer.rematerialize(request, timeout).await {
        log_source_error(
            ctx,
            Producer::Update,
            attempts,
            "rematerialization_failed",
            update,
            &source,
        );
        log_outcome(
            ctx,
            Producer::Update,
            attempts,
            "rematerialization_failed",
            update,
            None,
        );
        return Err(ControlPlaneError::RematerializationFailed {
            environment: ctx.environment.to_string(),
        });
    }

    let snapshot = commit::read_snapshot(ctx, Producer::Update, update, attempts, true).await?;
    let coverage = read_coverage(ctx, Producer::Update, update, attempts, &snapshot.stream).await?;
    let environment = snapshot
        .stream
        .environments
        .get(ctx.environment)
        .ok_or_else(|| ControlPlaneError::RematerializationFailed {
            environment: ctx.environment.to_string(),
        })?;
    let status = match environment.status {
        StreamStatus::Active if coverage == Coverage::Uncovered => {
            return Ok(SweepReport::new(successful_outcome(kind, false)));
        }
        StreamStatus::Active => {
            return converge_rules(
                ctx,
                Producer::Update,
                update,
                snapshot,
                coverage,
                kind,
                attempts,
                remaining,
            )
            .await;
        }
        StreamStatus::AwaitingPromotion => RematerializedStatus::AwaitingPromotion,
        StreamStatus::Failed => RematerializedStatus::Failed,
        _ => {
            return Err(ControlPlaneError::RematerializationFailed {
                environment: ctx.environment.to_string(),
            });
        }
    };
    log_outcome(
        ctx,
        Producer::Update,
        attempts,
        "rematerialized",
        update,
        Some(&snapshot),
    );
    Ok(SweepReport::new(TransitionOutcome::Rematerialized {
        status,
        enabled: environment.enabled,
    }))
}
