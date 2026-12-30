use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::env;

use crate::handler::Clients;
use crate::outcome;
use crate::validate::{self, DomainLookup};
use konductor_common::envelope::{rule_name, SchemaName};
use konductor_common::grant_engine::actions;
use konductor_common::principal::{ResourceAuthorizer, TrustedPrincipal};
use konductor_common::streams::{EnvStream, EventStream, StreamStatus};
use konductor_common::streams_db::lifetime::{create_stream, get_stored_stream};
use konductor_common::subscription_resource::SubscriptionResource;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscribeMessage {
    pub body: SubscribeBody,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscribeBody {
    pub consumer_domain: String,
    pub producer_domain: String,
    pub schema_name: String,
    #[serde(default)]
    pub environments: HashMap<String, EnvDesiredState>,
}

#[derive(Debug, Deserialize)]
pub struct EnvDesiredState {
    pub enabled: bool,
}

pub async fn handle(
    clients: &Clients,
    authorizer: &impl ResourceAuthorizer,
    message: &SubscribeMessage,
    principal: &TrustedPrincipal,
    request_id: &str,
    accepted_at: DateTime<Utc>,
) -> Result<()> {
    let cp_bus = env::var("KONDUKTOR_EVENT_BUS").context("KONDUKTOR_EVENT_BUS not set")?;
    let streams_table = env::var("EVENT_STREAMS_TABLE").context("EVENT_STREAMS_TABLE not set")?;
    let organization = env::var("ORGANIZATION").context("ORGANIZATION not set")?;
    let state_machine_arn = env::var("ACTIVATE_SUBSCRIPTION_STATE_MACHINE_ARN")
        .context("ACTIVATE_SUBSCRIPTION_STATE_MACHINE_ARN not set")?;

    let body = &message.body;
    let subscription_id = format!(
        "{}.{}.{}",
        body.consumer_domain,
        body.producer_domain,
        schema_detail_type(&body.schema_name)
    );

    let emit_failed = |reason: String| {
        outcome::emit(
            &clients.eb,
            &cp_bus,
            "SubscribeFailed",
            json!({
                "subscriptionId": subscription_id,
                "consumerDomain": body.consumer_domain,
                "producerDomain": body.producer_domain,
                "schemaName": body.schema_name,
                "reason": reason,
                "failedAt": Utc::now().to_rfc3339(),
            }),
        )
    };

    // Authorization precedes validation so a denied caller learns nothing
    // about domain or schema existence (403-equivalent deterministic outcome).
    let resource = match SubscriptionResource::new(
        &body.consumer_domain,
        &body.producer_domain,
        schema_detail_type(&body.schema_name),
    ) {
        Ok(resource) => resource.to_string(),
        Err(e) => return emit_failed(e.to_string()).await,
    };
    let decision = authorizer
        .authorize(principal, actions::SUBSCRIPTION_CREATE, &resource)
        .await;
    if !decision.is_allowed() {
        tracing::warn!(
            action = actions::SUBSCRIPTION_CREATE,
            subscription_id,
            "subscribe authorization denied"
        );
        return emit_failed("unauthorized".to_string()).await;
    }

    let validated = match validate_request(clients, body, &organization).await? {
        Ok(validated) => validated,
        Err(reason) => {
            tracing::warn!(subscription_id, reason, "subscribe rejected by validation");
            return emit_failed(reason).await;
        }
    };
    let FoundOrCreated {
        stream,
        already_exists,
    } = find_or_create(
        clients,
        &streams_table,
        body,
        &validated,
        request_id,
        accepted_at,
    )
    .await?;

    if stream.status == StreamStatus::Pending {
        start_activation_workflow(
            clients,
            &state_machine_arn,
            &stream,
            &validated.rule_name,
            &validated.consumer.owner_account_id,
            request_id,
        )
        .await?;
    }

    let mut detail = json!({
        "subscriptionId": subscription_id,
        "consumerDomain": body.consumer_domain,
        "producerDomain": body.producer_domain,
        "schemaName": body.schema_name,
        "status": stream.status,
    });
    if already_exists {
        detail["idempotent"] = json!(true);
    } else {
        detail["requestId"] = json!(request_id);
    }
    outcome::emit(&clients.eb, &cp_bus, "SubscribeSucceeded", detail).await
}

struct FoundOrCreated {
    stream: EventStream,
    already_exists: bool,
}

/// Returns the live subscription with this identity, or creates it.
///
/// Losing the record to a running removal or to another command is an error,
/// so SQS redelivers this command once the other one has finished.
async fn find_or_create(
    clients: &Clients,
    streams_table: &str,
    body: &SubscribeBody,
    validated: &Validated,
    request_id: &str,
    accepted_at: DateTime<Utc>,
) -> Result<FoundOrCreated> {
    let now = Utc::now();
    let stored = get_stored_stream(
        &clients.ddb,
        streams_table,
        &body.producer_domain,
        &body.schema_name,
        &body.consumer_domain,
    )
    .await?;

    if let Some(stored) = stored {
        if stored.removal_in_progress(now) {
            bail!(
                "an unsubscribe for '{}' is still running",
                stored.stream.subscription_id()
            );
        }
        if matches!(
            stored.stream.status,
            StreamStatus::Active | StreamStatus::Pending
        ) {
            tracing::info!(
                subscription_id = %stored.stream.subscription_id(),
                status = %stored.stream.status,
                "subscription already exists; keeping it"
            );
            return Ok(FoundOrCreated {
                stream: stored.stream,
                already_exists: true,
            });
        }
    }

    let stream = build_pending_stream(
        body,
        &validated.schema,
        &validated.rule_name,
        &validated.producer.environments,
        request_id,
        accepted_at,
    );
    if !create_stream(&clients.ddb, streams_table, &stream, now).await? {
        bail!(
            "subscription '{}' changed while it was being created",
            stream.subscription_id()
        );
    }
    Ok(FoundOrCreated {
        stream,
        already_exists: false,
    })
}

fn build_pending_stream(
    body: &SubscribeBody,
    schema: &SchemaName,
    derived_rule_name: &str,
    environments: &[String],
    request_id: &str,
    accepted_at: DateTime<Utc>,
) -> EventStream {
    let env_map: HashMap<String, EnvStream> = environments
        .iter()
        .map(|env_name| {
            let enabled = body
                .environments
                .get(env_name)
                .map(|s| s.enabled)
                .unwrap_or(true);
            (
                env_name.clone(),
                EnvStream {
                    pinned_version: None,
                    rule_name: derived_rule_name.to_string(),
                    rule_arn: None,
                    enabled,
                    status: StreamStatus::Pending,
                    error_detail: None,
                },
            )
        })
        .collect();

    EventStream {
        producer_domain: body.producer_domain.clone(),
        consumer_domain: body.consumer_domain.clone(),
        source: schema.source.clone(),
        detail_type: schema.detail_type.clone(),
        schema_name: body.schema_name.clone(),
        status: StreamStatus::Pending,
        error_detail: None,
        environments: env_map,
        upgrade_events: None,
        request_id: Some(request_id.to_string()),
        created_at: accepted_at,
        updated_at: Utc::now(),
        removed_at: None,
        expires_at: None,
    }
}

/// Starts the activation of a `PENDING` record, or finds it already running.
///
/// The name and input come from the stored record, so a redelivered or repeated
/// create reaches the same execution. Step Functions accepts a repeated start
/// only while that execution runs. Once it has ended the start fails, and the
/// retry then reads the status that the execution left behind.
async fn start_activation_workflow(
    clients: &Clients,
    state_machine_arn: &str,
    stream: &EventStream,
    derived_rule_name: &str,
    consumer_account_id: &str,
    request_id: &str,
) -> Result<()> {
    let mut environments: Vec<(&String, bool)> = stream
        .environments
        .iter()
        .map(|(name, environment)| (name, environment.enabled))
        .collect();
    environments.sort();
    let workflow_input = json!({
        "producerDomain": stream.producer_domain,
        "consumerDomain": stream.consumer_domain,
        "consumerAccountId": consumer_account_id,
        "source": stream.source,
        "detailType": stream.detail_type,
        "schemaName": stream.schema_name,
        "ruleName": derived_rule_name,
        "environments": environments
            .iter()
            .map(|(name, enabled)| json!({"name": name, "enabled": enabled}))
            .collect::<Vec<_>>(),
    });
    let creating_request_id = stream.request_id.as_deref().unwrap_or(request_id);

    clients
        .sfn
        .start_execution()
        .state_machine_arn(state_machine_arn)
        .name(format!("activate-{creating_request_id}"))
        .input(workflow_input.to_string())
        .send()
        .await
        .map_err(|e| {
            konductor_common::error::ControlPlaneError::StepFunctions(
                e.into_service_error().to_string(),
            )
        })?;

    Ok(())
}

#[derive(Debug)]
struct Validated {
    producer: validate::DomainRecord,
    consumer: validate::DomainRecord,
    schema: SchemaName,
    rule_name: String,
}

/// Deterministic business validation. `Ok(Err(reason))` means the command is
/// rejected — the caller emits `SubscribeFailed` and acknowledges the message.
async fn validate_request(
    clients: &Clients,
    body: &SubscribeBody,
    organization: &str,
) -> Result<std::result::Result<Validated, String>> {
    let schema = match SchemaName::parse(&body.schema_name) {
        Ok(schema) => schema,
        Err(e) => return Ok(Err(e.to_string())),
    };

    let expected_source = format!("{organization}-{}", body.producer_domain);
    if schema.source != expected_source {
        return Ok(Err(format!(
            "schema source '{}' does not match producer domain identity '{expected_source}'",
            schema.source
        )));
    }

    let derived_rule_name = match rule_name(&body.consumer_domain, &schema.detail_type) {
        Ok(name) => name,
        Err(e) => return Ok(Err(e.to_string())),
    };

    let producer = match validate::lookup_active_domain(&clients.ddb, &body.producer_domain).await?
    {
        DomainLookup::Found(record) => record,
        DomainLookup::NotFound => {
            return Ok(Err(format!(
                "producer domain '{}' not found",
                body.producer_domain
            )))
        }
        DomainLookup::NotActive(status) => {
            return Ok(Err(format!(
                "producer domain '{}' is {status}, not ACTIVE",
                body.producer_domain
            )))
        }
    };

    let consumer = match validate::lookup_active_domain(&clients.ddb, &body.consumer_domain).await?
    {
        DomainLookup::Found(record) => record,
        DomainLookup::NotFound => {
            return Ok(Err(format!(
                "consumer domain '{}' not found",
                body.consumer_domain
            )))
        }
        DomainLookup::NotActive(status) => {
            return Ok(Err(format!(
                "consumer domain '{}' is {status}, not ACTIVE",
                body.consumer_domain
            )))
        }
    };

    for env_name in body.environments.keys() {
        if !producer.environments.contains(env_name) {
            return Ok(Err(format!(
                "unknown environment '{env_name}' — producer domain has {:?}",
                producer.environments
            )));
        }
    }

    Ok(Ok(Validated {
        producer,
        consumer,
        schema,
        rule_name: derived_rule_name,
    }))
}

fn schema_detail_type(schema_name: &str) -> &str {
    schema_name
        .split_once('@')
        .map(|(_, detail_type)| detail_type)
        .unwrap_or(schema_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_sdk_dynamodb::operation::get_item::GetItemOutput;
    use aws_sdk_dynamodb::types::AttributeValue;
    use aws_smithy_mocks::{mock, mock_client, RuleMode};
    use konductor_common::dynamodb::s;

    fn set_env() {
        std::env::set_var("DOMAINS_TABLE", "domains");
        std::env::set_var("EVENT_STREAMS_TABLE", "streams");
        std::env::set_var("KONDUKTOR_EVENT_BUS", "konductor-bus");
        std::env::set_var("ORGANIZATION", "acme");
        std::env::set_var(
            "ACTIVATE_SUBSCRIPTION_STATE_MACHINE_ARN",
            "arn:aws:states:us-east-1:123:stateMachine:activate",
        );
    }

    fn domain_item(name: &str, owner: &str, status: &str) -> GetItemOutput {
        GetItemOutput::builder()
            .item("domainName", s(name))
            .item("ownerAccountId", s(owner))
            .item("status", s(status))
            .item("environments", AttributeValue::L(vec![s("dev"), s("prod")]))
            .build()
    }

    fn body(consumer: &str, producer: &str, schema: &str) -> SubscribeBody {
        SubscribeBody {
            consumer_domain: consumer.to_string(),
            producer_domain: producer.to_string(),
            schema_name: schema.to_string(),
            environments: HashMap::new(),
        }
    }

    fn clients_with_domains(producer_owner: &str, consumer_owner: &str) -> Clients {
        let producer_owner = producer_owner.to_string();
        let consumer_owner = consumer_owner.to_string();
        let get_rule = mock!(aws_sdk_dynamodb::Client::get_item)
            .match_requests(|req| req.key().unwrap().get("domainName").is_some())
            .then_output(move || domain_item("orders", &producer_owner, "ACTIVE"));
        let consumer_rule = mock!(aws_sdk_dynamodb::Client::get_item)
            .match_requests(|req| {
                req.key()
                    .unwrap()
                    .get("domainName")
                    .and_then(|v| v.as_s().ok())
                    .map(|v| v == "checkout")
                    .unwrap_or(false)
            })
            .then_output(move || domain_item("checkout", &consumer_owner, "ACTIVE"));
        Clients {
            ddb: mock_client!(
                aws_sdk_dynamodb,
                RuleMode::MatchAny,
                [&consumer_rule, &get_rule]
            ),
            eb: mock_client!(aws_sdk_eventbridge, []),
            sfn: mock_client!(aws_sdk_sfn, []),
            lambda: mock_client!(aws_sdk_lambda, []),
        }
    }

    #[tokio::test]
    async fn active_domains_pass_validation() {
        set_env();
        let clients = clients_with_domains("111122223333", "444455556666");
        let body = body("checkout", "orders", "acme-orders@OrderNotification");

        let verdict = validate_request(&clients, &body, "acme").await.unwrap();

        assert!(verdict.is_ok());
    }

    #[tokio::test]
    async fn self_subscription_is_permitted() {
        set_env();
        let owner = "444455556666";
        let get_rule = mock!(aws_sdk_dynamodb::Client::get_item)
            .then_output(move || domain_item("checkout", owner, "ACTIVE"));
        let clients = Clients {
            ddb: mock_client!(aws_sdk_dynamodb, RuleMode::MatchAny, [&get_rule]),
            eb: mock_client!(aws_sdk_eventbridge, []),
            sfn: mock_client!(aws_sdk_sfn, []),
            lambda: mock_client!(aws_sdk_lambda, []),
        };
        let body = body("checkout", "checkout", "acme-checkout@CartAbandoned");

        let verdict = validate_request(&clients, &body, "acme").await.unwrap();

        assert!(verdict.is_ok());
    }

    #[tokio::test]
    async fn schema_source_mismatching_producer_identity_is_rejected() {
        set_env();
        let clients = clients_with_domains("111122223333", "444455556666");
        let body = body("checkout", "orders", "acme-billing@OrderNotification");

        let verdict = validate_request(&clients, &body, "acme").await.unwrap();

        assert!(verdict
            .unwrap_err()
            .contains("does not match producer domain identity"));
    }

    #[tokio::test]
    async fn malformed_schema_name_is_rejected() {
        set_env();
        let clients = clients_with_domains("111122223333", "444455556666");
        let body = body("checkout", "orders", "no-at-sign");

        let verdict = validate_request(&clients, &body, "acme").await.unwrap();

        assert!(verdict.unwrap_err().contains("must be"));
    }

    #[tokio::test]
    async fn rule_name_over_budget_is_rejected() {
        set_env();
        let clients = clients_with_domains("111122223333", "444455556666");
        let long_event = "E".repeat(80);
        let body = body("checkout", "orders", &format!("acme-orders@{long_event}"));

        let verdict = validate_request(&clients, &body, "acme").await.unwrap();

        assert!(verdict.unwrap_err().contains("at most 64"));
    }

    #[tokio::test]
    async fn unknown_environment_override_is_rejected() {
        set_env();
        let clients = clients_with_domains("111122223333", "444455556666");
        let mut body = body("checkout", "orders", "acme-orders@OrderNotification");
        body.environments
            .insert("qa".to_string(), EnvDesiredState { enabled: false });

        let verdict = validate_request(&clients, &body, "acme").await.unwrap();

        assert!(verdict.unwrap_err().contains("unknown environment 'qa'"));
    }

    #[test]
    fn schema_detail_type_extracts_after_at() {
        assert_eq!(
            schema_detail_type("acme-orders@OrderNotification"),
            "OrderNotification"
        );
    }
}
