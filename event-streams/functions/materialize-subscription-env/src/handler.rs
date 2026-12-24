use anyhow::{Context, Result};
use lambda_runtime::Error;
use serde::Deserialize;
use serde_json::Value;

use konductor_common::subscription_transition::sdk::transition_timeout_config;

use crate::config::Config;
use crate::{create, repin};

pub struct Clients {
    pub ddb: aws_sdk_dynamodb::Client,
    pub schemas: aws_sdk_schemas::Client,
    pub eventbridge: aws_sdk_eventbridge::Client,
    pub cloudwatch: aws_sdk_cloudwatch::Client,
}

impl Clients {
    pub fn new(config: &aws_config::SdkConfig) -> Self {
        Self {
            ddb: aws_sdk_dynamodb::Client::from_conf(
                aws_sdk_dynamodb::config::Builder::from(config)
                    .timeout_config(transition_timeout_config())
                    .build(),
            ),
            schemas: aws_sdk_schemas::Client::new(config),
            eventbridge: aws_sdk_eventbridge::Client::from_conf(
                aws_sdk_eventbridge::config::Builder::from(config)
                    .timeout_config(transition_timeout_config())
                    .build(),
            ),
            cloudwatch: aws_sdk_cloudwatch::Client::new(config),
        }
    }
}

#[derive(Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum MaterializeMode {
    /// Full materialization: resolve the pin, create rule, target, and alarm.
    #[default]
    Create,
    /// Promotion re-pin: rewrite the rule's version list only. Targets,
    /// alarms, and entitlement checks are untouched — the rule already exists.
    Repin,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MaterializeInput {
    pub(crate) producer_domain: String,
    pub(crate) consumer_domain: String,
    #[serde(default)]
    pub(crate) consumer_account_id: String,
    pub(crate) source: String,
    pub(crate) detail_type: String,
    pub(crate) schema_name: String,
    pub(crate) rule_name: String,
    pub(crate) environment: String,
    pub(crate) enabled: bool,
    #[serde(default)]
    pub(crate) trigger_id: Option<String>,
    #[serde(default)]
    pub(crate) deadline_epoch_ms: Option<i64>,
    #[serde(default)]
    pub(crate) mode: MaterializeMode,
    /// Explicit pattern versions for `mode: repin` (created modes resolve the
    /// pin from the registry instead).
    #[serde(default)]
    pub(crate) versions: Vec<i64>,
    /// `mode: repin` only: commit the new pin to the stream record after the
    /// rule update commits (the narrow step; widen leaves the recorded pin).
    #[serde(default)]
    pub(crate) commit_pin: bool,
    /// `mode: repin` only: operation facts for the upgrade phase snapshots.
    /// Absent when system-event emission is disabled or for legacy in-flight
    /// executions; the step then writes no snapshots.
    #[serde(default)]
    pub(crate) upgrade: Option<crate::repin::UpgradeFactsInput>,
}

pub async fn handle(clients: &Clients, event: Value) -> Result<Value, Error> {
    let input: MaterializeInput =
        serde_json::from_value(event).context("invalid materialization input")?;
    if let Some(trigger_id) = &input.trigger_id {
        tracing::info!(%trigger_id, "materializing subscription environment");
    }
    let config = Config::from_env()?;
    match input.mode {
        MaterializeMode::Create => Ok(serde_json::to_value(
            create::materialize(clients, &config, &input).await?,
        )?),
        MaterializeMode::Repin => Ok(serde_json::to_value(
            repin::repin(clients, &config, &input).await?,
        )?),
    }
}
