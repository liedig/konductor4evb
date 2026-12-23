use std::collections::HashMap;

use anyhow::{anyhow, Context, Result};
use aws_sdk_dynamodb::operation::update_item::UpdateItemError;
use aws_sdk_dynamodb::types::{AttributeValue, ReturnValue};
use chrono::Utc;

use crate::dynamodb::s;
use crate::streams::{EnvStream, EventStream};

use super::{env_stream_to_attr, PK, SK};

fn number(value: i64) -> AttributeValue {
    AttributeValue::N(value.to_string())
}

fn stored_enabled(
    attributes: Option<HashMap<String, AttributeValue>>,
    environment: &str,
) -> Result<bool> {
    attributes
        .as_ref()
        .and_then(|item| item.get("environments"))
        .and_then(|value| value.as_m().ok())
        .and_then(|environments| environments.get(environment))
        .and_then(|value| value.as_m().ok())
        .and_then(|entry| entry.get("enabled"))
        .and_then(|value| value.as_bool().ok())
        .copied()
        .ok_or_else(|| anyhow!("materialize merge returned no stored enabled value"))
}

fn existing_entry_expression(entry: &EnvStream) -> (String, Vec<(&'static str, AttributeValue)>) {
    let mut set = vec![
        "environments.#env.ruleName = :ruleName".to_string(),
        "environments.#env.status = :status".to_string(),
        "updatedAt = :now".to_string(),
    ];
    let mut remove = Vec::new();
    let mut values = vec![
        (":ruleName", s(&entry.rule_name)),
        (":status", s(entry.status.as_str())),
        (":now", s(&Utc::now().to_rfc3339())),
    ];
    if let Some(version) = entry.pinned_version {
        set.push("environments.#env.pinnedVersion = :pinnedVersion".to_string());
        values.push((":pinnedVersion", number(version)));
    } else {
        remove.push("environments.#env.pinnedVersion");
    }
    if let Some(arn) = &entry.rule_arn {
        set.push("environments.#env.ruleArn = :ruleArn".to_string());
        values.push((":ruleArn", s(arn)));
    } else {
        remove.push("environments.#env.ruleArn");
    }
    if let Some(detail) = &entry.error_detail {
        set.push("environments.#env.errorDetail = :errorDetail".to_string());
        values.push((":errorDetail", s(detail)));
    } else {
        remove.push("environments.#env.errorDetail");
    }
    let mut expression = format!("SET {}", set.join(", "));
    if !remove.is_empty() {
        expression.push_str(&format!(" REMOVE {}", remove.join(", ")));
    }
    (expression, values)
}

/// Merges a materialized environment while leaving existing desired state alone.
///
/// The existing-entry path is attempted first without a read. If its condition
/// fails, one whole-entry write handles a previously absent environment and
/// includes the input `enabled` value. The returned Boolean is the stored
/// `enabled` value for an existing entry, or `None` for a newly created entry.
pub async fn merge_env_stream(
    ddb: &aws_sdk_dynamodb::Client,
    table: &str,
    producer_domain: &str,
    schema_name: &str,
    consumer_domain: &str,
    environment: &str,
    entry: &EnvStream,
) -> Result<Option<bool>> {
    let (expression, values) = existing_entry_expression(entry);
    let mut update = ddb
        .update_item()
        .table_name(table)
        .key(PK, s(producer_domain))
        .key(SK, s(&EventStream::sort_key(schema_name, consumer_domain)))
        .update_expression(expression)
        .condition_expression("attribute_exists(environments.#env)")
        .expression_attribute_names("#env", environment)
        .return_values(ReturnValue::AllNew);
    for (name, value) in values {
        update = update.expression_attribute_values(name, value);
    }
    match update.send().await {
        Ok(output) => return stored_enabled(output.attributes, environment).map(Some),
        Err(error)
            if matches!(
                error.as_service_error(),
                Some(UpdateItemError::ConditionalCheckFailedException(_))
            ) => {}
        Err(error) => {
            return Err(error).context("failed to merge existing materialized stream entry");
        }
    }

    ddb.update_item()
        .table_name(table)
        .key(PK, s(producer_domain))
        .key(SK, s(&EventStream::sort_key(schema_name, consumer_domain)))
        .update_expression("SET environments.#env = :entry, updatedAt = :now")
        .condition_expression("attribute_not_exists(environments.#env)")
        .expression_attribute_names("#env", environment)
        .expression_attribute_values(":entry", env_stream_to_attr(entry))
        .expression_attribute_values(":now", s(&Utc::now().to_rfc3339()))
        .send()
        .await
        .context("failed to create materialized stream entry after conditional fallback")?;
    Ok(None)
}
#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use aws_sdk_dynamodb::operation::update_item::{UpdateItemError, UpdateItemOutput};
    use aws_sdk_dynamodb::types::error::ConditionalCheckFailedException;
    use aws_sdk_dynamodb::types::AttributeValue;
    use aws_smithy_mocks::{mock, mock_client, RuleMode};

    use crate::streams::{EnvStream, StreamStatus};
    use crate::streams_db::merge_env_stream;

    fn entry() -> EnvStream {
        EnvStream {
            pinned_version: None,
            rule_name: "checkout-OrderNotification".to_string(),
            rule_arn: None,
            enabled: true,
            status: StreamStatus::AwaitingPromotion,
            error_detail: None,
        }
    }

    fn existing_item(enabled: bool) -> HashMap<String, AttributeValue> {
        HashMap::from([(
            "environments".to_string(),
            AttributeValue::M(HashMap::from([(
                "staging".to_string(),
                AttributeValue::M(HashMap::from([(
                    "enabled".to_string(),
                    AttributeValue::Bool(enabled),
                )])),
            )])),
        )])
    }

    async fn merge(ddb: &aws_sdk_dynamodb::Client) -> anyhow::Result<Option<bool>> {
        merge_env_stream(
            ddb,
            "konductor-event-streams",
            "orders",
            "acme-orders@OrderNotification",
            "checkout",
            "staging",
            &entry(),
        )
        .await
    }

    #[tokio::test]
    async fn existing_materialization_merges_fields_without_enabled() {
        let attributes = existing_item(false);
        let merge_rule = mock!(aws_sdk_dynamodb::Client::update_item)
            .match_requests(|req| {
                let expression = req.update_expression().unwrap_or_default();
                req.condition_expression() == Some("attribute_exists(environments.#env)")
                    && expression.contains("environments.#env.status = :status")
                    && expression.contains("environments.#env.ruleName = :ruleName")
                    && expression.contains("REMOVE environments.#env.pinnedVersion")
                    && expression.contains("environments.#env.ruleArn")
                    && expression.contains("environments.#env.errorDetail")
                    && !expression.contains("environments.#env.enabled")
                    && !req
                        .expression_attribute_values()
                        .is_some_and(|values| values.contains_key(":enabled"))
            })
            .then_output(move || {
                UpdateItemOutput::builder()
                    .set_attributes(Some(attributes.clone()))
                    .build()
            });
        let ddb = mock_client!(aws_sdk_dynamodb, &[&merge_rule]);

        assert_eq!(merge(&ddb).await.unwrap(), Some(false));
        assert_eq!(merge_rule.num_calls(), 1);
    }

    #[tokio::test]
    async fn absent_materialization_falls_back_to_whole_entry_with_enabled() {
        let existing = mock!(aws_sdk_dynamodb::Client::update_item)
            .match_requests(|req| {
                req.condition_expression() == Some("attribute_exists(environments.#env)")
            })
            .then_error(|| {
                UpdateItemError::ConditionalCheckFailedException(
                    ConditionalCheckFailedException::builder().build(),
                )
            });
        let absent = mock!(aws_sdk_dynamodb::Client::update_item)
            .match_requests(|req| {
                req.condition_expression() == Some("attribute_not_exists(environments.#env)")
                    && req.update_expression()
                        == Some("SET environments.#env = :entry, updatedAt = :now")
                    && req
                        .expression_attribute_values()
                        .and_then(|values| values.get(":entry"))
                        .and_then(|value| value.as_m().ok())
                        .and_then(|entry| entry.get("enabled"))
                        .and_then(|value| value.as_bool().ok())
                        == Some(&true)
            })
            .then_output(|| UpdateItemOutput::builder().build());
        let ddb = mock_client!(
            aws_sdk_dynamodb,
            RuleMode::Sequential,
            &[&existing, &absent]
        );

        assert_eq!(merge(&ddb).await.unwrap(), None);
        assert_eq!(existing.num_calls(), 1);
        assert_eq!(absent.num_calls(), 1);
    }

    #[tokio::test]
    async fn materialization_merge_stops_after_a_second_condition_failure() {
        let rule = mock!(aws_sdk_dynamodb::Client::update_item)
            .then_error(|| {
                UpdateItemError::ConditionalCheckFailedException(
                    ConditionalCheckFailedException::builder().build(),
                )
            });
        let ddb = mock_client!(aws_sdk_dynamodb, RuleMode::MatchAny, &[&rule]);

        assert!(merge(&ddb).await.is_err());
        assert_eq!(rule.num_calls(), 2);
    }
}
