use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use lambda_runtime::{Error, LambdaEvent};
use serde_json::{json, Value};
use std::env;
use std::time::Duration;

use crate::subscribe;
use crate::unsubscribe;
use crate::update_state;
use konductor_common::entitlement_store::EntitlementStore;
use konductor_common::envelope::published_at_from_sent_timestamp;
use konductor_common::error::ControlPlaneError;
use konductor_common::grant_engine::DynamoGrantEngine;
use konductor_common::grant_store::BindingStore;
use konductor_common::principal::TrustedPrincipal;
use konductor_common::principal_context::sqs_attribute_map;
use konductor_common::subscription_transition::sdk::{
    transition_retry_config, transition_timeout_config,
};

pub struct Clients {
    pub ddb: aws_sdk_dynamodb::Client,
    pub eb: aws_sdk_eventbridge::Client,
    pub sfn: aws_sdk_sfn::Client,
    pub lambda: aws_sdk_lambda::Client,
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
            sfn: aws_sdk_sfn::Client::new(config),
            lambda: aws_sdk_lambda::Client::new(config),
        }
    }
}

pub async fn handle(clients: &Clients, event: LambdaEvent<Value>) -> Result<Value, Error> {
    let deadline_ms = event.context.deadline;
    let remaining = || {
        Duration::from_millis(
            deadline_ms.saturating_sub(chrono::Utc::now().timestamp_millis().max(0) as u64),
        )
    };
    let records = event
        .payload
        .get("Records")
        .and_then(|r| r.as_array())
        .context("missing Records array")?;

    let mut batch_item_failures = Vec::new();

    for record in records {
        let Some(message_id) = record.get("messageId").and_then(|v| v.as_str()) else {
            tracing::error!("skipping SQS record without messageId");
            continue;
        };

        if let Err(e) = process_record(clients, record, message_id, &remaining).await {
            tracing::error!(error = %e, message_id, "record processing failed; reporting for retry");
            batch_item_failures.push(json!({ "itemIdentifier": message_id }));
        }
    }

    Ok(json!({ "batchItemFailures": batch_item_failures }))
}

async fn process_record(
    clients: &Clients,
    record: &Value,
    message_id: &str,
    remaining: konductor_common::subscription_transition::RemainingTime<'_>,
) -> Result<()> {
    let http_method = record
        .get("messageAttributes")
        .and_then(|a| a.get("HttpMethod"))
        .and_then(|m| m.get("stringValue"))
        .and_then(|v| v.as_str())
        .context("missing messageAttributes.HttpMethod.stringValue")?;

    let route = record
        .get("messageAttributes")
        .and_then(|a| a.get("Resource"))
        .and_then(|m| m.get("stringValue"))
        .and_then(|v| v.as_str())
        .context("missing messageAttributes.Resource.stringValue")?;

    let body_str = record
        .get("body")
        .and_then(|b| b.as_str())
        .context("missing SQS record body")?;

    let attributes = sqs_attribute_map(record);
    let principal = TrustedPrincipal::from_sqs_attributes(&attributes)
        .context("invalid trusted-principal envelope")?;

    let bindings_table = env::var("BINDINGS_TABLE").context("BINDINGS_TABLE not set")?;
    let entitlements_table =
        env::var("ENTITLEMENTS_TABLE").context("ENTITLEMENTS_TABLE not set")?;
    let authorizer = DynamoGrantEngine::new(
        BindingStore::new(clients.ddb.clone(), bindings_table),
        EntitlementStore::new(clients.ddb.clone(), entitlements_table),
    );

    match (http_method, route) {
        ("POST", "/subscriptions") => {
            let message: subscribe::SubscribeMessage =
                serde_json::from_str(body_str).context("invalid SubscribeMessage")?;
            subscribe::handle(
                clients,
                &authorizer,
                &message,
                &principal,
                message_id,
                accepted_at(record)?,
            )
            .await
        }
        ("POST", "/subscriptions/state") => {
            let message: update_state::UpdateStateMessage =
                serde_json::from_str(body_str).context("invalid UpdateStateMessage")?;
            update_state::handle(
                clients,
                &authorizer,
                record,
                &message,
                &principal,
                message_id,
                remaining,
            )
            .await
        }
        ("DELETE", "/subscriptions/{subscriptionId}") => {
            let message: unsubscribe::UnsubscribeMessage =
                serde_json::from_str(body_str).context("invalid UnsubscribeMessage")?;
            unsubscribe::handle(
                clients,
                &authorizer,
                &message,
                &principal,
                message_id,
                accepted_at(record)?,
            )
            .await
        }
        _ => Err(ControlPlaneError::ValidationException {
            message: format!("unrecognised subscription command: {http_method} {route}"),
            reason: konductor_common::error::ValidationExceptionReason::UnknownOperation,
            field_list: None,
        }
        .into()),
    }
}

/// When SQS accepted the command. Redelivery keeps this time, so it orders
/// creates and unsubscribes however long they waited or were retried.
fn accepted_at(record: &Value) -> Result<DateTime<Utc>> {
    record
        .get("attributes")
        .and_then(|a| a.get("SentTimestamp"))
        .and_then(|v| v.as_str())
        .and_then(|v| published_at_from_sent_timestamp(v).ok())
        .context("missing or invalid attributes.SentTimestamp")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use aws_sdk_dynamodb::operation::get_item::GetItemOutput;
    use aws_sdk_dynamodb::operation::put_item::{PutItemError, PutItemOutput};
    use aws_sdk_dynamodb::operation::query::{QueryError, QueryOutput};
    use aws_sdk_dynamodb::operation::update_item::{
        UpdateItemError, UpdateItemInput, UpdateItemOutput,
    };
    use aws_sdk_dynamodb::types::error::{
        ConditionalCheckFailedException, ResourceNotFoundException,
    };
    use aws_sdk_dynamodb::types::AttributeValue;
    use aws_sdk_eventbridge::operation::disable_rule::DisableRuleOutput;
    use aws_sdk_eventbridge::operation::enable_rule::EnableRuleOutput;
    use aws_sdk_eventbridge::operation::put_events::PutEventsOutput;
    use aws_sdk_lambda::operation::invoke::InvokeOutput;
    use aws_sdk_lambda::primitives::Blob;
    use aws_sdk_sfn::operation::start_execution::{StartExecutionError, StartExecutionOutput};
    use aws_smithy_mocks::{mock, mock_client, Rule, RuleMode};
    use lambda_runtime::Context as LambdaContext;

    use konductor_common::dynamodb::s;
    use konductor_common::entitlement::{Entitlement, ScopePattern};
    use konductor_common::entitlement_store::entitlement_to_item;
    use konductor_common::grant::{BindingPrincipal, ResourceRole, RoleBinding};
    use konductor_common::grant_store::binding_to_item;
    use konductor_common::streams::{EnvStream, EventStream, StreamStatus};
    use konductor_common::streams_db::stream_to_item;

    #[derive(Debug, Clone)]
    struct StalledHttpClient {
        inner: aws_sdk_dynamodb::config::SharedHttpClient,
    }

    impl StalledHttpClient {
        fn new() -> Self {
            Self {
                inner: aws_smithy_mocks::create_mock_http_client(),
            }
        }
    }

    impl aws_smithy_runtime_api::client::http::HttpClient for StalledHttpClient {
        fn http_connector(
            &self,
            settings: &aws_smithy_runtime_api::client::http::HttpConnectorSettings,
            components: &aws_smithy_runtime_api::client::runtime_components::RuntimeComponents,
        ) -> aws_smithy_runtime_api::client::http::SharedHttpConnector {
            aws_smithy_runtime_api::client::http::SharedHttpConnector::new(StalledConnector {
                inner: self.inner.http_connector(settings, components),
            })
        }
    }

    #[derive(Debug)]
    struct StalledConnector {
        inner: aws_smithy_runtime_api::client::http::SharedHttpConnector,
    }

    impl aws_smithy_runtime_api::client::http::HttpConnector for StalledConnector {
        fn call(
            &self,
            request: aws_smithy_runtime_api::client::orchestrator::HttpRequest,
        ) -> aws_smithy_runtime_api::client::http::HttpConnectorFuture {
            let inner = self.inner.clone();
            aws_smithy_runtime_api::client::http::HttpConnectorFuture::new(async move {
                tokio::time::sleep(Duration::from_secs(10)).await;
                inner.call(request).await
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn clients_bound_stalled_dynamodb_calls_to_the_transition_timeout() {
        let config = aws_config::SdkConfig::builder()
            .behavior_version(aws_sdk_dynamodb::config::BehaviorVersion::latest())
            .region(aws_sdk_dynamodb::config::Region::new("us-east-1"))
            .credentials_provider(aws_sdk_dynamodb::config::SharedCredentialsProvider::new(
                aws_sdk_dynamodb::config::Credentials::new("test", "test", None, None, "test"),
            ))
            .http_client(StalledHttpClient::new())
            .build();
        let clients = Clients::new(&config);
        let started = tokio::time::Instant::now();

        let result = clients
            .ddb
            .get_item()
            .table_name("streams")
            .key("PK", AttributeValue::S("orders".to_string()))
            .send()
            .await;

        assert!(result.is_err());
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_secs(3),
            "returned before the operation timeout: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(4),
            "waited beyond the operation timeout: {elapsed:?}"
        );
    }
    const ACCOUNT: &str = "111122223333";
    const SENT_MS: i64 = 1_700_000_001_000;

    static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    async fn set_env() -> tokio::sync::MutexGuard<'static, ()> {
        let guard = ENV_LOCK.lock().await;
        std::env::set_var("DOMAINS_TABLE", "domains");
        std::env::set_var("EVENT_STREAMS_TABLE", "streams");
        std::env::set_var("KONDUKTOR_EVENT_BUS", "konductor-bus");
        std::env::set_var("ORGANIZATION", "acme");
        std::env::set_var("BINDINGS_TABLE", "bindings");
        std::env::set_var("ENTITLEMENTS_TABLE", "entitlements");
        std::env::set_var("SUBSCRIPTIONS_MAX_RECEIVE_COUNT", "3");
        std::env::set_var(
            "ACTIVATE_SUBSCRIPTION_STATE_MACHINE_ARN",
            "arn:aws:states:us-east-1:123:stateMachine:activate",
        );
        std::env::set_var(
            "REMOVE_SUBSCRIPTION_STATE_MACHINE_ARN",
            "arn:aws:states:us-east-1:123:stateMachine:remove",
        );
        std::env::set_var(
            "MATERIALIZE_FUNCTION_ARN",
            "arn:aws:lambda:us-east-1:123:function:materialize",
        );
        guard
    }

    fn iam_envelope(method: &str, route: &str) -> Value {
        json!({
            "HttpMethod": { "stringValue": method },
            "Resource": { "stringValue": route },
            "PrincipalVersion": { "stringValue": "1" },
            "AuthMechanism": { "stringValue": "iam" },
            "AccountId": { "stringValue": ACCOUNT }
        })
    }

    fn oauth_admin_envelope(method: &str, route: &str) -> Value {
        json!({
            "HttpMethod": { "stringValue": method },
            "Resource": { "stringValue": route },
            "PrincipalVersion": { "stringValue": "1" },
            "AuthMechanism": { "stringValue": "oauth" },
            "PrincipalId": { "stringValue": "a1b2c3d4-1111" },
            "Issuer": { "stringValue": "https://cognito-idp.example/pool" },
            "ClientId": { "stringValue": "client123" },
            "GlobalRoles": { "stringValue": "[\"platform-admin\"]" },
            "TeamGroups": { "stringValue": "[]" }
        })
    }

    fn sqs_event(records: Vec<Value>) -> LambdaEvent<Value> {
        let mut context = LambdaContext::default();
        context.deadline = (Utc::now() + chrono::Duration::seconds(30)).timestamp_millis() as u64;
        LambdaEvent::new(json!({ "Records": records }), context)
    }

    fn record(id: &str, mut attrs: Value, body: Value) -> Value {
        attrs["RequestTimeEpoch"] = json!({
            "dataType": "String",
            "stringValue": "1700000000000"
        });
        json!({
            "messageId": id,
            "body": body.to_string(),
            "messageAttributes": attrs,
            "attributes": {
                "SentTimestamp": SENT_MS.to_string(),
                "ApproximateReceiveCount": "1"
            }
        })
    }

    fn subscriber_binding_item(domain: &str) -> HashMap<String, AttributeValue> {
        let binding = RoleBinding::new(
            "rb-test-1",
            BindingPrincipal::aws_account(ACCOUNT).unwrap(),
            ResourceRole::Subscriber,
            domain,
            Utc::now(),
            "test",
        )
        .unwrap();
        binding_to_item(&binding)
    }

    fn binding_rule(domain: &str) -> Rule {
        let item = subscriber_binding_item(domain);
        mock!(aws_sdk_dynamodb::Client::get_item)
            .match_requests(|req| req.key().map(|k| k.contains_key("PK")).unwrap_or(false))
            .then_output(move || {
                GetItemOutput::builder()
                    .set_item(Some(item.clone()))
                    .build()
            })
    }

    fn no_binding_rule() -> Rule {
        mock!(aws_sdk_dynamodb::Client::get_item)
            .match_requests(|req| req.key().map(|k| k.contains_key("PK")).unwrap_or(false))
            .then_output(|| GetItemOutput::builder().build())
    }

    fn domain_item(name: &str, status: &str) -> GetItemOutput {
        GetItemOutput::builder()
            .item("domainName", s(name))
            .item("ownerAccountId", s(ACCOUNT))
            .item("status", s(status))
            .item("environments", AttributeValue::L(vec![s("dev"), s("prod")]))
            .build()
    }

    fn domain_rule(name: &'static str) -> Rule {
        mock!(aws_sdk_dynamodb::Client::get_item)
            .match_requests(move |req| {
                req.key()
                    .and_then(|k| k.get("domainName"))
                    .and_then(|v| v.as_s().ok())
                    .map(|v| v == name)
                    .unwrap_or(false)
            })
            .then_output(move || domain_item(name, "ACTIVE"))
    }

    fn empty_stream_rule() -> Rule {
        mock!(aws_sdk_dynamodb::Client::get_item)
            .match_requests(|req| {
                req.key()
                    .map(|k| k.contains_key("producerDomain"))
                    .unwrap_or(false)
            })
            .then_output(|| GetItemOutput::builder().build())
    }

    fn stream_item_with_env(
        status: StreamStatus,
        enabled: bool,
    ) -> HashMap<String, AttributeValue> {
        let mut environments = HashMap::new();
        environments.insert(
            "prod".to_string(),
            EnvStream {
                pinned_version: None,
                rule_name: "checkout-OrderNotification".to_string(),
                rule_arn: None,
                enabled,
                status,
                error_detail: None,
            },
        );
        let stream = EventStream {
            producer_domain: "orders".to_string(),
            consumer_domain: "checkout".to_string(),
            source: "acme-orders".to_string(),
            detail_type: "OrderNotification".to_string(),
            schema_name: "acme-orders@OrderNotification".to_string(),
            status: StreamStatus::Active,
            error_detail: None,
            environments,
            upgrade_events: None,
            request_id: None,
            created_at: chrono::DateTime::from_timestamp_millis(SENT_MS - 60_000).unwrap(),
            updated_at: Utc::now(),
            removed_at: None,
            expires_at: None,
        };
        stream_to_item(&stream)
    }

    fn active_stream_item() -> HashMap<String, AttributeValue> {
        stream_item_with_env(StreamStatus::Active, false)
    }

    fn with_fence(
        mut item: HashMap<String, AttributeValue>,
        environment: &str,
        command_at: i64,
    ) -> HashMap<String, AttributeValue> {
        item.insert(
            "stateCommandAt".to_string(),
            AttributeValue::M(HashMap::from([(
                environment.to_string(),
                AttributeValue::N(command_at.to_string()),
            )])),
        );
        item
    }

    fn add_environment(
        item: &mut HashMap<String, AttributeValue>,
        environment: &str,
        status: StreamStatus,
        enabled: bool,
    ) {
        let mut environments = item["environments"].as_m().unwrap().clone();
        environments.insert(
            environment.to_string(),
            konductor_common::streams_db::env_stream_to_attr(&EnvStream {
                pinned_version: None,
                rule_name: format!("checkout-{environment}-OrderNotification"),
                rule_arn: None,
                enabled,
                status,
                error_detail: None,
            }),
        );
        item.insert("environments".to_string(), AttributeValue::M(environments));
    }

    fn stream_rule(item: HashMap<String, AttributeValue>) -> Rule {
        mock!(aws_sdk_dynamodb::Client::get_item)
            .match_requests(|req| {
                req.key()
                    .map(|k| k.contains_key("producerDomain"))
                    .unwrap_or(false)
            })
            .then_output(move || {
                GetItemOutput::builder()
                    .set_item(Some(item.clone()))
                    .build()
            })
    }

    fn active_stream_rule() -> Rule {
        stream_rule(active_stream_item())
    }

    fn stateful_stream_rules(
        item: HashMap<String, AttributeValue>,
    ) -> (Rule, Rule, Arc<Mutex<HashMap<String, AttributeValue>>>) {
        let state = Arc::new(Mutex::new(item));
        let read_state = state.clone();
        let read = mock!(aws_sdk_dynamodb::Client::get_item)
            .match_requests(|req| {
                req.key()
                    .map(|key| key.contains_key("producerDomain"))
                    .unwrap_or(false)
            })
            .then_output(move || {
                GetItemOutput::builder()
                    .set_item(Some(read_state.lock().unwrap().clone()))
                    .build()
            });
        let write_state = state.clone();
        let write = mock!(aws_sdk_dynamodb::Client::update_item)
            .match_requests(move |req| {
                if req.table_name() != Some("streams") {
                    return false;
                }
                let mut item = write_state.lock().unwrap();
                let values = req.expression_attribute_values().unwrap();
                let version = values[":version"].as_s().unwrap();
                assert_eq!(item["updatedAt"].as_s().unwrap(), version);
                let environment = req.expression_attribute_names().unwrap()["#env"].clone();
                let mut environments = item["environments"].as_m().unwrap().clone();
                let mut entry = environments[&environment].as_m().unwrap().clone();
                entry.insert("enabled".to_string(), values[":enabled"].clone());
                environments.insert(environment.clone(), AttributeValue::M(entry));
                item.insert("environments".to_string(), AttributeValue::M(environments));
                item.insert("updatedAt".to_string(), values[":now"].clone());
                if let Some(map) = values.get(":map") {
                    item.insert("stateCommandAt".to_string(), map.clone());
                }
                if let Some(time) = values.get(":time") {
                    let mut fences = item
                        .get("stateCommandAt")
                        .and_then(|value| value.as_m().ok())
                        .cloned()
                        .unwrap_or_default();
                    fences.insert(environment, time.clone());
                    item.insert("stateCommandAt".to_string(), AttributeValue::M(fences));
                }
                true
            })
            .then_output(|| UpdateItemOutput::builder().build());
        (read, write, state)
    }

    fn entitlements_rule(covering: bool) -> Rule {
        entitlements_rule_with_pattern(if covering { "*" } else { "" })
    }

    fn entitlements_rule_with_pattern(pattern: &str) -> Rule {
        let pattern = pattern.to_string();
        mock!(aws_sdk_dynamodb::Client::query)
            .match_requests(|req| {
                req.expression_attribute_values()
                    .and_then(|v| v.get(":pk"))
                    .and_then(|v| v.as_s().ok())
                    .map(|v| v.starts_with("CONSUMER#"))
                    .unwrap_or(false)
            })
            .then_output(move || {
                if pattern.is_empty() {
                    QueryOutput::builder().build()
                } else {
                    let entitlement = Entitlement::new(
                        "checkout",
                        "orders",
                        ScopePattern::new(pattern.clone()).unwrap(),
                        Utc::now(),
                        "test",
                    )
                    .unwrap();
                    QueryOutput::builder()
                        .set_items(Some(vec![entitlement_to_item(&entitlement)]))
                        .build()
                }
            })
    }

    fn put_stream_rule() -> Rule {
        mock!(aws_sdk_dynamodb::Client::put_item)
            .match_requests(|request| {
                request
                    .item()
                    .is_some_and(|item| !item.contains_key("stateCommandAt"))
            })
            .then_output(|| PutItemOutput::builder().build())
    }

    fn update_rule() -> Rule {
        mock!(aws_sdk_dynamodb::Client::update_item)
            .then_output(|| UpdateItemOutput::builder().build())
    }

    fn put_events_rule() -> Rule {
        mock!(aws_sdk_eventbridge::Client::put_events)
            .then_output(|| PutEventsOutput::builder().build())
    }

    fn capture_put_events() -> (Rule, Arc<Mutex<Vec<Value>>>) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let captured = events.clone();
        let rule = mock!(aws_sdk_eventbridge::Client::put_events)
            .match_requests(move |request| {
                let details = request
                    .entries()
                    .iter()
                    .filter_map(|entry| entry.detail())
                    .map(|detail| serde_json::from_str(detail).unwrap())
                    .collect::<Vec<Value>>();
                captured.lock().unwrap().extend(details);
                true
            })
            .then_output(|| PutEventsOutput::builder().build());
        (rule, events)
    }

    fn start_execution_rule() -> Rule {
        mock!(aws_sdk_sfn::Client::start_execution).then_output(|| {
            StartExecutionOutput::builder()
                .execution_arn("arn:aws:states:us-east-1:123:execution:activate:x")
                .start_date(aws_sdk_sfn::primitives::DateTime::from_secs(1_700_000_000))
                .build()
                .unwrap()
        })
    }

    fn clients(ddb_rules: &[&Rule], eb_rules: &[&Rule], sfn_rules: &[&Rule]) -> Clients {
        clients_with_lambda(ddb_rules, eb_rules, sfn_rules, &[])
    }

    fn clients_with_lambda(
        ddb_rules: &[&Rule],
        eb_rules: &[&Rule],
        sfn_rules: &[&Rule],
        lambda_rules: &[&Rule],
    ) -> Clients {
        Clients {
            ddb: mock_client!(aws_sdk_dynamodb, RuleMode::MatchAny, ddb_rules),
            eb: mock_client!(aws_sdk_eventbridge, RuleMode::MatchAny, eb_rules),
            sfn: mock_client!(aws_sdk_sfn, RuleMode::MatchAny, sfn_rules),
            lambda: mock_client!(aws_sdk_lambda, RuleMode::MatchAny, lambda_rules),
        }
    }

    fn sequenced_coverage_rules(second: Result<bool, ()>) -> (Rule, Rule) {
        let calls = Arc::new(AtomicUsize::new(0));
        let first_calls = calls.clone();
        let first = mock!(aws_sdk_dynamodb::Client::query)
            .match_requests(move |req| {
                req.table_name() == Some("entitlements")
                    && first_calls.fetch_add(1, Ordering::SeqCst) == 0
            })
            .then_output(|| {
                let entitlement = Entitlement::new(
                    "checkout",
                    "orders",
                    ScopePattern::new("*").unwrap(),
                    Utc::now(),
                    "test",
                )
                .unwrap();
                QueryOutput::builder()
                    .set_items(Some(vec![entitlement_to_item(&entitlement)]))
                    .build()
            });
        let second = match second {
            Ok(covered) => mock!(aws_sdk_dynamodb::Client::query)
                .match_requests(|req| req.table_name() == Some("entitlements"))
                .then_output(move || {
                    if covered {
                        let entitlement = Entitlement::new(
                            "checkout",
                            "orders",
                            ScopePattern::new("*").unwrap(),
                            Utc::now(),
                            "test",
                        )
                        .unwrap();
                        QueryOutput::builder()
                            .set_items(Some(vec![entitlement_to_item(&entitlement)]))
                            .build()
                    } else {
                        QueryOutput::builder().build()
                    }
                }),
            Err(()) => mock!(aws_sdk_dynamodb::Client::query)
                .match_requests(|req| req.table_name() == Some("entitlements"))
                .then_error(|| {
                    QueryError::ResourceNotFoundException(
                        ResourceNotFoundException::builder().build(),
                    )
                }),
        };
        (first, second)
    }

    fn update_body(environments: Value) -> Value {
        json!({
            "body": {
                "subscriptionId": "checkout.orders.OrderNotification",
                "consumerDomain": "checkout",
                "environments": environments
            }
        })
    }

    fn subscribe_body() -> Value {
        json!({
            "body": {
                "consumerDomain": "checkout",
                "producerDomain": "orders",
                "schemaName": "acme-orders@OrderNotification"
            }
        })
    }

    #[tokio::test]
    async fn unknown_command_is_reported_as_item_failure() {
        let _env_guard = set_env().await;
        let c = clients(&[], &[&put_events_rule()], &[]);
        let rec = record(
            "msg-1",
            iam_envelope("OPTIONS", "/subscriptions"),
            json!({}),
        );

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(
            result["batchItemFailures"],
            json!([{ "itemIdentifier": "msg-1" }])
        );
    }

    #[tokio::test]
    async fn unknown_route_is_reported_as_item_failure() {
        let _env_guard = set_env().await;
        let c = clients(&[], &[&put_events_rule()], &[]);
        let rec = record(
            "msg-2",
            iam_envelope("POST", "/subscriptions/nope"),
            json!({}),
        );

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(
            result["batchItemFailures"],
            json!([{ "itemIdentifier": "msg-2" }])
        );
    }

    #[tokio::test]
    async fn malformed_body_is_reported_as_item_failure() {
        let _env_guard = set_env().await;
        let c = clients(&[], &[&put_events_rule()], &[]);
        let rec = json!({
            "messageId": "msg-bad",
            "body": "not json {",
            "messageAttributes": iam_envelope("POST", "/subscriptions")
        });

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(
            result["batchItemFailures"],
            json!([{ "itemIdentifier": "msg-bad" }])
        );
    }

    #[tokio::test]
    async fn subscribe_without_binding_is_denied_without_retry() {
        let _env_guard = set_env().await;
        let c = clients(&[&no_binding_rule()], &[&put_events_rule()], &[]);
        let rec = record(
            "msg-deny",
            iam_envelope("POST", "/subscriptions"),
            subscribe_body(),
        );

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(result["batchItemFailures"], json!([]));
    }

    #[tokio::test]
    async fn subscribe_with_binding_and_entitlement_starts_workflow() {
        let _env_guard = set_env().await;
        let binding = binding_rule("checkout");
        let orders = domain_rule("orders");
        let checkout = domain_rule("checkout");
        let no_stream = empty_stream_rule();
        let entitlements = entitlements_rule(true);
        let put = put_stream_rule();
        let put_events = put_events_rule();
        let start = start_execution_rule();
        let c = clients(
            &[
                &binding,
                &orders,
                &checkout,
                &no_stream,
                &entitlements,
                &put,
            ],
            &[&put_events],
            &[&start],
        );
        let rec = record(
            "msg-sub",
            iam_envelope("POST", "/subscriptions"),
            subscribe_body(),
        );

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(result["batchItemFailures"], json!([]));
        assert_eq!(start.num_calls(), 1, "activation workflow must start");
    }

    #[tokio::test]
    async fn subscribe_without_entitlement_is_denied_before_workflow() {
        let _env_guard = set_env().await;
        let binding = binding_rule("checkout");
        let no_stream = empty_stream_rule();
        let entitlements = entitlements_rule(false);
        let put_events = put_events_rule();
        let start = start_execution_rule();
        let c = clients(
            &[&binding, &no_stream, &entitlements],
            &[&put_events],
            &[&start],
        );
        let rec = record(
            "msg-noent",
            iam_envelope("POST", "/subscriptions"),
            subscribe_body(),
        );

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(result["batchItemFailures"], json!([]));
        assert_eq!(start.num_calls(), 0, "uncovered subscribe must not start");
    }

    #[tokio::test]
    async fn platform_admin_subscribes_without_binding_when_entitlement_covers() {
        let _env_guard = set_env().await;
        let no_binding = no_binding_rule();
        let orders = domain_rule("orders");
        let checkout = domain_rule("checkout");
        let no_stream = empty_stream_rule();
        let entitlements = entitlements_rule(true);
        let put = put_stream_rule();
        let put_events = put_events_rule();
        let start = start_execution_rule();
        let c = clients(
            &[
                &no_binding,
                &orders,
                &checkout,
                &no_stream,
                &entitlements,
                &put,
            ],
            &[&put_events],
            &[&start],
        );
        let rec = record(
            "msg-admin",
            oauth_admin_envelope("POST", "/subscriptions"),
            subscribe_body(),
        );

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(result["batchItemFailures"], json!([]));
        assert_eq!(start.num_calls(), 1);
    }

    #[tokio::test]
    async fn invalid_update_command_time_emits_failed_without_a_write() {
        let _env_guard = set_env().await;
        let (put_events, events) = capture_put_events();
        let update = update_rule();
        let enable = mock!(aws_sdk_eventbridge::Client::enable_rule)
            .then_output(|| EnableRuleOutput::builder().build());
        let c = clients(&[&update], &[&put_events, &enable], &[]);
        let body = json!({
            "body": {
                "subscriptionId": "checkout.orders.OrderNotification",
                "consumerDomain": "checkout",
                "environments": { "prod": { "enabled": true } }
            }
        });
        let mut rec = record(
            "msg-invalid-time",
            iam_envelope("POST", "/subscriptions/state"),
            body,
        );
        rec["messageAttributes"]["RequestTimeEpoch"]["stringValue"] = json!("1700000006001");

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(result["batchItemFailures"], json!([]));
        assert_eq!(update.num_calls(), 0);
        assert_eq!(enable.num_calls(), 0);
        let events = events.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0]["subscriptionId"],
            "checkout.orders.OrderNotification"
        );
        assert_eq!(events[0]["reason"], "invalid command time");
        assert!(events[0]["failedAt"].is_string());
    }

    #[tokio::test]
    async fn enable_without_entitlement_fails_deterministically() {
        let _env_guard = set_env().await;
        let binding = binding_rule("checkout");
        let checkout = domain_rule("checkout");
        let stream = active_stream_rule();
        let entitlements = entitlements_rule(false);
        let put_events = put_events_rule();
        let enable = mock!(aws_sdk_eventbridge::Client::enable_rule)
            .then_output(|| EnableRuleOutput::builder().build());
        let c = clients(
            &[&binding, &checkout, &stream, &entitlements],
            &[&put_events, &enable],
            &[],
        );
        let body = json!({
            "body": {
                "subscriptionId": "checkout.orders.OrderNotification",
                "consumerDomain": "checkout",
                "environments": { "prod": { "enabled": true } }
            }
        });
        let rec = record(
            "msg-enable",
            iam_envelope("POST", "/subscriptions/state"),
            body,
        );

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(result["batchItemFailures"], json!([]));
        assert_eq!(
            enable.num_calls(),
            0,
            "uncovered enable must not flip the rule"
        );
    }

    #[tokio::test]
    async fn enable_with_binding_and_entitlement_flips_rule() {
        let _env_guard = set_env().await;
        let binding = binding_rule("checkout");
        let checkout = domain_rule("checkout");
        let (stream, update, state) = stateful_stream_rules(active_stream_item());
        let entitlements = entitlements_rule(true);
        let put_events = put_events_rule();
        let enable = mock!(aws_sdk_eventbridge::Client::enable_rule)
            .then_output(|| EnableRuleOutput::builder().build());
        let c = clients(
            &[&binding, &checkout, &stream, &entitlements, &update],
            &[&put_events, &enable],
            &[],
        );
        let body = json!({
            "body": {
                "subscriptionId": "checkout.orders.OrderNotification",
                "consumerDomain": "checkout",
                "environments": { "prod": { "enabled": true } }
            }
        });
        let rec = record(
            "msg-enable-ok",
            iam_envelope("POST", "/subscriptions/state"),
            body,
        );

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(result["batchItemFailures"], json!([]));
        assert_eq!(enable.num_calls(), 1);
        assert_eq!(update.num_calls(), 1);
        let item = state.lock().unwrap();
        assert_eq!(
            item["stateCommandAt"].as_m().unwrap()["prod"]
                .as_n()
                .unwrap(),
            "1700000000000"
        );
    }

    #[tokio::test]
    async fn disable_needs_binding_only_for_authorization() {
        let _env_guard = set_env().await;
        let binding = binding_rule("checkout");
        let checkout = domain_rule("checkout");
        let (stream, update, _state) = stateful_stream_rules(active_stream_item());
        let entitlements = entitlements_rule(true);
        let put_events = put_events_rule();
        let disable = mock!(aws_sdk_eventbridge::Client::disable_rule)
            .then_output(|| DisableRuleOutput::builder().build());
        let c = clients(
            &[&binding, &checkout, &stream, &entitlements, &update],
            &[&put_events, &disable],
            &[],
        );
        let body = json!({
            "body": {
                "subscriptionId": "checkout.orders.OrderNotification",
                "consumerDomain": "checkout",
                "environments": { "prod": { "enabled": false } }
            }
        });
        let rec = record(
            "msg-disable",
            iam_envelope("POST", "/subscriptions/state"),
            body,
        );

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(result["batchItemFailures"], json!([]));
        assert_eq!(disable.num_calls(), 1);
    }

    #[tokio::test]
    async fn pausing_an_awaiting_env_records_the_flag_without_eventbridge() {
        let _env_guard = set_env().await;
        let binding = binding_rule("checkout");
        let checkout = domain_rule("checkout");
        let (stream, update, _state) =
            stateful_stream_rules(stream_item_with_env(StreamStatus::AwaitingPromotion, true));
        let entitlements = entitlements_rule(true);
        let put_events = put_events_rule();
        // No enable/disable rule mocks: an awaiting env has no rule to flip.
        let c = clients(
            &[&binding, &checkout, &stream, &entitlements, &update],
            &[&put_events],
            &[],
        );
        let body = json!({
            "body": {
                "subscriptionId": "checkout.orders.OrderNotification",
                "consumerDomain": "checkout",
                "environments": { "prod": { "enabled": false } }
            }
        });
        let rec = record(
            "msg-pause-awaiting",
            iam_envelope("POST", "/subscriptions/state"),
            body,
        );

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(result["batchItemFailures"], json!([]));
        assert_eq!(update.num_calls(), 1);
    }

    #[tokio::test]
    async fn resuming_an_awaiting_env_records_the_flag_without_materializing() {
        let _env_guard = set_env().await;
        let binding = binding_rule("checkout");
        let checkout = domain_rule("checkout");
        let (stream, update, _state) =
            stateful_stream_rules(stream_item_with_env(StreamStatus::AwaitingPromotion, false));
        let entitlements = entitlements_rule(true);
        let put_events = put_events_rule();
        // No lambda mock: promotion-following extension, not this command,
        // materializes an awaiting env.
        let c = clients(
            &[&binding, &checkout, &stream, &entitlements, &update],
            &[&put_events],
            &[],
        );
        let body = json!({
            "body": {
                "subscriptionId": "checkout.orders.OrderNotification",
                "consumerDomain": "checkout",
                "environments": { "prod": { "enabled": true } }
            }
        });
        let rec = record(
            "msg-resume-awaiting",
            iam_envelope("POST", "/subscriptions/state"),
            body,
        );

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(result["batchItemFailures"], json!([]));
        assert_eq!(update.num_calls(), 1);
    }

    #[tokio::test]
    async fn enabling_a_failed_env_reinvokes_materialization() {
        let _env_guard = set_env().await;
        let binding = binding_rule("checkout");
        let checkout = domain_rule("checkout");
        let (stream, update, state) =
            stateful_stream_rules(stream_item_with_env(StreamStatus::Failed, false));
        let entitlements = entitlements_rule(true);
        let invoke_state = state.clone();
        let invoke = mock!(aws_sdk_lambda::Client::invoke)
            .match_requests(move |req| {
                let mut item = invoke_state.lock().unwrap();
                let mut environments = item["environments"].as_m().unwrap().clone();
                let mut prod = environments["prod"].as_m().unwrap().clone();
                prod.insert(
                    "status".to_string(),
                    s(StreamStatus::AwaitingPromotion.as_str()),
                );
                prod.insert("enabled".to_string(), AttributeValue::Bool(false));
                environments.insert("prod".to_string(), AttributeValue::M(prod));
                item.insert("environments".to_string(), AttributeValue::M(environments));
                drop(item);
                req.function_name() == Some("arn:aws:lambda:us-east-1:123:function:materialize")
                    && req
                        .payload()
                        .map(|b| {
                            let payload: Value = serde_json::from_slice(b.as_ref()).unwrap();
                            payload["environment"] == "prod"
                                && payload["enabled"] == false
                                && payload["triggerId"] == "msg-heal-failed"
                                && payload["deadlineEpochMs"].is_i64()
                        })
                        .unwrap_or(false)
            })
            .then_output(|| {
                InvokeOutput::builder()
                    .payload(Blob::new(
                        serde_json::to_vec(&json!({
                            "status": "AWAITING",
                            "environment": "prod",
                            "enabled": true,
                            "ruleName": "checkout-OrderNotification",
                            "pinnedVersion": 4,
                        }))
                        .unwrap(),
                    ))
                    .build()
            });
        let (put_events, events) = capture_put_events();
        let c = clients_with_lambda(
            &[&binding, &checkout, &stream, &entitlements, &update],
            &[&put_events],
            &[],
            &[&invoke],
        );
        let body = json!({
            "body": {
                "subscriptionId": "checkout.orders.OrderNotification",
                "consumerDomain": "checkout",
                "environments": { "prod": { "enabled": true } }
            }
        });
        let rec = record(
            "msg-heal-failed",
            iam_envelope("POST", "/subscriptions/state"),
            body,
        );

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(result["batchItemFailures"], json!([]));
        assert_eq!(invoke.num_calls(), 1);
        assert_eq!(update.num_calls(), 1);
        let events = events.lock().unwrap();
        assert_eq!(events[0]["environments"]["prod"]["enabled"], false);
        assert_eq!(
            events[0]["environments"]["prod"]["materialization"],
            "AWAITING"
        );
    }

    #[tokio::test]
    async fn disabling_a_failed_env_records_and_disables_the_rule() {
        let _env_guard = set_env().await;
        let binding = binding_rule("checkout");
        let checkout = domain_rule("checkout");
        let (stream, update, _state) =
            stateful_stream_rules(stream_item_with_env(StreamStatus::Failed, true));
        let entitlements = entitlements_rule(true);
        let put_events = put_events_rule();
        let disable = mock!(aws_sdk_eventbridge::Client::disable_rule)
            .then_output(|| DisableRuleOutput::builder().build());
        let c = clients(
            &[&binding, &checkout, &stream, &entitlements, &update],
            &[&put_events, &disable],
            &[],
        );
        let body = json!({
            "body": {
                "subscriptionId": "checkout.orders.OrderNotification",
                "consumerDomain": "checkout",
                "environments": { "prod": { "enabled": false } }
            }
        });
        let rec = record(
            "msg-disable-failed",
            iam_envelope("POST", "/subscriptions/state"),
            body,
        );

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(result["batchItemFailures"], json!([]));
        assert_eq!(update.num_calls(), 1);
        assert_eq!(disable.num_calls(), 1);
    }

    #[tokio::test]
    async fn authorization_store_error_is_retryable_without_unauthorized_event() {
        let _env_guard = set_env().await;
        let store_error = mock!(aws_sdk_dynamodb::Client::get_item)
            .match_requests(|req| req.table_name() == Some("bindings"))
            .then_error(|| {
                aws_sdk_dynamodb::operation::get_item::GetItemError::ResourceNotFoundException(
                    ResourceNotFoundException::builder().build(),
                )
            });
        let (put_events, events) = capture_put_events();
        let c = clients(&[&store_error], &[&put_events], &[]);
        let rec = record(
            "msg-auth-store-error",
            iam_envelope("POST", "/subscriptions/state"),
            update_body(json!({"prod": {"enabled": true}})),
        );

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(
            result["batchItemFailures"],
            json!([{"itemIdentifier": "msg-auth-store-error"}])
        );
        assert!(events.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn final_receive_authorization_store_error_emits_retries_exhausted_once() {
        let _env_guard = set_env().await;
        let store_error = mock!(aws_sdk_dynamodb::Client::get_item)
            .match_requests(|req| req.table_name() == Some("bindings"))
            .then_error(|| {
                aws_sdk_dynamodb::operation::get_item::GetItemError::ResourceNotFoundException(
                    ResourceNotFoundException::builder().build(),
                )
            });
        let (put_events, events) = capture_put_events();
        let c = clients(&[&store_error], &[&put_events], &[]);
        let mut rec = record(
            "msg-final-auth-store-error",
            iam_envelope("POST", "/subscriptions/state"),
            update_body(json!({"prod": {"enabled": true}})),
        );
        rec["attributes"]["ApproximateReceiveCount"] = json!("3");

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(
            result["batchItemFailures"],
            json!([{"itemIdentifier": "msg-final-auth-store-error"}])
        );
        let events = events.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["reason"], "retries exhausted");
    }
    #[tokio::test]
    async fn coverage_read_failure_before_a_rule_call_returns_the_record() {
        let _env_guard = set_env().await;
        let binding = binding_rule("checkout");
        let checkout = domain_rule("checkout");
        let (stream, update, _state) = stateful_stream_rules(active_stream_item());
        let (covered, coverage_error) = sequenced_coverage_rules(Err(()));
        let (put_events, events) = capture_put_events();
        let enable = mock!(aws_sdk_eventbridge::Client::enable_rule)
            .then_output(|| EnableRuleOutput::builder().build());
        let disable = mock!(aws_sdk_eventbridge::Client::disable_rule)
            .then_output(|| DisableRuleOutput::builder().build());
        let c = clients(
            &[
                &binding,
                &checkout,
                &stream,
                &covered,
                &coverage_error,
                &update,
            ],
            &[&put_events, &enable, &disable],
            &[],
        );
        let rec = record(
            "msg-coverage-error",
            iam_envelope("POST", "/subscriptions/state"),
            update_body(json!({"prod": {"enabled": true}})),
        );

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(
            result["batchItemFailures"],
            json!([{"itemIdentifier": "msg-coverage-error"}])
        );
        assert_eq!(update.num_calls(), 0);
        assert_eq!(enable.num_calls(), 0);
        assert_eq!(disable.num_calls(), 0);
        assert!(events.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn final_receive_emits_retries_exhausted_before_batch_failure() {
        let _env_guard = set_env().await;
        let binding = binding_rule("checkout");
        let checkout = domain_rule("checkout");
        let (stream, update, _state) = stateful_stream_rules(active_stream_item());
        let (covered, coverage_error) = sequenced_coverage_rules(Err(()));
        let (put_events, events) = capture_put_events();
        let c = clients(
            &[
                &binding,
                &checkout,
                &stream,
                &covered,
                &coverage_error,
                &update,
            ],
            &[&put_events],
            &[],
        );
        let mut rec = record(
            "msg-final-receive",
            iam_envelope("POST", "/subscriptions/state"),
            update_body(json!({"prod": {"enabled": true}})),
        );
        rec["attributes"]["ApproximateReceiveCount"] = json!("3");

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(
            result["batchItemFailures"],
            json!([{"itemIdentifier": "msg-final-receive"}])
        );
        assert_eq!(update.num_calls(), 0);
        let events = events.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["reason"], "retries exhausted");
    }

    #[tokio::test]
    async fn receive_below_the_configured_limit_does_not_emit_retries_exhausted() {
        let _env_guard = set_env().await;
        std::env::set_var("SUBSCRIPTIONS_MAX_RECEIVE_COUNT", "4");
        let binding = binding_rule("checkout");
        let checkout = domain_rule("checkout");
        let (stream, update, _state) = stateful_stream_rules(active_stream_item());
        let (covered, coverage_error) = sequenced_coverage_rules(Err(()));
        let (put_events, events) = capture_put_events();
        let c = clients(
            &[
                &binding,
                &checkout,
                &stream,
                &covered,
                &coverage_error,
                &update,
            ],
            &[&put_events],
            &[],
        );
        let mut rec = record(
            "msg-non-final-receive",
            iam_envelope("POST", "/subscriptions/state"),
            update_body(json!({"prod": {"enabled": true}})),
        );
        rec["attributes"]["ApproximateReceiveCount"] = json!("3");

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(
            result["batchItemFailures"],
            json!([{"itemIdentifier": "msg-non-final-receive"}])
        );
        assert_eq!(update.num_calls(), 0);
        assert!(events.lock().unwrap().is_empty());
    }
    #[tokio::test]
    async fn equal_time_redelivery_reapplies_the_rule_without_writing() {
        let _env_guard = set_env().await;
        let binding = binding_rule("checkout");
        let checkout = domain_rule("checkout");
        let item = with_fence(
            stream_item_with_env(StreamStatus::Active, true),
            "prod",
            1_700_000_000_000,
        );
        let (stream, update, _state) = stateful_stream_rules(item);
        let entitlements = entitlements_rule(true);
        let (put_events, events) = capture_put_events();
        let enable = mock!(aws_sdk_eventbridge::Client::enable_rule)
            .then_output(|| EnableRuleOutput::builder().build());
        let c = clients(
            &[&binding, &checkout, &stream, &entitlements, &update],
            &[&put_events, &enable],
            &[],
        );
        let rec = record(
            "msg-equal-redelivery",
            iam_envelope("POST", "/subscriptions/state"),
            update_body(json!({"prod": {"enabled": true}})),
        );

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(result["batchItemFailures"], json!([]));
        assert_eq!(update.num_calls(), 0);
        assert_eq!(enable.num_calls(), 1);
        assert_eq!(
            events.lock().unwrap()[0]["environments"]["prod"]["enabled"],
            true
        );
    }

    #[tokio::test]
    async fn already_stored_value_still_writes_a_newer_fence() {
        let _env_guard = set_env().await;
        let binding = binding_rule("checkout");
        let checkout = domain_rule("checkout");
        let (stream, update, state) =
            stateful_stream_rules(stream_item_with_env(StreamStatus::Active, true));
        let entitlements = entitlements_rule(true);
        let put_events = put_events_rule();
        let enable = mock!(aws_sdk_eventbridge::Client::enable_rule)
            .then_output(|| EnableRuleOutput::builder().build());
        let c = clients(
            &[&binding, &checkout, &stream, &entitlements, &update],
            &[&put_events, &enable],
            &[],
        );
        let rec = record(
            "msg-already-stored",
            iam_envelope("POST", "/subscriptions/state"),
            update_body(json!({"prod": {"enabled": true}})),
        );

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(result["batchItemFailures"], json!([]));
        assert_eq!(update.num_calls(), 1);
        assert_eq!(enable.num_calls(), 1);
        assert_eq!(
            state.lock().unwrap()["stateCommandAt"].as_m().unwrap()["prod"]
                .as_n()
                .unwrap(),
            "1700000000000"
        );
    }

    #[tokio::test]
    async fn legacy_message_is_superseded_by_a_fence_and_applies_stored_state() {
        let _env_guard = set_env().await;
        let binding = binding_rule("checkout");
        let checkout = domain_rule("checkout");
        let item = with_fence(active_stream_item(), "prod", 1_700_000_000_000);
        let (stream, update, _state) = stateful_stream_rules(item);
        let entitlements = entitlements_rule(true);
        let (put_events, events) = capture_put_events();
        let disable = mock!(aws_sdk_eventbridge::Client::disable_rule)
            .then_output(|| DisableRuleOutput::builder().build());
        let c = clients(
            &[&binding, &checkout, &stream, &entitlements, &update],
            &[&put_events, &disable],
            &[],
        );
        let mut rec = record(
            "msg-legacy-superseded",
            iam_envelope("POST", "/subscriptions/state"),
            update_body(json!({"prod": {"enabled": true}})),
        );
        rec["messageAttributes"]
            .as_object_mut()
            .unwrap()
            .remove("RequestTimeEpoch");

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(result["batchItemFailures"], json!([]));
        assert_eq!(update.num_calls(), 0);
        assert_eq!(disable.num_calls(), 1);
        assert_eq!(
            events.lock().unwrap()[0]["reason"],
            "superseded by a newer state change"
        );
    }

    #[tokio::test]
    async fn legacy_message_without_a_fence_commits_without_a_fence() {
        let _env_guard = set_env().await;
        let binding = binding_rule("checkout");
        let checkout = domain_rule("checkout");
        let (stream, update, state) = stateful_stream_rules(active_stream_item());
        let entitlements = entitlements_rule(true);
        let (put_events, events) = capture_put_events();
        let enable = mock!(aws_sdk_eventbridge::Client::enable_rule)
            .then_output(|| EnableRuleOutput::builder().build());
        let c = clients(
            &[&binding, &checkout, &stream, &entitlements, &update],
            &[&put_events, &enable],
            &[],
        );
        let mut rec = record(
            "msg-legacy-commit",
            iam_envelope("POST", "/subscriptions/state"),
            update_body(json!({"prod": {"enabled": true}})),
        );
        rec["messageAttributes"]
            .as_object_mut()
            .unwrap()
            .remove("RequestTimeEpoch");

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(result["batchItemFailures"], json!([]));
        assert_eq!(update.num_calls(), 1);
        assert_eq!(enable.num_calls(), 1);
        assert!(!state.lock().unwrap().contains_key("stateCommandAt"));
        assert_eq!(
            events.lock().unwrap()[0]["environments"]["prod"]["enabled"],
            true
        );
    }

    #[tokio::test]
    async fn superseded_enable_without_coverage_reports_not_entitled() {
        let _env_guard = set_env().await;
        let binding = binding_rule("checkout");
        let checkout = domain_rule("checkout");
        let item = with_fence(
            stream_item_with_env(StreamStatus::Active, true),
            "prod",
            1_700_000_000_001,
        );
        let (stream, update, _state) = stateful_stream_rules(item);
        let (covered, uncovered) = sequenced_coverage_rules(Ok(false));
        let (put_events, events) = capture_put_events();
        let disable = mock!(aws_sdk_eventbridge::Client::disable_rule)
            .then_output(|| DisableRuleOutput::builder().build());
        let c = clients(
            &[&binding, &checkout, &stream, &covered, &uncovered, &update],
            &[&put_events, &disable],
            &[],
        );
        let rec = record(
            "msg-superseded-uncovered",
            iam_envelope("POST", "/subscriptions/state"),
            update_body(json!({"prod": {"enabled": true}})),
        );

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(result["batchItemFailures"], json!([]));
        assert_eq!(update.num_calls(), 0);
        assert_eq!(disable.num_calls(), 1);
        assert_eq!(
            events.lock().unwrap()[0]["reason"],
            "no covering entitlement for consumer 'checkout' on 'OrderNotification'"
        );
    }

    #[tokio::test]
    async fn multi_environment_success_omits_the_superseded_environment() {
        let _env_guard = set_env().await;
        let binding = binding_rule("checkout");
        let checkout = domain_rule("checkout");
        let mut item = with_fence(active_stream_item(), "prod", 1_700_000_000_001);
        add_environment(&mut item, "dev", StreamStatus::Active, false);
        let (stream, update, _state) = stateful_stream_rules(item);
        let entitlements = entitlements_rule(true);
        let (put_events, events) = capture_put_events();
        let enable = mock!(aws_sdk_eventbridge::Client::enable_rule)
            .match_requests(|req| req.name() == Some("checkout-dev-OrderNotification"))
            .then_output(|| EnableRuleOutput::builder().build());
        let disable = mock!(aws_sdk_eventbridge::Client::disable_rule)
            .match_requests(|req| req.name() == Some("checkout-OrderNotification"))
            .then_output(|| DisableRuleOutput::builder().build());
        let c = clients(
            &[&binding, &checkout, &stream, &entitlements, &update],
            &[&put_events, &enable, &disable],
            &[],
        );
        let rec = record(
            "msg-partial-superseded",
            iam_envelope("POST", "/subscriptions/state"),
            update_body(json!({
                "prod": {"enabled": true},
                "dev": {"enabled": true}
            })),
        );

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(result["batchItemFailures"], json!([]));
        assert_eq!(update.num_calls(), 1);
        assert_eq!(enable.num_calls(), 1);
        assert_eq!(disable.num_calls(), 1);
        let events = events.lock().unwrap();
        assert_eq!(events[0]["environments"], json!({"dev": {"enabled": true}}));
    }

    #[tokio::test]
    async fn revocation_during_phase_two_reports_effective_disabled_state() {
        let _env_guard = set_env().await;
        let binding = binding_rule("checkout");
        let checkout = domain_rule("checkout");
        let (stream, update, state) = stateful_stream_rules(active_stream_item());
        let entitlements = entitlements_rule(true);
        let (put_events, events) = capture_put_events();
        let enable_state = state.clone();
        let enable = mock!(aws_sdk_eventbridge::Client::enable_rule)
            .match_requests(move |_req| {
                let mut item = enable_state.lock().unwrap();
                let mut environments = item["environments"].as_m().unwrap().clone();
                let mut prod = environments["prod"].as_m().unwrap().clone();
                prod.insert("enabled".to_string(), AttributeValue::Bool(false));
                environments.insert("prod".to_string(), AttributeValue::M(prod));
                item.insert("environments".to_string(), AttributeValue::M(environments));
                true
            })
            .then_output(|| EnableRuleOutput::builder().build());
        let disable = mock!(aws_sdk_eventbridge::Client::disable_rule)
            .then_output(|| DisableRuleOutput::builder().build());
        let c = clients(
            &[&binding, &checkout, &stream, &entitlements, &update],
            &[&put_events, &enable, &disable],
            &[],
        );
        let rec = record(
            "msg-phase-two-revocation",
            iam_envelope("POST", "/subscriptions/state"),
            update_body(json!({"prod": {"enabled": true}})),
        );

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(result["batchItemFailures"], json!([]));
        assert_eq!(enable.num_calls(), 1);
        assert_eq!(disable.num_calls(), 1);
        assert_eq!(
            events.lock().unwrap()[0]["environments"]["prod"]["enabled"],
            false
        );
    }

    #[tokio::test]
    async fn superseded_environment_without_a_rule_makes_no_rule_call() {
        let _env_guard = set_env().await;
        let binding = binding_rule("checkout");
        let checkout = domain_rule("checkout");
        let item = with_fence(
            stream_item_with_env(StreamStatus::AwaitingPromotion, false),
            "prod",
            1_700_000_000_001,
        );
        let (stream, update, _state) = stateful_stream_rules(item);
        let entitlements = entitlements_rule(true);
        let (put_events, events) = capture_put_events();
        let c = clients(
            &[&binding, &checkout, &stream, &entitlements, &update],
            &[&put_events],
            &[],
        );
        let rec = record(
            "msg-superseded-awaiting",
            iam_envelope("POST", "/subscriptions/state"),
            update_body(json!({"prod": {"enabled": true}})),
        );

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(result["batchItemFailures"], json!([]));
        assert_eq!(update.num_calls(), 0);
        assert_eq!(
            events.lock().unwrap()[0]["reason"],
            "superseded by a newer state change"
        );
    }

    #[tokio::test]
    async fn rematerialize_function_error_is_retryable_without_a_rule_call() {
        let _env_guard = set_env().await;
        let binding = binding_rule("checkout");
        let checkout = domain_rule("checkout");
        let (stream, update, _state) =
            stateful_stream_rules(stream_item_with_env(StreamStatus::Failed, false));
        let entitlements = entitlements_rule(true);
        let invoke = mock!(aws_sdk_lambda::Client::invoke)
            .then_output(|| InvokeOutput::builder().function_error("Unhandled").build());
        let (put_events, events) = capture_put_events();
        let enable = mock!(aws_sdk_eventbridge::Client::enable_rule)
            .then_output(|| EnableRuleOutput::builder().build());
        let disable = mock!(aws_sdk_eventbridge::Client::disable_rule)
            .then_output(|| DisableRuleOutput::builder().build());
        let c = clients_with_lambda(
            &[&binding, &checkout, &stream, &entitlements, &update],
            &[&put_events, &enable, &disable],
            &[],
            &[&invoke],
        );
        let rec = record(
            "msg-materialize-error",
            iam_envelope("POST", "/subscriptions/state"),
            update_body(json!({"prod": {"enabled": true}})),
        );

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(
            result["batchItemFailures"],
            json!([{"itemIdentifier": "msg-materialize-error"}])
        );
        assert_eq!(enable.num_calls(), 0);
        assert_eq!(disable.num_calls(), 0);
        assert!(events.lock().unwrap().is_empty());
    }
    #[tokio::test]
    async fn strong_stream_read_failure_before_a_rule_call_is_retryable() {
        let _env_guard = set_env().await;
        let binding = binding_rule("checkout");
        let checkout = domain_rule("checkout");
        let stream_error = mock!(aws_sdk_dynamodb::Client::get_item)
            .match_requests(|req| req.table_name() == Some("streams"))
            .then_error(|| {
                aws_sdk_dynamodb::operation::get_item::GetItemError::ResourceNotFoundException(
                    ResourceNotFoundException::builder().build(),
                )
            });
        let entitlements = entitlements_rule(true);
        let (put_events, events) = capture_put_events();
        let enable = mock!(aws_sdk_eventbridge::Client::enable_rule)
            .then_output(|| EnableRuleOutput::builder().build());
        let c = clients(
            &[&binding, &checkout, &entitlements, &stream_error],
            &[&put_events, &enable],
            &[],
        );
        let rec = record(
            "msg-stream-read-error",
            iam_envelope("POST", "/subscriptions/state"),
            update_body(json!({"prod": {"enabled": true}})),
        );

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(
            result["batchItemFailures"],
            json!([{"itemIdentifier": "msg-stream-read-error"}])
        );
        assert_eq!(enable.num_calls(), 0);
        assert!(events.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn ordinary_disable_rule_failure_is_retryable() {
        let _env_guard = set_env().await;
        let binding = binding_rule("checkout");
        let checkout = domain_rule("checkout");
        let (stream, update, _state) = stateful_stream_rules(active_stream_item());
        let entitlements = entitlements_rule(true);
        let disable = mock!(aws_sdk_eventbridge::Client::disable_rule).then_error(|| {
            aws_sdk_eventbridge::operation::disable_rule::DisableRuleError::InternalException(
                aws_sdk_eventbridge::types::error::InternalException::builder().build(),
            )
        });
        let (put_events, events) = capture_put_events();
        let c = clients(
            &[&binding, &checkout, &stream, &entitlements, &update],
            &[&put_events, &disable],
            &[],
        );
        let rec = record(
            "msg-disable-error",
            iam_envelope("POST", "/subscriptions/state"),
            update_body(json!({"prod": {"enabled": false}})),
        );

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(
            result["batchItemFailures"],
            json!([{"itemIdentifier": "msg-disable-error"}])
        );
        assert_eq!(disable.num_calls(), 1);
        assert!(events.lock().unwrap().is_empty());
    }
    #[tokio::test]
    async fn sweep_disable_failure_fails_the_candidate() {
        let item = active_stream_item();
        let stream = konductor_common::streams_db::item_to_stream(&item).unwrap();
        let (read, update, _state) = stateful_stream_rules(item);
        let entitlements = entitlements_rule(true);
        let ddb = mock_client!(
            aws_sdk_dynamodb,
            RuleMode::MatchAny,
            &[&read, &entitlements, &update]
        );
        let describe = mock!(aws_sdk_eventbridge::Client::describe_rule).then_output(|| {
            aws_sdk_eventbridge::operation::describe_rule::DescribeRuleOutput::builder()
                .state(aws_sdk_eventbridge::types::RuleState::Enabled)
                .build()
        });
        let disable = mock!(aws_sdk_eventbridge::Client::disable_rule).then_error(|| {
            aws_sdk_eventbridge::operation::disable_rule::DisableRuleError::InternalException(
                aws_sdk_eventbridge::types::error::InternalException::builder().build(),
            )
        });
        let eventbridge = mock_client!(
            aws_sdk_eventbridge,
            RuleMode::MatchAny,
            &[&describe, &disable]
        );
        let context = konductor_common::subscription_transition::TransitionContext {
            ddb: &ddb,
            eventbridge: &eventbridge,
            streams_table: "streams",
            entitlements_table: "entitlements",
            organization: "acme",
            stream: &stream,
            environment: "prod",
            trigger_id: "sweep-request",
            revocation_id: None,
            entitlement_id: None,
            principal_id: None,
            authentication_mechanism: None,
        };

        let result = konductor_common::subscription_transition::reconcile_sweep(&context, &|| {
            Duration::from_secs(60)
        })
        .await;

        assert!(matches!(
            result,
            Err(
                konductor_common::subscription_transition::SweepFailure::CandidateFailed(
                    ControlPlaneError::EventBridge(_)
                )
            )
        ));
        assert_eq!(disable.num_calls(), 1);
    }
    #[tokio::test]
    async fn mismatched_consumer_domain_is_rejected_deterministically() {
        let _env_guard = set_env().await;
        let put_events = put_events_rule();
        let c = clients(&[], &[&put_events], &[]);
        let body = json!({
            "body": {
                "subscriptionId": "checkout.orders.OrderNotification",
                "consumerDomain": "billing",
                "environments": { "prod": { "enabled": true } }
            }
        });
        let rec = record(
            "msg-mismatch",
            iam_envelope("POST", "/subscriptions/state"),
            body,
        );

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(result["batchItemFailures"], json!([]));
    }

    #[tokio::test]
    async fn unsubscribe_with_binding_starts_removal_workflow() {
        let _env_guard = set_env().await;
        let binding = binding_rule("checkout");
        let stream = active_stream_rule();
        let producer = domain_rule("orders");
        let put_events = put_events_rule();
        let start = start_execution_rule();
        let hold = update_rule();
        let c = clients(
            &[&binding, &stream, &producer, &hold],
            &[&put_events],
            &[&start],
        );
        let body = json!({
            "body": { "subscriptionId": "checkout.orders.OrderNotification" }
        });
        let rec = record(
            "msg-unsub",
            iam_envelope("DELETE", "/subscriptions/{subscriptionId}"),
            body,
        );

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(result["batchItemFailures"], json!([]));
        assert_eq!(start.num_calls(), 1, "removal workflow must start");
    }

    #[tokio::test]
    async fn unsubscribe_covers_producer_envs_missing_from_the_record() {
        let _env_guard = set_env().await;
        let binding = binding_rule("checkout");
        // The record only ever captured prod (e.g. a crash orphaned dev's
        // rule); the producer domain still lists dev and prod.
        let stream = active_stream_rule();
        let producer = domain_rule("orders");
        let put_events = put_events_rule();
        let start = mock!(aws_sdk_sfn::Client::start_execution)
            .match_requests(|req| {
                let input: Value = serde_json::from_str(req.input().unwrap()).unwrap();
                let envs: Vec<&str> = input["environments"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(Value::as_str)
                    .collect();
                envs == ["dev", "prod"] && input["ruleName"] == "checkout-OrderNotification"
            })
            .then_output(|| {
                StartExecutionOutput::builder()
                    .execution_arn("arn:aws:states:us-east-1:123:execution:remove:x")
                    .start_date(aws_sdk_sfn::primitives::DateTime::from_secs(1_700_000_000))
                    .build()
                    .unwrap()
            });
        let hold = update_rule();
        let c = clients(
            &[&binding, &stream, &producer, &hold],
            &[&put_events],
            &[&start],
        );
        let body = json!({
            "body": { "subscriptionId": "checkout.orders.OrderNotification" }
        });
        let rec = record(
            "msg-unsub-orphan",
            iam_envelope("DELETE", "/subscriptions/{subscriptionId}"),
            body,
        );

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(result["batchItemFailures"], json!([]));
        assert_eq!(
            start.num_calls(),
            1,
            "removal must cover producer envs absent from the record"
        );
    }

    #[tokio::test]
    async fn unsubscribe_without_binding_is_denied() {
        let _env_guard = set_env().await;
        let no_binding = no_binding_rule();
        let put_events = put_events_rule();
        let start = start_execution_rule();
        let c = clients(&[&no_binding], &[&put_events], &[&start]);
        let body = json!({
            "body": { "subscriptionId": "checkout.orders.OrderNotification" }
        });
        let rec = record(
            "msg-unsub-deny",
            iam_envelope("DELETE", "/subscriptions/{subscriptionId}"),
            body,
        );

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(result["batchItemFailures"], json!([]));
        assert_eq!(start.num_calls(), 0);
    }

    #[tokio::test]
    async fn subscribe_with_prefix_entitlement_starts_workflow() {
        let _env_guard = set_env().await;
        let binding = binding_rule("checkout");
        let orders = domain_rule("orders");
        let checkout = domain_rule("checkout");
        let no_stream = empty_stream_rule();
        let prefix = entitlements_rule_with_pattern("Order*");
        let put = put_stream_rule();
        let put_events = put_events_rule();
        let start = start_execution_rule();
        let c = clients(
            &[&binding, &orders, &checkout, &no_stream, &prefix, &put],
            &[&put_events],
            &[&start],
        );
        let rec = record(
            "msg-prefix",
            iam_envelope("POST", "/subscriptions"),
            subscribe_body(),
        );

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(result["batchItemFailures"], json!([]));
        assert_eq!(
            start.num_calls(),
            1,
            "prefix grant covers OrderNotification"
        );
    }

    #[tokio::test]
    async fn self_subscription_needs_no_entitlement() {
        let _env_guard = set_env().await;
        let binding = binding_rule("orders");
        let orders = domain_rule("orders");
        let no_stream = empty_stream_rule();
        let put = put_stream_rule();
        let put_events = put_events_rule();
        let start = start_execution_rule();
        // No entitlement query rule: self-subscription must not consult coverage.
        let c = clients(
            &[&binding, &orders, &no_stream, &put],
            &[&put_events],
            &[&start],
        );
        let body = json!({
            "body": {
                "consumerDomain": "orders",
                "producerDomain": "orders",
                "schemaName": "acme-orders@OrderNotification"
            }
        });
        let rec = record("msg-self", iam_envelope("POST", "/subscriptions"), body);

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(result["batchItemFailures"], json!([]));
        assert_eq!(start.num_calls(), 1);
    }

    #[tokio::test]
    async fn duplicate_subscribe_is_idempotent_and_starts_no_workflow() {
        let _env_guard = set_env().await;
        let binding = binding_rule("checkout");
        let orders = domain_rule("orders");
        let checkout = domain_rule("checkout");
        let existing = active_stream_rule();
        let entitlements = entitlements_rule(true);
        let put_events = put_events_rule();
        let start = start_execution_rule();
        let c = clients(
            &[&binding, &orders, &checkout, &existing, &entitlements],
            &[&put_events],
            &[&start],
        );
        let rec = record(
            "msg-dupe",
            iam_envelope("POST", "/subscriptions"),
            subscribe_body(),
        );

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(result["batchItemFailures"], json!([]));
        assert_eq!(
            start.num_calls(),
            0,
            "existing ACTIVE stream short-circuits before workflow start"
        );
    }

    fn stored_subscription(status: StreamStatus) -> HashMap<String, AttributeValue> {
        let mut item = stream_item_with_env(status, false);
        item.insert("status".to_string(), s(status.as_str()));
        item.insert("requestId".to_string(), s("msg-original"));
        item
    }

    fn with_workflow_started(
        mut item: HashMap<String, AttributeValue>,
        seconds_ago: i64,
    ) -> HashMap<String, AttributeValue> {
        let started = Utc::now().timestamp_millis() - seconds_ago * 1_000;
        item.insert(
            "workflowStartedAt".to_string(),
            AttributeValue::N(started.to_string()),
        );
        item
    }

    fn with_command_at(
        mut item: HashMap<String, AttributeValue>,
        attribute: &str,
        accepted_at: i64,
    ) -> HashMap<String, AttributeValue> {
        item.insert(
            attribute.to_string(),
            AttributeValue::N(accepted_at.to_string()),
        );
        item
    }

    type CapturedUpdates = Arc<Mutex<Vec<UpdateItemInput>>>;

    fn capture_updates() -> (Rule, CapturedUpdates) {
        let updates = Arc::new(Mutex::new(Vec::new()));
        let captured = updates.clone();
        let rule = mock!(aws_sdk_dynamodb::Client::update_item)
            .match_requests(move |request| {
                captured.lock().unwrap().push(request.clone());
                true
            })
            .then_output(|| UpdateItemOutput::builder().build());
        (rule, updates)
    }

    fn assert_releases_its_hold(updates: &CapturedUpdates) {
        let updates = updates.lock().unwrap();
        assert_eq!(updates.len(), 2, "one hold and one release");
        let holder = updates[0].expression_attribute_values().unwrap()[":holder"].clone();
        let release = &updates[1];
        assert_eq!(release.key(), updates[0].key());
        assert_eq!(release.update_expression(), Some("REMOVE #hold, #holder"));
        assert_eq!(release.condition_expression(), Some("#holder = :holder"));
        let names = release.expression_attribute_names().unwrap();
        assert_eq!(names["#hold"], "workflowStartedAt");
        assert_eq!(names["#holder"], "workflowHolder");
        assert_eq!(
            release.expression_attribute_values().unwrap()[":holder"],
            holder
        );
    }

    /// Execution name and input of each captured start.
    type Starts = Arc<Mutex<Vec<(String, Value)>>>;

    fn capture_start_execution() -> (Rule, Starts) {
        let starts = Arc::new(Mutex::new(Vec::new()));
        let captured = starts.clone();
        let rule = mock!(aws_sdk_sfn::Client::start_execution)
            .match_requests(move |request| {
                captured.lock().unwrap().push((
                    request.name().unwrap().to_string(),
                    serde_json::from_str(request.input().unwrap()).unwrap(),
                ));
                true
            })
            .then_output(|| {
                StartExecutionOutput::builder()
                    .execution_arn("arn:aws:states:us-east-1:123:execution:x:y")
                    .start_date(aws_sdk_sfn::primitives::DateTime::from_secs(1_700_000_000))
                    .build()
                    .unwrap()
            });
        (rule, starts)
    }

    fn execution_name_taken_rule() -> Rule {
        mock!(aws_sdk_sfn::Client::start_execution).then_error(|| {
            StartExecutionError::ExecutionAlreadyExists(
                aws_sdk_sfn::types::error::ExecutionAlreadyExists::builder()
                    .message("Execution Already Exists")
                    .build(),
            )
        })
    }

    struct CommandRun {
        failures: Value,
        events: Vec<Value>,
        starts: Vec<(String, Value)>,
        puts: usize,
        updates: usize,
    }

    async fn run_command(
        message_id: &str,
        method: &str,
        route: &str,
        body: Value,
        stream: &Rule,
        put: &Rule,
        update: &Rule,
    ) -> CommandRun {
        let binding = binding_rule("checkout");
        let orders = domain_rule("orders");
        let checkout = domain_rule("checkout");
        let entitlements = entitlements_rule(true);
        let (put_events, events) = capture_put_events();
        let (start, starts) = capture_start_execution();
        let c = clients(
            &[
                &binding,
                &orders,
                &checkout,
                stream,
                &entitlements,
                put,
                update,
            ],
            &[&put_events],
            &[&start],
        );

        let result = handle(
            &c,
            sqs_event(vec![record(message_id, iam_envelope(method, route), body)]),
        )
        .await
        .unwrap();

        let events = events.lock().unwrap().clone();
        let starts = starts.lock().unwrap().clone();
        CommandRun {
            failures: result["batchItemFailures"].clone(),
            events,
            starts,
            puts: put.num_calls(),
            updates: update.num_calls(),
        }
    }

    async fn run_create(message_id: &str, stream: &Rule) -> CommandRun {
        run_command(
            message_id,
            "POST",
            "/subscriptions",
            subscribe_body(),
            stream,
            &put_stream_rule(),
            &update_rule(),
        )
        .await
    }

    async fn run_unsubscribe(message_id: &str, stream: &Rule, update: &Rule) -> CommandRun {
        run_command(
            message_id,
            "DELETE",
            "/subscriptions/{subscriptionId}",
            json!({ "body": { "subscriptionId": "checkout.orders.OrderNotification" } }),
            stream,
            &put_stream_rule(),
            update,
        )
        .await
    }

    #[tokio::test]
    async fn create_resumes_activation_of_a_stored_pending_subscription() {
        let _env_guard = set_env().await;
        let stream = stream_rule(stored_subscription(StreamStatus::Pending));
        let (update, updates) = capture_updates();

        let run = run_command(
            "msg-replay",
            "POST",
            "/subscriptions",
            subscribe_body(),
            &stream,
            &put_stream_rule(),
            &update,
        )
        .await;

        assert_eq!(run.failures, json!([]));
        assert_eq!(run.puts, 0, "the stored subscription must be kept");
        assert_eq!(run.updates, 1, "the record must be held for the workflow");
        let updates = updates.lock().unwrap();
        let values = updates[0].expression_attribute_values().unwrap();
        assert_eq!(values.get(":holder"), Some(&s("msg-replay")));
        assert_eq!(
            values.get(":requestId"),
            Some(&s("msg-replay")),
            "a redelivery must recognize the result of this activation"
        );
        assert_eq!(run.starts.len(), 1, "activation must be started");
        let (name, input) = &run.starts[0];
        assert_eq!(name, "activate-msg-replay");
        assert_eq!(
            input,
            &json!({
                "producerDomain": "orders",
                "consumerDomain": "checkout",
                "consumerAccountId": ACCOUNT,
                "source": "acme-orders",
                "detailType": "OrderNotification",
                "schemaName": "acme-orders@OrderNotification",
                "ruleName": "checkout-OrderNotification",
                "environments": [{ "name": "prod", "enabled": false }],
                "holdToken": "msg-replay"
            }),
            "activation must use the stored environments and enabled flags"
        );
        assert_eq!(run.events.len(), 1);
        assert_eq!(run.events[0]["status"], "PENDING");
        assert_eq!(run.events[0]["idempotent"], true);
    }

    #[tokio::test]
    async fn older_create_resuming_a_newer_subscription_keeps_its_owner() {
        let _env_guard = set_env().await;
        let pending = with_command_at(
            stored_subscription(StreamStatus::Pending),
            "createCommandAt",
            SENT_MS + 1,
        );
        let (update, updates) = capture_updates();

        let run = run_command(
            "msg-older",
            "POST",
            "/subscriptions",
            subscribe_body(),
            &stream_rule(pending),
            &put_stream_rule(),
            &update,
        )
        .await;

        assert_eq!(run.failures, json!([]));
        assert_eq!(run.starts[0].0, "activate-msg-older");
        let updates = updates.lock().unwrap();
        let values = updates[0].expression_attribute_values().unwrap();
        assert_eq!(values[":requestId"], s("msg-original"));
        assert_eq!(
            values[":command"],
            AttributeValue::N((SENT_MS + 1).to_string())
        );
    }

    #[tokio::test]
    async fn create_that_loses_the_pending_subscription_does_not_activate_it() {
        let _env_guard = set_env().await;
        let conflict = mock!(aws_sdk_dynamodb::Client::update_item).then_error(|| {
            UpdateItemError::ConditionalCheckFailedException(
                ConditionalCheckFailedException::builder().build(),
            )
        });

        let run = run_command(
            "msg-stale",
            "POST",
            "/subscriptions",
            subscribe_body(),
            &stream_rule(stored_subscription(StreamStatus::Pending)),
            &put_stream_rule(),
            &conflict,
        )
        .await;

        assert_eq!(run.failures, json!([{ "itemIdentifier": "msg-stale" }]));
        assert!(run.starts.is_empty());
        assert!(run.events.is_empty());
    }

    #[tokio::test]
    async fn create_no_newer_than_the_last_unsubscribe_does_not_bring_it_back() {
        let _env_guard = set_env().await;
        for (status, removed_at) in [
            (StreamStatus::Removed, SENT_MS + 1),
            (StreamStatus::Pending, SENT_MS + 1),
            (StreamStatus::Failed, SENT_MS + 1),
            (StreamStatus::Removed, SENT_MS),
        ] {
            // A running workflow does not delay a command that can change nothing.
            let stream = stream_rule(with_workflow_started(
                with_command_at(stored_subscription(status), "removeCommandAt", removed_at),
                1,
            ));

            let run = run_create("msg-superseded", &stream).await;

            assert_eq!(run.failures, json!([]), "{status} must be acknowledged");
            assert_eq!(run.puts + run.updates, 0, "{status} must not change");
            assert!(run.starts.is_empty(), "{status} must not be activated");
            assert_eq!(run.events.len(), 1);
            assert_eq!(run.events[0]["reason"], "superseded by a newer unsubscribe");
        }
    }

    #[tokio::test]
    async fn create_sent_after_the_last_unsubscribe_starts_a_new_subscription() {
        let _env_guard = set_env().await;
        let stream = stream_rule(with_command_at(
            stored_subscription(StreamStatus::Removed),
            "removeCommandAt",
            SENT_MS - 1,
        ));

        let run = run_create("msg-fresh", &stream).await;

        assert_eq!(run.failures, json!([]));
        assert_eq!(run.puts, 1);
        assert_eq!(run.starts[0].0, "activate-msg-fresh");
    }

    #[tokio::test]
    async fn redelivered_create_keeps_the_result_of_its_failed_activation() {
        let _env_guard = set_env().await;
        let mut failed = stored_subscription(StreamStatus::Failed);
        failed.insert("requestId".to_string(), s("msg-again"));
        let failed = with_command_at(failed, "createCommandAt", SENT_MS);

        let run = run_create("msg-again", &stream_rule(failed)).await;

        assert_eq!(run.failures, json!([]));
        assert_eq!(run.puts + run.updates, 0, "the result must be kept");
        assert!(run.starts.is_empty(), "the activation already ran");
        assert_eq!(run.events.len(), 1);
        assert_eq!(run.events[0]["status"], "FAILED");
        assert_eq!(run.events[0]["idempotent"], true);
    }

    #[tokio::test]
    async fn equal_time_resumer_redelivery_keeps_the_original_owners_failed_result() {
        let _env_guard = set_env().await;
        let failed = with_command_at(
            stored_subscription(StreamStatus::Failed),
            "createCommandAt",
            SENT_MS,
        );

        let run = run_create("msg-equal-resumer", &stream_rule(failed)).await;

        assert_eq!(run.failures, json!([]));
        assert_eq!(run.puts + run.updates, 0, "the failed result must be kept");
        assert!(run.starts.is_empty());
        assert_eq!(run.events[0]["status"], "FAILED");
        assert_eq!(run.events[0]["idempotent"], true);
    }

    #[tokio::test]
    async fn create_older_than_a_failed_one_keeps_the_newer_result() {
        let _env_guard = set_env().await;
        let failed = with_command_at(
            stored_subscription(StreamStatus::Failed),
            "createCommandAt",
            SENT_MS + 1,
        );

        let run = run_create("msg-older", &stream_rule(failed)).await;

        assert_eq!(run.failures, json!([]));
        assert_eq!(run.puts + run.updates, 0, "the newer result must be kept");
        assert!(run.starts.is_empty());
        assert_eq!(run.events[0]["status"], "FAILED");
        assert_eq!(run.events[0]["idempotent"], true);
    }

    #[tokio::test]
    async fn create_interrupted_before_activation_starts_it_on_redelivery() {
        let _env_guard = set_env().await;
        let stored: Arc<Mutex<Option<HashMap<String, AttributeValue>>>> =
            Arc::new(Mutex::new(None));
        let read = stored.clone();
        let stream = mock!(aws_sdk_dynamodb::Client::get_item)
            .match_requests(|req| {
                req.key()
                    .is_some_and(|key| key.contains_key("producerDomain"))
            })
            .then_output(move || {
                GetItemOutput::builder()
                    .set_item(read.lock().unwrap().clone())
                    .build()
            });
        let write = stored.clone();
        let put = mock!(aws_sdk_dynamodb::Client::put_item)
            .match_requests(move |req| {
                *write.lock().unwrap() = req.item().cloned();
                true
            })
            .then_output(|| PutItemOutput::builder().build());
        let hold = update_rule();
        let binding = binding_rule("checkout");
        let orders = domain_rule("orders");
        let checkout = domain_rule("checkout");
        let entitlements = entitlements_rule(true);
        let (put_events, events) = capture_put_events();
        let throttled = mock!(aws_sdk_sfn::Client::start_execution).then_error(|| {
            StartExecutionError::ExecutionLimitExceeded(
                aws_sdk_sfn::types::error::ExecutionLimitExceeded::builder().build(),
            )
        });
        let ddb: &[&Rule] = &[
            &binding,
            &orders,
            &checkout,
            &stream,
            &entitlements,
            &put,
            &hold,
        ];
        let delivery = || {
            sqs_event(vec![record(
                "msg-crash",
                iam_envelope("POST", "/subscriptions"),
                subscribe_body(),
            )])
        };

        let first = handle(&clients(ddb, &[&put_events], &[&throttled]), delivery())
            .await
            .unwrap();
        let held = stored.lock().unwrap().take().unwrap();
        *stored.lock().unwrap() = Some(with_workflow_started(held, 180));
        let (start, starts) = capture_start_execution();
        let second = handle(&clients(ddb, &[&put_events], &[&start]), delivery())
            .await
            .unwrap();

        assert_eq!(
            first["batchItemFailures"],
            json!([{ "itemIdentifier": "msg-crash" }])
        );
        assert_eq!(second["batchItemFailures"], json!([]));
        assert_eq!(put.num_calls(), 1);
        let starts = starts.lock().unwrap();
        assert_eq!(starts.len(), 1, "redelivery must start activation");
        assert_eq!(starts[0].0, "activate-msg-crash");
        assert_eq!(events.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn create_reports_failure_when_its_earlier_activation_ended_early() {
        let _env_guard = set_env().await;
        let binding = binding_rule("checkout");
        let orders = domain_rule("orders");
        let checkout = domain_rule("checkout");
        let entitlements = entitlements_rule(true);
        let stream = stream_rule(stored_subscription(StreamStatus::Pending));
        let (update, updates) = capture_updates();
        let (put_events, events) = capture_put_events();
        let taken = execution_name_taken_rule();
        let c = clients(
            &[
                &binding,
                &orders,
                &checkout,
                &entitlements,
                &stream,
                &update,
            ],
            &[&put_events],
            &[&taken],
        );
        let rec = record(
            "msg-ended",
            iam_envelope("POST", "/subscriptions"),
            subscribe_body(),
        );

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(
            result["batchItemFailures"],
            json!([{ "itemIdentifier": "msg-ended" }])
        );
        assert!(events.lock().unwrap().is_empty());
        assert_releases_its_hold(&updates);
    }

    #[tokio::test]
    async fn create_waits_while_a_workflow_is_running() {
        let _env_guard = set_env().await;
        for status in [
            StreamStatus::Active,
            StreamStatus::Pending,
            StreamStatus::Failed,
        ] {
            let stream = stream_rule(with_workflow_started(stored_subscription(status), 5));

            let run = run_create("msg-early", &stream).await;

            assert_eq!(
                run.failures,
                json!([{ "itemIdentifier": "msg-early" }]),
                "{status} must be retried"
            );
            assert_eq!(run.puts, 0, "{status} must not be replaced");
            assert!(run.starts.is_empty(), "{status} must not be activated");
            assert!(run.events.is_empty(), "{status} must not report success");
            assert_eq!(run.updates, 0, "{status} must not be held twice");
        }
    }

    #[tokio::test]
    async fn create_replaces_a_failed_subscription_after_an_abandoned_removal_lapses() {
        let _env_guard = set_env().await;
        let stream = stream_rule(with_workflow_started(
            stored_subscription(StreamStatus::Failed),
            3_600,
        ));

        let run = run_create("msg-later", &stream).await;

        assert_eq!(run.failures, json!([]));
        assert_eq!(run.puts, 1);
        assert_eq!(run.starts[0].0, "activate-msg-later");
    }

    #[tokio::test]
    async fn create_that_loses_a_concurrent_write_is_retried() {
        let _env_guard = set_env().await;
        let conflict = mock!(aws_sdk_dynamodb::Client::put_item).then_error(|| {
            PutItemError::ConditionalCheckFailedException(
                ConditionalCheckFailedException::builder().build(),
            )
        });

        let run = run_command(
            "msg-race",
            "POST",
            "/subscriptions",
            subscribe_body(),
            &empty_stream_rule(),
            &conflict,
            &update_rule(),
        )
        .await;

        assert_eq!(run.failures, json!([{ "itemIdentifier": "msg-race" }]));
        assert!(run.starts.is_empty());
        assert!(run.events.is_empty());
    }

    #[tokio::test]
    async fn create_records_its_acceptance_time_and_holds_the_new_record() {
        let _env_guard = set_env().await;
        let written = Arc::new(Mutex::new(None));
        let captured = written.clone();
        let put = mock!(aws_sdk_dynamodb::Client::put_item)
            .match_requests(move |request| {
                *captured.lock().unwrap() = request.item().cloned();
                true
            })
            .then_output(|| PutItemOutput::builder().build());

        let run = run_command(
            "msg-time",
            "POST",
            "/subscriptions",
            subscribe_body(),
            &empty_stream_rule(),
            &put,
            &update_rule(),
        )
        .await;

        assert_eq!(run.failures, json!([]));
        let item = written.lock().unwrap().take().unwrap();
        assert_eq!(
            item["createCommandAt"].as_n().unwrap(),
            &SENT_MS.to_string()
        );
        let holder = item["workflowHolder"].as_s().unwrap();
        assert_eq!(run.starts[0].0, format!("activate-{holder}"));
        assert_eq!(run.starts[0].1["holdToken"], json!(holder));
    }

    #[tokio::test]
    async fn unsubscribe_keeps_a_subscription_created_after_the_command() {
        let _env_guard = set_env().await;
        let newer = with_workflow_started(
            with_command_at(
                stored_subscription(StreamStatus::Active),
                "createCommandAt",
                SENT_MS + 1,
            ),
            1,
        );

        let run = run_unsubscribe("msg-old", &stream_rule(newer), &update_rule()).await;

        assert_eq!(run.failures, json!([]));
        assert!(run.starts.is_empty(), "the newer subscription must be kept");
        assert_eq!(run.updates, 0);
        assert_eq!(run.events.len(), 1);
        assert_eq!(run.events[0]["idempotent"], true);
    }

    #[tokio::test]
    async fn unsubscribe_removes_a_subscription_that_is_not_known_to_be_newer() {
        let _env_guard = set_env().await;
        let mut without_acceptance_time = stored_subscription(StreamStatus::Active);
        without_acceptance_time.insert("createdAt".to_string(), s("2023-11-14T22:13:26.000+00:00"));
        let accepted_together = with_command_at(
            stored_subscription(StreamStatus::Active),
            "createCommandAt",
            SENT_MS,
        );

        for stored in [without_acceptance_time, accepted_together] {
            let run = run_unsubscribe("msg-remove", &stream_rule(stored), &update_rule()).await;

            assert_eq!(run.failures, json!([]));
            assert_eq!(run.starts.len(), 1);
        }
    }

    #[tokio::test]
    async fn unsubscribe_holds_the_subscription_it_read_before_removing_it() {
        let _env_guard = set_env().await;
        let stored = stored_subscription(StreamStatus::Active);
        let created_at = stored["createdAt"].clone();
        let (update, updates) = capture_updates();

        let run = run_unsubscribe("msg-remove", &stream_rule(stored), &update).await;

        assert_eq!(run.failures, json!([]));
        let updates = updates.lock().unwrap();
        assert_eq!(updates.len(), 1);
        let values = updates[0].expression_attribute_values().unwrap();
        assert_eq!(values[":createdAt"], created_at);
        assert_eq!(values[":command"], AttributeValue::N(SENT_MS.to_string()));
        assert_eq!(run.starts.len(), 1);
        let (name, input) = &run.starts[0];
        assert_eq!(name, "remove-msg-remove");
        assert_eq!(values[":holder"], s("msg-remove"));
        assert_eq!(input["holdToken"], json!("msg-remove"));
    }

    #[tokio::test]
    async fn unsubscribe_waits_when_the_subscription_cannot_be_held() {
        let _env_guard = set_env().await;
        let conflict = mock!(aws_sdk_dynamodb::Client::update_item).then_error(|| {
            UpdateItemError::ConditionalCheckFailedException(
                ConditionalCheckFailedException::builder().build(),
            )
        });

        let run = run_unsubscribe(
            "msg-second",
            &stream_rule(stored_subscription(StreamStatus::Active)),
            &conflict,
        )
        .await;

        assert_eq!(run.failures, json!([{ "itemIdentifier": "msg-second" }]));
        assert!(run.starts.is_empty());
        assert!(run.events.is_empty());
    }

    #[tokio::test]
    async fn unsubscribe_reports_failure_when_its_earlier_removal_ended_early() {
        let _env_guard = set_env().await;
        let binding = binding_rule("checkout");
        let producer = domain_rule("orders");
        let stream = stream_rule(stored_subscription(StreamStatus::Active));
        let (update, updates) = capture_updates();
        let (put_events, events) = capture_put_events();
        let taken = execution_name_taken_rule();
        let c = clients(
            &[&binding, &producer, &stream, &update],
            &[&put_events],
            &[&taken],
        );
        let rec = record(
            "msg-again",
            iam_envelope("DELETE", "/subscriptions/{subscriptionId}"),
            json!({ "body": { "subscriptionId": "checkout.orders.OrderNotification" } }),
        );

        let result = handle(&c, sqs_event(vec![rec])).await.unwrap();

        assert_eq!(
            result["batchItemFailures"],
            json!([{ "itemIdentifier": "msg-again" }])
        );
        assert!(events.lock().unwrap().is_empty());
        assert_releases_its_hold(&updates);
    }
}
