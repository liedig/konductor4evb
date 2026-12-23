use std::collections::HashMap;

use aws_sdk_dynamodb::operation::update_item::UpdateItemError;
use aws_sdk_dynamodb::types::AttributeValue;
use chrono::Utc;

use crate::dynamodb::s;
use crate::error::ControlPlaneError;
use crate::streams::{EventStream, StreamStatus};
use crate::streams_db::{item_to_stream, PK, SK};

use super::command_time::CommandTime;
use super::converge::{log_source_error, Producer, UpdateIntent};
use super::coverage::Coverage;
use super::TransitionContext;

pub(super) struct Snapshot {
    pub stream: EventStream,
    pub stored_updated_at: String,
    pub stored_command_at: Option<i64>,
    pub command_map_exists: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CommitKind {
    Committed,
    AlreadyDesired,
    Superseded,
    NotEntitled,
}

pub(super) fn stream_read_failed(ctx: &TransitionContext<'_>) -> ControlPlaneError {
    ControlPlaneError::StreamReadFailed {
        producer_domain: ctx.stream.producer_domain.clone(),
        schema_name: ctx.stream.schema_name.clone(),
        consumer_domain: ctx.stream.consumer_domain.clone(),
    }
}

pub(super) async fn read_snapshot(
    ctx: &TransitionContext<'_>,
    producer: Producer,
    update: Option<UpdateIntent>,
    attempt: u32,
    decode_fence: bool,
) -> Result<Snapshot, ControlPlaneError> {
    let output = ctx
        .ddb
        .get_item()
        .table_name(ctx.streams_table)
        .key(PK, s(&ctx.stream.producer_domain))
        .key(
            SK,
            s(&EventStream::sort_key(
                &ctx.stream.schema_name,
                &ctx.stream.consumer_domain,
            )),
        )
        .consistent_read(true)
        .send()
        .await
        .map_err(|error| {
            log_source_error(ctx, producer, attempt, "stream_read_failed", update, &error);
            stream_read_failed(ctx)
        })?;
    let item = output.item.ok_or_else(|| stream_read_failed(ctx))?;
    let stored_updated_at = item
        .get("updatedAt")
        .and_then(|value| value.as_s().ok())
        .cloned()
        .ok_or_else(|| stream_read_failed(ctx))?;
    let stream = item_to_stream(&item).ok_or_else(|| stream_read_failed(ctx))?;
    let command_map_exists = item.contains_key("stateCommandAt");
    let stored_command_at = if decode_fence {
        match item.get("stateCommandAt") {
            None => None,
            Some(value) => {
                let entries =
                    value
                        .as_m()
                        .map_err(|_| ControlPlaneError::MalformedCommandFence {
                            environment: ctx.environment.to_string(),
                        })?;
                entries
                    .get(ctx.environment)
                    .map(|value| {
                        value
                            .as_n()
                            .ok()
                            .and_then(|number| number.parse::<i64>().ok())
                            .ok_or_else(|| ControlPlaneError::MalformedCommandFence {
                                environment: ctx.environment.to_string(),
                            })
                    })
                    .transpose()?
            }
        }
    } else {
        None
    };
    Ok(Snapshot {
        stream,
        stored_updated_at,
        stored_command_at,
        command_map_exists,
    })
}

fn superseded(
    command: CommandTime,
    stored: Option<i64>,
    current_value: bool,
    requested: bool,
) -> bool {
    match (command, stored) {
        (CommandTime::Legacy, Some(_)) => true,
        (CommandTime::Legacy, None) => false,
        (CommandTime::Accepted(_), None) => false,
        (CommandTime::Accepted(time), Some(stored)) => {
            stored > time.epoch_ms() || (stored == time.epoch_ms() && current_value != requested)
        }
    }
}

fn already_desired(
    command: CommandTime,
    stored: Option<i64>,
    current: bool,
    requested: bool,
) -> bool {
    matches!(command, CommandTime::Accepted(time) if stored == Some(time.epoch_ms()) && current == requested)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn commit(
    ctx: &TransitionContext<'_>,
    update: Option<UpdateIntent>,
    snapshot: &Snapshot,
    coverage: Coverage,
) -> Result<CommitKind, ControlPlaneError> {
    let environment = snapshot
        .stream
        .environments
        .get(ctx.environment)
        .ok_or_else(|| stream_read_failed(ctx))?;
    if let Some(update) = update {
        if update.requested && coverage == Coverage::Uncovered {
            return Ok(CommitKind::NotEntitled);
        }
        if superseded(
            update.command_time,
            snapshot.stored_command_at,
            environment.enabled,
            update.requested,
        ) {
            return Ok(CommitKind::Superseded);
        }
        if already_desired(
            update.command_time,
            snapshot.stored_command_at,
            environment.enabled,
            update.requested,
        ) {
            return Ok(CommitKind::AlreadyDesired);
        }
        write_commit(ctx, snapshot, update.requested, Some(update.command_time)).await?;
        return Ok(CommitKind::Committed);
    }

    if coverage == Coverage::Uncovered && environment.enabled {
        write_commit(ctx, snapshot, false, None).await?;
        Ok(CommitKind::Committed)
    } else {
        Ok(CommitKind::AlreadyDesired)
    }
}

async fn write_commit(
    ctx: &TransitionContext<'_>,
    snapshot: &Snapshot,
    enabled: bool,
    command: Option<CommandTime>,
) -> Result<(), ControlPlaneError> {
    let version = &snapshot.stored_updated_at;
    let now = Utc::now().to_rfc3339();
    let mut builder = ctx
        .ddb
        .update_item()
        .table_name(ctx.streams_table)
        .key(PK, s(&ctx.stream.producer_domain))
        .key(
            SK,
            s(&EventStream::sort_key(
                &ctx.stream.schema_name,
                &ctx.stream.consumer_domain,
            )),
        )
        .expression_attribute_names("#env", ctx.environment)
        .expression_attribute_values(":version", s(version))
        .expression_attribute_values(":now", s(&now))
        .expression_attribute_values(":enabled", AttributeValue::Bool(enabled));

    match command {
        Some(CommandTime::Accepted(time)) if snapshot.command_map_exists => {
            builder = builder
                .update_expression(
                    "SET environments.#env.enabled = :enabled, stateCommandAt.#env = :time, updatedAt = :now",
                )
                .condition_expression(
                    "updatedAt = :version AND (attribute_not_exists(stateCommandAt.#env) OR stateCommandAt.#env < :time)",
                )
                .expression_attribute_values(":time", AttributeValue::N(time.epoch_ms().to_string()));
        }
        Some(CommandTime::Accepted(time)) => {
            let map = AttributeValue::M(HashMap::from([(
                ctx.environment.to_string(),
                AttributeValue::N(time.epoch_ms().to_string()),
            )]));
            builder = builder
                .update_expression(
                    "SET environments.#env.enabled = :enabled, stateCommandAt = :map, updatedAt = :now",
                )
                .condition_expression(
                    "updatedAt = :version AND attribute_not_exists(stateCommandAt)",
                )
                .expression_attribute_values(":map", map);
        }
        Some(CommandTime::Legacy) => {
            builder = builder
                .update_expression("SET environments.#env.enabled = :enabled, updatedAt = :now")
                .condition_expression(
                    "updatedAt = :version AND attribute_not_exists(stateCommandAt.#env)",
                );
        }
        None => {
            builder = builder
                .update_expression("SET environments.#env.enabled = :enabled, updatedAt = :now")
                .condition_expression("updatedAt = :version");
        }
    }

    match builder.send().await {
        Ok(_) => Ok(()),
        Err(error)
            if matches!(
                error.as_service_error(),
                Some(UpdateItemError::ConditionalCheckFailedException(_))
            ) =>
        {
            Err(ControlPlaneError::SubscriptionTransitionConflict {
                environment: ctx.environment.to_string(),
                attempts: 1,
            })
        }
        Err(error) => Err(ControlPlaneError::DynamoDb(format!("{error:?}"))),
    }
}

pub(super) fn has_rule(status: StreamStatus) -> bool {
    matches!(status, StreamStatus::Active | StreamStatus::Failed)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use aws_sdk_dynamodb::types::AttributeValue;
    use aws_smithy_mocks::mock_client;
    use chrono::Utc;

    use crate::streams::{EnvStream, EventStream, StreamStatus};
    use crate::streams_db::{item_to_stream, stream_to_item};
    use crate::subscription_transition::test_support::DynamoFixture;
    use crate::subscription_transition::converge::{Producer, UpdateIntent};
    use crate::subscription_transition::{CommandTime, StateCommandTime, TransitionContext};

    use super::{read_snapshot, write_commit, Snapshot};

    fn stream(status: StreamStatus) -> EventStream {
        EventStream {
            producer_domain: "orders".to_string(),
            consumer_domain: "checkout".to_string(),
            source: "acme-orders".to_string(),
            detail_type: "OrderCreated".to_string(),
            schema_name: "acme-orders@OrderCreated".to_string(),
            status,
            error_detail: None,
            environments: HashMap::from([(
                "dev".to_string(),
                EnvStream {
                    pinned_version: Some(1),
                    rule_name: "checkout-OrderCreated".to_string(),
                    rule_arn: None,
                    enabled: false,
                    status: StreamStatus::Active,
                    error_detail: None,
                },
            )]),
            upgrade_events: None,
            request_id: None,
            created_at: Utc::now(),
            updated_at: "2026-12-23T02:00:00Z".parse().unwrap(),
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

    fn snapshot(item: &HashMap<String, AttributeValue>, decode_fence: bool) -> Snapshot {
        let stored_updated_at = item["updatedAt"].as_s().unwrap().clone();
        let command_map_exists = item.contains_key("stateCommandAt");
        let stored_command_at = decode_fence
            .then(|| {
                item.get("stateCommandAt")?
                    .as_m()
                    .ok()?
                    .get("dev")?
                    .as_n()
                    .ok()?
                    .parse()
                    .ok()
            })
            .flatten();
        Snapshot {
            stream: item_to_stream(item).unwrap(),
            stored_updated_at,
            stored_command_at,
            command_map_exists,
        }
    }

    fn accepted() -> CommandTime {
        CommandTime::Accepted(StateCommandTime::from_epoch_ms(100))
    }

    async fn assert_commit_visible(
        ctx: &TransitionContext<'_>,
        enabled: bool,
        stored_command_at: Option<i64>,
    ) {
        let stored = read_snapshot(
            ctx,
            Producer::Update,
            Some(UpdateIntent {
                requested: enabled,
                command_time: accepted(),
            }),
            0,
            true,
        )
        .await
        .unwrap();
        assert_eq!(
            stored.stream.environments["dev"].enabled,
            enabled,
            "the production read must observe the committed enabled value"
        );
        assert_eq!(stored.stored_command_at, stored_command_at);
    }

    fn with_fence(stream: &EventStream, fence: i64) -> HashMap<String, AttributeValue> {
        let mut item = stream_to_item(stream);
        item.insert(
            "stateCommandAt".to_string(),
            AttributeValue::M(HashMap::from([(
                "dev".to_string(),
                AttributeValue::N(fence.to_string()),
            )])),
        );
        item
    }

    #[tokio::test]
    async fn stateful_commit_uses_exact_step_functions_updated_at() {
        let stream = stream(StreamStatus::AwaitingPromotion);
        let stored_version = "2026-12-23T02:00:00.000Z";
        let mut item = stream_to_item(&stream);
        item.insert(
            "updatedAt".to_string(),
            AttributeValue::S(stored_version.to_string()),
        );
        let snapshot = snapshot(&item, true);
        let fixture = DynamoFixture::from_item(item);
        let ddb = fixture.client();
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[]);

        let context = context(&ddb, &eventbridge, &stream);
        write_commit(&context, &snapshot, true, Some(accepted()))
            .await
            .unwrap();

        assert_eq!(
            fixture.update_body(0)["ExpressionAttributeValues"][":version"]["S"],
            stored_version
        );
        assert_eq!(fixture.stored_fence(), Some(100));
        assert_eq!(
            fixture.stored_json()["environments"]["M"]["dev"]["M"]["enabled"]["BOOL"],
            true,
            "enabled=true must be written at the real DynamoDB map path"
        );
        assert_commit_visible(&context, true, Some(100)).await;
        assert_eq!(
            fixture.stored_json()["updatedAt"]["S"],
            fixture.update_body(0)["ExpressionAttributeValues"][":now"]["S"]
        );
    }

    #[tokio::test]
    async fn nested_fence_commit_round_trips_through_the_production_read() {
        let stream = stream(StreamStatus::Active);
        let item = with_fence(&stream, 50);
        let snapshot = snapshot(&item, true);
        let fixture = DynamoFixture::from_item(item);
        let ddb = fixture.client();
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[]);
        let context = context(&ddb, &eventbridge, &stream);

        write_commit(&context, &snapshot, true, Some(accepted()))
            .await
            .unwrap();

        assert_commit_visible(&context, true, Some(100)).await;
        assert_eq!(
            fixture.stored_json()["updatedAt"]["S"],
            fixture.update_body(0)["ExpressionAttributeValues"][":now"]["S"]
        );
    }

    #[tokio::test]
    async fn legacy_commit_round_trips_through_the_production_read() {
        let stream = stream(StreamStatus::Active);
        let item = stream_to_item(&stream);
        let snapshot = snapshot(&item, true);
        let fixture = DynamoFixture::from_item(item);
        let ddb = fixture.client();
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[]);
        let context = context(&ddb, &eventbridge, &stream);

        write_commit(&context, &snapshot, true, Some(CommandTime::Legacy))
            .await
            .unwrap();

        assert_commit_visible(&context, true, None).await;
        assert_eq!(
            fixture.stored_json()["updatedAt"]["S"],
            fixture.update_body(0)["ExpressionAttributeValues"][":now"]["S"]
        );
    }

    #[tokio::test]
    async fn equal_fence_cannot_pass_conditional_commit() {
        let stream = stream(StreamStatus::Active);
        let item = with_fence(&stream, 100);
        let snapshot = snapshot(&item, true);
        let fixture = DynamoFixture::from_item(item);
        let ddb = fixture.client();
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[]);

        let result = write_commit(
            &context(&ddb, &eventbridge, &stream),
            &snapshot,
            true,
            Some(accepted()),
        )
        .await;

        assert!(result.is_err());
        assert!(
            !fixture.stored_json()["environments"]["M"]["dev"]["M"]["enabled"]["BOOL"]
                .as_bool()
                .unwrap()
        );
    }

    #[tokio::test]
    async fn revocation_commit_rejects_a_stored_version_race() {
        let stream = stream(StreamStatus::Active);
        let stale = stream_to_item(&stream);
        let snapshot = snapshot(&stale, false);
        let mut current = stale;
        current.insert(
            "updatedAt".to_string(),
            AttributeValue::S("2026-12-23T02:00:00.001Z".to_string()),
        );
        let fixture = DynamoFixture::from_item(current);
        let ddb = fixture.client();
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[]);

        let result = write_commit(
            &context(&ddb, &eventbridge, &stream),
            &snapshot,
            false,
            None,
        )
        .await;

        assert!(result.is_err());
        assert_eq!(
            fixture.stored_json()["updatedAt"]["S"],
            "2026-12-23T02:00:00.001Z"
        );
    }

    #[tokio::test]
    async fn whole_map_commit_cannot_overwrite_a_concurrent_fence() {
        let stream = stream(StreamStatus::Active);
        let stale = stream_to_item(&stream);
        let snapshot = snapshot(&stale, true);
        let fixture = DynamoFixture::from_item(with_fence(&stream, 200));
        let ddb = fixture.client();
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[]);

        let result = write_commit(
            &context(&ddb, &eventbridge, &stream),
            &snapshot,
            true,
            Some(accepted()),
        )
        .await;

        assert!(result.is_err());
        assert_eq!(fixture.stored_fence(), Some(200));
    }

    #[tokio::test]
    async fn worker_commit_leaves_the_command_fence_unchanged() {
        let stream = stream(StreamStatus::Active);
        let item = with_fence(&stream, 200);
        let snapshot = snapshot(&item, false);
        let fixture = DynamoFixture::from_item(item);
        let ddb = fixture.client();
        let eventbridge = mock_client!(aws_sdk_eventbridge, &[]);

        let context = context(&ddb, &eventbridge, &stream);
        write_commit(&context, &snapshot, false, None)
            .await
            .unwrap();

        assert_eq!(fixture.stored_fence(), Some(200));
        assert_commit_visible(&context, false, Some(200)).await;
        assert_eq!(fixture.stored_fence(), Some(200));
        assert_eq!(
            fixture.stored_json()["updatedAt"]["S"],
            fixture.update_body(0)["ExpressionAttributeValues"][":now"]["S"]
        );
    }
}
