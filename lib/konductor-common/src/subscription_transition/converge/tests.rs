use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use aws_sdk_eventbridge::operation::describe_rule::DescribeRuleOutput;
use aws_sdk_eventbridge::operation::disable_rule::DisableRuleError;
use aws_sdk_eventbridge::operation::enable_rule::EnableRuleError;
use aws_sdk_eventbridge::types::error::InternalException;
use aws_sdk_eventbridge::types::RuleState;
use aws_smithy_mocks::{mock, mock_client, Rule, RuleMode};
use chrono::Utc;

use crate::error::ControlPlaneError;
use crate::streams::{EnvStream, EventStream, StreamStatus};
use crate::streams_db::stream_to_item;
use crate::subscription_transition::{
    reconcile_revocation, reconcile_revocation_with_coverage, reconcile_sweep, reconcile_update,
    CommandTime, RematerializeRequest, Rematerializer, RetryableFailure, StateCommandTime,
    SweepFailure, TransitionContext, TransitionOutcome,
};

use super::Producer;
use crate::subscription_transition::test_support::DynamoFixture;
use crate::subscription_transition::MaterializeStatus;

static LOG_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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

#[tokio::test(flavor = "current_thread")]
async fn awaiting_environment_records_flag_and_whole_map_fence_without_rule_call() {
    let stream = stream(StreamStatus::AwaitingPromotion, false);
    let mut fixture = DynamoFixture::new(&stream);
    let _get = fixture.get_stream(&stream);
    let _uncovered = fixture.coverage(false);
    let _update = fixture.commit();
    let ddb = fixture.client();
    let eventbridge = mock_client!(aws_sdk_eventbridge, &[]);
    let buffer = LogBuffer::default();
    let _log_lock = LOG_LOCK.lock().await;
    let _guard = tracing::subscriber::set_default(log_subscriber(&buffer));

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
    assert_eq!(_update.num_calls(), 1);
    let _update = fixture.update_body(0);
    let expression = _update["UpdateExpression"].as_str().unwrap();
    assert!(expression.contains("stateCommandAt = :map"));
    assert!(expression.contains("environments.#env.enabled = :enabled"));
    let condition = _update["ConditionExpression"].as_str().unwrap();
    assert!(condition.contains("updatedAt = :version"));
    assert!(condition.contains("attribute_not_exists(stateCommandAt)"));
    assert!(logged_outcomes(&buffer).contains(&"recorded".to_string()));
}

#[tokio::test(flavor = "current_thread")]
async fn not_entitled_commit_logs_named_outcome() {
    let stream = stream(StreamStatus::AwaitingPromotion, false);
    let mut fixture = DynamoFixture::new(&stream);
    let _get = fixture.get_stream(&stream);
    let _uncovered = fixture.coverage(false);
    let ddb = fixture.client();
    let eventbridge = mock_client!(aws_sdk_eventbridge, &[]);
    let buffer = LogBuffer::default();
    let _log_lock = LOG_LOCK.lock().await;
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
    let mut fixture = DynamoFixture::new(&stream);
    let _first_get = fixture.get_stream_with_command_at(&stream, 200);
    let _first_coverage = fixture.coverage(true);
    let enable_rule = enable();
    let _second_get = fixture.get_stream(&stream);
    let _second_coverage = fixture.coverage(true);
    let ddb = fixture.client();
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
    let mut fixture = DynamoFixture::new(&stream);
    let _first_get = fixture.get_stream_with_command_at(&stream, 100);
    let _first_coverage = fixture.coverage(true);
    let enable_rule = enable();
    let _second_get = fixture.get_stream(&stream);
    let _second_coverage = fixture.coverage(true);
    let ddb = fixture.client();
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
    let mut fixture = DynamoFixture::new(&stream);
    let _first_get = fixture.get_stream(&stream);
    let _first_coverage = fixture.coverage(true);
    let _first_update = fixture.conflict();
    let _second_get = fixture.get_stream(&stream);
    let _second_coverage = fixture.coverage(true);
    let second_update = fixture.commit();
    let disable_rule = disable();
    let _third_get = fixture.get_stream(&stream);
    let _third_coverage = fixture.coverage(true);
    let ddb = fixture.client();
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
    assert_eq!(second_update.num_calls(), 2);
    assert_eq!(disable_rule.num_calls(), 1);
}

#[tokio::test]
async fn post_call_disagreement_converges_to_newer_stored_state() {
    let enabled = stream(StreamStatus::Active, true);
    let mut fixture = DynamoFixture::new(&enabled);
    let mut disabled = enabled.clone();
    disabled.environments.get_mut("dev").unwrap().enabled = false;
    let _first_get = fixture.get_stream(&enabled);
    let _first_coverage = fixture.coverage(true);
    let _update = fixture.commit();
    let enable_rule = enable();
    fixture.external_write_before_read(2, &disabled);
    let _second_get = fixture.get_stream(&disabled);
    let _second_coverage = fixture.coverage(true);
    let disable_rule = disable();
    let _third_get = fixture.get_stream(&disabled);
    let _third_coverage = fixture.coverage(true);
    let ddb = fixture.client();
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
    assert_eq!(_update.num_calls(), 1);
    assert_eq!(disable_rule.num_calls(), 1);
}

#[tokio::test]
async fn failed_enable_is_treated_as_applied_and_disabled_fail_closed() {
    let stream = stream(StreamStatus::Active, false);
    let mut fixture = DynamoFixture::new(&stream);
    let _get = fixture.get_stream(&stream);
    let _covered = fixture.coverage(true);
    let _update = fixture.commit();
    let enable_rule = mock!(aws_sdk_eventbridge::Client::enable_rule)
        .then_error(|| EnableRuleError::InternalException(InternalException::builder().build()));
    let disable_rule = disable();
    let ddb = fixture.client();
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
    let mut fixture = DynamoFixture::new(&stream);
    let _get = fixture.get_stream(&stream);
    let _covered = fixture.coverage(true);
    let _update = fixture.commit();
    let enable_rule = mock!(aws_sdk_eventbridge::Client::enable_rule)
        .then_error(|| EnableRuleError::InternalException(InternalException::builder().build()));
    let disable_rule = mock!(aws_sdk_eventbridge::Client::disable_rule)
        .then_error(|| DisableRuleError::InternalException(InternalException::builder().build()));
    let ddb = fixture.client();
    let eventbridge = mock_client!(
        aws_sdk_eventbridge,
        RuleMode::Sequential,
        &[&enable_rule, &disable_rule]
    );
    let buffer = LogBuffer::default();
    let _log_lock = LOG_LOCK.lock().await;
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
    assert!(logged_outcomes(&buffer).contains(&"fail_closed_disable_failed".to_string()));
}

#[tokio::test]
async fn read_failure_after_enable_disables_without_another_commit() {
    let stream = stream(StreamStatus::Active, true);
    let mut fixture = DynamoFixture::new(&stream);
    let _first_get = fixture.get_stream(&stream);
    let _covered = fixture.coverage(true);
    let _update = fixture.commit();
    let enable_rule = enable();
    let _failed_read = fixture.get_error_on_read(2);
    let disable_rule = disable();
    let ddb = fixture.client();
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
    assert_eq!(_update.num_calls(), 1);
    assert_eq!(disable_rule.num_calls(), 1);
}

#[tokio::test]
async fn malformed_stored_fence_is_never_treated_as_absent() {
    let stream = stream(StreamStatus::Active, false);
    let mut fixture = DynamoFixture::new(&stream);
    let mut item = stream_to_item(&stream);
    item.insert(
        "stateCommandAt".to_string(),
        aws_sdk_dynamodb::types::AttributeValue::M(HashMap::from([(
            "dev".to_string(),
            aws_sdk_dynamodb::types::AttributeValue::S("bad".to_string()),
        )])),
    );
    let _get = fixture.get_item(item);
    let ddb = fixture.client();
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
    let mut fixture = DynamoFixture::new(&stream);
    let mut item = stream_to_item(&stream);
    item.insert(
        "stateCommandAt".to_string(),
        aws_sdk_dynamodb::types::AttributeValue::M(HashMap::from([(
            "dev".to_string(),
            aws_sdk_dynamodb::types::AttributeValue::N("1700000001000.5".to_string()),
        )])),
    );
    let _get = fixture.get_item(item);
    let ddb = fixture.client();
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
    let mut fixture = DynamoFixture::new(&stream);
    let _get = fixture.get_stream(&stream);
    let _covered = fixture.coverage(true);
    let _update = fixture.commit();
    let ddb = fixture.client();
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
    let mut fixture = DynamoFixture::new(&stream);
    let _first_get = fixture.get_stream(&stream);
    let _first_coverage = fixture.coverage(true);
    let _update = fixture.commit();
    let enable_rule = enable();
    let _second_get = fixture.get_stream(&stream);
    let _second_coverage = fixture.coverage(false);
    let disable_rule = disable();
    let ddb = fixture.client();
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
    let mut fixture = DynamoFixture::new(&enabled);
    let mut disabled = enabled.clone();
    disabled.environments.get_mut("dev").unwrap().enabled = false;
    let _first_get = fixture.get_stream(&enabled);
    let _first_coverage = fixture.coverage(true);
    let _update = fixture.commit();
    let enable_rule = enable();
    fixture.external_write_before_read(2, &disabled);
    let _second_get = fixture.get_stream(&disabled);
    let _second_coverage = fixture.coverage(true);
    let disable_rule = disable();
    let ddb = fixture.client();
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
    assert_eq!(_first_get.num_calls(), 2);
    assert_eq!(disable_rule.num_calls(), 1);
}

#[tokio::test]
async fn missing_environment_is_a_read_error_not_a_deadline() {
    let stream = stream(StreamStatus::Active, false);
    let mut fixture = DynamoFixture::new(&stream);
    let mut item = stream_to_item(&stream);
    item.insert(
        "environments".to_string(),
        aws_sdk_dynamodb::types::AttributeValue::M(HashMap::new()),
    );
    let _get = fixture.get_item(item);
    let _covered = fixture.coverage(true);
    let ddb = fixture.client();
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
        Err(RetryableFailure(ControlPlaneError::StreamReadFailed { .. }))
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn missing_rule_on_disable_is_converged() {
    let stream = stream(StreamStatus::Active, false);
    let mut fixture = DynamoFixture::new(&stream);
    let _get = fixture.get_stream(&stream);
    let _covered = fixture.coverage(true);
    let _update = fixture.commit();
    let disable_rule = mock!(aws_sdk_eventbridge::Client::disable_rule).then_error(|| {
        DisableRuleError::ResourceNotFoundException(
            aws_sdk_eventbridge::types::error::ResourceNotFoundException::builder().build(),
        )
    });
    let ddb = fixture.client();
    let eventbridge = mock_client!(aws_sdk_eventbridge, &[&disable_rule]);
    let buffer = LogBuffer::default();
    let _log_lock = LOG_LOCK.lock().await;
    let _guard = tracing::subscriber::set_default(log_subscriber(&buffer));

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
    assert!(logged_outcomes(&buffer).contains(&"rule_missing".to_string()));
}

#[tokio::test(flavor = "current_thread")]
async fn revocation_coverage_failure_disables_without_committing() {
    let stream = stream(StreamStatus::Active, true);
    let mut fixture = DynamoFixture::new(&stream);
    let _get = fixture.get_stream(&stream);
    let _read_error = fixture.coverage_error();
    let disable_rule = disable();
    let ddb = fixture.client();
    let eventbridge = mock_client!(aws_sdk_eventbridge, &[&disable_rule]);
    let buffer = LogBuffer::default();
    let _log_lock = LOG_LOCK.lock().await;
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
async fn revocation_coverage_failure_skips_disable_below_four_seconds() {
    let stream = stream(StreamStatus::Active, true);
    let mut fixture = DynamoFixture::new(&stream);
    let _get = fixture.get_stream(&stream);
    let _read_error = fixture.coverage_error();
    let ddb = fixture.client();
    let eventbridge = mock_client!(aws_sdk_eventbridge, &[]);

    let result = reconcile_revocation(&context(&ddb, &eventbridge, &stream), &|| {
        Duration::from_secs(3)
    })
    .await;

    assert!(matches!(
        result,
        Err(RetryableFailure(
            ControlPlaneError::EntitlementReadFailed { .. }
        ))
    ));
}

#[tokio::test]
async fn revocation_never_enables_an_environment_on_a_failed_stream() {
    let mut stream = stream(StreamStatus::Active, true);
    stream.status = StreamStatus::Failed;
    let mut fixture = DynamoFixture::new(&stream);
    let _first_get = fixture.get_stream(&stream);
    let _first_coverage = fixture.coverage(true);
    let disable_rule = disable();
    let _second_get = fixture.get_stream(&stream);
    let _second_coverage = fixture.coverage(true);
    let ddb = fixture.client();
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
async fn sweep_deadline_exceeded_aborts_the_run() {
    let stream = stream(StreamStatus::Active, false);
    let mut fixture = DynamoFixture::new(&stream);
    let _get = fixture.get_stream(&stream);
    let _covered = fixture.coverage(true);
    let ddb = fixture.client();
    let eventbridge = mock_client!(aws_sdk_eventbridge, &[]);

    let result = reconcile_sweep(&context(&ddb, &eventbridge, &stream), &|| {
        Duration::from_secs(15)
    })
    .await;

    assert!(matches!(
        result,
        Err(SweepFailure::AbortRun(
            ControlPlaneError::DeadlineExceeded { .. }
        ))
    ));
}

#[tokio::test]
async fn sweep_with_no_drift_describes_without_calling_a_rule_mutator() {
    let stream = stream(StreamStatus::Active, true);
    let mut fixture = DynamoFixture::new(&stream);
    let _get = fixture.get_stream(&stream);
    let _covered = fixture.coverage(true);
    let describe = mock!(aws_sdk_eventbridge::Client::describe_rule).then_output(|| {
        DescribeRuleOutput::builder()
            .state(RuleState::Enabled)
            .build()
    });
    let ddb = fixture.client();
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
    let mut fixture = DynamoFixture::new(&stream);
    let _get = fixture.get_stream(&stream);
    let _covered = fixture.coverage(true);
    let describe = mock!(aws_sdk_eventbridge::Client::describe_rule).then_error(|| {
        aws_sdk_eventbridge::operation::describe_rule::DescribeRuleError::ResourceNotFoundException(
            aws_sdk_eventbridge::types::error::ResourceNotFoundException::builder().build(),
        )
    });
    let ddb = fixture.client();
    let eventbridge = mock_client!(aws_sdk_eventbridge, &[&describe]);
    let buffer = LogBuffer::default();
    let _log_lock = LOG_LOCK.lock().await;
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
    let mut fixture = DynamoFixture::new(&enabled);
    let mut disabled = enabled.clone();
    disabled.environments.get_mut("dev").unwrap().enabled = false;
    let _first_get = fixture.get_stream(&enabled);
    let _first_coverage = fixture.coverage(true);
    let describe_disabled = mock!(aws_sdk_eventbridge::Client::describe_rule).then_output(|| {
        DescribeRuleOutput::builder()
            .state(RuleState::Disabled)
            .build()
    });
    let _fresh_coverage = fixture.coverage(true);
    let enable_rule = enable();
    fixture.external_write_before_read(2, &disabled);
    let _second_get = fixture.get_stream(&disabled);
    let _second_coverage = fixture.coverage(true);
    let describe_error = mock!(aws_sdk_eventbridge::Client::describe_rule).then_error(|| {
        aws_sdk_eventbridge::operation::describe_rule::DescribeRuleError::InternalException(
            InternalException::builder().build(),
        )
    });
    let disable_rule = disable();
    let ddb = fixture.client();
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
    let mut fixture = DynamoFixture::new(&stream);
    let mut rules = vec![fixture.get_stream(&stream), fixture.coverage(true)];
    for attempt in 0..8 {
        if attempt > 0 {
            rules.push(fixture.get_stream(&stream));
            rules.push(fixture.coverage(true));
        }
        rules.push(fixture.conflict());
    }
    let ddb = fixture.client();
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
    assert_eq!(rules[0].num_calls(), 8);
    assert_eq!(rules[1].num_calls(), 8);
    assert_eq!(rules[2].num_calls(), 8);
}

#[tokio::test]
async fn equal_time_with_a_different_value_is_superseded() {
    let stream = stream(StreamStatus::Active, true);
    let mut fixture = DynamoFixture::new(&stream);
    let _first_get = fixture.get_stream_with_command_at(&stream, 100);
    let _first_coverage = fixture.coverage(true);
    let enable_rule = enable();
    let _second_get = fixture.get_stream(&stream);
    let _second_coverage = fixture.coverage(true);
    let ddb = fixture.client();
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
    let mut fixture = DynamoFixture::new(&stream);
    let _get = fixture.get_stream(&stream);
    let _covered = fixture.coverage(true);
    let _update = fixture.commit();
    let ddb = fixture.client();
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
    assert_eq!(_update.num_calls(), 1);
    let _update = fixture.update_body(0);
    assert_eq!(
        _update["UpdateExpression"],
        "SET environments.#env.enabled = :enabled, updatedAt = :now"
    );
    assert!(_update["ConditionExpression"]
        .as_str()
        .unwrap()
        .contains("attribute_not_exists(stateCommandAt.#env)"));
    assert!(_update["ExpressionAttributeValues"].get(":map").is_none());
}

#[tokio::test]
async fn legacy_command_is_superseded_by_any_stored_fence() {
    let stream = stream(StreamStatus::Active, true);
    let mut fixture = DynamoFixture::new(&stream);
    let _first_get = fixture.get_stream_with_command_at(&stream, 1);
    let _first_coverage = fixture.coverage(true);
    let enable_rule = enable();
    let _second_get = fixture.get_stream(&stream);
    let _second_coverage = fixture.coverage(true);
    let ddb = fixture.client();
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
    let mut fixture = DynamoFixture::new(&stream);
    let _first_get = fixture.get_stream(&stream);
    let _first_coverage = fixture.coverage(true);
    let disable_rule = disable();
    let _second_get = fixture.get_stream(&stream);
    let _second_coverage = fixture.coverage(true);
    let ddb = fixture.client();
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
    let mut fixture = DynamoFixture::new(&enabled);
    let mut disabled = enabled.clone();
    disabled.environments.get_mut("dev").unwrap().enabled = false;
    let _first_get = fixture.get_stream(&enabled);
    let _update = fixture.commit();
    let disable_rule = disable();
    fixture.external_write_before_read(2, &disabled);
    let _second_get = fixture.get_stream(&disabled);
    let _fresh_coverage = fixture.coverage(false);
    let ddb = fixture.client();
    let eventbridge = mock_client!(aws_sdk_eventbridge, &[&disable_rule]);

    let outcome = reconcile_revocation_with_coverage(
        &context(&ddb, &eventbridge, &enabled),
        super::Coverage::Uncovered,
        &|| Duration::from_secs(60),
    )
    .await
    .unwrap();

    assert_eq!(outcome, TransitionOutcome::Converged { enabled: false });
    assert_eq!(_fresh_coverage.num_calls(), 1);
}

#[tokio::test]
async fn attempt_exhaustion_after_an_own_enable_fails_closed() {
    let enabled = stream(StreamStatus::Active, true);
    let mut fixture = DynamoFixture::new(&enabled);
    let mut disabled = enabled.clone();
    disabled.environments.get_mut("dev").unwrap().enabled = false;
    let mut ddb_rules = vec![
        fixture.get_stream(&enabled),
        fixture.coverage(true),
        fixture.commit(),
    ];
    let mut eventbridge_rules = Vec::new();
    for attempt in 0..8 {
        let stored = if attempt % 2 == 0 {
            &disabled
        } else {
            &enabled
        };
        fixture.external_write_before_read(attempt + 2, stored);
        ddb_rules.push(fixture.get_stream(stored));
        ddb_rules.push(fixture.coverage(true));
        eventbridge_rules.push(if attempt % 2 == 0 {
            enable()
        } else {
            disable()
        });
    }
    eventbridge_rules.push(disable());
    let eventbridge_refs: Vec<_> = eventbridge_rules.iter().collect();
    let ddb = fixture.client();
    let eventbridge = mock_client!(aws_sdk_eventbridge, RuleMode::Sequential, &eventbridge_refs);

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
    let mut fixture = DynamoFixture::new(&stream);
    let _first_get = fixture.get_stream(&stream);
    let _first_coverage = fixture.coverage(true);
    let describe = mock!(aws_sdk_eventbridge::Client::describe_rule).then_output(|| {
        DescribeRuleOutput::builder()
            .state(RuleState::Disabled)
            .build()
    });
    let _fresh_coverage = fixture.coverage(false);
    let ddb = fixture.client();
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
    let mut fixture = DynamoFixture::new(&enabled);
    let mut disabled = enabled.clone();
    disabled.environments.get_mut("dev").unwrap().enabled = false;
    let _first_get = fixture.get_stream(&enabled);
    let _first_coverage = fixture.coverage(false);
    let _update = fixture.commit();
    let describe = mock!(aws_sdk_eventbridge::Client::describe_rule).then_output(|| {
        DescribeRuleOutput::builder()
            .state(RuleState::Enabled)
            .build()
    });
    let disable_rule = disable();
    fixture.external_write_before_read(2, &disabled);
    let _second_get = fixture.get_stream(&disabled);
    let _second_coverage = fixture.coverage(false);
    let ddb = fixture.client();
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
    let mut fixture = DynamoFixture::new(&stream);
    let _get = fixture.get_stream(&stream);
    let _covered = fixture.coverage(true);
    let describe = mock!(aws_sdk_eventbridge::Client::describe_rule).then_error(|| {
        aws_sdk_eventbridge::operation::describe_rule::DescribeRuleError::ResourceNotFoundException(
            aws_sdk_eventbridge::types::error::ResourceNotFoundException::builder().build(),
        )
    });
    let ddb = fixture.client();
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
    let mut fixture = DynamoFixture::new(&stream);
    let _first_get = fixture.get_stream(&stream);
    let _first_coverage = fixture.coverage(true);
    let _update = fixture.commit();
    let disable_rule = disable();
    let _failed_read = fixture.get_error_on_read(2);
    let ddb = fixture.client();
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

    let _first_get = fixture.get_stream(&stream);
    let _first_coverage = fixture.coverage(true);
    let _failed_read = fixture.get_error_on_read(4);
    let ddb = fixture.client();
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

#[tokio::test]
async fn transition_log_contains_fence_identity_and_correlation_fields() {
    let stream = stream(StreamStatus::Active, true);
    let fixture = DynamoFixture::new(&stream);
    let snapshot = crate::subscription_transition::commit::Snapshot {
        stored_updated_at: stream.updated_at.to_rfc3339(),
        stream: stream.clone(),
        stored_command_at: Some(200),
        command_map_exists: true,
    };
    let ddb = fixture.client();
    let eventbridge = mock_client!(aws_sdk_eventbridge, &[]);
    let context = context(&ddb, &eventbridge, &stream);
    let buffer = LogBuffer::default();
    let _log_lock = LOG_LOCK.lock().await;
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
async fn legacy_and_worker_logs_carry_command_and_revocation_correlation() {
    let stream = stream(StreamStatus::Active, true);
    let fixture = DynamoFixture::new(&stream);
    let ddb = fixture.client();
    let eventbridge = mock_client!(aws_sdk_eventbridge, &[]);
    let context = context(&ddb, &eventbridge, &stream);
    let legacy_buffer = LogBuffer::default();
    let worker_buffer = LogBuffer::default();
    let _log_lock = LOG_LOCK.lock().await;

    tracing::subscriber::with_default(log_subscriber(&legacy_buffer), || {
        super::log_outcome(
            &context,
            Producer::Update,
            0,
            "recorded",
            Some(super::UpdateIntent {
                requested: false,
                command_time: CommandTime::Legacy,
            }),
            None,
        );
    });
    let mut worker_context = context;
    worker_context.revocation_id = Some("revocation-1");
    worker_context.entitlement_id = Some("entitlement-1");
    tracing::subscriber::with_default(log_subscriber(&worker_buffer), || {
        super::log_outcome(
            &worker_context,
            Producer::Revocation,
            2,
            "fail_closed_disabled",
            None,
            None,
        );
    });

    let legacy_output = String::from_utf8(legacy_buffer.0.lock().unwrap().clone()).unwrap();
    let legacy: serde_json::Value = serde_json::from_str(legacy_output.trim()).unwrap();
    assert_eq!(legacy["fields"]["commandAtSource"], "legacy");
    assert!(legacy["fields"]["commandAt"].is_null());
    let worker_output = String::from_utf8(worker_buffer.0.lock().unwrap().clone()).unwrap();
    let worker: serde_json::Value = serde_json::from_str(worker_output.trim()).unwrap();
    assert_eq!(worker["fields"]["producer_role"], "revocation");
    assert_eq!(worker["fields"]["revocation_id"], "revocation-1");
    assert_eq!(worker["fields"]["entitlement_id"], "entitlement-1");
    assert_eq!(worker["fields"]["trigger"], "message-1");
    assert_eq!(worker["fields"]["attempt"], 2);
}

#[tokio::test]
async fn failed_environment_rematerializes_disabled_then_enables_after_fresh_reads() {
    let failed = stream(StreamStatus::Failed, false);
    let mut fixture = DynamoFixture::new(&failed);
    let active = stream(StreamStatus::Active, true);
    let _first_get = fixture.get_stream(&failed);
    let _first_coverage = fixture.coverage(true);
    let _update = fixture.commit();
    fixture.external_write_before_read(2, &active);
    let _second_get = fixture.get_stream(&active);
    let _second_coverage = fixture.coverage(true);
    let enable_rule = enable();
    let _third_get = fixture.get_stream(&active);
    let _third_coverage = fixture.coverage(true);
    let ddb = fixture.client();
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
    let mut fixture = DynamoFixture::new(&failed);
    let awaiting = stream(StreamStatus::AwaitingPromotion, false);
    let _first_get = fixture.get_stream(&failed);
    let _first_coverage = fixture.coverage(true);
    let _update = fixture.commit();
    fixture.external_write_before_read(2, &awaiting);
    let _second_get = fixture.get_stream(&awaiting);
    let _second_coverage = fixture.coverage(true);
    let ddb = fixture.client();
    let eventbridge = mock_client!(aws_sdk_eventbridge, &[]);
    let rematerializer = StubRematerializer::status(MaterializeStatus::Awaiting);
    let buffer = LogBuffer::default();
    let _log_lock = LOG_LOCK.lock().await;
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
            enabled: false,
        }
    );
    assert!(logged_outcomes(&buffer).contains(&"rematerialized".to_string()));
}

#[tokio::test]
async fn already_enabled_failed_environment_still_rematerializes() {
    let failed = stream(StreamStatus::Failed, true);
    let mut fixture = DynamoFixture::new(&failed);
    let awaiting = stream(StreamStatus::AwaitingPromotion, true);
    let _first_get = fixture.get_stream_with_command_at(&failed, 100);
    let _first_coverage = fixture.coverage(true);
    fixture.external_write_before_read(2, &awaiting);
    let _second_get = fixture.get_stream(&awaiting);
    let _second_coverage = fixture.coverage(true);
    let ddb = fixture.client();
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

    assert_eq!(
        outcome,
        TransitionOutcome::Rematerialized {
            status: crate::subscription_transition::RematerializedStatus::AwaitingPromotion,
            enabled: true,
        }
    );
    assert_eq!(rematerializer.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn invoke_failure_is_retryable_without_a_rule_call() {
    let failed = stream(StreamStatus::Failed, false);
    let mut fixture = DynamoFixture::new(&failed);
    let _get = fixture.get_stream(&failed);
    let _covered = fixture.coverage(true);
    let _update = fixture.commit();
    let ddb = fixture.client();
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
    let mut fixture = DynamoFixture::new(&failed);
    let _get = fixture.get_stream(&failed);
    let _covered = fixture.coverage(true);
    let _update = fixture.commit();
    let ddb = fixture.client();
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
    let mut fixture = DynamoFixture::new(&failed);
    let active = stream(StreamStatus::Active, true);
    let _first_get = fixture.get_stream(&failed);
    let _first_coverage = fixture.coverage(true);
    let _update = fixture.commit();
    fixture.external_write_before_read(2, &active);
    let _second_get = fixture.get_stream(&active);
    let _second_coverage = fixture.coverage(false);
    let ddb = fixture.client();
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
    let mut fixture = DynamoFixture::new(&failed);
    let pending = stream(StreamStatus::Pending, false);
    let _first_get = fixture.get_stream(&failed);
    let _first_coverage = fixture.coverage(true);
    let _update = fixture.commit();
    fixture.external_write_before_read(2, &pending);
    let _second_get = fixture.get_stream(&pending);
    let _second_coverage = fixture.coverage(true);
    let ddb = fixture.client();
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
