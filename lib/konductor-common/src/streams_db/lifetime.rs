//! Orders create and unsubscribe commands for one subscription ID, and keeps
//! their workflows from running at the same time.
//!
//! A subscription ID is reused when a consumer unsubscribes and subscribes
//! again, so the ID alone cannot tell the two subscriptions apart.

use std::collections::HashMap;

use anyhow::{Context, Result};
use aws_sdk_dynamodb::operation::put_item::PutItemError;
use aws_sdk_dynamodb::operation::update_item::builders::UpdateItemFluentBuilder;
use aws_sdk_dynamodb::operation::update_item::UpdateItemError;
use aws_sdk_dynamodb::types::AttributeValue;
use chrono::{DateTime, Utc};

use super::{get_n, get_stream_item, item_to_stream, n, stream_to_item, PK, SK};
use crate::dynamodb::{get_s, s};
use crate::streams::{EventStream, StreamStatus};

/// Epoch milliseconds at which a command took the record for its workflow. The
/// workflow deletes it with its final status write.
pub const WORKFLOW_STARTED_AT: &str = "workflowStartedAt";

/// SQS message ID of the command that holds the record. The workflow's final
/// write must still find it, because two holds can start in the same
/// millisecond.
pub const WORKFLOW_HOLDER: &str = "workflowHolder";

/// Epoch milliseconds at which SQS accepted the newest create that wrote the
/// record or resumed its activation.
/// Records from releases before this attribute existed do not have it.
pub const CREATE_COMMAND_AT: &str = "createCommandAt";

/// Epoch milliseconds at which SQS accepted the newest unsubscribe that took
/// the record.
pub const REMOVE_COMMAND_AT: &str = "removeCommandAt";

/// How long a command keeps other creates and unsubscribes off a record.
///
/// It covers the handler timeout plus the longest workflow, so no workflow is
/// still changing rules once it lapses. It also lapses before SQS redelivers
/// the command, so a retry is not blocked by its own first attempt.
pub const WORKFLOW_HOLD_SECONDS: i64 = 150;

/// A stored subscription with the attributes that order its commands.
#[derive(Debug, Clone)]
pub struct StoredStream {
    pub stream: EventStream,
    created_at: String,
    workflow_started_at: Option<i64>,
    create_command_at: Option<i64>,
    remove_command_at: Option<i64>,
}

impl StoredStream {
    /// Whether a workflow could still be changing this subscription's rules.
    pub fn is_held(&self, now: DateTime<Utc>) -> bool {
        self.workflow_started_at
            .is_some_and(|started| started > lapsed_before(now))
    }

    /// Whether the subscription comes from a create that SQS accepted after
    /// this command. A record without an acceptance time counts as older.
    pub fn created_after(&self, command: DateTime<Utc>) -> bool {
        self.create_command_at
            .is_some_and(|created| created > command.timestamp_millis())
    }

    /// Whether the subscription comes from a create that SQS accepted at or
    /// after this command. Equal-time creates share their activation result.
    pub fn created_at_or_after(&self, command: DateTime<Utc>) -> bool {
        self.create_command_at
            .is_some_and(|created| created >= command.timestamp_millis())
    }

    /// Whether SQS accepted an unsubscribe for this record at or after this
    /// command. Removal wins when both were accepted in the same millisecond.
    pub fn unsubscribed_at_or_after(&self, command: DateTime<Utc>) -> bool {
        self.remove_command_at
            .is_some_and(|removed| removed >= command.timestamp_millis())
    }
}

/// A command's exclusive claim on a record while its workflow runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowHold {
    holder: String,
}

impl WorkflowHold {
    /// The value that the workflow's final write must still find on the record.
    pub fn token(&self) -> &str {
        &self.holder
    }
}

fn lapsed_before(now: DateTime<Utc>) -> i64 {
    now.timestamp_millis() - WORKFLOW_HOLD_SECONDS * 1_000
}

fn stored_stream(item: &HashMap<String, AttributeValue>) -> Option<StoredStream> {
    Some(StoredStream {
        stream: item_to_stream(item)?,
        created_at: get_s(item, "createdAt")?,
        workflow_started_at: get_n(item, WORKFLOW_STARTED_AT),
        create_command_at: get_n(item, CREATE_COMMAND_AT),
        remove_command_at: get_n(item, REMOVE_COMMAND_AT),
    })
}

/// Reads a subscription with strong consistency, because the caller decides
/// from it whether to start a workflow.
pub async fn get_stored_stream(
    ddb: &aws_sdk_dynamodb::Client,
    table: &str,
    producer_domain: &str,
    schema_name: &str,
    consumer_domain: &str,
) -> Result<Option<StoredStream>> {
    let item = get_stream_item(
        ddb,
        table,
        producer_domain,
        schema_name,
        consumer_domain,
        true,
    )
    .await?;
    Ok(item.as_ref().and_then(stored_stream))
}

/// Writes a new subscription and holds it for its activation. Returns `None`
/// when a live subscription, a running workflow or a newer command is in the
/// way.
pub async fn create_stream(
    ddb: &aws_sdk_dynamodb::Client,
    table: &str,
    stream: &EventStream,
    accepted_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<Option<WorkflowHold>> {
    let request_id = stream
        .request_id
        .as_deref()
        .context("a new subscription needs the message ID of its create command")?;
    let accepted = n(accepted_at.timestamp_millis());
    let result = ddb
        .put_item()
        .table_name(table)
        .set_item(Some(stream_to_item(stream)))
        .item(WORKFLOW_STARTED_AT, n(now.timestamp_millis()))
        .item(WORKFLOW_HOLDER, s(request_id))
        .item(CREATE_COMMAND_AT, accepted.clone())
        .condition_expression(
            "attribute_not_exists(#pk) OR (NOT (#status IN (:active, :pending)) AND (attribute_not_exists(#hold) OR #hold <= :lapsed) AND (attribute_not_exists(#createCommand) OR #createCommand < :createCommand) AND (attribute_not_exists(#removeCommand) OR #removeCommand < :createCommand))",
        )
        .expression_attribute_names("#pk", PK)
        .expression_attribute_names("#status", "status")
        .expression_attribute_names("#hold", WORKFLOW_STARTED_AT)
        .expression_attribute_names("#createCommand", CREATE_COMMAND_AT)
        .expression_attribute_names("#removeCommand", REMOVE_COMMAND_AT)
        .expression_attribute_values(":active", s(StreamStatus::Active.as_str()))
        .expression_attribute_values(":pending", s(StreamStatus::Pending.as_str()))
        .expression_attribute_values(":lapsed", n(lapsed_before(now)))
        .expression_attribute_values(":createCommand", accepted)
        .send()
        .await;
    match result {
        Ok(_) => Ok(Some(WorkflowHold {
            holder: request_id.to_string(),
        })),
        Err(error)
            if matches!(
                error.as_service_error(),
                Some(PutItemError::ConditionalCheckFailedException(_))
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error).context("failed to create event stream record"),
    }
}

/// Holds the subscription that was read, so that this create can start its
/// activation. Records the newest create's identity, so that its redelivery can
/// recognize the result. Returns `None` when the record changed or another
/// workflow holds it.
pub async fn hold_for_activation(
    ddb: &aws_sdk_dynamodb::Client,
    table: &str,
    stored: &StoredStream,
    request_id: &str,
    accepted_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<Option<WorkflowHold>> {
    let owner = stored
        .stream
        .request_id
        .as_deref()
        .filter(|_| stored.created_at_or_after(accepted_at))
        .unwrap_or(request_id);
    let request = ddb
        .update_item()
        .update_expression(
            "SET #hold = :now, #holder = :holder, #command = :command, #requestId = :requestId",
        )
        .expression_attribute_names("#command", CREATE_COMMAND_AT)
        .expression_attribute_names("#requestId", "requestId")
        .expression_attribute_values(":command", newest(stored.create_command_at, accepted_at))
        .expression_attribute_values(":requestId", s(owner));
    hold(request, table, stored, request_id, now).await
}

/// Holds the subscription that was read, so that its removal can start, and
/// records when the unsubscribe was accepted. Returns `None` when the record
/// changed or another workflow holds it.
pub async fn hold_for_removal(
    ddb: &aws_sdk_dynamodb::Client,
    table: &str,
    stored: &StoredStream,
    request_id: &str,
    accepted_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<Option<WorkflowHold>> {
    let request = ddb
        .update_item()
        .update_expression("SET #hold = :now, #holder = :holder, #command = :command")
        .expression_attribute_names("#command", REMOVE_COMMAND_AT)
        .expression_attribute_values(":command", newest(stored.remove_command_at, accepted_at));
    hold(request, table, stored, request_id, now).await
}

fn newest(previous: Option<i64>, accepted_at: DateTime<Utc>) -> AttributeValue {
    let accepted = accepted_at.timestamp_millis();
    n(previous.map_or(accepted, |previous| previous.max(accepted)))
}

async fn hold(
    mut request: UpdateItemFluentBuilder,
    table: &str,
    stored: &StoredStream,
    request_id: &str,
    now: DateTime<Utc>,
) -> Result<Option<WorkflowHold>> {
    let mut condition =
        "#createdAt = :createdAt AND #status = :status AND (attribute_not_exists(#hold) OR #hold <= :lapsed)"
            .to_string();
    // Another command can take and release the record without changing its
    // status, so the command times must also still be the ones that were read.
    for (placeholder, attribute, seen) in [
        ("seenCreate", CREATE_COMMAND_AT, stored.create_command_at),
        ("seenRemove", REMOVE_COMMAND_AT, stored.remove_command_at),
    ] {
        request = request.expression_attribute_names(format!("#{placeholder}"), attribute);
        if let Some(seen) = seen {
            condition += &format!(" AND #{placeholder} = :{placeholder}");
            request = request.expression_attribute_values(format!(":{placeholder}"), n(seen));
        } else {
            condition += &format!(" AND attribute_not_exists(#{placeholder})");
        }
    }
    let result = request
        .table_name(table)
        .set_key(Some(stream_key(&stored.stream)))
        .condition_expression(condition)
        .expression_attribute_names("#hold", WORKFLOW_STARTED_AT)
        .expression_attribute_names("#holder", WORKFLOW_HOLDER)
        .expression_attribute_names("#createdAt", "createdAt")
        .expression_attribute_names("#status", "status")
        .expression_attribute_values(":now", n(now.timestamp_millis()))
        .expression_attribute_values(":holder", s(request_id))
        .expression_attribute_values(":createdAt", s(&stored.created_at))
        .expression_attribute_values(":status", s(stored.stream.status.as_str()))
        .expression_attribute_values(":lapsed", n(lapsed_before(now)))
        .send()
        .await;
    match result {
        Ok(_) => Ok(Some(WorkflowHold {
            holder: request_id.to_string(),
        })),
        Err(error) if is_condition_failure(&error) => Ok(None),
        Err(error) => Err(error).context("failed to hold event stream record"),
    }
}

/// Gives up a hold whose workflow did not start. Does nothing when the hold is
/// already gone.
pub async fn release_hold(
    ddb: &aws_sdk_dynamodb::Client,
    table: &str,
    stream: &EventStream,
    hold: WorkflowHold,
) -> Result<()> {
    let result = ddb
        .update_item()
        .table_name(table)
        .set_key(Some(stream_key(stream)))
        .update_expression("REMOVE #hold, #holder")
        .condition_expression("#holder = :holder")
        .expression_attribute_names("#hold", WORKFLOW_STARTED_AT)
        .expression_attribute_names("#holder", WORKFLOW_HOLDER)
        .expression_attribute_values(":holder", s(&hold.holder))
        .send()
        .await;
    match result {
        Ok(_) => Ok(()),
        Err(error) if is_condition_failure(&error) => Ok(()),
        Err(error) => Err(error).context("failed to release event stream record"),
    }
}

fn stream_key(stream: &EventStream) -> HashMap<String, AttributeValue> {
    HashMap::from([
        (PK.to_string(), s(&stream.producer_domain)),
        (
            SK.to_string(),
            s(&EventStream::sort_key(
                &stream.schema_name,
                &stream.consumer_domain,
            )),
        ),
    ])
}

fn is_condition_failure<R>(error: &aws_sdk_dynamodb::error::SdkError<UpdateItemError, R>) -> bool {
    matches!(
        error.as_service_error(),
        Some(UpdateItemError::ConditionalCheckFailedException(_))
    )
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use aws_sdk_dynamodb::operation::put_item::{PutItemInput, PutItemOutput};
    use aws_sdk_dynamodb::operation::update_item::{UpdateItemInput, UpdateItemOutput};
    use aws_smithy_mocks::{mock, mock_client};

    use super::*;

    const NOW_MS: i64 = 1_798_624_800_000;
    const ACCEPTED_MS: i64 = NOW_MS - 2_000;

    fn at(millis: i64) -> DateTime<Utc> {
        DateTime::from_timestamp_millis(millis).unwrap()
    }

    fn stored(attributes: &[(&str, i64)]) -> StoredStream {
        let mut item = HashMap::from([
            (PK.to_string(), s("orders")),
            ("consumerDomain".to_string(), s("checkout")),
            ("source".to_string(), s("acme-orders")),
            ("detailType".to_string(), s("OrderNotification")),
            ("schemaName".to_string(), s("acme-orders@OrderNotification")),
            ("status".to_string(), s("FAILED")),
            ("createdAt".to_string(), s("2026-12-30T09:00:00.120Z")),
            ("updatedAt".to_string(), s("2026-12-30T09:00:05Z")),
        ]);
        for (name, value) in attributes {
            item.insert((*name).to_string(), n(*value));
        }
        stored_stream(&item).unwrap()
    }

    async fn captured_update<F, T>(operation: F) -> UpdateItemInput
    where
        F: AsyncFnOnce(aws_sdk_dynamodb::Client) -> T,
    {
        let request = Arc::new(Mutex::new(None));
        let captured = request.clone();
        let rule = mock!(aws_sdk_dynamodb::Client::update_item)
            .match_requests(move |input| {
                *captured.lock().unwrap() = Some(input.clone());
                true
            })
            .then_output(|| UpdateItemOutput::builder().build());
        operation(mock_client!(aws_sdk_dynamodb, [&rule])).await;
        let request = request.lock().unwrap().take();
        request.unwrap()
    }

    fn bound(
        names: Option<&HashMap<String, String>>,
        values: Option<&HashMap<String, AttributeValue>>,
        expression: Option<&str>,
    ) -> String {
        let mut text = expression.unwrap().to_string();
        let mut bindings: Vec<(String, String)> = names
            .into_iter()
            .flatten()
            .map(|(placeholder, name)| (placeholder.clone(), name.clone()))
            .chain(values.into_iter().flatten().map(|(placeholder, value)| {
                let value = value.as_s().or(value.as_n()).unwrap();
                (placeholder.clone(), value.clone())
            }))
            .collect();
        bindings.sort_by_key(|(placeholder, _)| std::cmp::Reverse(placeholder.len()));
        for (placeholder, value) in bindings {
            text = text.replace(&placeholder, &value);
        }
        text
    }

    #[test]
    fn record_is_held_until_the_hold_lapses() {
        let held_for = |seconds: i64| stored(&[(WORKFLOW_STARTED_AT, NOW_MS - seconds * 1_000)]);

        assert!(!stored(&[]).is_held(at(NOW_MS)));
        assert!(held_for(0).is_held(at(NOW_MS)));
        assert!(held_for(WORKFLOW_HOLD_SECONDS - 1).is_held(at(NOW_MS)));
        assert!(!held_for(WORKFLOW_HOLD_SECONDS).is_held(at(NOW_MS)));
    }

    #[test]
    fn equal_acceptance_times_share_a_create_and_let_a_removal_win() {
        for (offset, newer) in [(-1, false), (0, false), (1, true)] {
            let created = stored(&[(CREATE_COMMAND_AT, ACCEPTED_MS + offset)]);
            let removed = stored(&[(REMOVE_COMMAND_AT, ACCEPTED_MS + offset)]);

            assert_eq!(created.created_after(at(ACCEPTED_MS)), newer);
            assert_eq!(created.created_at_or_after(at(ACCEPTED_MS)), offset >= 0);
            assert_eq!(
                removed.unsubscribed_at_or_after(at(ACCEPTED_MS)),
                offset >= 0
            );
        }
        assert!(!stored(&[]).created_after(at(ACCEPTED_MS)));
        assert!(!stored(&[]).created_at_or_after(at(ACCEPTED_MS)));
        assert!(!stored(&[]).unsubscribed_at_or_after(at(ACCEPTED_MS)));
    }

    #[tokio::test]
    async fn create_only_replaces_a_finished_subscription_that_nothing_newer_claims() {
        let request: Arc<Mutex<Option<PutItemInput>>> = Arc::new(Mutex::new(None));
        let captured = request.clone();
        let rule = mock!(aws_sdk_dynamodb::Client::put_item)
            .match_requests(move |input| {
                *captured.lock().unwrap() = Some(input.clone());
                true
            })
            .then_output(|| PutItemOutput::builder().build());
        let ddb = mock_client!(aws_sdk_dynamodb, [&rule]);

        let mut stream = stored(&[]).stream;
        stream.request_id = Some("msg-1".to_string());

        let hold = create_stream(&ddb, "streams", &stream, at(ACCEPTED_MS), at(NOW_MS))
            .await
            .unwrap()
            .unwrap();

        let request = request.lock().unwrap().take().unwrap();
        assert_eq!(
            bound(
                request.expression_attribute_names(),
                request.expression_attribute_values(),
                request.condition_expression(),
            ),
            format!(
                "attribute_not_exists(producerDomain) OR (NOT (status IN (ACTIVE, PENDING)) \
                 AND (attribute_not_exists(workflowStartedAt) OR workflowStartedAt <= {}) \
                 AND (attribute_not_exists(createCommandAt) OR createCommandAt < {ACCEPTED_MS}) \
                 AND (attribute_not_exists(removeCommandAt) OR removeCommandAt < {ACCEPTED_MS}))",
                NOW_MS - 150_000
            )
        );
        let item = request.item().unwrap();
        assert_eq!(item[WORKFLOW_STARTED_AT], n(NOW_MS));
        assert_eq!(item[CREATE_COMMAND_AT], n(ACCEPTED_MS));
        assert_eq!(item[WORKFLOW_HOLDER], s("msg-1"));
        assert_eq!(hold.token(), "msg-1");
    }

    #[tokio::test]
    async fn create_without_a_command_id_writes_nothing() {
        let rule = mock!(aws_sdk_dynamodb::Client::put_item)
            .then_output(|| PutItemOutput::builder().build());
        let ddb = mock_client!(aws_sdk_dynamodb, [&rule]);
        let mut stream = stored(&[]).stream;
        stream.request_id = None;

        let error = create_stream(&ddb, "streams", &stream, at(ACCEPTED_MS), at(NOW_MS))
            .await
            .unwrap_err();

        assert!(error.to_string().contains("message ID"));
        assert_eq!(rule.num_calls(), 0);
    }

    #[tokio::test]
    async fn hold_takes_only_the_unheld_record_that_was_read() {
        let condition = format!(
            "createdAt = 2026-12-30T09:00:00.120Z AND status = FAILED \
             AND (attribute_not_exists(workflowStartedAt) OR workflowStartedAt <= {}) \
             AND attribute_not_exists(createCommandAt) AND attribute_not_exists(removeCommandAt)",
            NOW_MS - 150_000
        );
        let activation = captured_update(async |ddb| {
            hold_for_activation(
                &ddb,
                "streams",
                &stored(&[]),
                "msg-2",
                at(ACCEPTED_MS),
                at(NOW_MS),
            )
            .await
        })
        .await;
        let removal = captured_update(async |ddb| {
            hold_for_removal(
                &ddb,
                "streams",
                &stored(&[]),
                "msg-3",
                at(ACCEPTED_MS),
                at(NOW_MS),
            )
            .await
        })
        .await;

        for (request, update) in [
            (
                activation,
                format!("SET workflowStartedAt = {NOW_MS}, workflowHolder = msg-2, createCommandAt = {ACCEPTED_MS}, requestId = msg-2"),
            ),
            (
                removal,
                format!("SET workflowStartedAt = {NOW_MS}, workflowHolder = msg-3, removeCommandAt = {ACCEPTED_MS}"),
            ),
        ] {
            let names = request.expression_attribute_names();
            let values = request.expression_attribute_values();
            assert_eq!(
                bound(names, values, request.condition_expression()),
                condition
            );
            assert_eq!(bound(names, values, request.update_expression()), update);
            assert_eq!(request.key(), Some(&stream_key(&stored(&[]).stream)));
        }
    }

    #[tokio::test]
    async fn late_command_keeps_the_newest_acceptance_time() {
        let newest = ACCEPTED_MS + 500;
        let record = stored(&[(CREATE_COMMAND_AT, newest), (REMOVE_COMMAND_AT, newest)]);
        let activation = captured_update(async |ddb| {
            hold_for_activation(
                &ddb,
                "streams",
                &record,
                "msg-2",
                at(ACCEPTED_MS),
                at(NOW_MS),
            )
            .await
        })
        .await;
        let removal = captured_update(async |ddb| {
            hold_for_removal(
                &ddb,
                "streams",
                &record,
                "msg-3",
                at(ACCEPTED_MS),
                at(NOW_MS),
            )
            .await
        })
        .await;

        for request in [activation, removal] {
            let condition = bound(
                request.expression_attribute_names(),
                request.expression_attribute_values(),
                request.condition_expression(),
            );
            assert!(
                condition.ends_with(&format!(
                    "AND createCommandAt = {newest} AND removeCommandAt = {newest}"
                )),
                "a stale snapshot must not take the record: {condition}"
            );
            assert_eq!(
                request.expression_attribute_values().unwrap()[":command"],
                n(newest)
            );
        }
    }
}
