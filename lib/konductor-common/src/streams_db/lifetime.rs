//! Guards that keep a create or unsubscribe command from acting on another
//! subscription with the same identity.
//!
//! A subscription ID is reused when a consumer unsubscribes and subscribes
//! again, so the ID alone cannot tell the two subscriptions apart.

use std::collections::HashMap;

use anyhow::{Context, Result};
use aws_sdk_dynamodb::operation::put_item::PutItemError;
use aws_sdk_dynamodb::operation::update_item::UpdateItemError;
use aws_sdk_dynamodb::types::AttributeValue;
use chrono::{DateTime, Utc};

use super::{get_n, item_to_stream, n, stream_to_item, PK, SK};
use crate::dynamodb::{get_s, s};
use crate::streams::{EventStream, StreamStatus};

/// Epoch milliseconds at which an unsubscribe took the record. The removal
/// workflow deletes it when it marks the record `REMOVED`.
pub const REMOVAL_STARTED_AT: &str = "removalStartedAt";

/// How long an unsubscribe keeps other creates and unsubscribes off a record.
///
/// It covers the handler timeout plus the removal workflow timeout, so no
/// removal is still deleting rules once it lapses. It also lapses before SQS
/// redelivers the command, so a retry is not blocked by its own first attempt.
pub const REMOVAL_HOLD_SECONDS: i64 = 150;

/// A stored subscription with the attributes that guard its lifetime.
#[derive(Debug, Clone)]
pub struct StoredStream {
    pub stream: EventStream,
    created_at: String,
    removal_started_at: Option<i64>,
}

impl StoredStream {
    /// Whether a removal could still be deleting this subscription's rules.
    pub fn removal_in_progress(&self, now: DateTime<Utc>) -> bool {
        self.removal_started_at
            .is_some_and(|started| started > lapsed_before(now))
    }
}

fn lapsed_before(now: DateTime<Utc>) -> i64 {
    now.timestamp_millis() - REMOVAL_HOLD_SECONDS * 1_000
}

fn stored_stream(item: &HashMap<String, AttributeValue>) -> Option<StoredStream> {
    Some(StoredStream {
        stream: item_to_stream(item)?,
        created_at: get_s(item, "createdAt")?,
        removal_started_at: get_n(item, REMOVAL_STARTED_AT),
    })
}

/// Reads a subscription with strong consistency, because the caller decides
/// from its status whether to start a workflow.
pub async fn get_stored_stream(
    ddb: &aws_sdk_dynamodb::Client,
    table: &str,
    producer_domain: &str,
    schema_name: &str,
    consumer_domain: &str,
) -> Result<Option<StoredStream>> {
    let output = ddb
        .get_item()
        .table_name(table)
        .key(PK, s(producer_domain))
        .key(SK, s(&EventStream::sort_key(schema_name, consumer_domain)))
        .consistent_read(true)
        .send()
        .await
        .context("failed to get event stream record")?;
    Ok(output.item.as_ref().and_then(stored_stream))
}

/// Writes a new subscription unless a live one exists or a removal could
/// still be deleting the previous one's rules. Returns whether it was written.
pub async fn create_stream(
    ddb: &aws_sdk_dynamodb::Client,
    table: &str,
    stream: &EventStream,
    now: DateTime<Utc>,
) -> Result<bool> {
    let result = ddb
        .put_item()
        .table_name(table)
        .set_item(Some(stream_to_item(stream)))
        .condition_expression(
            "attribute_not_exists(#pk) OR (NOT (#status IN (:active, :pending)) AND (attribute_not_exists(#removal) OR #removal <= :lapsed))",
        )
        .expression_attribute_names("#pk", PK)
        .expression_attribute_names("#status", "status")
        .expression_attribute_names("#removal", REMOVAL_STARTED_AT)
        .expression_attribute_values(":active", s(StreamStatus::Active.as_str()))
        .expression_attribute_values(":pending", s(StreamStatus::Pending.as_str()))
        .expression_attribute_values(":lapsed", n(lapsed_before(now)))
        .send()
        .await;
    match result {
        Ok(_) => Ok(true),
        Err(error)
            if matches!(
                error.as_service_error(),
                Some(PutItemError::ConditionalCheckFailedException(_))
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error).context("failed to create event stream record"),
    }
}

/// Reserves exactly the subscription that was read for one removal. Returns
/// `false` when it was replaced or removed, or another removal holds it.
pub async fn hold_for_removal(
    ddb: &aws_sdk_dynamodb::Client,
    table: &str,
    stored: &StoredStream,
    now: DateTime<Utc>,
) -> Result<bool> {
    let stream = &stored.stream;
    let result = ddb
        .update_item()
        .table_name(table)
        .key(PK, s(&stream.producer_domain))
        .key(
            SK,
            s(&EventStream::sort_key(
                &stream.schema_name,
                &stream.consumer_domain,
            )),
        )
        .update_expression("SET #removal = :now")
        .condition_expression(
            "#createdAt = :createdAt AND #status <> :removed AND (attribute_not_exists(#removal) OR #removal <= :lapsed)",
        )
        .expression_attribute_names("#removal", REMOVAL_STARTED_AT)
        .expression_attribute_names("#createdAt", "createdAt")
        .expression_attribute_names("#status", "status")
        .expression_attribute_values(":now", n(now.timestamp_millis()))
        .expression_attribute_values(":createdAt", s(&stored.created_at))
        .expression_attribute_values(":removed", s(StreamStatus::Removed.as_str()))
        .expression_attribute_values(":lapsed", n(lapsed_before(now)))
        .send()
        .await;
    match result {
        Ok(_) => Ok(true),
        Err(error)
            if matches!(
                error.as_service_error(),
                Some(UpdateItemError::ConditionalCheckFailedException(_))
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error).context("failed to hold event stream record for removal"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored(removal_started_at: Option<i64>) -> StoredStream {
        let mut item = HashMap::from([
            (PK.to_string(), s("orders")),
            ("consumerDomain".to_string(), s("checkout")),
            ("source".to_string(), s("acme-orders")),
            ("detailType".to_string(), s("OrderNotification")),
            ("schemaName".to_string(), s("acme-orders@OrderNotification")),
            ("status".to_string(), s("ACTIVE")),
            ("createdAt".to_string(), s("2026-12-30T09:00:00.120Z")),
            ("updatedAt".to_string(), s("2026-12-30T09:00:05Z")),
        ]);
        if let Some(started) = removal_started_at {
            item.insert(REMOVAL_STARTED_AT.to_string(), n(started));
        }
        stored_stream(&item).unwrap()
    }

    #[test]
    fn removal_holds_the_record_until_the_hold_lapses() {
        let now: DateTime<Utc> = "2026-12-30T10:00:00Z".parse().unwrap();
        let at = |seconds_ago: i64| Some(now.timestamp_millis() - seconds_ago * 1_000);

        assert!(!stored(None).removal_in_progress(now));
        assert!(stored(at(0)).removal_in_progress(now));
        assert!(stored(at(REMOVAL_HOLD_SECONDS - 1)).removal_in_progress(now));
        assert!(!stored(at(REMOVAL_HOLD_SECONDS)).removal_in_progress(now));
    }

    #[test]
    fn stored_creation_time_keeps_its_exact_text_for_the_hold_condition() {
        assert_eq!(stored(None).created_at, "2026-12-30T09:00:00.120Z");
    }
}
