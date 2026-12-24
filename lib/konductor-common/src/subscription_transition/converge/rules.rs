use crate::error::ControlPlaneError;
use crate::subscription_transition::commit::{self, CommitKind, Snapshot};
use crate::subscription_transition::coverage::{read_coverage, Coverage};
use crate::subscription_transition::{RemainingTime, RuleRepair, SweepReport, TransitionContext};

use super::log::{log_fail_closed, log_outcome, log_source_error};
use super::{
    backoff, conflict, deadline, effective_state, successful_outcome, Producer, UpdateIntent,
    MAX_ATTEMPTS, RESERVED_SLICE,
};

const ENABLE_LOOP_HEADROOM: std::time::Duration = std::time::Duration::from_secs(22);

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

pub(super) async fn fail_closed_disable(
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
pub(super) async fn converge_rules(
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
