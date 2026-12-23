use std::time::Duration;

use crate::backoff::{transition_retry_delay, UuidJitter};
use crate::error::ControlPlaneError;
use crate::streams::StreamStatus;

use super::command_time::CommandTime;
use super::commit::{self, CommitKind, Snapshot};
use super::coverage::{read_coverage, Coverage};
use super::{
    RemainingTime, Rematerializer, RuleRepair, SweepReport, TransitionContext, TransitionOutcome,
};

const MAX_ATTEMPTS: u32 = 8;
const RESERVED_SLICE: Duration = Duration::from_secs(16);
const ENABLE_LOOP_HEADROOM: Duration = Duration::from_secs(22);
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

fn command_time(update: Option<UpdateIntent>) -> Option<CommandTime> {
    update.map(|intent| intent.command_time)
}

fn log_outcome(
    ctx: &TransitionContext<'_>,
    producer: Producer,
    attempt: u32,
    outcome: &'static str,
    update: Option<UpdateIntent>,
    snapshot: Option<&Snapshot>,
) {
    let command = command_time(update);
    tracing::info!(
        producer_role = producer.as_str(),
        consumer = %ctx.stream.consumer_domain,
        producer = %ctx.stream.producer_domain,
        schema = %ctx.stream.schema_name,
        environment = ctx.environment,
        attempt,
        outcome,
        trigger = ctx.trigger_id,
        revocation_id = ctx.revocation_id,
        entitlement_id = ctx.entitlement_id,
        principal_id = ctx.principal_id,
        authentication_mechanism = ctx.authentication_mechanism,
        commandAt = command.and_then(CommandTime::accepted).map(|time| time.epoch_ms()),
        commandAtSource = command.map(CommandTime::source),
        storedCommandAt = snapshot.and_then(|current| current.stored_command_at),
        storedValue = snapshot.and_then(|current| {
            current.stream.environments.get(ctx.environment).map(|env| env.enabled)
        }),
        "subscription transition"
    );
}

pub(super) fn log_source_error(
    ctx: &TransitionContext<'_>,
    producer: Producer,
    attempt: u32,
    outcome: &'static str,
    update: Option<UpdateIntent>,
    error: &dyn std::fmt::Display,
) {
    let command = command_time(update);
    tracing::warn!(
        producer_role = producer.as_str(),
        consumer = %ctx.stream.consumer_domain,
        producer = %ctx.stream.producer_domain,
        schema = %ctx.stream.schema_name,
        environment = ctx.environment,
        attempt,
        outcome,
        trigger = ctx.trigger_id,
        revocation_id = ctx.revocation_id,
        entitlement_id = ctx.entitlement_id,
        principal_id = ctx.principal_id,
        authentication_mechanism = ctx.authentication_mechanism,
        commandAt = command.and_then(CommandTime::accepted).map(|time| time.epoch_ms()),
        commandAtSource = command.map(CommandTime::source),
        error = %error,
        "subscription transition"
    );
}

fn log_fail_closed(
    ctx: &TransitionContext<'_>,
    producer: Producer,
    attempt: u32,
    update: Option<UpdateIntent>,
    error: &ControlPlaneError,
) {
    let command = command_time(update);
    tracing::error!(
        producer_role = producer.as_str(),
        consumer = %ctx.stream.consumer_domain,
        producer = %ctx.stream.producer_domain,
        schema = %ctx.stream.schema_name,
        environment = ctx.environment,
        attempt,
        outcome = "fail_closed_incomplete",
        trigger = ctx.trigger_id,
        revocation_id = ctx.revocation_id,
        entitlement_id = ctx.entitlement_id,
        principal_id = ctx.principal_id,
        authentication_mechanism = ctx.authentication_mechanism,
        commandAt = command.and_then(CommandTime::accepted).map(|time| time.epoch_ms()),
        commandAtSource = command.map(CommandTime::source),
        error = %error,
        "subscription transition"
    );
}

fn deadline(ctx: &TransitionContext<'_>) -> ControlPlaneError {
    ControlPlaneError::DeadlineExceeded {
        environment: ctx.environment.to_string(),
    }
}

fn conflict(ctx: &TransitionContext<'_>, attempts: u32) -> ControlPlaneError {
    ControlPlaneError::SubscriptionTransitionConflict {
        environment: ctx.environment.to_string(),
        attempts,
    }
}

async fn backoff(attempt: u32) {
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

fn effective_state(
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

fn successful_outcome(kind: CommitKind, enabled: bool) -> TransitionOutcome {
    match kind {
        CommitKind::Superseded => TransitionOutcome::Superseded { enabled },
        CommitKind::NotEntitled => TransitionOutcome::NotEntitled { enabled },
        CommitKind::Committed | CommitKind::AlreadyDesired => {
            TransitionOutcome::Converged { enabled }
        }
    }
}

enum RuleCallError {
    Missing,
    Failed(ControlPlaneError),
}

async fn disable_rule(ctx: &TransitionContext<'_>, rule_name: &str) -> Result<(), RuleCallError> {
    let bus = format!(
        "{}-{}-{}-event-bus",
        ctx.organization, ctx.environment, ctx.stream.producer_domain
    );
    ctx.eventbridge
        .disable_rule()
        .name(rule_name)
        .event_bus_name(bus)
        .send()
        .await
        .map(|_| ())
        .map_err(|error| {
            if error.as_service_error().is_some_and(|error| {
                matches!(
                    error,
                    aws_sdk_eventbridge::operation::disable_rule::DisableRuleError::ResourceNotFoundException(_)
                )
            }) {
                RuleCallError::Missing
            } else {
                RuleCallError::Failed(ControlPlaneError::EventBridge(format!("{error:?}")))
            }
        })
}

async fn fail_closed_disable(
    ctx: &TransitionContext<'_>,
    rule_name: &str,
    producer: Producer,
    attempt: u32,
    update: Option<UpdateIntent>,
) -> Result<(), ControlPlaneError> {
    match disable_rule(ctx, rule_name).await {
        Ok(()) | Err(RuleCallError::Missing) => Ok(()),
        Err(RuleCallError::Failed(source)) => {
            log_source_error(
                ctx,
                producer,
                attempt,
                "fail_closed_disable_failed",
                update,
                &source,
            );
            let error = ControlPlaneError::FailClosedIncomplete {
                environment: ctx.environment.to_string(),
            };
            log_fail_closed(ctx, producer, attempt, update, &error);
            Err(error)
        }
    }
}

async fn enable_rule(
    ctx: &TransitionContext<'_>,
    rule_name: &str,
) -> Result<(), ControlPlaneError> {
    let bus = format!(
        "{}-{}-{}-event-bus",
        ctx.organization, ctx.environment, ctx.stream.producer_domain
    );
    ctx.eventbridge
        .enable_rule()
        .name(rule_name)
        .event_bus_name(bus)
        .send()
        .await
        .map(|_| ())
        .map_err(|error| ControlPlaneError::EventBridge(format!("{error:?}")))
}

async fn describe_rule(
    ctx: &TransitionContext<'_>,
    rule_name: &str,
) -> Result<Option<bool>, ControlPlaneError> {
    let bus = format!(
        "{}-{}-{}-event-bus",
        ctx.organization, ctx.environment, ctx.stream.producer_domain
    );
    match ctx
        .eventbridge
        .describe_rule()
        .name(rule_name)
        .event_bus_name(bus)
        .send()
        .await
    {
        Ok(output) => Ok(Some(output.state() != Some(&aws_sdk_eventbridge::types::RuleState::Disabled))),
        Err(error)
            if error.as_service_error().is_some_and(|error| {
                matches!(
                    error,
                    aws_sdk_eventbridge::operation::describe_rule::DescribeRuleError::ResourceNotFoundException(_)
                )
            }) => Ok(None),
        Err(error) => Err(ControlPlaneError::EventBridge(format!("{error:?}"))),
    }
}

async fn recover_after_failure(
    ctx: &TransitionContext<'_>,
    rule_name: &str,
    own_enable: bool,
    producer: Producer,
    attempt: u32,
    update: Option<UpdateIntent>,
    error: ControlPlaneError,
) -> ControlPlaneError {
    if own_enable {
        if let Err(fail_closed) =
            fail_closed_disable(ctx, rule_name, producer, attempt, update).await
        {
            return fail_closed;
        }
    }
    error
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn converge_rules(
    ctx: &TransitionContext<'_>,
    producer: Producer,
    update: Option<UpdateIntent>,
    mut snapshot: Snapshot,
    mut coverage: Coverage,
    kind: CommitKind,
    mut attempts: u32,
    remaining: RemainingTime<'_>,
) -> Result<SweepReport, ControlPlaneError> {
    let rule_name = snapshot
        .stream
        .environments
        .get(ctx.environment)
        .map(|environment| environment.rule_name.clone())
        .ok_or_else(|| commit::stream_read_failed(ctx))?;
    let mut own_enable = false;
    let mut repair = None;
    loop {
        let mut target = effective_state(ctx, producer, &snapshot, coverage);
        let actual;
        if producer == Producer::Sweep {
            if remaining() < RESERVED_SLICE {
                let error = recover_after_failure(
                    ctx,
                    &rule_name,
                    own_enable,
                    producer,
                    attempts,
                    update,
                    deadline(ctx),
                )
                .await;
                return Err(error);
            }
            match describe_rule(ctx, &rule_name).await {
                Ok(None) => {
                    log_outcome(
                        ctx,
                        producer,
                        attempts,
                        "rule_missing",
                        update,
                        Some(&snapshot),
                    );
                    if !target {
                        let mut report = SweepReport::new(successful_outcome(kind, false));
                        report.rule_missing = true;
                        return Ok(report);
                    }
                    let error = ControlPlaneError::RuleMissing {
                        environment: ctx.environment.to_string(),
                    };
                    let error = recover_after_failure(
                        ctx, &rule_name, own_enable, producer, attempts, update, error,
                    )
                    .await;
                    return Err(error);
                }
                Ok(Some(rule_enabled)) if rule_enabled == target => {
                    return Ok(SweepReport::new(successful_outcome(kind, target)));
                }
                Ok(Some(rule_enabled)) => actual = rule_enabled,
                Err(error) => {
                    let error = recover_after_failure(
                        ctx, &rule_name, own_enable, producer, attempts, update, error,
                    )
                    .await;
                    return Err(error);
                }
            }
            if target {
                coverage =
                    match read_coverage(ctx, producer, update, attempts, &snapshot.stream).await {
                        Ok(coverage) => coverage,
                        Err(error) => {
                            let error = recover_after_failure(
                                ctx, &rule_name, own_enable, producer, attempts, update, error,
                            )
                            .await;
                            return Err(error);
                        }
                    };
                let fresh_target = effective_state(ctx, producer, &snapshot, coverage);
                target = fresh_target;
            }
            if actual == target {
                return Ok(SweepReport::new(successful_outcome(kind, target)));
            }
            repair = Some(RuleRepair {
                actual_enabled: actual,
                effective_enabled: target,
                stored_enabled: snapshot
                    .stream
                    .environments
                    .get(ctx.environment)
                    .is_some_and(|environment| environment.enabled),
                coverage,
            });
        }

        if remaining() < RESERVED_SLICE {
            let error = recover_after_failure(
                ctx,
                &rule_name,
                own_enable,
                producer,
                attempts,
                update,
                deadline(ctx),
            )
            .await;
            return Err(error);
        }
        if target {
            own_enable = true;
            if let Err(error) = enable_rule(ctx, &rule_name).await {
                let error =
                    recover_after_failure(ctx, &rule_name, true, producer, attempts, update, error)
                        .await;
                return Err(error);
            }
        } else {
            match disable_rule(ctx, &rule_name).await {
                Ok(()) => {}
                Err(RuleCallError::Missing) => {
                    log_outcome(
                        ctx,
                        producer,
                        attempts,
                        "rule_missing",
                        update,
                        Some(&snapshot),
                    );
                    let mut report = SweepReport::new(successful_outcome(kind, false));
                    report.rule_missing = true;
                    report.repair = repair;
                    return Ok(report);
                }
                Err(RuleCallError::Failed(error)) => {
                    let error = recover_after_failure(
                        ctx, &rule_name, own_enable, producer, attempts, update, error,
                    )
                    .await;
                    return Err(error);
                }
            }
        }

        snapshot = match commit::read_snapshot(
            ctx,
            producer,
            update,
            attempts,
            producer == Producer::Update,
        )
        .await
        {
            Ok(snapshot) => snapshot,
            Err(error) => {
                let error = recover_after_failure(
                    ctx, &rule_name, own_enable, producer, attempts, update, error,
                )
                .await;
                return Err(error);
            }
        };
        coverage = match read_coverage(ctx, producer, update, attempts, &snapshot.stream).await {
            Ok(coverage) => coverage,
            Err(error) => {
                let error = recover_after_failure(
                    ctx, &rule_name, own_enable, producer, attempts, update, error,
                )
                .await;
                return Err(error);
            }
        };
        let effective = effective_state(ctx, producer, &snapshot, coverage);
        if effective == target {
            log_outcome(ctx, producer, attempts, "converged", update, None);
            let mut report = SweepReport::new(successful_outcome(kind, target));
            report.repair = repair;
            return Ok(report);
        }

        attempts += 1;
        if attempts >= MAX_ATTEMPTS {
            let error = conflict(ctx, attempts);
            let error = recover_after_failure(
                ctx, &rule_name, own_enable, producer, attempts, update, error,
            )
            .await;
            return Err(error);
        }
        if own_enable && remaining() < ENABLE_LOOP_HEADROOM {
            let error = recover_after_failure(
                ctx,
                &rule_name,
                true,
                producer,
                attempts,
                update,
                deadline(ctx),
            )
            .await;
            return Err(error);
        }
        backoff(attempts).await;
    }
}

const REMATERIALIZE_HEADROOM: Duration = Duration::from_secs(19);

async fn rematerialize_failed<R: Rematerializer>(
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
    let request = super::RematerializeRequest {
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
        StreamStatus::AwaitingPromotion => super::RematerializedStatus::AwaitingPromotion,
        StreamStatus::Failed => super::RematerializedStatus::Failed,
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
    }))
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
