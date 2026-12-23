use std::collections::HashMap;

use aws_sdk_dynamodb::operation::update_item::UpdateItemError;
use aws_sdk_dynamodb::types::AttributeValue;
use chrono::Utc;

use crate::dynamodb::s;
use crate::error::ControlPlaneError;
use crate::streams::{EventStream, StreamStatus};
use crate::streams_db::{item_to_stream, PK, SK};

use super::command_time::CommandTime;
use super::converge::UpdateIntent;
use super::coverage::Coverage;
use super::TransitionContext;

pub(super) struct Snapshot {
    pub stream: EventStream,
    pub stored_updated_at: String,
    pub stored_command_at: Option<i64>,
    pub command_map_exists: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CommitKind {
    Committed,
    AlreadyDesired,
    Superseded,
    NotEntitled,
}

pub(super) fn stream_read_failed(ctx: &TransitionContext<'_>) -> ControlPlaneError {
    ControlPlaneError::StreamReadFailed {
        producer_domain: ctx.stream.producer_domain.clone(),
        schema_name: ctx.stream.schema_name.clone(),
        consumer_domain: ctx.stream.consumer_domain.clone(),
    }
}

pub(super) async fn read_snapshot(
    ctx: &TransitionContext<'_>,
    decode_fence: bool,
) -> Result<Snapshot, ControlPlaneError> {
    let output = ctx
        .ddb
        .get_item()
        .table_name(ctx.streams_table)
        .key(PK, s(&ctx.stream.producer_domain))
        .key(
            SK,
            s(&EventStream::sort_key(
                &ctx.stream.schema_name,
                &ctx.stream.consumer_domain,
            )),
        )
        .consistent_read(true)
        .send()
        .await
        .map_err(|_| stream_read_failed(ctx))?;
    let item = output.item.ok_or_else(|| stream_read_failed(ctx))?;
    let stored_updated_at = item
        .get("updatedAt")
        .and_then(|value| value.as_s().ok())
        .cloned()
        .ok_or_else(|| stream_read_failed(ctx))?;
    let stream = item_to_stream(&item).ok_or_else(|| stream_read_failed(ctx))?;
    let command_map_exists = item.contains_key("stateCommandAt");
    let stored_command_at = if decode_fence {
        match item.get("stateCommandAt") {
            None => None,
            Some(value) => {
                let entries =
                    value
                        .as_m()
                        .map_err(|_| ControlPlaneError::MalformedCommandFence {
                            environment: ctx.environment.to_string(),
                        })?;
                entries
                    .get(ctx.environment)
                    .map(|value| {
                        value
                            .as_n()
                            .ok()
                            .and_then(|number| number.parse::<i64>().ok())
                            .ok_or_else(|| ControlPlaneError::MalformedCommandFence {
                                environment: ctx.environment.to_string(),
                            })
                    })
                    .transpose()?
            }
        }
    } else {
        None
    };
    Ok(Snapshot {
        stream,
        stored_updated_at,
        stored_command_at,
        command_map_exists,
    })
}

fn superseded(
    command: CommandTime,
    stored: Option<i64>,
    current_value: bool,
    requested: bool,
) -> bool {
    match (command, stored) {
        (CommandTime::Legacy, Some(_)) => true,
        (CommandTime::Legacy, None) => false,
        (CommandTime::Accepted(_), None) => false,
        (CommandTime::Accepted(time), Some(stored)) => {
            stored > time.epoch_ms() || (stored == time.epoch_ms() && current_value != requested)
        }
    }
}

fn already_desired(
    command: CommandTime,
    stored: Option<i64>,
    current: bool,
    requested: bool,
) -> bool {
    matches!(command, CommandTime::Accepted(time) if stored == Some(time.epoch_ms()) && current == requested)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn commit(
    ctx: &TransitionContext<'_>,
    update: Option<UpdateIntent>,
    snapshot: &Snapshot,
    coverage: Coverage,
) -> Result<CommitKind, ControlPlaneError> {
    let environment = snapshot
        .stream
        .environments
        .get(ctx.environment)
        .ok_or_else(|| stream_read_failed(ctx))?;
    if let Some(update) = update {
        if update.requested && coverage == Coverage::Uncovered {
            return Ok(CommitKind::NotEntitled);
        }
        if superseded(
            update.command_time,
            snapshot.stored_command_at,
            environment.enabled,
            update.requested,
        ) {
            return Ok(CommitKind::Superseded);
        }
        if already_desired(
            update.command_time,
            snapshot.stored_command_at,
            environment.enabled,
            update.requested,
        ) {
            return Ok(CommitKind::AlreadyDesired);
        }
        write_commit(ctx, snapshot, update.requested, Some(update.command_time)).await?;
        return Ok(CommitKind::Committed);
    }

    if coverage == Coverage::Uncovered && environment.enabled {
        write_commit(ctx, snapshot, false, None).await?;
        Ok(CommitKind::Committed)
    } else {
        Ok(CommitKind::AlreadyDesired)
    }
}

async fn write_commit(
    ctx: &TransitionContext<'_>,
    snapshot: &Snapshot,
    enabled: bool,
    command: Option<CommandTime>,
) -> Result<(), ControlPlaneError> {
    let version = &snapshot.stored_updated_at;
    let now = Utc::now().to_rfc3339();
    let mut builder = ctx
        .ddb
        .update_item()
        .table_name(ctx.streams_table)
        .key(PK, s(&ctx.stream.producer_domain))
        .key(
            SK,
            s(&EventStream::sort_key(
                &ctx.stream.schema_name,
                &ctx.stream.consumer_domain,
            )),
        )
        .expression_attribute_names("#env", ctx.environment)
        .expression_attribute_values(":version", s(version))
        .expression_attribute_values(":now", s(&now))
        .expression_attribute_values(":enabled", AttributeValue::Bool(enabled));

    match command {
        Some(CommandTime::Accepted(time)) if snapshot.command_map_exists => {
            builder = builder
                .update_expression(
                    "SET environments.#env.enabled = :enabled, stateCommandAt.#env = :time, updatedAt = :now",
                )
                .condition_expression(
                    "updatedAt = :version AND (attribute_not_exists(stateCommandAt.#env) OR stateCommandAt.#env < :time)",
                )
                .expression_attribute_values(":time", AttributeValue::N(time.epoch_ms().to_string()));
        }
        Some(CommandTime::Accepted(time)) => {
            let map = AttributeValue::M(HashMap::from([(
                ctx.environment.to_string(),
                AttributeValue::N(time.epoch_ms().to_string()),
            )]));
            builder = builder
                .update_expression(
                    "SET environments.#env.enabled = :enabled, stateCommandAt = :map, updatedAt = :now",
                )
                .condition_expression(
                    "updatedAt = :version AND attribute_not_exists(stateCommandAt)",
                )
                .expression_attribute_values(":map", map);
        }
        Some(CommandTime::Legacy) => {
            builder = builder
                .update_expression("SET environments.#env.enabled = :enabled, updatedAt = :now")
                .condition_expression(
                    "updatedAt = :version AND attribute_not_exists(stateCommandAt.#env)",
                );
        }
        None => {
            builder = builder
                .update_expression("SET environments.#env.enabled = :enabled, updatedAt = :now")
                .condition_expression("updatedAt = :version");
        }
    }

    match builder.send().await {
        Ok(_) => Ok(()),
        Err(error)
            if matches!(
                error.as_service_error(),
                Some(UpdateItemError::ConditionalCheckFailedException(_))
            ) =>
        {
            Err(ControlPlaneError::SubscriptionTransitionConflict {
                environment: ctx.environment.to_string(),
                attempts: 1,
            })
        }
        Err(error) => Err(ControlPlaneError::DynamoDb(format!("{error:?}"))),
    }
}

pub(super) fn has_rule(status: StreamStatus) -> bool {
    matches!(status, StreamStatus::Active | StreamStatus::Failed)
}
