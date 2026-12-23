use std::time::Duration;

use crate::backoff::{retry_delay_with, UuidJitter};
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
    tokio::time::sleep(retry_delay_with(
        &UuidJitter,
        attempt,
        Duration::from_millis(20),
        Duration::from_millis(500),
    ))
    .await;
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
        Err(RuleCallError::Failed(_)) => {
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
                    match read_coverage(ctx.ddb, ctx.entitlements_table, &snapshot.stream).await {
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

        snapshot = match commit::read_snapshot(ctx, producer == Producer::Update).await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                let error = recover_after_failure(
                    ctx, &rule_name, own_enable, producer, attempts, update, error,
                )
                .await;
                return Err(error);
            }
        };
        coverage = match read_coverage(ctx.ddb, ctx.entitlements_table, &snapshot.stream).await {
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
    if rematerializer
        .rematerialize(request, timeout)
        .await
        .is_err()
    {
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

    let snapshot = commit::read_snapshot(ctx, true).await?;
    let coverage = read_coverage(ctx.ddb, ctx.entitlements_table, &snapshot.stream).await?;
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
        let snapshot = commit::read_snapshot(ctx, producer == Producer::Update).await?;
        let coverage = match match initial_coverage.take() {
            Some(coverage) => Ok(coverage),
            None => read_coverage(ctx.ddb, ctx.entitlements_table, &snapshot.stream).await,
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
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use aws_sdk_dynamodb::operation::get_item::{GetItemError, GetItemOutput};
    use aws_sdk_dynamodb::operation::query::{QueryError, QueryOutput};
    use aws_sdk_dynamodb::operation::update_item::{UpdateItemError, UpdateItemOutput};
    use aws_sdk_dynamodb::types::error::{
        ConditionalCheckFailedException, InternalServerError, ResourceNotFoundException,
    };
    use aws_sdk_eventbridge::operation::describe_rule::DescribeRuleOutput;
    use aws_sdk_eventbridge::operation::disable_rule::DisableRuleError;
    use aws_sdk_eventbridge::operation::enable_rule::EnableRuleError;
    use aws_sdk_eventbridge::types::error::InternalException;
    use aws_sdk_eventbridge::types::RuleState;
    use aws_smithy_mocks::{mock, mock_client, Rule, RuleMode};
    use chrono::Utc;

    use crate::entitlement::{Entitlement, ScopePattern};
    use crate::entitlement_store::entitlement_to_item;
    use crate::error::ControlPlaneError;
    use crate::streams::{EnvStream, EventStream, StreamStatus};
    use crate::streams_db::stream_to_item;
    use crate::subscription_transition::{
        reconcile_revocation, reconcile_revocation_with_coverage, reconcile_sweep,
        reconcile_update, CommandTime, RematerializeRequest, Rematerializer, RetryableFailure,
        StateCommandTime, SweepFailure, TransitionContext, TransitionOutcome,
    };

    use super::Producer;
    use crate::subscription_transition::MaterializeStatus;

    static LOG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[derive(Clone, Default)]
    struct LogBuffer(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for LogBuffer {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn log_subscriber(buffer: &LogBuffer) -> impl tracing::Subscriber {
        static GLOBAL_TRACING: std::sync::Once = std::sync::Once::new();
        GLOBAL_TRACING.call_once(|| {
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(std::io::sink)
                .finish();
            tracing::subscriber::set_global_default(subscriber).unwrap();
        });
        tracing::callsite::rebuild_interest_cache();
        let buffer = buffer.clone();
        tracing_subscriber::fmt()
            .json()
            .with_ansi(false)
            .with_writer(move || buffer.clone())
            .finish()
    }

    fn logged_outcomes(buffer: &LogBuffer) -> Vec<String> {
        let output = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        output
            .lines()
            .map(|line| {
                let line: serde_json::Value = serde_json::from_str(line).unwrap();
                line["fields"]["outcome"].as_str().unwrap().to_string()
            })
            .collect()
    }

    struct NoRematerializer;

    impl Rematerializer for NoRematerializer {
        async fn rematerialize(
            &self,
            _request: RematerializeRequest,
            _timeout: Duration,
        ) -> Result<MaterializeStatus, ControlPlaneError> {
            panic!("rematerialization was not expected")
        }
    }

    struct StubRematerializer {
        reply: Result<MaterializeStatus, ()>,
        requests: std::sync::Mutex<Vec<RematerializeRequest>>,
        timeouts: std::sync::Mutex<Vec<Duration>>,
    }

    impl StubRematerializer {
        fn status(status: MaterializeStatus) -> Self {
            Self {
                reply: Ok(status),
                requests: std::sync::Mutex::new(Vec::new()),
                timeouts: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn failure() -> Self {
            Self {
                reply: Err(()),
                requests: std::sync::Mutex::new(Vec::new()),
                timeouts: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    impl Rematerializer for StubRematerializer {
        async fn rematerialize(
            &self,
            request: RematerializeRequest,
            timeout: Duration,
        ) -> Result<MaterializeStatus, ControlPlaneError> {
            self.timeouts.lock().unwrap().push(timeout);
            self.requests.lock().unwrap().push(request);
            self.reply
                .map_err(|()| ControlPlaneError::RematerializationFailed {
                    environment: "dev".to_string(),
                })
        }
    }

    fn stream(status: StreamStatus, enabled: bool) -> EventStream {
        EventStream {
            producer_domain: "orders".to_string(),
            consumer_domain: "checkout".to_string(),
            source: "acme-orders".to_string(),
            detail_type: "OrderCreated".to_string(),
            schema_name: "acme-orders@OrderCreated".to_string(),
            status: StreamStatus::Active,
            error_detail: None,
            environments: HashMap::from([(
                "dev".to_string(),
                EnvStream {
                    pinned_version: Some(1),
                    rule_name: "checkout-OrderCreated".to_string(),
                    rule_arn: None,
                    enabled,
                    status,
                    error_detail: None,
                },
            )]),
            upgrade_events: None,
            request_id: None,
            created_at: Utc::now(),
            updated_at: "2026-01-01T00:00:00Z".parse().unwrap(),
            removed_at: None,
            expires_at: None,
        }
    }

    fn context<'a>(
        ddb: &'a aws_sdk_dynamodb::Client,
        eventbridge: &'a aws_sdk_eventbridge::Client,
        stream: &'a EventStream,
    ) -> TransitionContext<'a> {
        TransitionContext {
            ddb,
            eventbridge,
            streams_table: "streams",
            entitlements_table: "entitlements",
            organization: "acme",
            stream,
            environment: "dev",
            trigger_id: "message-1",
            revocation_id: None,
            entitlement_id: None,
            principal_id: Some("principal-1"),
            authentication_mechanism: Some("oauth"),
        }
    }

    fn get_stream(stream: &EventStream) -> Rule {
        let item = stream_to_item(stream);
        mock!(aws_sdk_dynamodb::Client::get_item)
            .match_requests(|request| request.consistent_read() == Some(true))
            .then_output(move || {
                GetItemOutput::builder()
                    .set_item(Some(item.clone()))
                    .build()
            })
    }

    fn get_stream_with_command_at(stream: &EventStream, command_at: i64) -> Rule {
        let mut item = stream_to_item(stream);
        item.insert(
            "stateCommandAt".to_string(),
            aws_sdk_dynamodb::types::AttributeValue::M(HashMap::from([(
                "dev".to_string(),
                aws_sdk_dynamodb::types::AttributeValue::N(command_at.to_string()),
            )])),
        );
        mock!(aws_sdk_dynamodb::Client::get_item)
            .match_requests(|request| request.consistent_read() == Some(true))
            .then_output(move || {
                GetItemOutput::builder()
                    .set_item(Some(item.clone()))
                    .build()
            })
    }

    fn coverage(covered: bool) -> Rule {
        let items = covered.then(|| {
            vec![entitlement_to_item(&Entitlement {
                entitlement_id: "entitlement-1".to_string(),
                consumer_domain: "checkout".to_string(),
                producer_domain: "orders".to_string(),
                scope: ScopePattern::new("OrderCreated").unwrap(),
                created_at: Utc::now(),
                created_by: "fixture".to_string(),
            })]
        });
        mock!(aws_sdk_dynamodb::Client::query)
            .match_requests(|request| request.consistent_read() == Some(true))
            .then_output(move || QueryOutput::builder().set_items(items.clone()).build())
    }

    fn commit() -> Rule {
        mock!(aws_sdk_dynamodb::Client::update_item)
            .then_output(|| UpdateItemOutput::builder().build())
    }

    fn conflict() -> Rule {
        mock!(aws_sdk_dynamodb::Client::update_item).then_error(|| {
            UpdateItemError::ConditionalCheckFailedException(
                ConditionalCheckFailedException::builder().build(),
            )
        })
    }

    fn enable() -> Rule {
        mock!(aws_sdk_eventbridge::Client::enable_rule).then_output(|| {
            aws_sdk_eventbridge::operation::enable_rule::EnableRuleOutput::builder().build()
        })
    }

    fn disable() -> Rule {
        mock!(aws_sdk_eventbridge::Client::disable_rule).then_output(|| {
            aws_sdk_eventbridge::operation::disable_rule::DisableRuleOutput::builder().build()
        })
    }

    fn accepted() -> CommandTime {
        CommandTime::Accepted(StateCommandTime::from_epoch_ms(100))
    }

    #[tokio::test]
    async fn awaiting_environment_records_flag_and_whole_map_fence_without_rule_call() {
        let stream = stream(StreamStatus::AwaitingPromotion, false);
        let get = get_stream(&stream);
        let uncovered = coverage(false);
        let update = mock!(aws_sdk_dynamodb::Client::update_item)
            .match_requests(|request| {
                request.update_expression().is_some_and(|expression| {
                    expression.contains("stateCommandAt = :map")
                        && expression.contains("environments.#env.enabled = :enabled")
                }) && request.condition_expression().is_some_and(|condition| {
                    condition.contains("updatedAt = :version")
                        && condition.contains("attribute_not_exists(stateCommandAt)")
                })
            })
            .then_output(|| UpdateItemOutput::builder().build());
        let ddb = mock_client!(
            aws_sdk_dynamodb,
            RuleMode::Sequential,
            &[&get, &uncovered, &update]
        );
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[]);

        let outcome = reconcile_update(
            &context(&ddb, &eventbridge, &stream),
            &NoRematerializer,
            false,
            accepted(),
            &|| Duration::from_secs(60),
        )
        .await
        .unwrap();

        assert_eq!(outcome, TransitionOutcome::Recorded { enabled: false });
        assert_eq!(update.num_calls(), 1);
    }

    #[tokio::test]
    async fn step_functions_updated_at_is_the_exact_commit_version() {
        let stream = stream(StreamStatus::AwaitingPromotion, false);
        let stored_version = "2026-12-23T02:00:00.000Z";
        let mut item = stream_to_item(&stream);
        item.insert(
            "updatedAt".to_string(),
            aws_sdk_dynamodb::types::AttributeValue::S(stored_version.to_string()),
        );
        let get = mock!(aws_sdk_dynamodb::Client::get_item).then_output(move || {
            GetItemOutput::builder()
                .set_item(Some(item.clone()))
                .build()
        });
        let covered = coverage(true);
        let update = mock!(aws_sdk_dynamodb::Client::update_item)
            .match_requests(move |request| {
                request
                    .expression_attribute_values()
                    .and_then(|values| values.get(":version"))
                    .and_then(|value| value.as_s().ok())
                    == Some(&stored_version.to_string())
            })
            .then_output(|| UpdateItemOutput::builder().build());
        let ddb = mock_client!(
            aws_sdk_dynamodb,
            RuleMode::Sequential,
            &[&get, &covered, &update]
        );
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[]);

        let outcome = reconcile_update(
            &context(&ddb, &eventbridge, &stream),
            &NoRematerializer,
            false,
            accepted(),
            &|| Duration::from_secs(60),
        )
        .await
        .unwrap();

        assert_eq!(outcome, TransitionOutcome::Recorded { enabled: false });
        assert_eq!(update.num_calls(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn not_entitled_commit_logs_named_outcome() {
        let stream = stream(StreamStatus::AwaitingPromotion, false);
        let get = get_stream(&stream);
        let uncovered = coverage(false);
        let ddb = mock_client!(aws_sdk_dynamodb, RuleMode::Sequential, &[&get, &uncovered]);
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[]);
        let buffer = LogBuffer::default();
        let _log_lock = LOG_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _guard = tracing::subscriber::set_default(log_subscriber(&buffer));

        let outcome = reconcile_update(
            &context(&ddb, &eventbridge, &stream),
            &NoRematerializer,
            true,
            accepted(),
            &|| Duration::from_secs(60),
        )
        .await
        .unwrap();

        assert_eq!(outcome, TransitionOutcome::NotEntitled { enabled: false });
        let outcomes = logged_outcomes(&buffer);
        assert!(
            outcomes.contains(&"not_entitled".to_string()),
            "{outcomes:?}"
        );
    }

    #[tokio::test]
    async fn older_command_is_superseded_but_reapplies_stored_rule_state() {
        let stream = stream(StreamStatus::Active, true);
        let first_get = get_stream_with_command_at(&stream, 200);
        let first_coverage = coverage(true);
        let enable_rule = enable();
        let second_get = get_stream(&stream);
        let second_coverage = coverage(true);
        let ddb = mock_client!(
            aws_sdk_dynamodb,
            RuleMode::Sequential,
            &[&first_get, &first_coverage, &second_get, &second_coverage]
        );
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[&enable_rule]);

        let outcome = reconcile_update(
            &context(&ddb, &eventbridge, &stream),
            &NoRematerializer,
            false,
            accepted(),
            &|| Duration::from_secs(60),
        )
        .await
        .unwrap();

        assert_eq!(outcome, TransitionOutcome::Superseded { enabled: true });
        assert_eq!(enable_rule.num_calls(), 1);
    }

    #[tokio::test]
    async fn equal_time_same_value_redelivery_reapplies_without_a_commit() {
        let stream = stream(StreamStatus::Active, true);
        let first_get = get_stream_with_command_at(&stream, 100);
        let first_coverage = coverage(true);
        let enable_rule = enable();
        let second_get = get_stream(&stream);
        let second_coverage = coverage(true);
        let ddb = mock_client!(
            aws_sdk_dynamodb,
            RuleMode::Sequential,
            &[&first_get, &first_coverage, &second_get, &second_coverage]
        );
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[&enable_rule]);

        let outcome = reconcile_update(
            &context(&ddb, &eventbridge, &stream),
            &NoRematerializer,
            true,
            accepted(),
            &|| Duration::from_secs(60),
        )
        .await
        .unwrap();

        assert_eq!(outcome, TransitionOutcome::Converged { enabled: true });
        assert_eq!(enable_rule.num_calls(), 1);
    }

    #[tokio::test]
    async fn conditional_conflict_rereads_and_retries_the_same_intent() {
        let stream = stream(StreamStatus::Active, false);
        let first_get = get_stream(&stream);
        let first_coverage = coverage(true);
        let first_update = conflict();
        let second_get = get_stream(&stream);
        let second_coverage = coverage(true);
        let second_update = commit();
        let disable_rule = disable();
        let third_get = get_stream(&stream);
        let third_coverage = coverage(true);
        let ddb = mock_client!(
            aws_sdk_dynamodb,
            RuleMode::Sequential,
            &[
                &first_get,
                &first_coverage,
                &first_update,
                &second_get,
                &second_coverage,
                &second_update,
                &third_get,
                &third_coverage,
            ]
        );
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[&disable_rule]);

        let outcome = reconcile_update(
            &context(&ddb, &eventbridge, &stream),
            &NoRematerializer,
            false,
            accepted(),
            &|| Duration::from_secs(60),
        )
        .await
        .unwrap();

        assert_eq!(outcome, TransitionOutcome::Converged { enabled: false });
        assert_eq!(second_update.num_calls(), 1);
        assert_eq!(disable_rule.num_calls(), 1);
    }

    #[tokio::test]
    async fn post_call_disagreement_converges_to_newer_stored_state() {
        let enabled = stream(StreamStatus::Active, true);
        let mut disabled = enabled.clone();
        disabled.environments.get_mut("dev").unwrap().enabled = false;
        let first_get = get_stream(&enabled);
        let first_coverage = coverage(true);
        let update = commit();
        let enable_rule = enable();
        let second_get = get_stream(&disabled);
        let second_coverage = coverage(true);
        let disable_rule = disable();
        let third_get = get_stream(&disabled);
        let third_coverage = coverage(true);
        let ddb = mock_client!(
            aws_sdk_dynamodb,
            RuleMode::Sequential,
            &[
                &first_get,
                &first_coverage,
                &update,
                &second_get,
                &second_coverage,
                &third_get,
                &third_coverage,
            ]
        );
        let eventbridge = mock_client!(
            aws_sdk_eventbridge,
            RuleMode::Sequential,
            &[&enable_rule, &disable_rule]
        );

        let outcome = reconcile_update(
            &context(&ddb, &eventbridge, &enabled),
            &NoRematerializer,
            true,
            accepted(),
            &|| Duration::from_secs(60),
        )
        .await
        .unwrap();

        assert_eq!(outcome, TransitionOutcome::Converged { enabled: false });
        assert_eq!(update.num_calls(), 1);
        assert_eq!(disable_rule.num_calls(), 1);
    }

    #[tokio::test]
    async fn failed_enable_is_treated_as_applied_and_disabled_fail_closed() {
        let stream = stream(StreamStatus::Active, false);
        let get = get_stream(&stream);
        let covered = coverage(true);
        let update = commit();
        let enable_rule = mock!(aws_sdk_eventbridge::Client::enable_rule).then_error(|| {
            EnableRuleError::InternalException(InternalException::builder().build())
        });
        let disable_rule = disable();
        let ddb = mock_client!(
            aws_sdk_dynamodb,
            RuleMode::Sequential,
            &[&get, &covered, &update]
        );
        let eventbridge = mock_client!(
            aws_sdk_eventbridge,
            RuleMode::Sequential,
            &[&enable_rule, &disable_rule]
        );

        let result = reconcile_update(
            &context(&ddb, &eventbridge, &stream),
            &NoRematerializer,
            true,
            accepted(),
            &|| Duration::from_secs(60),
        )
        .await;

        assert!(matches!(
            result,
            Err(RetryableFailure(ControlPlaneError::EventBridge(_)))
        ));
        assert_eq!(disable_rule.num_calls(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn failed_fail_closed_disable_returns_fail_closed_incomplete() {
        let stream = stream(StreamStatus::Active, false);
        let get = get_stream(&stream);
        let covered = coverage(true);
        let update = commit();
        let enable_rule = mock!(aws_sdk_eventbridge::Client::enable_rule).then_error(|| {
            EnableRuleError::InternalException(InternalException::builder().build())
        });
        let disable_rule = mock!(aws_sdk_eventbridge::Client::disable_rule).then_error(|| {
            DisableRuleError::InternalException(InternalException::builder().build())
        });
        let ddb = mock_client!(
            aws_sdk_dynamodb,
            RuleMode::Sequential,
            &[&get, &covered, &update]
        );
        let eventbridge = mock_client!(
            aws_sdk_eventbridge,
            RuleMode::Sequential,
            &[&enable_rule, &disable_rule]
        );
        let buffer = LogBuffer::default();
        let _log_lock = LOG_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _guard = tracing::subscriber::set_default(log_subscriber(&buffer));

        let result = reconcile_update(
            &context(&ddb, &eventbridge, &stream),
            &NoRematerializer,
            true,
            accepted(),
            &|| Duration::from_secs(60),
        )
        .await;

        assert!(matches!(
            result,
            Err(RetryableFailure(ControlPlaneError::FailClosedIncomplete { environment }))
                if environment == "dev"
        ));
        let output = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        let line = output
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .find(|line| line["fields"]["outcome"] == "fail_closed_incomplete")
            .unwrap();
        assert_eq!(line["fields"]["commandAt"], 100);
        assert_eq!(line["fields"]["commandAtSource"], "request");
    }

    #[tokio::test]
    async fn read_failure_after_enable_disables_without_another_commit() {
        let stream = stream(StreamStatus::Active, true);
        let first_get = get_stream(&stream);
        let covered = coverage(true);
        let update = commit();
        let enable_rule = enable();
        let failed_read = mock!(aws_sdk_dynamodb::Client::get_item).then_error(|| {
            GetItemError::InternalServerError(InternalServerError::builder().build())
        });
        let disable_rule = disable();
        let ddb = mock_client!(
            aws_sdk_dynamodb,
            RuleMode::Sequential,
            &[&first_get, &covered, &update, &failed_read]
        );
        let eventbridge = mock_client!(
            aws_sdk_eventbridge,
            RuleMode::Sequential,
            &[&enable_rule, &disable_rule]
        );

        let result = reconcile_update(
            &context(&ddb, &eventbridge, &stream),
            &NoRematerializer,
            true,
            accepted(),
            &|| Duration::from_secs(60),
        )
        .await;

        assert!(matches!(
            result,
            Err(RetryableFailure(ControlPlaneError::StreamReadFailed { .. }))
        ));
        assert_eq!(update.num_calls(), 1);
        assert_eq!(disable_rule.num_calls(), 1);
    }

    #[tokio::test]
    async fn malformed_stored_fence_is_never_treated_as_absent() {
        let stream = stream(StreamStatus::Active, false);
        let mut item = stream_to_item(&stream);
        item.insert(
            "stateCommandAt".to_string(),
            aws_sdk_dynamodb::types::AttributeValue::M(HashMap::from([(
                "dev".to_string(),
                aws_sdk_dynamodb::types::AttributeValue::S("bad".to_string()),
            )])),
        );
        let get = mock!(aws_sdk_dynamodb::Client::get_item).then_output(move || {
            GetItemOutput::builder()
                .set_item(Some(item.clone()))
                .build()
        });
        let ddb = mock_client!(aws_sdk_dynamodb, &[&get]);
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[]);

        let result = reconcile_update(
            &context(&ddb, &eventbridge, &stream),
            &NoRematerializer,
            false,
            accepted(),
            &|| Duration::from_secs(60),
        )
        .await;

        assert!(matches!(
            result,
            Err(RetryableFailure(ControlPlaneError::MalformedCommandFence { environment }))
                if environment == "dev"
        ));
    }

    #[tokio::test]
    async fn non_epoch_number_stored_fence_is_rejected_without_a_write() {
        let stream = stream(StreamStatus::Active, false);
        let mut item = stream_to_item(&stream);
        item.insert(
            "stateCommandAt".to_string(),
            aws_sdk_dynamodb::types::AttributeValue::M(HashMap::from([(
                "dev".to_string(),
                aws_sdk_dynamodb::types::AttributeValue::N("1700000001000.5".to_string()),
            )])),
        );
        let get = mock!(aws_sdk_dynamodb::Client::get_item).then_output(move || {
            GetItemOutput::builder()
                .set_item(Some(item.clone()))
                .build()
        });
        let ddb = mock_client!(aws_sdk_dynamodb, &[&get]);
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[]);

        let result = reconcile_update(
            &context(&ddb, &eventbridge, &stream),
            &NoRematerializer,
            false,
            accepted(),
            &|| Duration::from_secs(60),
        )
        .await;

        assert!(matches!(
            result,
            Err(RetryableFailure(ControlPlaneError::MalformedCommandFence { environment }))
                if environment == "dev"
        ));
    }

    #[tokio::test]
    async fn deadline_gate_prevents_initial_rule_call() {
        let stream = stream(StreamStatus::Active, false);
        let get = get_stream(&stream);
        let covered = coverage(true);
        let update = commit();
        let ddb = mock_client!(
            aws_sdk_dynamodb,
            RuleMode::Sequential,
            &[&get, &covered, &update]
        );
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[]);

        let result = reconcile_update(
            &context(&ddb, &eventbridge, &stream),
            &NoRematerializer,
            false,
            accepted(),
            &|| Duration::from_secs(15),
        )
        .await;

        assert!(matches!(
            result,
            Err(RetryableFailure(ControlPlaneError::DeadlineExceeded { .. }))
        ));
    }

    #[tokio::test]
    async fn uncovered_reread_after_enable_uses_deadline_exempt_fail_closed_disable() {
        let stream = stream(StreamStatus::Active, true);
        let first_get = get_stream(&stream);
        let first_coverage = coverage(true);
        let update = commit();
        let enable_rule = enable();
        let second_get = get_stream(&stream);
        let second_coverage = coverage(false);
        let disable_rule = disable();
        let ddb = mock_client!(
            aws_sdk_dynamodb,
            RuleMode::Sequential,
            &[
                &first_get,
                &first_coverage,
                &update,
                &second_get,
                &second_coverage
            ]
        );
        let eventbridge = mock_client!(
            aws_sdk_eventbridge,
            RuleMode::Sequential,
            &[&enable_rule, &disable_rule]
        );
        let calls = AtomicUsize::new(0);
        let remaining = || {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Duration::from_secs(60)
            } else {
                Duration::from_secs(15)
            }
        };

        let result = reconcile_update(
            &context(&ddb, &eventbridge, &stream),
            &NoRematerializer,
            true,
            accepted(),
            &remaining,
        )
        .await;

        assert!(matches!(
            result,
            Err(RetryableFailure(ControlPlaneError::DeadlineExceeded { .. }))
        ));
        assert_eq!(disable_rule.num_calls(), 1);
    }

    #[tokio::test]
    async fn slow_reread_after_own_enable_disables_with_twenty_one_seconds_left() {
        let enabled = stream(StreamStatus::Active, true);
        let mut disabled = enabled.clone();
        disabled.environments.get_mut("dev").unwrap().enabled = false;
        let first_get = get_stream(&enabled);
        let first_coverage = coverage(true);
        let update = commit();
        let enable_rule = enable();
        let second_get = get_stream(&disabled);
        let second_coverage = coverage(true);
        let disable_rule = disable();
        let ddb = mock_client!(
            aws_sdk_dynamodb,
            RuleMode::Sequential,
            &[
                &first_get,
                &first_coverage,
                &update,
                &second_get,
                &second_coverage
            ]
        );
        let eventbridge = mock_client!(
            aws_sdk_eventbridge,
            RuleMode::Sequential,
            &[&enable_rule, &disable_rule]
        );
        let calls = AtomicUsize::new(0);
        let remaining = || {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                Duration::from_secs(60)
            } else {
                Duration::from_secs(21)
            }
        };

        let result = reconcile_update(
            &context(&ddb, &eventbridge, &enabled),
            &NoRematerializer,
            true,
            accepted(),
            &remaining,
        )
        .await;

        assert!(matches!(
            result,
            Err(RetryableFailure(ControlPlaneError::DeadlineExceeded { .. }))
        ));
        assert_eq!(first_get.num_calls() + second_get.num_calls(), 2);
        assert_eq!(disable_rule.num_calls(), 1);
    }

    #[tokio::test]
    async fn missing_rule_on_disable_is_converged() {
        let stream = stream(StreamStatus::Active, false);
        let get = get_stream(&stream);
        let covered = coverage(true);
        let update = commit();
        let disable_rule = mock!(aws_sdk_eventbridge::Client::disable_rule).then_error(|| {
            DisableRuleError::ResourceNotFoundException(
                aws_sdk_eventbridge::types::error::ResourceNotFoundException::builder().build(),
            )
        });
        let ddb = mock_client!(
            aws_sdk_dynamodb,
            RuleMode::Sequential,
            &[&get, &covered, &update]
        );
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[&disable_rule]);

        let outcome = reconcile_update(
            &context(&ddb, &eventbridge, &stream),
            &NoRematerializer,
            false,
            accepted(),
            &|| Duration::from_secs(60),
        )
        .await
        .unwrap();

        assert_eq!(outcome, TransitionOutcome::Converged { enabled: false });
    }

    #[tokio::test(flavor = "current_thread")]
    async fn revocation_coverage_failure_disables_without_committing() {
        let stream = stream(StreamStatus::Active, true);
        let get = get_stream(&stream);
        let read_error = mock!(aws_sdk_dynamodb::Client::query).then_error(|| {
            QueryError::ResourceNotFoundException(ResourceNotFoundException::builder().build())
        });
        let disable_rule = disable();
        let ddb = mock_client!(aws_sdk_dynamodb, RuleMode::Sequential, &[&get, &read_error]);
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[&disable_rule]);
        let buffer = LogBuffer::default();
        let _log_lock = LOG_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _guard = tracing::subscriber::set_default(log_subscriber(&buffer));

        let result = reconcile_revocation(&context(&ddb, &eventbridge, &stream), &|| {
            Duration::from_secs(60)
        })
        .await;

        assert!(matches!(
            result,
            Err(RetryableFailure(
                ControlPlaneError::EntitlementReadFailed { .. }
            ))
        ));
        assert_eq!(disable_rule.num_calls(), 1);
        assert!(logged_outcomes(&buffer).contains(&"fail_closed_disabled".to_string()));
    }

    #[tokio::test]
    async fn sweep_with_no_drift_describes_without_calling_a_rule_mutator() {
        let stream = stream(StreamStatus::Active, true);
        let get = get_stream(&stream);
        let covered = coverage(true);
        let describe = mock!(aws_sdk_eventbridge::Client::describe_rule).then_output(|| {
            DescribeRuleOutput::builder()
                .state(RuleState::Enabled)
                .build()
        });
        let ddb = mock_client!(aws_sdk_dynamodb, RuleMode::Sequential, &[&get, &covered]);
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[&describe]);

        let outcome = reconcile_sweep(&context(&ddb, &eventbridge, &stream), &|| {
            Duration::from_secs(60)
        })
        .await
        .unwrap();

        assert_eq!(
            outcome.outcome,
            TransitionOutcome::Converged { enabled: true }
        );
        assert!(!outcome.rule_missing);
        assert!(!outcome.intent_disabled);
        assert!(outcome.repair.is_none());
        assert_eq!(describe.num_calls(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn sweep_missing_disabled_rule_is_converged() {
        let stream = stream(StreamStatus::Active, false);
        let get = get_stream(&stream);
        let covered = coverage(true);
        let describe = mock!(aws_sdk_eventbridge::Client::describe_rule).then_error(|| {
            aws_sdk_eventbridge::operation::describe_rule::DescribeRuleError::ResourceNotFoundException(
                aws_sdk_eventbridge::types::error::ResourceNotFoundException::builder().build(),
            )
        });
        let ddb = mock_client!(aws_sdk_dynamodb, RuleMode::Sequential, &[&get, &covered]);
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[&describe]);
        let buffer = LogBuffer::default();
        let _log_lock = LOG_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _guard = tracing::subscriber::set_default(log_subscriber(&buffer));

        let outcome = reconcile_sweep(&context(&ddb, &eventbridge, &stream), &|| {
            Duration::from_secs(60)
        })
        .await
        .unwrap();

        assert_eq!(
            outcome.outcome,
            TransitionOutcome::Converged { enabled: false }
        );
        assert!(outcome.rule_missing);
        assert!(!outcome.intent_disabled);
        assert!(outcome.repair.is_none());
        assert!(logged_outcomes(&buffer).contains(&"rule_missing".to_string()));
    }

    #[tokio::test]
    async fn describe_error_after_own_enable_fails_closed() {
        let enabled = stream(StreamStatus::Active, true);
        let mut disabled = enabled.clone();
        disabled.environments.get_mut("dev").unwrap().enabled = false;
        let first_get = get_stream(&enabled);
        let first_coverage = coverage(true);
        let describe_disabled =
            mock!(aws_sdk_eventbridge::Client::describe_rule).then_output(|| {
                DescribeRuleOutput::builder()
                    .state(RuleState::Disabled)
                    .build()
            });
        let fresh_coverage = coverage(true);
        let enable_rule = enable();
        let second_get = get_stream(&disabled);
        let second_coverage = coverage(true);
        let describe_error = mock!(aws_sdk_eventbridge::Client::describe_rule).then_error(|| {
            aws_sdk_eventbridge::operation::describe_rule::DescribeRuleError::InternalException(
                InternalException::builder().build(),
            )
        });
        let disable_rule = disable();
        let ddb = mock_client!(
            aws_sdk_dynamodb,
            RuleMode::Sequential,
            &[
                &first_get,
                &first_coverage,
                &fresh_coverage,
                &second_get,
                &second_coverage
            ]
        );
        let eventbridge = mock_client!(
            aws_sdk_eventbridge,
            RuleMode::Sequential,
            &[
                &describe_disabled,
                &enable_rule,
                &describe_error,
                &disable_rule
            ]
        );

        let result = reconcile_sweep(&context(&ddb, &eventbridge, &enabled), &|| {
            Duration::from_secs(60)
        })
        .await;

        assert!(matches!(
            result,
            Err(SweepFailure::CandidateFailed(
                ControlPlaneError::EventBridge(_)
            ))
        ));
        assert_eq!(disable_rule.num_calls(), 1);
    }

    #[tokio::test]
    async fn eight_conditional_conflicts_exhaust_the_shared_attempt_budget() {
        let stream = stream(StreamStatus::Active, false);
        let mut rules = vec![get_stream(&stream), coverage(true)];
        for attempt in 0..8 {
            if attempt > 0 {
                rules.push(get_stream(&stream));
                rules.push(coverage(true));
            }
            rules.push(conflict());
        }
        let refs: Vec<_> = rules.iter().collect();
        let ddb = mock_client!(aws_sdk_dynamodb, RuleMode::Sequential, &refs);
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[]);

        let result = reconcile_update(
            &context(&ddb, &eventbridge, &stream),
            &NoRematerializer,
            false,
            accepted(),
            &|| Duration::from_secs(60),
        )
        .await;

        assert!(matches!(
            result,
            Err(RetryableFailure(
                ControlPlaneError::SubscriptionTransitionConflict { attempts: 8, .. }
            ))
        ));
        assert_eq!(
            rules.iter().filter(|rule| rule.num_calls() == 1).count(),
            rules.len()
        );
    }

    #[tokio::test]
    async fn equal_time_with_a_different_value_is_superseded() {
        let stream = stream(StreamStatus::Active, true);
        let first_get = get_stream_with_command_at(&stream, 100);
        let first_coverage = coverage(true);
        let enable_rule = enable();
        let second_get = get_stream(&stream);
        let second_coverage = coverage(true);
        let ddb = mock_client!(
            aws_sdk_dynamodb,
            RuleMode::Sequential,
            &[&first_get, &first_coverage, &second_get, &second_coverage]
        );
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[&enable_rule]);

        let outcome = reconcile_update(
            &context(&ddb, &eventbridge, &stream),
            &NoRematerializer,
            false,
            accepted(),
            &|| Duration::from_secs(60),
        )
        .await
        .unwrap();

        assert_eq!(outcome, TransitionOutcome::Superseded { enabled: true });
    }

    #[tokio::test]
    async fn legacy_command_commits_without_a_fence_when_none_exists() {
        let stream = stream(StreamStatus::AwaitingPromotion, false);
        let get = get_stream(&stream);
        let covered = coverage(true);
        let update = mock!(aws_sdk_dynamodb::Client::update_item)
            .match_requests(|request| {
                request.update_expression()
                    == Some("SET environments.#env.enabled = :enabled, updatedAt = :now")
                    && request.condition_expression().is_some_and(|condition| {
                        condition.contains("attribute_not_exists(stateCommandAt.#env)")
                    })
                    && !request
                        .expression_attribute_values()
                        .is_some_and(|values| values.contains_key(":map"))
            })
            .then_output(|| UpdateItemOutput::builder().build());
        let ddb = mock_client!(
            aws_sdk_dynamodb,
            RuleMode::Sequential,
            &[&get, &covered, &update]
        );
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[]);

        let outcome = reconcile_update(
            &context(&ddb, &eventbridge, &stream),
            &NoRematerializer,
            false,
            CommandTime::Legacy,
            &|| Duration::from_secs(60),
        )
        .await
        .unwrap();

        assert_eq!(outcome, TransitionOutcome::Recorded { enabled: false });
    }

    #[tokio::test]
    async fn legacy_command_is_superseded_by_any_stored_fence() {
        let stream = stream(StreamStatus::Active, true);
        let first_get = get_stream_with_command_at(&stream, 1);
        let first_coverage = coverage(true);
        let enable_rule = enable();
        let second_get = get_stream(&stream);
        let second_coverage = coverage(true);
        let ddb = mock_client!(
            aws_sdk_dynamodb,
            RuleMode::Sequential,
            &[&first_get, &first_coverage, &second_get, &second_coverage]
        );
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[&enable_rule]);

        let outcome = reconcile_update(
            &context(&ddb, &eventbridge, &stream),
            &NoRematerializer,
            false,
            CommandTime::Legacy,
            &|| Duration::from_secs(60),
        )
        .await
        .unwrap();

        assert_eq!(outcome, TransitionOutcome::Superseded { enabled: true });
    }

    #[tokio::test]
    async fn revocation_redelivery_disables_already_disabled_intent() {
        let stream = stream(StreamStatus::Active, false);
        let first_get = get_stream(&stream);
        let first_coverage = coverage(true);
        let disable_rule = disable();
        let second_get = get_stream(&stream);
        let second_coverage = coverage(true);
        let ddb = mock_client!(
            aws_sdk_dynamodb,
            RuleMode::Sequential,
            &[&first_get, &first_coverage, &second_get, &second_coverage]
        );
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[&disable_rule]);

        let outcome = reconcile_revocation(&context(&ddb, &eventbridge, &stream), &|| {
            Duration::from_secs(60)
        })
        .await
        .unwrap();

        assert_eq!(outcome, TransitionOutcome::Converged { enabled: false });
        assert_eq!(disable_rule.num_calls(), 1);
    }

    #[tokio::test]
    async fn revocation_uses_initial_coverage_and_still_rereads_after_rule_calls() {
        let enabled = stream(StreamStatus::Active, true);
        let mut disabled = enabled.clone();
        disabled.environments.get_mut("dev").unwrap().enabled = false;
        let first_get = get_stream(&enabled);
        let update = commit();
        let disable_rule = disable();
        let second_get = get_stream(&disabled);
        let fresh_coverage = coverage(false);
        let ddb = mock_client!(
            aws_sdk_dynamodb,
            RuleMode::Sequential,
            &[&first_get, &update, &second_get, &fresh_coverage]
        );
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[&disable_rule]);

        let outcome = reconcile_revocation_with_coverage(
            &context(&ddb, &eventbridge, &enabled),
            super::Coverage::Uncovered,
            &|| Duration::from_secs(60),
        )
        .await
        .unwrap();

        assert_eq!(outcome, TransitionOutcome::Converged { enabled: false });
        assert_eq!(fresh_coverage.num_calls(), 1);
    }

    #[tokio::test]
    async fn attempt_exhaustion_after_an_own_enable_fails_closed() {
        let enabled = stream(StreamStatus::Active, true);
        let mut disabled = enabled.clone();
        disabled.environments.get_mut("dev").unwrap().enabled = false;
        let mut ddb_rules = vec![get_stream(&enabled), coverage(true), commit()];
        let mut eventbridge_rules = Vec::new();
        for attempt in 0..8 {
            let stored = if attempt % 2 == 0 {
                &disabled
            } else {
                &enabled
            };
            ddb_rules.push(get_stream(stored));
            ddb_rules.push(coverage(true));
            eventbridge_rules.push(if attempt % 2 == 0 {
                enable()
            } else {
                disable()
            });
        }
        eventbridge_rules.push(disable());
        let ddb_refs: Vec<_> = ddb_rules.iter().collect();
        let eventbridge_refs: Vec<_> = eventbridge_rules.iter().collect();
        let ddb = mock_client!(aws_sdk_dynamodb, RuleMode::Sequential, &ddb_refs);
        let eventbridge =
            mock_client!(aws_sdk_eventbridge, RuleMode::Sequential, &eventbridge_refs);

        let result = reconcile_update(
            &context(&ddb, &eventbridge, &enabled),
            &NoRematerializer,
            true,
            accepted(),
            &|| Duration::from_secs(60),
        )
        .await;

        assert!(matches!(
            result,
            Err(RetryableFailure(
                ControlPlaneError::SubscriptionTransitionConflict { attempts: 8, .. }
            ))
        ));
        assert_eq!(eventbridge_rules.last().unwrap().num_calls(), 1);
    }

    #[tokio::test]
    async fn sweep_coverage_lost_before_enable_skips_an_unneeded_disable() {
        let stream = stream(StreamStatus::Active, true);
        let first_get = get_stream(&stream);
        let first_coverage = coverage(true);
        let describe = mock!(aws_sdk_eventbridge::Client::describe_rule).then_output(|| {
            DescribeRuleOutput::builder()
                .state(RuleState::Disabled)
                .build()
        });
        let fresh_coverage = coverage(false);
        let ddb = mock_client!(
            aws_sdk_dynamodb,
            RuleMode::Sequential,
            &[&first_get, &first_coverage, &fresh_coverage]
        );
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[&describe]);

        let report = reconcile_sweep(&context(&ddb, &eventbridge, &stream), &|| {
            Duration::from_secs(60)
        })
        .await
        .unwrap();

        assert_eq!(
            report.outcome,
            TransitionOutcome::Converged { enabled: false }
        );
        assert!(report.repair.is_none());
    }

    #[tokio::test]
    async fn sweep_reports_disabled_intent_and_rule_repair() {
        let enabled = stream(StreamStatus::Active, true);
        let mut disabled = enabled.clone();
        disabled.environments.get_mut("dev").unwrap().enabled = false;
        let first_get = get_stream(&enabled);
        let first_coverage = coverage(false);
        let update = commit();
        let describe = mock!(aws_sdk_eventbridge::Client::describe_rule).then_output(|| {
            DescribeRuleOutput::builder()
                .state(RuleState::Enabled)
                .build()
        });
        let disable_rule = disable();
        let second_get = get_stream(&disabled);
        let second_coverage = coverage(false);
        let ddb = mock_client!(
            aws_sdk_dynamodb,
            RuleMode::Sequential,
            &[
                &first_get,
                &first_coverage,
                &update,
                &second_get,
                &second_coverage
            ]
        );
        let eventbridge = mock_client!(
            aws_sdk_eventbridge,
            RuleMode::Sequential,
            &[&describe, &disable_rule]
        );

        let report = reconcile_sweep(&context(&ddb, &eventbridge, &enabled), &|| {
            Duration::from_secs(60)
        })
        .await
        .unwrap();

        assert_eq!(
            report.outcome,
            TransitionOutcome::Converged { enabled: false }
        );
        assert!(report.intent_disabled);
        assert!(!report.rule_missing);
        let repair = report.repair.unwrap();
        assert!(repair.actual_enabled);
        assert!(!repair.effective_enabled);
        assert!(!repair.stored_enabled);
        assert_eq!(repair.coverage, super::Coverage::Uncovered);
    }

    #[tokio::test]
    async fn sweep_missing_enabled_rule_fails_the_candidate() {
        let stream = stream(StreamStatus::Active, true);
        let get = get_stream(&stream);
        let covered = coverage(true);
        let describe = mock!(aws_sdk_eventbridge::Client::describe_rule).then_error(|| {
            aws_sdk_eventbridge::operation::describe_rule::DescribeRuleError::ResourceNotFoundException(
                aws_sdk_eventbridge::types::error::ResourceNotFoundException::builder().build(),
            )
        });
        let ddb = mock_client!(aws_sdk_dynamodb, RuleMode::Sequential, &[&get, &covered]);
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[&describe]);

        let result = reconcile_sweep(&context(&ddb, &eventbridge, &stream), &|| {
            Duration::from_secs(60)
        })
        .await;

        assert!(matches!(
            result,
            Err(SweepFailure::CandidateFailed(
                ControlPlaneError::RuleMissing { environment }
            )) if environment == "dev"
        ));
    }

    #[tokio::test]
    async fn read_failure_after_disable_is_retryable_for_update_and_aborts_sweep() {
        let stream = stream(StreamStatus::Active, false);
        let first_get = get_stream(&stream);
        let first_coverage = coverage(true);
        let update = commit();
        let disable_rule = disable();
        let failed_read = mock!(aws_sdk_dynamodb::Client::get_item).then_error(|| {
            GetItemError::InternalServerError(InternalServerError::builder().build())
        });
        let ddb = mock_client!(
            aws_sdk_dynamodb,
            RuleMode::Sequential,
            &[&first_get, &first_coverage, &update, &failed_read]
        );
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[&disable_rule]);
        let result = reconcile_update(
            &context(&ddb, &eventbridge, &stream),
            &NoRematerializer,
            false,
            accepted(),
            &|| Duration::from_secs(60),
        )
        .await;
        assert!(matches!(
            result,
            Err(RetryableFailure(ControlPlaneError::StreamReadFailed { .. }))
        ));

        let first_get = get_stream(&stream);
        let first_coverage = coverage(true);
        let failed_read = mock!(aws_sdk_dynamodb::Client::get_item).then_error(|| {
            GetItemError::InternalServerError(InternalServerError::builder().build())
        });
        let ddb = mock_client!(
            aws_sdk_dynamodb,
            RuleMode::Sequential,
            &[&first_get, &first_coverage, &failed_read]
        );
        let describe = mock!(aws_sdk_eventbridge::Client::describe_rule).then_output(|| {
            DescribeRuleOutput::builder()
                .state(RuleState::Enabled)
                .build()
        });
        let disable_rule = disable();
        let eventbridge = mock_client!(
            aws_sdk_eventbridge,
            RuleMode::Sequential,
            &[&describe, &disable_rule]
        );
        let result = reconcile_sweep(&context(&ddb, &eventbridge, &stream), &|| {
            Duration::from_secs(60)
        })
        .await;
        assert!(matches!(
            result,
            Err(SweepFailure::AbortRun(
                ControlPlaneError::StreamReadFailed { .. }
            ))
        ));
    }

    #[test]
    fn transition_log_contains_fence_identity_and_correlation_fields() {
        let stream = stream(StreamStatus::Active, true);
        let snapshot = crate::subscription_transition::commit::Snapshot {
            stored_updated_at: stream.updated_at.to_rfc3339(),
            stream: stream.clone(),
            stored_command_at: Some(200),
            command_map_exists: true,
        };
        let ddb = mock_client!(aws_sdk_dynamodb, &[]);
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[]);
        let context = context(&ddb, &eventbridge, &stream);
        let buffer = LogBuffer::default();
        let _log_lock = LOG_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let subscriber = log_subscriber(&buffer);

        tracing::subscriber::with_default(subscriber, || {
            super::log_outcome(
                &context,
                Producer::Update,
                3,
                "superseded",
                Some(super::UpdateIntent {
                    requested: false,
                    command_time: accepted(),
                }),
                Some(&snapshot),
            );
        });

        let output = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        let line: serde_json::Value = serde_json::from_str(output.trim()).unwrap();
        for (field, expected) in [
            ("producer_role", "update"),
            ("consumer", "checkout"),
            ("producer", "orders"),
            ("schema", "acme-orders@OrderCreated"),
            ("environment", "dev"),
            ("outcome", "superseded"),
            ("trigger", "message-1"),
            ("commandAtSource", "request"),
            ("principal_id", "principal-1"),
            ("authentication_mechanism", "oauth"),
        ] {
            assert_eq!(line["fields"][field], expected, "field {field}");
        }
        assert_eq!(line["fields"]["attempt"], 3);
        assert_eq!(line["fields"]["commandAt"], 100);
        assert_eq!(line["fields"]["storedCommandAt"], 200);
        assert_eq!(line["fields"]["storedValue"], true);
    }
    #[tokio::test]
    async fn failed_environment_rematerializes_disabled_then_enables_after_fresh_reads() {
        let failed = stream(StreamStatus::Failed, false);
        let active = stream(StreamStatus::Active, true);
        let first_get = get_stream(&failed);
        let first_coverage = coverage(true);
        let update = commit();
        let second_get = get_stream(&active);
        let second_coverage = coverage(true);
        let enable_rule = enable();
        let third_get = get_stream(&active);
        let third_coverage = coverage(true);
        let ddb = mock_client!(
            aws_sdk_dynamodb,
            RuleMode::Sequential,
            &[
                &first_get,
                &first_coverage,
                &update,
                &second_get,
                &second_coverage,
                &third_get,
                &third_coverage,
            ]
        );
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[&enable_rule]);
        let rematerializer = StubRematerializer::status(MaterializeStatus::Succeeded);

        let outcome = reconcile_update(
            &context(&ddb, &eventbridge, &failed),
            &rematerializer,
            true,
            accepted(),
            &|| Duration::from_secs(60),
        )
        .await
        .unwrap();

        assert_eq!(outcome, TransitionOutcome::Converged { enabled: true });
        let requests = rematerializer.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(!requests[0].enabled);
        assert_eq!(requests[0].trigger_id, "message-1");
        assert!(requests[0].deadline_epoch_ms > Utc::now().timestamp_millis());
        assert_eq!(
            rematerializer.timeouts.lock().unwrap().as_slice(),
            &[Duration::from_secs(44)]
        );
        assert_eq!(enable_rule.num_calls(), 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rematerialization_to_awaiting_returns_rematerialized_without_rule_call() {
        let failed = stream(StreamStatus::Failed, false);
        let awaiting = stream(StreamStatus::AwaitingPromotion, false);
        let first_get = get_stream(&failed);
        let first_coverage = coverage(true);
        let update = commit();
        let second_get = get_stream(&awaiting);
        let second_coverage = coverage(true);
        let ddb = mock_client!(
            aws_sdk_dynamodb,
            RuleMode::Sequential,
            &[
                &first_get,
                &first_coverage,
                &update,
                &second_get,
                &second_coverage
            ]
        );
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[]);
        let rematerializer = StubRematerializer::status(MaterializeStatus::Awaiting);
        let buffer = LogBuffer::default();
        let _log_lock = LOG_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _guard = tracing::subscriber::set_default(log_subscriber(&buffer));

        let outcome = reconcile_update(
            &context(&ddb, &eventbridge, &failed),
            &rematerializer,
            true,
            accepted(),
            &|| Duration::from_secs(60),
        )
        .await
        .unwrap();

        assert_eq!(
            outcome,
            TransitionOutcome::Rematerialized {
                status: crate::subscription_transition::RematerializedStatus::AwaitingPromotion,
            }
        );
        assert!(logged_outcomes(&buffer).contains(&"rematerialized".to_string()));
    }

    #[tokio::test]
    async fn already_enabled_failed_environment_still_rematerializes() {
        let failed = stream(StreamStatus::Failed, true);
        let awaiting = stream(StreamStatus::AwaitingPromotion, true);
        let first_get = get_stream_with_command_at(&failed, 100);
        let first_coverage = coverage(true);
        let second_get = get_stream(&awaiting);
        let second_coverage = coverage(true);
        let ddb = mock_client!(
            aws_sdk_dynamodb,
            RuleMode::Sequential,
            &[&first_get, &first_coverage, &second_get, &second_coverage]
        );
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[]);
        let rematerializer = StubRematerializer::status(MaterializeStatus::Awaiting);

        let outcome = reconcile_update(
            &context(&ddb, &eventbridge, &failed),
            &rematerializer,
            true,
            accepted(),
            &|| Duration::from_secs(60),
        )
        .await
        .unwrap();

        assert!(matches!(outcome, TransitionOutcome::Rematerialized { .. }));
        assert_eq!(rematerializer.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn invoke_failure_is_retryable_without_a_rule_call() {
        let failed = stream(StreamStatus::Failed, false);
        let get = get_stream(&failed);
        let covered = coverage(true);
        let update = commit();
        let ddb = mock_client!(
            aws_sdk_dynamodb,
            RuleMode::Sequential,
            &[&get, &covered, &update]
        );
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[]);
        let rematerializer = StubRematerializer::failure();

        let result = reconcile_update(
            &context(&ddb, &eventbridge, &failed),
            &rematerializer,
            true,
            accepted(),
            &|| Duration::from_secs(60),
        )
        .await;

        assert!(matches!(
            result,
            Err(RetryableFailure(ControlPlaneError::RematerializationFailed { environment }))
                if environment == "dev"
        ));
    }

    #[tokio::test]
    async fn rematerialization_invoke_requires_nineteen_seconds() {
        let failed = stream(StreamStatus::Failed, false);
        let get = get_stream(&failed);
        let covered = coverage(true);
        let update = commit();
        let ddb = mock_client!(
            aws_sdk_dynamodb,
            RuleMode::Sequential,
            &[&get, &covered, &update]
        );
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[]);
        let rematerializer = StubRematerializer::status(MaterializeStatus::Succeeded);

        let result = reconcile_update(
            &context(&ddb, &eventbridge, &failed),
            &rematerializer,
            true,
            accepted(),
            &|| Duration::from_secs(18),
        )
        .await;

        assert!(matches!(
            result,
            Err(RetryableFailure(ControlPlaneError::DeadlineExceeded { .. }))
        ));
        assert!(rematerializer.requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn coverage_lost_during_rematerialization_converges_disabled_without_enable() {
        let failed = stream(StreamStatus::Failed, false);
        let active = stream(StreamStatus::Active, true);
        let first_get = get_stream(&failed);
        let first_coverage = coverage(true);
        let update = commit();
        let second_get = get_stream(&active);
        let second_coverage = coverage(false);
        let ddb = mock_client!(
            aws_sdk_dynamodb,
            RuleMode::Sequential,
            &[
                &first_get,
                &first_coverage,
                &update,
                &second_get,
                &second_coverage
            ]
        );
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[]);
        let rematerializer = StubRematerializer::status(MaterializeStatus::Succeeded);

        let outcome = reconcile_update(
            &context(&ddb, &eventbridge, &failed),
            &rematerializer,
            true,
            accepted(),
            &|| Duration::from_secs(60),
        )
        .await
        .unwrap();

        assert_eq!(outcome, TransitionOutcome::Converged { enabled: false });
    }

    #[tokio::test]
    async fn unknown_stored_status_after_rematerialization_is_retryable() {
        let failed = stream(StreamStatus::Failed, false);
        let pending = stream(StreamStatus::Pending, false);
        let first_get = get_stream(&failed);
        let first_coverage = coverage(true);
        let update = commit();
        let second_get = get_stream(&pending);
        let second_coverage = coverage(true);
        let ddb = mock_client!(
            aws_sdk_dynamodb,
            RuleMode::Sequential,
            &[
                &first_get,
                &first_coverage,
                &update,
                &second_get,
                &second_coverage
            ]
        );
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[]);
        let rematerializer = StubRematerializer::status(MaterializeStatus::Succeeded);

        let result = reconcile_update(
            &context(&ddb, &eventbridge, &failed),
            &rematerializer,
            true,
            accepted(),
            &|| Duration::from_secs(60),
        )
        .await;

        assert!(matches!(
            result,
            Err(RetryableFailure(
                ControlPlaneError::RematerializationFailed { .. }
            ))
        ));
    }
    #[test]
    fn producer_role_has_stable_log_strings() {
        assert_eq!(Producer::Update.as_str(), "update");
        assert_eq!(Producer::Revocation.as_str(), "revocation");
        assert_eq!(Producer::Sweep.as_str(), "sweep");
    }
}
