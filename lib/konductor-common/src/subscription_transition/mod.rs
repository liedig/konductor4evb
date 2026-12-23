mod commit;
mod converge;
mod coverage;

pub mod command_time;
pub mod rematerialize;
pub mod sdk;

use std::time::Duration;

use crate::error::ControlPlaneError;
use crate::streams::EventStream;

pub use command_time::{command_time, CommandTime, StateCommandTime};
pub use coverage::Coverage;
pub use rematerialize::{
    MaterializeStatus, RematerializeRequest, RematerializedStatus, Rematerializer,
};

use converge::{Producer, UpdateIntent};

/// Time left before the Lambda invocation deadline.
pub type RemainingTime<'a> = &'a (dyn Fn() -> Duration + Send + Sync);

/// Shared clients, identity, and correlation fields for one environment.
pub struct TransitionContext<'a> {
    /// DynamoDB client used for strong stream and coverage reads.
    pub ddb: &'a aws_sdk_dynamodb::Client,
    /// EventBridge client used for rule reconciliation.
    pub eventbridge: &'a aws_sdk_eventbridge::Client,
    /// Event-stream table name.
    pub streams_table: &'a str,
    /// Authorization-entitlement table name.
    pub entitlements_table: &'a str,
    /// Organization prefix used to derive the producer bus name.
    pub organization: &'a str,
    /// Subscription identity; current state is always read strongly again.
    pub stream: &'a EventStream,
    /// Environment being reconciled.
    pub environment: &'a str,
    /// SQS message ID or Lambda request ID used as the log trigger.
    pub trigger_id: &'a str,
    /// Revocation identifier for worker log records.
    pub revocation_id: Option<&'a str>,
    /// Entitlement identifier for worker log records.
    pub entitlement_id: Option<&'a str>,
    /// Trusted principal ID for update fence log records.
    pub principal_id: Option<&'a str>,
    /// Trusted authentication mechanism for update fence log records.
    pub authentication_mechanism: Option<&'a str>,
}

/// The observable result of reconciling one subscription environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitionOutcome {
    /// Stored desired state, current coverage, and the rule agree.
    Converged { enabled: bool },
    /// A newer command owns the fence; the stored effective state was applied.
    Superseded { enabled: bool },
    /// An enable lacked coverage; the stored effective state was applied.
    NotEntitled { enabled: bool },
    /// Materialize finished without making the environment ACTIVE.
    Rematerialized { status: RematerializedStatus },
    /// An environment without a rule recorded only its desired state.
    Recorded { enabled: bool },
}

/// An update or revocation failure that its SQS envelope can retry.
#[derive(Debug)]
pub struct RetryableFailure(pub ControlPlaneError);

/// A sweep candidate failure or an error that must abort the whole scan.
#[derive(Debug)]
pub enum SweepFailure {
    /// Record the candidate as failed and continue scanning.
    CandidateFailed(ControlPlaneError),
    /// Stop the scan because continued writes or enables would be unsafe.
    AbortRun(ControlPlaneError),
}

/// Reconciles one environment for an accepted queued state command.
pub async fn reconcile_update<R: Rematerializer>(
    ctx: &TransitionContext<'_>,
    rematerializer: &R,
    requested: bool,
    command_time: CommandTime,
    remaining: RemainingTime<'_>,
) -> Result<TransitionOutcome, RetryableFailure> {
    converge::reconcile(
        ctx,
        Producer::Update,
        Some(UpdateIntent {
            requested,
            command_time,
        }),
        rematerializer,
        remaining,
    )
    .await
    .map_err(RetryableFailure)
}

/// Reconciles one environment for a queued entitlement revocation.
pub async fn reconcile_revocation(
    ctx: &TransitionContext<'_>,
    remaining: RemainingTime<'_>,
) -> Result<TransitionOutcome, RetryableFailure> {
    converge::reconcile(
        ctx,
        Producer::Revocation,
        None,
        &NoRematerialization,
        remaining,
    )
    .await
    .map_err(RetryableFailure)
}

/// Reconciles one environment for the hourly coverage sweep.
pub async fn reconcile_sweep(
    ctx: &TransitionContext<'_>,
    remaining: RemainingTime<'_>,
) -> Result<TransitionOutcome, SweepFailure> {
    converge::reconcile(
        ctx,
        Producer::Sweep,
        None,
        &NoRematerialization,
        remaining,
    )
    .await
    .map_err(|error| match error {
        ControlPlaneError::EntitlementReadFailed { .. }
        | ControlPlaneError::StreamReadFailed { .. }
        | ControlPlaneError::DeadlineExceeded { .. }
        | ControlPlaneError::FailClosedIncomplete { .. } => SweepFailure::AbortRun(error),
        _ => SweepFailure::CandidateFailed(error),
    })
}

struct NoRematerialization;

impl Rematerializer for NoRematerialization {
    async fn rematerialize(
        &self,
        request: RematerializeRequest,
        _timeout: Duration,
    ) -> Result<MaterializeStatus, ControlPlaneError> {
        Err(ControlPlaneError::RematerializationFailed {
            environment: request.environment,
        })
    }
}
