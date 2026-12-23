use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::env;

use crate::handler::Clients;
use crate::validate::{self, DomainLookup};
use konductor_common::error::ControlPlaneError;
use konductor_common::grant_engine::{actions, DynamoGrantEngine};
use konductor_common::principal::TrustedPrincipal;
use konductor_common::streams::{EventStream, StreamStatus, SubscriptionId};
use konductor_common::streams_db;
use konductor_common::subscription_resource::SubscriptionResource;
use konductor_common::subscription_transition::{
    command_time, reconcile_update, RemainingTime, TransitionContext, TransitionOutcome,
};

pub mod command;
mod rematerialize;
mod report;

use rematerialize::LambdaRematerializer;
use report::{environment_outcome, UpdateFailureReason};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStateMessage {
    pub body: UpdateStateBody,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStateBody {
    pub subscription_id: String,
    pub consumer_domain: String,
    pub environments: HashMap<String, EnvDesiredState>,
}

#[derive(Debug, Deserialize)]
pub struct EnvDesiredState {
    pub enabled: bool,
}

enum StreamLookup {
    Ready(Box<EventStream>, validate::DomainRecord),
    Failed(String),
}

pub async fn handle(
    clients: &Clients,
    authorizer: &DynamoGrantEngine,
    record: &Value,
    message: &UpdateStateMessage,
    principal: &TrustedPrincipal,
    message_id: &str,
    remaining: RemainingTime<'_>,
) -> Result<()> {
    let result = handle_inner(
        clients, authorizer, record, message, principal, message_id, remaining,
    )
    .await;

    if result.is_err() {
        let max_receive_count = command::configured_max_receive_count()?;
        if command::is_final_receive(record, max_receive_count) {
            let cp_bus = env::var("KONDUKTOR_EVENT_BUS").context("KONDUKTOR_EVENT_BUS not set")?;
            report::emit_failed(
                &clients.eb,
                &cp_bus,
                &message.body.subscription_id,
                UpdateFailureReason::RetriesExhausted.to_string(),
            )
            .await?;
        }
    }

    result
}
async fn handle_inner(
    clients: &Clients,
    authorizer: &DynamoGrantEngine,
    record: &Value,
    message: &UpdateStateMessage,
    principal: &TrustedPrincipal,
    message_id: &str,
    remaining: RemainingTime<'_>,
) -> Result<()> {
    let cp_bus = env::var("KONDUKTOR_EVENT_BUS").context("KONDUKTOR_EVENT_BUS not set")?;
    let streams_table = env::var("EVENT_STREAMS_TABLE").context("EVENT_STREAMS_TABLE not set")?;
    let entitlements_table =
        env::var("ENTITLEMENTS_TABLE").context("ENTITLEMENTS_TABLE not set")?;
    let organization = env::var("ORGANIZATION").context("ORGANIZATION not set")?;
    let function_arn =
        env::var("MATERIALIZE_FUNCTION_ARN").context("MATERIALIZE_FUNCTION_ARN not set")?;

    let body = &message.body;
    let emit_failed =
        |reason: String| report::emit_failed(&clients.eb, &cp_bus, &body.subscription_id, reason);

    let command_time = match command_time(record) {
        Ok(command_time) => command_time,
        Err(ControlPlaneError::InvalidCommandTime { reason }) => {
            tracing::warn!(
                message_id,
                reason,
                "rejecting invalid subscription command time"
            );
            return emit_failed(UpdateFailureReason::InvalidCommandTime.to_string()).await;
        }
        Err(error) => return Err(error.into()),
    };

    let id = match SubscriptionId::parse(&body.subscription_id) {
        Ok(id) => id,
        Err(e) => return emit_failed(e.to_string()).await,
    };
    if id.consumer_domain != body.consumer_domain {
        return emit_failed(format!(
            "consumerDomain '{}' does not match subscription id consumer '{}'",
            body.consumer_domain, id.consumer_domain
        ))
        .await;
    }

    if !authorize_transitions(authorizer, principal, body, &id).await? {
        return emit_failed("unauthorized".to_string()).await;
    }

    let (stream, domain) =
        match load_validated_stream(clients, body, &id, &streams_table, &organization).await? {
            StreamLookup::Ready(stream, domain) => (stream, domain),
            StreamLookup::Failed(reason) => return emit_failed(reason).await,
        };

    let runner = UpdateRunner {
        clients,
        stream: &stream,
        principal,
        message_id,
        remaining,
        streams_table: &streams_table,
        entitlements_table: &entitlements_table,
        organization: &organization,
        function_arn,
        consumer_account_id: domain.owner_account_id.clone(),
    };
    let outcomes = runner.run(body, command_time).await?;
    let env_outcomes = outcomes.values;

    if env_outcomes.is_empty() {
        let reason = if outcomes.not_entitled {
            UpdateFailureReason::NotEntitled {
                consumer: &id.consumer_domain,
                detail_type: &id.detail_type,
            }
        } else {
            UpdateFailureReason::Superseded
        };
        return emit_failed(reason.to_string()).await;
    }

    report::emit_succeeded(&clients.eb, &cp_bus, &body.subscription_id, env_outcomes).await
}

struct UpdateRunner<'a> {
    clients: &'a Clients,
    stream: &'a EventStream,
    principal: &'a TrustedPrincipal,
    message_id: &'a str,
    remaining: RemainingTime<'a>,
    streams_table: &'a str,
    entitlements_table: &'a str,
    organization: &'a str,
    function_arn: String,
    consumer_account_id: String,
}

struct EnvironmentOutcomes {
    values: serde_json::Map<String, Value>,
    not_entitled: bool,
}

impl UpdateRunner<'_> {
    async fn run(
        &self,
        body: &UpdateStateBody,
        command_time: konductor_common::subscription_transition::CommandTime,
    ) -> Result<EnvironmentOutcomes> {
        let rematerializer = LambdaRematerializer::new(
            &self.clients.lambda,
            self.function_arn.clone(),
            self.consumer_account_id.clone(),
        );
        let mut values = serde_json::Map::new();
        let mut not_entitled = false;
        for (environment, desired) in &body.environments {
            let context = TransitionContext {
                ddb: &self.clients.ddb,
                eventbridge: &self.clients.eb,
                streams_table: self.streams_table,
                entitlements_table: self.entitlements_table,
                organization: self.organization,
                stream: self.stream,
                environment,
                trigger_id: self.message_id,
                revocation_id: None,
                entitlement_id: None,
                principal_id: Some(self.principal.principal_id()),
                authentication_mechanism: Some(match self.principal.authentication_mechanism() {
                    konductor_common::principal::AuthenticationMechanism::Oauth => "oauth",
                    konductor_common::principal::AuthenticationMechanism::Iam => "iam",
                }),
            };
            let outcome = reconcile_update(
                &context,
                &rematerializer,
                desired.enabled,
                command_time,
                self.remaining,
            )
            .await
            .map_err(|error| anyhow::Error::new(error.0))?;
            if let TransitionOutcome::Superseded { enabled } = outcome {
                tracing::info!(
                    self.message_id,
                    environment,
                    enabled,
                    "omitting superseded environment from update outcome"
                );
            }
            not_entitled |= matches!(outcome, TransitionOutcome::NotEntitled { .. });
            if let Some(value) = environment_outcome(outcome) {
                values.insert(environment.clone(), value);
            }
        }
        Ok(EnvironmentOutcomes {
            values,
            not_entitled,
        })
    }
}

async fn authorize_transitions(
    authorizer: &DynamoGrantEngine,
    principal: &TrustedPrincipal,
    body: &UpdateStateBody,
    id: &SubscriptionId,
) -> Result<bool> {
    let resource =
        SubscriptionResource::new(&id.consumer_domain, &id.producer_domain, &id.detail_type)?
            .to_string();
    let enabling = body.environments.values().any(|desired| desired.enabled);
    let disabling = body.environments.values().any(|desired| !desired.enabled);

    for (required, action) in [
        (enabling, actions::SUBSCRIPTION_ENABLE),
        (disabling, actions::SUBSCRIPTION_DISABLE),
    ] {
        if required {
            let decision = authorizer
                .authorize_checked(principal, action, &resource)
                .await?;
            if !decision.is_allowed() {
                tracing::warn!(
                    action,
                    resource,
                    "subscription state-change authorization denied"
                );
                return Ok(false);
            }
        }
    }
    Ok(true)
}

async fn load_validated_stream(
    clients: &Clients,
    body: &UpdateStateBody,
    id: &SubscriptionId,
    streams_table: &str,
    organization: &str,
) -> Result<StreamLookup> {
    let domain = match validate::lookup_active_domain(&clients.ddb, &id.consumer_domain).await? {
        DomainLookup::Found(domain) => domain,
        DomainLookup::NotFound => {
            return Ok(StreamLookup::Failed(format!(
                "consumer domain '{}' not found",
                id.consumer_domain
            )))
        }
        DomainLookup::NotActive(status) => {
            return Ok(StreamLookup::Failed(format!(
                "consumer domain '{}' is {status}, not ACTIVE",
                id.consumer_domain
            )))
        }
    };

    let schema_name = format!("{organization}-{}@{}", id.producer_domain, id.detail_type);
    let Some(stream) = streams_db::get_stream(
        &clients.ddb,
        streams_table,
        &id.producer_domain,
        &schema_name,
        &id.consumer_domain,
    )
    .await?
    else {
        return Ok(StreamLookup::Failed(format!(
            "subscription '{}' not found",
            body.subscription_id
        )));
    };

    if stream.status != StreamStatus::Active {
        return Ok(StreamLookup::Failed(format!(
            "subscription '{}' is {}, not ACTIVE — only active streams can change state",
            body.subscription_id, stream.status
        )));
    }

    for env_name in body.environments.keys() {
        if !stream.environments.contains_key(env_name) {
            return Ok(StreamLookup::Failed(format!(
                "unknown environment '{env_name}' for subscription '{}'",
                body.subscription_id
            )));
        }
    }

    Ok(StreamLookup::Ready(Box::new(stream), domain))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn message_deserializes_flat_verb_body() {
        let message: UpdateStateMessage = serde_json::from_value(json!({
            "body": {
                "subscriptionId": "checkout.orders.OrderNotification",
                "consumerDomain": "checkout",
                "environments": { "prod": { "enabled": true } }
            }
        }))
        .unwrap();

        assert_eq!(
            message.body.subscription_id,
            "checkout.orders.OrderNotification"
        );
        assert_eq!(message.body.consumer_domain, "checkout");
        assert!(message.body.environments["prod"].enabled);
    }
}
