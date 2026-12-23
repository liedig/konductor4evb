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
