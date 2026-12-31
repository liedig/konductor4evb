use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::env;

use crate::handler::Clients;
use crate::outcome;
use crate::validate::{self, DomainLookup};
use crate::workflow::{self, WorkflowStart};
use konductor_common::envelope::{rule_name, SchemaName};
use konductor_common::grant_engine::actions;
use konductor_common::principal::{ResourceAuthorizer, TrustedPrincipal};
use konductor_common::streams::{EnvStream, EventStream, StreamStatus};
use konductor_common::streams_db::lifetime::{
    create_stream, get_stored_stream, hold_for_activation, WorkflowHold,
};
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
    let claim = claim_subscription(
        clients,
        &streams_table,
        body,
        &validated,
        request_id,
        accepted_at,
    )
    .await?;
    let (stream, hold, already_exists) = match claim {
        Claim::Superseded => {
            return emit_failed("superseded by a newer unsubscribe".to_string()).await;
        }
        Claim::Unchanged(stream) => (stream, None, true),
        Claim::Resumed(stream, hold) => (stream, Some(hold), true),
        Claim::Created(stream, hold) => (stream, Some(hold), false),
    };

    if let Some(hold) = hold {
        let activation = WorkflowStart {
            state_machine_arn: &state_machine_arn,
            name: format!("activate-{request_id}"),
            input: activation_input(&stream, &validated),
        };
        workflow::start(clients, &streams_table, &stream, hold, activation).await?;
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

enum Claim {
    Created(EventStream, WorkflowHold),
    Resumed(EventStream, WorkflowHold),
    Unchanged(EventStream),
    Superseded,
}

/// Decides what this create applies to, and holds a record that still needs
/// its activation.
///
/// Losing the record to another command is an error, so SQS redelivers this
/// command once the other one has finished.
async fn claim_subscription(
    clients: &Clients,
    streams_table: &str,
    body: &SubscribeBody,
    validated: &Validated,
    request_id: &str,
    accepted_at: DateTime<Utc>,
) -> Result<Claim> {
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
        let subscription_id = stored.stream.subscription_id();
        if stored.unsubscribed_at_or_after(accepted_at) {
            tracing::info!(%subscription_id, "subscribe superseded by an unsubscribe");
            return Ok(Claim::Superseded);
        }
        if stored.is_held(now) {
            bail!("another command for '{subscription_id}' is still running");
        }
        match stored.stream.status {
            StreamStatus::Active => {
                tracing::info!(%subscription_id, "subscription is already active; keeping it");
                return Ok(Claim::Unchanged(stored.stream));
            }
            StreamStatus::Failed
                if stored.stream.request_id.as_deref() == Some(request_id)
                    || stored.created_at_or_after(accepted_at) =>
            {
                tracing::info!(%subscription_id, "this create or a newer one already failed; keeping its result");
                return Ok(Claim::Unchanged(stored.stream));
            }
            StreamStatus::Pending => {
                tracing::info!(%subscription_id, "resuming the activation of a pending subscription");
                return hold_for_activation(
                    &clients.ddb,
                    streams_table,
                    &stored,
                    request_id,
                    accepted_at,
                    now,
                )
                .await?
                .map(|hold| Claim::Resumed(stored.stream, hold))
                .with_context(|| {
                    format!("subscription '{subscription_id}' changed before it was activated")
                });
            }
            _ => {}
        }
    }

    let stream = build_pending_stream(
        body,
        &validated.schema,
        &validated.rule_name,
        &validated.producer.environments,
        request_id,
    );
    let subscription_id = stream.subscription_id();
    create_stream(
        &clients.ddb,
        streams_table,
        &stream,
        request_id,
        accepted_at,
        now,
    )
    .await?
    .map(|hold| Claim::Created(stream, hold))
    .with_context(|| format!("subscription '{subscription_id}' changed while it was being created"))
}

fn build_pending_stream(
    body: &SubscribeBody,
    schema: &SchemaName,
    derived_rule_name: &str,
    environments: &[String],
    request_id: &str,
) -> EventStream {
    let now = Utc::now();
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
        created_at: now,
        updated_at: now,
        removed_at: None,
        expires_at: None,
    }
}

/// Builds the activation input from the stored record, so that a repeated
/// create keeps the environments and enabled flags of the original one.
fn activation_input(stream: &EventStream, validated: &Validated) -> Value {
    let mut environments: Vec<(&String, bool)> = stream
        .environments
        .iter()
        .map(|(name, environment)| (name, environment.enabled))
        .collect();
    environments.sort();
    json!({
        "producerDomain": stream.producer_domain,
        "consumerDomain": stream.consumer_domain,
        "consumerAccountId": validated.consumer.owner_account_id,
        "source": stream.source,
        "detailType": stream.detail_type,
        "schemaName": stream.schema_name,
        "ruleName": validated.rule_name,
        "environments": environments
            .iter()
            .map(|(name, enabled)| json!({"name": name, "enabled": enabled}))
            .collect::<Vec<_>>(),
    })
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
