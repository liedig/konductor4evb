//! Candidate discovery for one revoked entitlement.
//!
//! The revoked scope pattern narrows the candidate query on the event-streams
//! table's producer partition. The shared transition reconciler owns desired
//! state commits and EventBridge calls for every environment that has a rule.

use anyhow::{Context, Result};
use serde::Deserialize;

use konductor_common::entitlement_store::EntitlementStore;
use konductor_common::error::ControlPlaneError;
use konductor_common::grant_engine::covers;
use konductor_common::streams::{EventStream, StreamStatus};
use konductor_common::streams_db;
use konductor_common::subscription_transition::{
    reconcile_revocation, reconcile_revocation_with_coverage, Coverage, RemainingTime,
    TransitionContext,
};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RevocationMessage {
    pub revocation_id: String,
    pub entitlement_id: String,
    pub consumer_domain: String,
    pub producer_domain: String,
    pub scope_pattern: String,
    #[allow(dead_code)]
    pub revoked_at: String,
}

/// The shared context every candidate query and disable runs against.
pub struct RevocationContext<'a> {
    pub ddb: &'a aws_sdk_dynamodb::Client,
    pub eb: &'a aws_sdk_eventbridge::Client,
    pub streams_table: &'a str,
    pub entitlements_table: &'a str,
    pub organization: &'a str,
}

/// Streams on the revoked producer whose schema falls under the revoked pattern.
pub async fn candidates(
    ctx: &RevocationContext<'_>,
    message: &RevocationMessage,
) -> Result<Vec<EventStream>> {
    let schema_prefix = format!("{}-{}@", ctx.organization, message.producer_domain);
    match message.scope_pattern.strip_suffix('*') {
        None => {
            let schema_name = format!("{schema_prefix}{}", message.scope_pattern);
            streams_db::query_streams_by_schema(
                ctx.ddb,
                ctx.streams_table,
                &message.producer_domain,
                &schema_name,
            )
            .await
        }
        Some("") => {
            streams_db::query_streams_by_producer(
                ctx.ddb,
                ctx.streams_table,
                &message.producer_domain,
            )
            .await
        }
        Some(prefix) => {
            streams_db::query_streams_by_schema_prefix(
                ctx.ddb,
                ctx.streams_table,
                &message.producer_domain,
                &format!("{schema_prefix}{prefix}"),
            )
            .await
        }
    }
}

/// Whether `stream` belongs to the revoked consumer and can carry candidate rules.
pub fn is_revocation_target(stream: &EventStream, message: &RevocationMessage) -> bool {
    stream.consumer_domain == message.consumer_domain
        && stream.consumer_domain != stream.producer_domain
        && stream.status != StreamStatus::Removed
}

async fn initial_coverage(
    ctx: &RevocationContext<'_>,
    stream: &EventStream,
) -> Result<Coverage, ControlPlaneError> {
    if stream.consumer_domain == stream.producer_domain {
        return Ok(Coverage::Covered);
    }
    let store = EntitlementStore::new(ctx.ddb.clone(), ctx.entitlements_table);
    let entitlements = store
        .entitlements_for_consumer(&stream.consumer_domain)
        .await
        .map_err(|_| ControlPlaneError::EntitlementReadFailed {
            consumer_domain: stream.consumer_domain.clone(),
        })?;
    Ok(
        if covers(&entitlements, &stream.producer_domain, &stream.detail_type) {
            Coverage::Covered
        } else {
            Coverage::Uncovered
        },
    )
}

/// Legacy sweep disable path; the worker itself uses the transition reconciler.
pub async fn disable_stream_environments(
    ctx: &RevocationContext<'_>,
    stream: &EventStream,
) -> Result<usize> {
    let mut disabled = 0;
    for (env_name, env_stream) in &stream.environments {
        if !env_stream.enabled {
            continue;
        }
        let bus_name = format!(
            "{}-{env_name}-{}-event-bus",
            ctx.organization, stream.producer_domain
        );
        ctx.eb
            .disable_rule()
            .name(&env_stream.rule_name)
            .event_bus_name(&bus_name)
            .send()
            .await
            .map_err(|e| ControlPlaneError::EventBridge(e.into_service_error().to_string()))?;
        streams_db::set_stream_env_enabled(ctx.ddb, ctx.streams_table, stream, env_name, false)
            .await?;
        disabled += 1;
    }
    Ok(disabled)
}

/// Reconciles every candidate environment, retaining all failures until the record ends.
pub async fn process_revocation(
    ctx: &RevocationContext<'_>,
    message: &RevocationMessage,
    trigger_id: &str,
    remaining: RemainingTime<'_>,
) -> Result<()> {
    let candidates = candidates(ctx, message).await.context("candidate query")?;
    let mut failed = false;
    for stream in &candidates {
        if let Err(error) = reconcile_stream(ctx, message, trigger_id, stream, remaining).await {
            failed = true;
            tracing::error!(
                error = %error,
                consumer = stream.consumer_domain,
                schema = stream.schema_name,
                "revocation stream failed"
            );
        }
    }
    if failed {
        anyhow::bail!("one or more revocation candidates failed");
    }
    Ok(())
}

async fn reconcile_stream(
    ctx: &RevocationContext<'_>,
    message: &RevocationMessage,
    trigger_id: &str,
    stream: &EventStream,
    remaining: RemainingTime<'_>,
) -> Result<()> {
    if !is_revocation_target(stream, message) {
        return Ok(());
    }
    let mut environments: Vec<_> = stream
        .environments
        .keys()
        .filter(|environment| {
            matches!(
                stream.environments[*environment].status,
                StreamStatus::Active | StreamStatus::Failed
            )
        })
        .collect();
    environments.sort();
    if environments.is_empty() {
        return Ok(());
    }
    let coverage = initial_coverage(ctx, stream).await;
    if let Err(error) = &coverage {
        tracing::warn!(
            error = %error,
            consumer = stream.consumer_domain,
            schema = stream.schema_name,
            "initial coverage read failed; reconciler will fail closed"
        );
    }
    let mut failed = false;
    for environment in environments {
        if reconcile_candidate(
            ctx,
            message,
            trigger_id,
            stream,
            environment,
            &coverage,
            remaining,
        )
        .await
        .is_err()
        {
            failed = true;
        }
    }
    if failed {
        anyhow::bail!("one or more stream candidates failed");
    }
    Ok(())
}

async fn reconcile_candidate(
    ctx: &RevocationContext<'_>,
    message: &RevocationMessage,
    trigger_id: &str,
    stream: &EventStream,
    environment: &str,
    coverage: &Result<Coverage, ControlPlaneError>,
    remaining: RemainingTime<'_>,
) -> Result<()> {
    let transition = TransitionContext {
        ddb: ctx.ddb,
        eventbridge: ctx.eb,
        streams_table: ctx.streams_table,
        entitlements_table: ctx.entitlements_table,
        organization: ctx.organization,
        stream,
        environment,
        trigger_id,
        revocation_id: Some(&message.revocation_id),
        entitlement_id: Some(&message.entitlement_id),
        principal_id: None,
        authentication_mechanism: None,
    };
    let result = match coverage {
        Ok(coverage) => reconcile_revocation_with_coverage(&transition, *coverage, remaining).await,
        Err(_) => reconcile_revocation(&transition, remaining).await,
    };
    match result {
        Ok(outcome) => {
            tracing::info!(
                consumer = stream.consumer_domain,
                schema = stream.schema_name,
                environment,
                ?outcome,
                revocation_id = message.revocation_id,
                entitlement_id = message.entitlement_id,
                "revocation candidate reconciled"
            );
            Ok(())
        }
        Err(error) => {
            tracing::error!(
                error = %error.0,
                consumer = stream.consumer_domain,
                schema = stream.schema_name,
                environment,
                revocation_id = message.revocation_id,
                entitlement_id = message.entitlement_id,
                "revocation candidate failed"
            );
            anyhow::bail!("candidate reconciliation failed");
        }
    }
}
