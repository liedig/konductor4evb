use crate::error::ControlPlaneError;
use crate::subscription_transition::commit::Snapshot;
use crate::subscription_transition::TransitionContext;

use super::{Producer, UpdateIntent};
use crate::subscription_transition::CommandTime;

fn command_time(update: Option<UpdateIntent>) -> Option<CommandTime> {
    update.map(|intent| intent.command_time)
}

pub(crate) fn log_outcome(
    ctx: &TransitionContext<'_>,
    producer: Producer,
    attempt: u32,
    outcome: &'static str,
    update: Option<UpdateIntent>,
    snapshot: Option<&Snapshot>,
) {
    let command = command_time(update);
    tracing::info!(
        producer_role = producer.as_str(),
        consumer = %ctx.stream.consumer_domain,
        producer = %ctx.stream.producer_domain,
        schema = %ctx.stream.schema_name,
        environment = ctx.environment,
        attempt,
        outcome,
        trigger = ctx.trigger_id,
        revocation_id = ctx.revocation_id,
        entitlement_id = ctx.entitlement_id,
        principal_id = ctx.principal_id,
        authentication_mechanism = ctx.authentication_mechanism,
        commandAt = command.and_then(CommandTime::accepted).map(|time| time.epoch_ms()),
        commandAtSource = command.map(CommandTime::source),
        storedCommandAt = snapshot.and_then(|current| current.stored_command_at),
        storedValue = snapshot.and_then(|current| {
            current.stream.environments.get(ctx.environment).map(|env| env.enabled)
        }),
        "subscription transition"
    );
}

pub(crate) fn log_source_error(
    ctx: &TransitionContext<'_>,
    producer: Producer,
    attempt: u32,
    outcome: &'static str,
    update: Option<UpdateIntent>,
    error: &dyn std::fmt::Display,
) {
    let command = command_time(update);
    tracing::warn!(
        producer_role = producer.as_str(),
        consumer = %ctx.stream.consumer_domain,
        producer = %ctx.stream.producer_domain,
        schema = %ctx.stream.schema_name,
        environment = ctx.environment,
        attempt,
        outcome,
        trigger = ctx.trigger_id,
        revocation_id = ctx.revocation_id,
        entitlement_id = ctx.entitlement_id,
        principal_id = ctx.principal_id,
        authentication_mechanism = ctx.authentication_mechanism,
        commandAt = command.and_then(CommandTime::accepted).map(|time| time.epoch_ms()),
        commandAtSource = command.map(CommandTime::source),
        error = %error,
        "subscription transition"
    );
}

pub(super) fn log_fail_closed(
    ctx: &TransitionContext<'_>,
    producer: Producer,
    attempt: u32,
    update: Option<UpdateIntent>,
    error: &ControlPlaneError,
) {
    let command = command_time(update);
    tracing::error!(
        producer_role = producer.as_str(),
        consumer = %ctx.stream.consumer_domain,
        producer = %ctx.stream.producer_domain,
        schema = %ctx.stream.schema_name,
        environment = ctx.environment,
        attempt,
        outcome = "fail_closed_incomplete",
        trigger = ctx.trigger_id,
        revocation_id = ctx.revocation_id,
        entitlement_id = ctx.entitlement_id,
        principal_id = ctx.principal_id,
        authentication_mechanism = ctx.authentication_mechanism,
        commandAt = command.and_then(CommandTime::accepted).map(|time| time.epoch_ms()),
        commandAtSource = command.map(CommandTime::source),
        error = %error,
        "subscription transition"
    );
}
