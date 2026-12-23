use std::collections::HashMap;
use std::env;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use lambda_runtime::{Error, LambdaEvent};
use serde_json::{json, Value};
use tokio::sync::Semaphore;
use tokio::task::{Id, JoinSet};

use crate::revoke::{process_revocation, RevocationContext, RevocationMessage};
use konductor_common::subscription_transition::sdk::{
    transition_retry_config, transition_timeout_config,
};

const MAX_RECORD_CONCURRENCY: usize = 4;
const ACQUIRE_HEADROOM: Duration = Duration::from_secs(16);
const INVOCATION_CUTOFF: Duration = Duration::from_secs(1);

#[derive(Clone)]
pub struct Clients {
    pub ddb: aws_sdk_dynamodb::Client,
    pub eb: aws_sdk_eventbridge::Client,
}

impl Clients {
    pub fn new(config: &aws_config::SdkConfig) -> Self {
        let ddb_config = aws_sdk_dynamodb::config::Builder::from(config)
            .retry_config(transition_retry_config())
            .timeout_config(transition_timeout_config())
            .build();
        let eventbridge_config = aws_sdk_eventbridge::config::Builder::from(config)
            .retry_config(transition_retry_config())
            .timeout_config(transition_timeout_config())
            .build();
        Self {
            ddb: aws_sdk_dynamodb::Client::from_conf(ddb_config),
            eb: aws_sdk_eventbridge::Client::from_conf(eventbridge_config),
        }
    }
}

#[derive(Clone, Copy)]
struct InvocationDeadline {
    at: tokio::time::Instant,
}

impl InvocationDeadline {
    fn from_epoch_ms(epoch_ms: u64) -> Self {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        Self::after(Duration::from_millis(epoch_ms.saturating_sub(now_ms)))
    }

    fn after(remaining: Duration) -> Self {
        Self {
            at: tokio::time::Instant::now() + remaining,
        }
    }

    fn remaining(self) -> Duration {
        self.at
            .saturating_duration_since(tokio::time::Instant::now())
    }
}

#[derive(Clone)]
struct WorkerContext {
    clients: Clients,
    streams_table: Arc<str>,
    entitlements_table: Arc<str>,
    organization: Arc<str>,
}

impl WorkerContext {
    fn from_env(clients: Clients) -> Result<Self> {
        Ok(Self {
            clients,
            streams_table: env::var("EVENT_STREAMS_TABLE")
                .context("EVENT_STREAMS_TABLE not set")?
                .into(),
            entitlements_table: env::var("ENTITLEMENTS_TABLE")
                .context("ENTITLEMENTS_TABLE not set")?
                .into(),
            organization: env::var("ORGANIZATION")
                .context("ORGANIZATION not set")?
                .into(),
        })
    }

    async fn process(
        &self,
        record: Value,
        message_id: &str,
        deadline: InvocationDeadline,
    ) -> Result<()> {
        let body = record
            .get("body")
            .and_then(|body| body.as_str())
            .context("missing SQS record body")?;
        let message: RevocationMessage =
            serde_json::from_str(body).context("invalid revocation message")?;
        let ctx = RevocationContext {
            ddb: &self.clients.ddb,
            eb: &self.clients.eb,
            streams_table: &self.streams_table,
            entitlements_table: &self.entitlements_table,
            organization: &self.organization,
        };
        let remaining = || deadline.remaining();
        process_revocation(&ctx, &message, message_id, &remaining).await
    }
}

pub async fn handle(clients: &Clients, event: LambdaEvent<Value>) -> Result<Value, Error> {
    let records = event
        .payload
        .get("Records")
        .and_then(|records| records.as_array())
        .context("missing Records array")?
        .clone();
    let deadline = InvocationDeadline::from_epoch_ms(event.context.deadline);
    let worker = WorkerContext::from_env(clients.clone())?;
    let failures = process_batch(
        records,
        deadline,
        Arc::new(Semaphore::new(MAX_RECORD_CONCURRENCY)),
        move |record, message_id, deadline| {
            let worker = worker.clone();
            async move { worker.process(record, &message_id, deadline).await }
        },
    )
    .await;
    let batch_item_failures: Vec<_> = failures
        .into_iter()
        .map(|message_id| json!({ "itemIdentifier": message_id }))
        .collect();
    Ok(json!({ "batchItemFailures": batch_item_failures }))
}

async fn process_batch<F, Fut>(
    records: Vec<Value>,
    deadline: InvocationDeadline,
    semaphore: Arc<Semaphore>,
    processor: F,
) -> Vec<String>
where
    F: Fn(Value, String, InvocationDeadline) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<()>> + Send + 'static,
{
    let processor = Arc::new(processor);
    let mut tasks = JoinSet::new();
    let mut message_ids: HashMap<Id, String> = HashMap::new();
    for record in records {
        let Some(message_id) = record
            .get("messageId")
            .and_then(|message_id| message_id.as_str())
            .map(str::to_string)
        else {
            tracing::error!("skipping SQS record without messageId");
            continue;
        };
        let semaphore = semaphore.clone();
        let processor = processor.clone();
        let task_message_id = message_id.clone();
        let handle = tasks.spawn(async move {
            if deadline.remaining() < ACQUIRE_HEADROOM {
                tracing::error!(message_id = task_message_id, "revocation record missed its concurrency-slot deadline");
                return Some(task_message_id);
            }
            let wait = deadline
                .remaining()
                .checked_sub(ACQUIRE_HEADROOM)
                .unwrap_or_default();
            let _permit = match tokio::time::timeout(wait, semaphore.acquire_owned()).await {
                Ok(Ok(permit)) => permit,
                Ok(Err(error)) => {
                    tracing::error!(error = %error, message_id = task_message_id, "revocation concurrency slot closed");
                    return Some(task_message_id);
                }
                Err(_) => {
                    tracing::error!(message_id = task_message_id, "revocation record missed its concurrency-slot deadline");
                    return Some(task_message_id);
                }
            };
            match processor(record, task_message_id.clone(), deadline).await {
                Ok(()) => None,
                Err(error) => {
                    tracing::error!(error = %error, message_id = task_message_id, "revocation processing failed; reporting for retry");
                    Some(task_message_id)
                }
            }
        });
        message_ids.insert(handle.id(), message_id);
    }

    let mut failures = Vec::new();
    let cutoff = tokio::time::sleep(deadline.remaining().saturating_sub(INVOCATION_CUTOFF));
    tokio::pin!(cutoff);
    while !tasks.is_empty() {
        tokio::select! {
            joined = tasks.join_next() => {
                collect_task_result(&mut failures, joined, &message_ids);
            }
            () = &mut cutoff => {
                tasks.abort_all();
                while let Some(joined) = tasks.join_next().await {
                    collect_task_result(&mut failures, Some(joined), &message_ids);
                }
            }
        }
    }
    failures
}

fn collect_task_result(
    failures: &mut Vec<String>,
    joined: Option<Result<Option<String>, tokio::task::JoinError>>,
    message_ids: &HashMap<Id, String>,
) {
    match joined {
        Some(Ok(Some(message_id))) => failures.push(message_id),
        Some(Ok(None)) | None => {}
        Some(Err(error)) => {
            if let Some(message_id) = message_ids.get(&error.id()) {
                tracing::error!(error = %error, message_id, "revocation task did not finish; reporting for retry");
                failures.push(message_id.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests;
