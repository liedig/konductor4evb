//! Hourly reconciliation sweep over every cross-domain stream that has not
//! been removed, using the shared transition reconciler for each rule.

mod summary;

use std::env;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context};
use lambda_runtime::{Error, LambdaEvent};
use serde_json::Value;

use konductor_common::streams::{EventStream, StreamStatus};
use konductor_common::streams_db;
use konductor_common::subscription_transition::sdk::{
    transition_retry_config, transition_timeout_config,
};
use konductor_common::subscription_transition::{
    reconcile_sweep, RuleRepair, SweepFailure, TransitionContext,
};

use summary::{RunFailure, SweepStopReason, SweepSummary};

pub struct Clients {
    pub ddb: aws_sdk_dynamodb::Client,
    pub eb: aws_sdk_eventbridge::Client,
}

impl Clients {
    pub fn new(config: &aws_config::SdkConfig) -> Self {
        let ddb = aws_sdk_dynamodb::config::Builder::from(config)
            .retry_config(transition_retry_config())
            .timeout_config(transition_timeout_config())
            .build();
        let eb = aws_sdk_eventbridge::config::Builder::from(config)
            .retry_config(transition_retry_config())
            .timeout_config(transition_timeout_config())
            .build();
        Self {
            ddb: aws_sdk_dynamodb::Client::from_conf(ddb),
            eb: aws_sdk_eventbridge::Client::from_conf(eb),
        }
    }
}

pub async fn handle(clients: &Clients, event: LambdaEvent<Value>) -> Result<Value, Error> {
    let started = Instant::now();
    let request_id = event.context.request_id;
    let deadline = event.context.deadline;
    let mut summary = SweepSummary::default();
    let result = run_sweep(clients, &request_id, deadline, &mut summary).await;
    let reason = match &result {
        Ok(()) => SweepStopReason::after_scan(summary.failed),
        Err(failure) => failure.reason,
    };
    summary.log(reason, started.elapsed());
    match result {
        Ok(()) if summary.failed > 0 => {
            Err(anyhow!("{} coverage sweep candidates failed", summary.failed).into())
        }
        Ok(()) => Ok(Value::Null),
        Err(failure) => Err(failure.into()),
    }
}

async fn run_sweep(
    clients: &Clients,
    request_id: &str,
    deadline: u64,
    summary: &mut SweepSummary,
) -> Result<(), RunFailure> {
    let streams_table = env::var("EVENT_STREAMS_TABLE")
        .context("EVENT_STREAMS_TABLE not set")
        .map_err(RunFailure::scan_failed)?;
    let entitlements_table = env::var("ENTITLEMENTS_TABLE")
        .context("ENTITLEMENTS_TABLE not set")
        .map_err(RunFailure::scan_failed)?;
    let organization = env::var("ORGANIZATION")
        .context("ORGANIZATION not set")
        .map_err(RunFailure::scan_failed)?;
    let remaining = || {
        Duration::from_millis(
            deadline.saturating_sub(chrono::Utc::now().timestamp_millis().max(0) as u64),
        )
    };
    let mut cursor = None;

    loop {
        let (page, next) = streams_db::scan_streams_page(&clients.ddb, &streams_table, 200, cursor)
            .await
            .map_err(RunFailure::scan_failed)?;
        cursor = next;
        for stream in &page {
            summary.scanned += 1;
            if !is_sweep_target(stream) {
                continue;
            }
            let mut stream_drift = 0;
            for (environment, env_stream) in &stream.environments {
                if !matches!(
                    env_stream.status,
                    StreamStatus::Active | StreamStatus::Failed
                ) {
                    continue;
                }
                summary.checked += 1;
                let ctx = TransitionContext {
                    ddb: &clients.ddb,
                    eventbridge: &clients.eb,
                    streams_table: &streams_table,
                    entitlements_table: &entitlements_table,
                    organization: &organization,
                    stream,
                    environment,
                    trigger_id: request_id,
                    revocation_id: None,
                    entitlement_id: None,
                    principal_id: None,
                    authentication_mechanism: None,
                };
                match reconcile_sweep(&ctx, &remaining).await {
                    Ok(report) => {
                        if report.intent_disabled {
                            summary.intent_disabled += 1;
                            stream_drift += 1;
                        }
                        if report.rule_missing {
                            summary.rule_missing += 1;
                        }
                        if let Some(repair) = report.repair {
                            summary.rule_repairs += 1;
                            log_repair(stream, environment, repair);
                        }
                    }
                    Err(SweepFailure::CandidateFailed(error)) => {
                        summary.failed += 1;
                        tracing::error!(
                            error = %error,
                            consumer = stream.consumer_domain,
                            producer = stream.producer_domain,
                            schema = stream.schema_name,
                            environment,
                            "coverage sweep candidate failed"
                        );
                    }
                    Err(SweepFailure::AbortRun(error)) => {
                        log_drift(stream, stream_drift);
                        return Err(RunFailure::abort(error));
                    }
                }
            }
            log_drift(stream, stream_drift);
        }
        if cursor.is_none() {
            break;
        }
    }
    Ok(())
}

fn is_sweep_target(stream: &EventStream) -> bool {
    stream.status != StreamStatus::Removed && stream.consumer_domain != stream.producer_domain
}

fn log_repair(stream: &EventStream, environment: &str, repair: RuleRepair) {
    tracing::warn!(
        consumer = stream.consumer_domain,
        producer = stream.producer_domain,
        schema = stream.schema_name,
        environment,
        actual_enabled = repair.actual_enabled,
        effective_enabled = repair.effective_enabled,
        stored_enabled = repair.stored_enabled,
        coverage = ?repair.coverage,
        "coverage sweep repaired rule"
    );
}

fn log_drift(stream: &EventStream, drift: u64) {
    if drift == 0 {
        return;
    }
    tracing::warn!(
        consumer = stream.consumer_domain,
        producer = stream.producer_domain,
        schema = stream.schema_name,
        disabled = drift,
        "sweep disabled uncovered subscription environments"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use aws_sdk_dynamodb::error::ErrorMetadata;
    use aws_sdk_dynamodb::operation::get_item::GetItemOutput;
    use aws_sdk_dynamodb::operation::query::{QueryError, QueryOutput};
    use aws_sdk_dynamodb::operation::scan::{ScanError, ScanOutput};
    use aws_sdk_dynamodb::operation::update_item::UpdateItemOutput;
    use aws_sdk_dynamodb::types::AttributeValue;
    use aws_sdk_eventbridge::operation::describe_rule::{DescribeRuleError, DescribeRuleOutput};
    use aws_sdk_eventbridge::operation::disable_rule::{DisableRuleError, DisableRuleOutput};
    use aws_sdk_eventbridge::operation::enable_rule::{EnableRuleError, EnableRuleOutput};
    use aws_sdk_eventbridge::types::error::InternalException;
    use aws_sdk_eventbridge::types::RuleState;
    use aws_smithy_mocks::{mock, mock_client, Rule, RuleMode};
    use chrono::Utc;
    use lambda_runtime::Context as LambdaContext;
    use serde_json::{json, Value};

    use konductor_common::entitlement::{Entitlement, ScopePattern};
    use konductor_common::entitlement_store::entitlement_to_item;
    use konductor_common::streams::EnvStream;
    use konductor_common::streams_db::stream_to_item;

    static LOG_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[derive(Clone, Default)]
    struct LogBuffer(Arc<Mutex<Vec<u8>>>);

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

    fn log_entries(buffer: &LogBuffer) -> Vec<Value> {
        String::from_utf8(buffer.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn summary(buffer: &LogBuffer) -> Value {
        let summaries: Vec<_> = log_entries(buffer)
            .into_iter()
            .filter(|entry| entry["fields"]["message"] == "coverage sweep finished")
            .collect();
        assert_eq!(summaries.len(), 1, "exactly one run summary is logged");
        summaries.into_iter().next().unwrap()
    }

    fn assert_summary(
        buffer: &LogBuffer,
        reason: &str,
        outcome: &str,
        scan_complete: bool,
        counts: [(&str, u64); 6],
    ) {
        let summary = summary(buffer);
        let fields = &summary["fields"];
        assert_eq!(fields["reason"], reason);
        assert_eq!(fields["outcome"], outcome);
        assert_eq!(fields["scanComplete"].as_bool(), Some(scan_complete));
        assert!(fields["durationMs"].is_u64(), "durationMs must be numeric");
        for (name, expected) in counts {
            assert_eq!(fields[name].as_u64(), Some(expected), "count {name}");
        }
    }

    fn set_env() {
        std::env::set_var("EVENT_STREAMS_TABLE", "streams");
        std::env::set_var("ENTITLEMENTS_TABLE", "entitlements");
        std::env::set_var("ORGANIZATION", "acme");
    }

    fn stream(status: StreamStatus, env_status: StreamStatus, enabled: bool) -> EventStream {
        stream_for(
            "checkout",
            "orders",
            "OrderCreated",
            status,
            env_status,
            enabled,
        )
    }

    fn stream_for(
        consumer: &str,
        producer: &str,
        detail_type: &str,
        status: StreamStatus,
        env_status: StreamStatus,
        enabled: bool,
    ) -> EventStream {
        EventStream {
            producer_domain: producer.to_string(),
            consumer_domain: consumer.to_string(),
            source: format!("acme-{producer}"),
            detail_type: detail_type.to_string(),
            schema_name: format!("acme-{producer}@{detail_type}"),
            status,
            error_detail: None,
            environments: HashMap::from([(
                "prod".to_string(),
                EnvStream {
                    pinned_version: Some(1),
                    rule_name: format!("{consumer}-{detail_type}"),
                    rule_arn: None,
                    enabled,
                    status: env_status,
                    error_detail: None,
                },
            )]),
            upgrade_events: None,
            request_id: None,
            created_at: "2026-12-23T02:00:00Z".parse().unwrap(),
            updated_at: "2026-12-23T02:00:00Z".parse().unwrap(),
            removed_at: None,
            expires_at: None,
        }
    }

    fn with_stored_enabled(stream: &EventStream, enabled: bool) -> EventStream {
        let mut stored = stream.clone();
        stored.environments.get_mut("prod").unwrap().enabled = enabled;
        stored.updated_at = Utc::now();
        stored
    }

    fn scan_rule(streams: Vec<EventStream>) -> Rule {
        let items: Vec<HashMap<String, AttributeValue>> =
            streams.iter().map(stream_to_item).collect();
        mock!(aws_sdk_dynamodb::Client::scan)
            .then_output(move || ScanOutput::builder().set_items(Some(items.clone())).build())
    }

    fn scan_error() -> Rule {
        mock!(aws_sdk_dynamodb::Client::scan).then_error(|| {
            ScanError::generic(ErrorMetadata::builder().message("scan outage").build())
        })
    }

    fn get_rule(stream: &EventStream) -> Rule {
        let item = stream_to_item(stream);
        mock!(aws_sdk_dynamodb::Client::get_item).then_output(move || {
            GetItemOutput::builder()
                .set_item(Some(item.clone()))
                .build()
        })
    }

    fn coverage_rule(consumer: &str, producer: &str, covered: bool) -> Rule {
        let consumer = consumer.to_string();
        let producer = producer.to_string();
        mock!(aws_sdk_dynamodb::Client::query)
            .match_requests({
                let consumer = consumer.clone();
                move |req| {
                    req.expression_attribute_values()
                        .and_then(|values| values.get(":pk"))
                        .and_then(|value| value.as_s().ok())
                        .map(|value| *value == format!("CONSUMER#{consumer}"))
                        .unwrap_or(false)
                }
            })
            .then_output(move || {
                let items = if covered {
                    let entitlement = Entitlement::new(
                        &consumer,
                        &producer,
                        ScopePattern::new("Order*").unwrap(),
                        Utc::now(),
                        "test",
                    )
                    .unwrap();
                    vec![entitlement_to_item(&entitlement)]
                } else {
                    vec![]
                };
                QueryOutput::builder().set_items(Some(items)).build()
            })
    }

    fn coverage_error() -> Rule {
        mock!(aws_sdk_dynamodb::Client::query).then_error(|| {
            QueryError::generic(ErrorMetadata::builder().message("read outage").build())
        })
    }

    fn update_rule(enabled: bool) -> Rule {
        mock!(aws_sdk_dynamodb::Client::update_item)
            .match_requests(move |req| {
                req.condition_expression() == Some("updatedAt = :version")
                    && req
                        .expression_attribute_values()
                        .and_then(|values| values.get(":enabled"))
                        .and_then(|value| value.as_bool().ok())
                        == Some(&enabled)
            })
            .then_output(|| UpdateItemOutput::builder().build())
    }

    fn describe_rule(state: RuleState) -> Rule {
        mock!(aws_sdk_eventbridge::Client::describe_rule)
            .then_output(move || DescribeRuleOutput::builder().state(state.clone()).build())
    }

    fn describe_error() -> Rule {
        mock!(aws_sdk_eventbridge::Client::describe_rule).then_error(|| {
            DescribeRuleError::InternalException(InternalException::builder().build())
        })
    }

    fn describe_missing() -> Rule {
        mock!(aws_sdk_eventbridge::Client::describe_rule).then_error(|| {
            DescribeRuleError::ResourceNotFoundException(
                aws_sdk_eventbridge::types::error::ResourceNotFoundException::builder().build(),
            )
        })
    }

    fn enable_rule() -> Rule {
        mock!(aws_sdk_eventbridge::Client::enable_rule)
            .then_output(|| EnableRuleOutput::builder().build())
    }

    fn enable_error() -> Rule {
        mock!(aws_sdk_eventbridge::Client::enable_rule)
            .then_error(|| EnableRuleError::InternalException(InternalException::builder().build()))
    }

    fn disable_rule() -> Rule {
        mock!(aws_sdk_eventbridge::Client::disable_rule)
            .then_output(|| DisableRuleOutput::builder().build())
    }

    fn disable_error() -> Rule {
        mock!(aws_sdk_eventbridge::Client::disable_rule).then_error(|| {
            DisableRuleError::InternalException(InternalException::builder().build())
        })
    }

    fn clients(ddb_rules: &[&Rule], eb_rules: &[&Rule]) -> Clients {
        Clients {
            ddb: mock_client!(aws_sdk_dynamodb, RuleMode::Sequential, ddb_rules),
            eb: mock_client!(aws_sdk_eventbridge, RuleMode::Sequential, eb_rules),
        }
    }

    async fn run_with_deadline(c: &Clients, seconds: i64) -> Result<Value, Error> {
        let mut context = LambdaContext::default();
        context.request_id = "request-1".to_string();
        context.deadline = (Utc::now().timestamp_millis() + seconds * 1_000) as u64;
        handle(c, LambdaEvent::new(json!({}), context)).await
    }

    async fn run(c: &Clients) -> Result<Value, Error> {
        run_with_deadline(c, 300).await
    }

    #[tokio::test(flavor = "current_thread")]
    async fn describe_rule_no_drift_makes_no_rule_call_and_logs_completed_summary() {
        set_env();
        let stored = stream(StreamStatus::Active, StreamStatus::Active, true);
        let scan = scan_rule(vec![stored.clone()]);
        let get = get_rule(&stored);
        let covered = coverage_rule("checkout", "orders", true);
        let describe = describe_rule(RuleState::Enabled);
        let c = clients(&[&scan, &get, &covered], &[&describe]);
        let logs = LogBuffer::default();
        let _lock = LOG_LOCK.lock().await;
        let _guard = tracing::subscriber::set_default(log_subscriber(&logs));

        run(&c).await.unwrap();

        assert_eq!(describe.num_calls(), 1);
        assert_summary(
            &logs,
            "completed",
            "ok",
            true,
            [
                ("scanned", 1),
                ("checked", 1),
                ("intentDisabled", 0),
                ("ruleRepairs", 0),
                ("ruleMissing", 0),
                ("failed", 0),
            ],
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn describe_rule_drift_on_user_disabled_environment_disables_and_logs_repair() {
        set_env();
        let stored = stream(StreamStatus::Active, StreamStatus::Active, false);
        let scan = scan_rule(vec![stored.clone()]);
        let first_get = get_rule(&stored);
        let first_coverage = coverage_rule("checkout", "orders", true);
        let second_get = get_rule(&stored);
        let second_coverage = coverage_rule("checkout", "orders", true);
        let describe = describe_rule(RuleState::Enabled);
        let disable = disable_rule();
        let c = clients(
            &[
                &scan,
                &first_get,
                &first_coverage,
                &second_get,
                &second_coverage,
            ],
            &[&describe, &disable],
        );
        let logs = LogBuffer::default();
        let _lock = LOG_LOCK.lock().await;
        let _guard = tracing::subscriber::set_default(log_subscriber(&logs));

        run(&c).await.unwrap();

        assert_eq!(disable.num_calls(), 1);
        let repairs: Vec<_> = log_entries(&logs)
            .into_iter()
            .filter(|entry| entry["fields"]["message"] == "coverage sweep repaired rule")
            .collect();
        assert_eq!(repairs.len(), 1);
        let fields = &repairs[0]["fields"];
        assert_eq!(fields["environment"], "prod");
        assert_eq!(fields["consumer"], "checkout");
        assert_eq!(fields["producer"], "orders");
        assert_eq!(fields["schema"], "acme-orders@OrderCreated");
        assert_eq!(fields["actual_enabled"], true);
        assert_eq!(fields["effective_enabled"], false);
        assert_eq!(fields["stored_enabled"], false);
        assert_eq!(fields["coverage"], "Covered");
        assert_summary(
            &logs,
            "completed",
            "ok",
            true,
            [
                ("scanned", 1),
                ("checked", 1),
                ("intentDisabled", 0),
                ("ruleRepairs", 1),
                ("ruleMissing", 0),
                ("failed", 0),
            ],
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn describe_rule_cloudtrail_management_events_state_counts_as_enabled() {
        set_env();
        let stored = stream(StreamStatus::Active, StreamStatus::Active, false);
        let scan = scan_rule(vec![stored.clone()]);
        let first_get = get_rule(&stored);
        let first_coverage = coverage_rule("checkout", "orders", true);
        let second_get = get_rule(&stored);
        let second_coverage = coverage_rule("checkout", "orders", true);
        let describe = describe_rule(RuleState::EnabledWithAllCloudtrailManagementEvents);
        let disable = disable_rule();
        let c = clients(
            &[
                &scan,
                &first_get,
                &first_coverage,
                &second_get,
                &second_coverage,
            ],
            &[&describe, &disable],
        );
        let logs = LogBuffer::default();
        let _lock = LOG_LOCK.lock().await;
        let _guard = tracing::subscriber::set_default(log_subscriber(&logs));

        run(&c).await.unwrap();

        assert_eq!(disable.num_calls(), 1);
        assert_summary(
            &logs,
            "completed",
            "ok",
            true,
            [
                ("scanned", 1),
                ("checked", 1),
                ("intentDisabled", 0),
                ("ruleRepairs", 1),
                ("ruleMissing", 0),
                ("failed", 0),
            ],
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn describe_rule_uncovered_failed_and_pending_streams_are_disabled() {
        for status in [StreamStatus::Failed, StreamStatus::Pending] {
            set_env();
            let stored = stream(status, StreamStatus::Active, true);
            let disabled = with_stored_enabled(&stored, false);
            let scan = scan_rule(vec![stored.clone()]);
            let first_get = get_rule(&stored);
            let first_coverage = coverage_rule("checkout", "orders", false);
            let update = update_rule(false);
            let second_get = get_rule(&disabled);
            let second_coverage = coverage_rule("checkout", "orders", false);
            let describe = describe_rule(RuleState::Enabled);
            let disable = disable_rule();
            let c = clients(
                &[
                    &scan,
                    &first_get,
                    &first_coverage,
                    &update,
                    &second_get,
                    &second_coverage,
                ],
                &[&describe, &disable],
            );
            let logs = LogBuffer::default();
            let _lock = LOG_LOCK.lock().await;
            let _guard = tracing::subscriber::set_default(log_subscriber(&logs));

            run(&c).await.unwrap();

            assert_eq!(update.num_calls(), 1);
            assert_eq!(disable.num_calls(), 1);
            assert_summary(
                &logs,
                "completed",
                "ok",
                true,
                [
                    ("scanned", 1),
                    ("checked", 1),
                    ("intentDisabled", 1),
                    ("ruleRepairs", 1),
                    ("ruleMissing", 0),
                    ("failed", 0),
                ],
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn describe_rule_never_enables_rule_on_non_active_stream() {
        set_env();
        let stored = stream(StreamStatus::Failed, StreamStatus::Active, true);
        let scan = scan_rule(vec![stored.clone()]);
        let get = get_rule(&stored);
        let covered = coverage_rule("checkout", "orders", true);
        let describe = describe_rule(RuleState::Disabled);
        let c = clients(&[&scan, &get, &covered], &[&describe]);
        let logs = LogBuffer::default();
        let _lock = LOG_LOCK.lock().await;
        let _guard = tracing::subscriber::set_default(log_subscriber(&logs));

        run(&c).await.unwrap();

        assert_eq!(describe.num_calls(), 1);
        assert_summary(
            &logs,
            "completed",
            "ok",
            true,
            [
                ("scanned", 1),
                ("checked", 1),
                ("intentDisabled", 0),
                ("ruleRepairs", 0),
                ("ruleMissing", 0),
                ("failed", 0),
            ],
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn describe_rule_failed_environment_is_never_enabled() {
        set_env();
        let stored = stream(StreamStatus::Active, StreamStatus::Failed, true);
        let scan = scan_rule(vec![stored.clone()]);
        let get = get_rule(&stored);
        let covered = coverage_rule("checkout", "orders", true);
        let describe = describe_rule(RuleState::Disabled);
        let c = clients(&[&scan, &get, &covered], &[&describe]);
        let logs = LogBuffer::default();
        let _lock = LOG_LOCK.lock().await;
        let _guard = tracing::subscriber::set_default(log_subscriber(&logs));

        run(&c).await.unwrap();

        assert_eq!(describe.num_calls(), 1);
        assert_summary(
            &logs,
            "completed",
            "ok",
            true,
            [
                ("scanned", 1),
                ("checked", 1),
                ("intentDisabled", 0),
                ("ruleRepairs", 0),
                ("ruleMissing", 0),
                ("failed", 0),
            ],
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn describe_rule_covered_active_stored_enabled_is_reenabled_with_fresh_coverage() {
        set_env();
        let stored = stream(StreamStatus::Active, StreamStatus::Active, true);
        let scan = scan_rule(vec![stored.clone()]);
        let first_get = get_rule(&stored);
        let initial_coverage = coverage_rule("checkout", "orders", true);
        let pre_enable_coverage = coverage_rule("checkout", "orders", true);
        let second_get = get_rule(&stored);
        let post_enable_coverage = coverage_rule("checkout", "orders", true);
        let describe = describe_rule(RuleState::Disabled);
        let enable = enable_rule();
        let c = clients(
            &[
                &scan,
                &first_get,
                &initial_coverage,
                &pre_enable_coverage,
                &second_get,
                &post_enable_coverage,
            ],
            &[&describe, &enable],
        );
        let logs = LogBuffer::default();
        let _lock = LOG_LOCK.lock().await;
        let _guard = tracing::subscriber::set_default(log_subscriber(&logs));

        run(&c).await.unwrap();

        assert_eq!(enable.num_calls(), 1);
        assert_eq!(initial_coverage.num_calls(), 1);
        assert_eq!(pre_enable_coverage.num_calls(), 1);
        assert_eq!(post_enable_coverage.num_calls(), 1);
        assert_summary(
            &logs,
            "completed",
            "ok",
            true,
            [
                ("scanned", 1),
                ("checked", 1),
                ("intentDisabled", 0),
                ("ruleRepairs", 1),
                ("ruleMissing", 0),
                ("failed", 0),
            ],
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn describe_rule_disabled_intent_commits_use_fresh_coverage_per_candidate() {
        set_env();
        let first = stream_for(
            "checkout",
            "orders",
            "OrderCreated",
            StreamStatus::Active,
            StreamStatus::Active,
            true,
        );
        let second = stream_for(
            "checkout",
            "orders",
            "OrderRefunded",
            StreamStatus::Active,
            StreamStatus::Active,
            true,
        );
        let scan = scan_rule(vec![first.clone(), second.clone()]);
        let first_get = get_rule(&first);
        let first_coverage = coverage_rule("checkout", "orders", false);
        let first_update = update_rule(false);
        let second_get = get_rule(&second);
        let second_coverage = coverage_rule("checkout", "orders", false);
        let second_update = update_rule(false);
        let first_describe = describe_rule(RuleState::Disabled);
        let second_describe = describe_rule(RuleState::Disabled);
        let c = clients(
            &[
                &scan,
                &first_get,
                &first_coverage,
                &first_update,
                &second_get,
                &second_coverage,
                &second_update,
            ],
            &[&first_describe, &second_describe],
        );
        let logs = LogBuffer::default();
        let _lock = LOG_LOCK.lock().await;
        let _guard = tracing::subscriber::set_default(log_subscriber(&logs));

        run(&c).await.unwrap();

        assert_eq!(first_coverage.num_calls(), 1);
        assert_eq!(second_coverage.num_calls(), 1);
        assert_eq!(first_update.num_calls(), 1);
        assert_eq!(second_update.num_calls(), 1);
        assert_summary(
            &logs,
            "completed",
            "ok",
            true,
            [
                ("scanned", 2),
                ("checked", 2),
                ("intentDisabled", 2),
                ("ruleRepairs", 0),
                ("ruleMissing", 0),
                ("failed", 0),
            ],
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn describe_rule_read_failure_after_enable_disables_then_aborts() {
        set_env();
        let stored = stream(StreamStatus::Active, StreamStatus::Active, true);
        let scan = scan_rule(vec![stored.clone()]);
        let first_get = get_rule(&stored);
        let initial_coverage = coverage_rule("checkout", "orders", true);
        let pre_enable_coverage = coverage_rule("checkout", "orders", true);
        let second_get = get_rule(&stored);
        let failed_coverage = coverage_error();
        let describe = describe_rule(RuleState::Disabled);
        let enable = enable_rule();
        let disable = disable_rule();
        let c = clients(
            &[
                &scan,
                &first_get,
                &initial_coverage,
                &pre_enable_coverage,
                &second_get,
                &failed_coverage,
            ],
            &[&describe, &enable, &disable],
        );
        let logs = LogBuffer::default();
        let _lock = LOG_LOCK.lock().await;
        let _guard = tracing::subscriber::set_default(log_subscriber(&logs));

        let result = run(&c).await;

        assert!(result.is_err());
        assert_eq!(enable.num_calls(), 1);
        assert_eq!(
            disable.num_calls(),
            1,
            "fail-closed disable follows the read failure"
        );
        assert_summary(
            &logs,
            "entitlement_read_failed",
            "error",
            false,
            [
                ("scanned", 1),
                ("checked", 1),
                ("intentDisabled", 0),
                ("ruleRepairs", 0),
                ("ruleMissing", 0),
                ("failed", 0),
            ],
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn initial_entitlement_read_failure_aborts_without_commit_or_rule_call() {
        set_env();
        let stored = stream(StreamStatus::Active, StreamStatus::Active, true);
        let scan = scan_rule(vec![stored.clone()]);
        let get = get_rule(&stored);
        let failed_coverage = coverage_error();
        let update = update_rule(false);
        let describe = describe_rule(RuleState::Enabled);
        let enable = enable_rule();
        let disable = disable_rule();
        let c = clients(
            &[&scan, &get, &failed_coverage, &update],
            &[&describe, &enable, &disable],
        );
        let logs = LogBuffer::default();
        let _lock = LOG_LOCK.lock().await;
        let _guard = tracing::subscriber::set_default(log_subscriber(&logs));

        let result = run(&c).await;

        assert!(result.is_err());
        assert_eq!(
            update.num_calls(),
            0,
            "a read outage never commits disabled intent"
        );
        assert_eq!(
            describe.num_calls() + enable.num_calls() + disable.num_calls(),
            0,
            "a read outage never touches the rule"
        );
        assert_summary(
            &logs,
            "entitlement_read_failed",
            "error",
            false,
            [
                ("scanned", 1),
                ("checked", 1),
                ("intentDisabled", 0),
                ("ruleRepairs", 0),
                ("ruleMissing", 0),
                ("failed", 0),
            ],
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn describe_rule_failure_fails_candidate_and_scan_continues() {
        set_env();
        let first = stream(StreamStatus::Active, StreamStatus::Active, true);
        let second = stream_for(
            "checkout",
            "orders",
            "OrderRefunded",
            StreamStatus::Active,
            StreamStatus::Active,
            true,
        );
        let scan = scan_rule(vec![first.clone(), second.clone()]);
        let first_get = get_rule(&first);
        let first_coverage = coverage_rule("checkout", "orders", true);
        let second_get = get_rule(&second);
        let second_coverage = coverage_rule("checkout", "orders", true);
        let failed_describe = describe_error();
        let successful_describe = describe_rule(RuleState::Enabled);
        let c = clients(
            &[
                &scan,
                &first_get,
                &first_coverage,
                &second_get,
                &second_coverage,
            ],
            &[&failed_describe, &successful_describe],
        );
        let logs = LogBuffer::default();
        let _lock = LOG_LOCK.lock().await;
        let _guard = tracing::subscriber::set_default(log_subscriber(&logs));

        let result = run(&c).await;

        assert!(result.is_err());
        assert_eq!(successful_describe.num_calls(), 1);
        assert_summary(
            &logs,
            "candidate_failures",
            "error",
            true,
            [
                ("scanned", 2),
                ("checked", 2),
                ("intentDisabled", 0),
                ("ruleRepairs", 0),
                ("ruleMissing", 0),
                ("failed", 1),
            ],
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn describe_rule_non_read_failure_continues_scan_and_fails_run() {
        set_env();
        let first = stream(StreamStatus::Active, StreamStatus::Active, true);
        let second = stream_for(
            "checkout",
            "orders",
            "OrderRefunded",
            StreamStatus::Active,
            StreamStatus::Active,
            true,
        );
        let scan = scan_rule(vec![first.clone(), second.clone()]);
        let first_get = get_rule(&first);
        let first_coverage = coverage_rule("checkout", "orders", true);
        let pre_enable_coverage = coverage_rule("checkout", "orders", true);
        let second_get = get_rule(&second);
        let second_coverage = coverage_rule("checkout", "orders", true);
        let first_describe = describe_rule(RuleState::Disabled);
        let failed_enable = enable_error();
        let fail_closed = disable_rule();
        let second_describe = describe_rule(RuleState::Enabled);
        let c = clients(
            &[
                &scan,
                &first_get,
                &first_coverage,
                &pre_enable_coverage,
                &second_get,
                &second_coverage,
            ],
            &[
                &first_describe,
                &failed_enable,
                &fail_closed,
                &second_describe,
            ],
        );
        let logs = LogBuffer::default();
        let _lock = LOG_LOCK.lock().await;
        let _guard = tracing::subscriber::set_default(log_subscriber(&logs));

        let result = run(&c).await;

        assert!(result.is_err());
        assert_eq!(fail_closed.num_calls(), 1);
        assert_eq!(second_describe.num_calls(), 1);
        assert_summary(
            &logs,
            "candidate_failures",
            "error",
            true,
            [
                ("scanned", 2),
                ("checked", 2),
                ("intentDisabled", 0),
                ("ruleRepairs", 0),
                ("ruleMissing", 0),
                ("failed", 1),
            ],
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn describe_rule_fail_closed_incomplete_aborts_with_its_own_mapping() {
        set_env();
        let stored = stream(StreamStatus::Active, StreamStatus::Active, true);
        let scan = scan_rule(vec![stored.clone()]);
        let first_get = get_rule(&stored);
        let initial_coverage = coverage_rule("checkout", "orders", true);
        let pre_enable_coverage = coverage_rule("checkout", "orders", true);
        let second_get = get_rule(&stored);
        let failed_coverage = coverage_error();
        let describe = describe_rule(RuleState::Disabled);
        let enable = enable_rule();
        let failed_disable = disable_error();
        let c = clients(
            &[
                &scan,
                &first_get,
                &initial_coverage,
                &pre_enable_coverage,
                &second_get,
                &failed_coverage,
            ],
            &[&describe, &enable, &failed_disable],
        );
        let logs = LogBuffer::default();
        let _lock = LOG_LOCK.lock().await;
        let _guard = tracing::subscriber::set_default(log_subscriber(&logs));

        let result = run(&c).await;

        assert!(result.is_err());
        assert_eq!(failed_disable.num_calls(), 1);
        assert_summary(
            &logs,
            "fail_closed_incomplete",
            "error",
            false,
            [
                ("scanned", 1),
                ("checked", 1),
                ("intentDisabled", 0),
                ("ruleRepairs", 0),
                ("ruleMissing", 0),
                ("failed", 0),
            ],
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn describe_rule_deadline_aborts_with_incomplete_scan_summary() {
        set_env();
        let stored = stream(StreamStatus::Active, StreamStatus::Active, true);
        let scan = scan_rule(vec![stored.clone()]);
        let get = get_rule(&stored);
        let covered = coverage_rule("checkout", "orders", true);
        let c = clients(&[&scan, &get, &covered], &[]);
        let logs = LogBuffer::default();
        let _lock = LOG_LOCK.lock().await;
        let _guard = tracing::subscriber::set_default(log_subscriber(&logs));

        let result = run_with_deadline(&c, 15).await;

        assert!(result.is_err());
        assert_summary(
            &logs,
            "deadline",
            "error",
            false,
            [
                ("scanned", 1),
                ("checked", 1),
                ("intentDisabled", 0),
                ("ruleRepairs", 0),
                ("ruleMissing", 0),
                ("failed", 0),
            ],
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn describe_rule_scan_failure_logs_scan_failed_summary() {
        set_env();
        let failed_scan = scan_error();
        let c = clients(&[&failed_scan], &[]);
        let logs = LogBuffer::default();
        let _lock = LOG_LOCK.lock().await;
        let _guard = tracing::subscriber::set_default(log_subscriber(&logs));

        let result = run(&c).await;

        assert!(result.is_err());
        assert_summary(
            &logs,
            "scan_failed",
            "error",
            false,
            [
                ("scanned", 0),
                ("checked", 0),
                ("intentDisabled", 0),
                ("ruleRepairs", 0),
                ("ruleMissing", 0),
                ("failed", 0),
            ],
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn describe_rule_drift_is_logged_only_when_intent_disabled_count_is_positive() {
        set_env();
        let uncovered = stream(StreamStatus::Active, StreamStatus::Active, true);
        let covered = stream_for(
            "checkout",
            "orders",
            "OrderRefunded",
            StreamStatus::Active,
            StreamStatus::Active,
            true,
        );
        let scan = scan_rule(vec![uncovered.clone(), covered.clone()]);
        let first_get = get_rule(&uncovered);
        let no_coverage = coverage_rule("checkout", "orders", false);
        let update = update_rule(false);
        let second_get = get_rule(&covered);
        let has_coverage = coverage_rule("checkout", "orders", true);
        let first_describe = describe_rule(RuleState::Disabled);
        let second_describe = describe_rule(RuleState::Enabled);
        let c = clients(
            &[
                &scan,
                &first_get,
                &no_coverage,
                &update,
                &second_get,
                &has_coverage,
            ],
            &[&first_describe, &second_describe],
        );
        let logs = LogBuffer::default();
        let _lock = LOG_LOCK.lock().await;
        let _guard = tracing::subscriber::set_default(log_subscriber(&logs));

        run(&c).await.unwrap();

        let drift: Vec<_> = log_entries(&logs)
            .into_iter()
            .filter(|entry| {
                entry["fields"]["message"] == "sweep disabled uncovered subscription environments"
            })
            .collect();
        assert_eq!(drift.len(), 1);
        assert_eq!(drift[0]["fields"]["disabled"], 1);
        assert_eq!(drift[0]["fields"]["schema"], "acme-orders@OrderCreated");
        assert_summary(
            &logs,
            "completed",
            "ok",
            true,
            [
                ("scanned", 2),
                ("checked", 2),
                ("intentDisabled", 1),
                ("ruleRepairs", 0),
                ("ruleMissing", 0),
                ("failed", 0),
            ],
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn describe_rule_self_removed_and_ruleless_streams_are_not_candidates() {
        set_env();
        let self_subscription = stream_for(
            "orders",
            "orders",
            "OrderCreated",
            StreamStatus::Active,
            StreamStatus::Active,
            true,
        );
        let removed = stream(StreamStatus::Removed, StreamStatus::Active, true);
        let ruleless = stream_for(
            "checkout",
            "orders",
            "OrderRefunded",
            StreamStatus::Active,
            StreamStatus::Pending,
            true,
        );
        let scan = scan_rule(vec![self_subscription, removed, ruleless]);
        let c = clients(&[&scan], &[]);
        let logs = LogBuffer::default();
        let _lock = LOG_LOCK.lock().await;
        let _guard = tracing::subscriber::set_default(log_subscriber(&logs));

        run(&c).await.unwrap();

        assert_summary(
            &logs,
            "completed",
            "ok",
            true,
            [
                ("scanned", 3),
                ("checked", 0),
                ("intentDisabled", 0),
                ("ruleRepairs", 0),
                ("ruleMissing", 0),
                ("failed", 0),
            ],
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn describe_rule_repair_without_intent_disable_emits_no_drift_line() {
        set_env();
        let stored = stream(StreamStatus::Active, StreamStatus::Active, false);
        let scan = scan_rule(vec![stored.clone()]);
        let first_get = get_rule(&stored);
        let first_coverage = coverage_rule("checkout", "orders", true);
        let second_get = get_rule(&stored);
        let second_coverage = coverage_rule("checkout", "orders", true);
        let describe = describe_rule(RuleState::Enabled);
        let disable = disable_rule();
        let c = clients(
            &[
                &scan,
                &first_get,
                &first_coverage,
                &second_get,
                &second_coverage,
            ],
            &[&describe, &disable],
        );
        let logs = LogBuffer::default();
        let _lock = LOG_LOCK.lock().await;
        let _guard = tracing::subscriber::set_default(log_subscriber(&logs));

        run(&c).await.unwrap();

        assert_eq!(disable.num_calls(), 1);
        assert_eq!(
            log_entries(&logs)
                .into_iter()
                .filter(|entry| {
                    entry["fields"]["message"]
                        == "sweep disabled uncovered subscription environments"
                })
                .count(),
            0,
            "a rule repair without a disabled-intent commit is not drift"
        );
        assert_summary(
            &logs,
            "completed",
            "ok",
            true,
            [
                ("scanned", 1),
                ("checked", 1),
                ("intentDisabled", 0),
                ("ruleRepairs", 1),
                ("ruleMissing", 0),
                ("failed", 0),
            ],
        );
    }
    #[tokio::test(flavor = "current_thread")]
    async fn describe_rule_missing_disabled_rule_counts_rule_missing() {
        set_env();
        let stored = stream(StreamStatus::Active, StreamStatus::Active, false);
        let scan = scan_rule(vec![stored.clone()]);
        let get = get_rule(&stored);
        let covered = coverage_rule("checkout", "orders", true);
        let missing = describe_missing();
        let c = clients(&[&scan, &get, &covered], &[&missing]);
        let logs = LogBuffer::default();
        let _lock = LOG_LOCK.lock().await;
        let _guard = tracing::subscriber::set_default(log_subscriber(&logs));

        run(&c).await.unwrap();

        assert_summary(
            &logs,
            "completed",
            "ok",
            true,
            [
                ("scanned", 1),
                ("checked", 1),
                ("intentDisabled", 0),
                ("ruleRepairs", 0),
                ("ruleMissing", 1),
                ("failed", 0),
            ],
        );
    }
}
