use std::env;

use anyhow::{Context, Result};
use lambda_runtime::{Error, LambdaEvent};
use serde_json::{json, Value};

use crate::revoke::{process_revocation, RevocationContext, RevocationMessage};

pub struct Clients {
    pub ddb: aws_sdk_dynamodb::Client,
    pub eb: aws_sdk_eventbridge::Client,
}

impl Clients {
    pub fn new(config: &aws_config::SdkConfig) -> Self {
        Self {
            ddb: aws_sdk_dynamodb::Client::new(config),
            eb: aws_sdk_eventbridge::Client::new(config),
        }
    }
}

pub async fn handle(clients: &Clients, event: LambdaEvent<Value>) -> Result<Value, Error> {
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
        if let Err(e) = process_record(clients, record).await {
            tracing::error!(error = %e, message_id, "revocation processing failed; reporting for retry");
            batch_item_failures.push(json!({ "itemIdentifier": message_id }));
        }
    }

    Ok(json!({ "batchItemFailures": batch_item_failures }))
}

async fn process_record(clients: &Clients, record: &Value) -> Result<()> {
    let body = record
        .get("body")
        .and_then(|b| b.as_str())
        .context("missing SQS record body")?;
    let message: RevocationMessage =
        serde_json::from_str(body).context("invalid revocation message")?;

    let ctx = RevocationContext {
        ddb: &clients.ddb,
        eb: &clients.eb,
        streams_table: &env::var("EVENT_STREAMS_TABLE").context("EVENT_STREAMS_TABLE not set")?,
        entitlements_table: &env::var("ENTITLEMENTS_TABLE")
            .context("ENTITLEMENTS_TABLE not set")?,
        organization: &env::var("ORGANIZATION").context("ORGANIZATION not set")?,
    };
    process_revocation(&ctx, &message).await
}

#[cfg(test)]
mod tests;
