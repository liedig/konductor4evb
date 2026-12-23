#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use aws_sdk_dynamodb::operation::get_item::{GetItemError, GetItemOutput};
    use aws_sdk_dynamodb::operation::query::{QueryError, QueryOutput};
    use aws_sdk_dynamodb::operation::update_item::{UpdateItemError, UpdateItemOutput};
    use aws_sdk_dynamodb::types::error::{ConditionalCheckFailedException, InternalServerError, ResourceNotFoundException};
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
        reconcile_revocation, reconcile_sweep, reconcile_update, CommandTime,
        RematerializeRequest, Rematerializer, RetryableFailure, StateCommandTime,
        SweepFailure, TransitionContext, TransitionOutcome,
    };

    use super::{MaterializeStatus, Producer};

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
            state_command_at: None,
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
            .then_output(move || GetItemOutput::builder().set_item(Some(item.clone())).build())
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
        mock!(aws_sdk_eventbridge::Client::enable_rule)
            .then_output(|| aws_sdk_eventbridge::operation::enable_rule::EnableRuleOutput::builder().build())
    }

    fn disable() -> Rule {
        mock!(aws_sdk_eventbridge::Client::disable_rule)
            .then_output(|| aws_sdk_eventbridge::operation::disable_rule::DisableRuleOutput::builder().build())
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
        let ddb = mock_client!(aws_sdk_dynamodb, RuleMode::Sequential, &[&get, &uncovered, &update]);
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
    async fn older_command_is_superseded_but_reapplies_stored_rule_state() {
        let mut stream = stream(StreamStatus::Active, true);
        stream.state_command_at = Some(HashMap::from([("dev".to_string(), 200)]));
        let first_get = get_stream(&stream);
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
        let mut stream = stream(StreamStatus::Active, true);
        stream.state_command_at = Some(HashMap::from([("dev".to_string(), 100)]));
        let first_get = get_stream(&stream);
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
                &first_get, &first_coverage, &first_update, &second_get,
                &second_coverage, &second_update, &third_get, &third_coverage,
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
                &first_get, &first_coverage, &update, &second_get, &second_coverage,
                &third_get, &third_coverage,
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
        let ddb = mock_client!(aws_sdk_dynamodb, RuleMode::Sequential, &[&get, &covered, &update]);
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

        assert!(matches!(result, Err(RetryableFailure(ControlPlaneError::EventBridge(_)))));
        assert_eq!(disable_rule.num_calls(), 1);
    }

    #[tokio::test]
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
        let ddb = mock_client!(aws_sdk_dynamodb, RuleMode::Sequential, &[&get, &covered, &update]);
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
            Err(RetryableFailure(ControlPlaneError::FailClosedIncomplete { environment }))
                if environment == "dev"
        ));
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

        assert!(matches!(result, Err(RetryableFailure(ControlPlaneError::StreamReadFailed { .. }))));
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
        let get = mock!(aws_sdk_dynamodb::Client::get_item)
            .then_output(move || GetItemOutput::builder().set_item(Some(item.clone())).build());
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
        let ddb = mock_client!(aws_sdk_dynamodb, RuleMode::Sequential, &[&get, &covered, &update]);
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[]);

        let result = reconcile_update(
            &context(&ddb, &eventbridge, &stream),
            &NoRematerializer,
            false,
            accepted(),
            &|| Duration::from_secs(15),
        )
        .await;

        assert!(matches!(result, Err(RetryableFailure(ControlPlaneError::DeadlineExceeded { .. }))));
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
            &[&first_get, &first_coverage, &update, &second_get, &second_coverage]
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

        assert!(matches!(result, Err(RetryableFailure(ControlPlaneError::DeadlineExceeded { .. }))));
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
        let ddb = mock_client!(aws_sdk_dynamodb, RuleMode::Sequential, &[&get, &covered, &update]);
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

    #[tokio::test]
    async fn revocation_coverage_failure_disables_without_committing() {
        let stream = stream(StreamStatus::Active, true);
        let get = get_stream(&stream);
        let read_error = mock!(aws_sdk_dynamodb::Client::query).then_error(|| {
            QueryError::ResourceNotFoundException(ResourceNotFoundException::builder().build())
        });
        let disable_rule = disable();
        let ddb = mock_client!(aws_sdk_dynamodb, RuleMode::Sequential, &[&get, &read_error]);
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[&disable_rule]);

        let result = reconcile_revocation(
            &context(&ddb, &eventbridge, &stream),
            &|| Duration::from_secs(60),
        )
        .await;

        assert!(matches!(result, Err(RetryableFailure(ControlPlaneError::EntitlementReadFailed { .. }))));
        assert_eq!(disable_rule.num_calls(), 1);
    }

    #[tokio::test]
    async fn sweep_with_no_drift_describes_without_calling_a_rule_mutator() {
        let stream = stream(StreamStatus::Active, true);
        let get = get_stream(&stream);
        let covered = coverage(true);
        let describe = mock!(aws_sdk_eventbridge::Client::describe_rule)
            .then_output(|| DescribeRuleOutput::builder().state(RuleState::Enabled).build());
        let ddb = mock_client!(aws_sdk_dynamodb, RuleMode::Sequential, &[&get, &covered]);
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[&describe]);

        let outcome = reconcile_sweep(
            &context(&ddb, &eventbridge, &stream),
            &|| Duration::from_secs(60),
        )
        .await
        .unwrap();

        assert_eq!(outcome, TransitionOutcome::Converged { enabled: true });
        assert_eq!(describe.num_calls(), 1);
    }

    #[tokio::test]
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

        let outcome = reconcile_sweep(
            &context(&ddb, &eventbridge, &stream),
            &|| Duration::from_secs(60),
        )
        .await
        .unwrap();

        assert_eq!(outcome, TransitionOutcome::Converged { enabled: false });
    }

    #[test]
    fn producer_role_has_stable_log_strings() {
        assert_eq!(Producer::Update.as_str(), "update");
        assert_eq!(Producer::Revocation.as_str(), "revocation");
        assert_eq!(Producer::Sweep.as_str(), "sweep");
    }
}
