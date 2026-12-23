use crate::entitlement_store::EntitlementStore;
use crate::error::ControlPlaneError;
use crate::grant_engine::covers;
use crate::streams::EventStream;

use super::converge::{log_source_error, Producer, UpdateIntent};
use super::TransitionContext;

/// Current entitlement coverage for one consumer, producer, and detail type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coverage {
    /// A current entitlement covers the subscription, or it is a self-subscription.
    Covered,
    /// No current entitlement covers the subscription.
    Uncovered,
}

pub(super) async fn read_coverage(
    ctx: &TransitionContext<'_>,
    producer: Producer,
    update: Option<UpdateIntent>,
    attempt: u32,
    stream: &EventStream,
) -> Result<Coverage, ControlPlaneError> {
    if stream.consumer_domain == stream.producer_domain {
        return Ok(Coverage::Covered);
    }
    let store = EntitlementStore::new(ctx.ddb.clone(), ctx.entitlements_table);
    let entitlements = store
        .entitlements_for_consumer(&stream.consumer_domain)
        .await
        .map_err(|error| {
            log_source_error(
                ctx,
                producer,
                attempt,
                "entitlement_read_failed",
                update,
                &error,
            );
            ControlPlaneError::EntitlementReadFailed {
                consumer_domain: stream.consumer_domain.clone(),
            }
        })?;
    Ok(
        if covers(&entitlements, &stream.producer_domain, &stream.detail_type) {
            Coverage::Covered
        } else {
            Coverage::Uncovered
        },
    )
}
