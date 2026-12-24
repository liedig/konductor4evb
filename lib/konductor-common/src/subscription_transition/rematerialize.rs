use std::str::FromStr;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::ControlPlaneError;

/// What the materialize function reports on its invoke wire response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum MaterializeStatus {
    /// The environment reached its materialized ACTIVE state.
    Succeeded,
    /// No schema version is available for promotion yet.
    Awaiting,
    /// Materialization did not complete.
    Failed,
}

impl MaterializeStatus {
    /// Returns the materialize function's wire string.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "SUCCEEDED",
            Self::Awaiting => "AWAITING",
            Self::Failed => "FAILED",
        }
    }
}

impl FromStr for MaterializeStatus {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "SUCCEEDED" => Ok(Self::Succeeded),
            "AWAITING" => Ok(Self::Awaiting),
            "FAILED" => Ok(Self::Failed),
            _ => Err(()),
        }
    }
}

/// The stored status after a rematerialization that did not reach ACTIVE.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RematerializedStatus {
    /// The environment is waiting for a promotable schema version.
    AwaitingPromotion,
    /// The environment remains failed.
    Failed,
}

/// The owned input needed for one create-mode materialize invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RematerializeRequest {
    /// Producer domain owning the rule bus.
    pub producer_domain: String,
    /// Consumer domain receiving matching events.
    pub consumer_domain: String,
    /// Event source copied from the subscription.
    pub source: String,
    /// Event detail type covered by the entitlement.
    pub detail_type: String,
    /// Fully qualified producer schema name.
    pub schema_name: String,
    /// Existing rule identity to recreate or update.
    pub rule_name: String,
    /// Environment being rematerialized.
    pub environment: String,
    /// Always false for reconciler-driven rematerialization.
    pub enabled: bool,
    /// SQS message ID used for correlation.
    pub trigger_id: String,
    /// Epoch milliseconds after which materialize must stop making changes.
    pub deadline_epoch_ms: i64,
}

/// Invokes create-mode materialization without taking a Lambda SDK dependency.
pub trait Rematerializer {
    /// Runs one invocation with the supplied client operation timeout.
    fn rematerialize(
        &self,
        request: RematerializeRequest,
        timeout: Duration,
    ) -> impl std::future::Future<Output = Result<MaterializeStatus, ControlPlaneError>> + Send;
}
#[cfg(test)]
mod tests {
    use super::{MaterializeStatus, RematerializedStatus};
    use crate::subscription_transition::TransitionOutcome;

    #[test]
    fn materialize_status_round_trips_only_known_wire_values() {
        for (status, wire) in [
            (MaterializeStatus::Succeeded, "SUCCEEDED"),
            (MaterializeStatus::Awaiting, "AWAITING"),
            (MaterializeStatus::Failed, "FAILED"),
        ] {
            assert_eq!(status.as_str(), wire);
            assert_eq!(wire.parse::<MaterializeStatus>(), Ok(status));
            assert_eq!(
                serde_json::to_string(&status).unwrap(),
                format!("\"{wire}\"")
            );
            assert_eq!(
                serde_json::from_str::<MaterializeStatus>(&format!("\"{wire}\"")).unwrap(),
                status
            );
        }
        assert!("UNKNOWN".parse::<MaterializeStatus>().is_err());
        assert!(serde_json::from_str::<MaterializeStatus>("\"UNKNOWN\"").is_err());
    }

    #[test]
    fn transition_outcomes_expose_recorded_and_rematerialized_states() {
        assert_eq!(
            TransitionOutcome::Recorded { enabled: true },
            TransitionOutcome::Recorded { enabled: true }
        );
        assert_eq!(
            TransitionOutcome::Rematerialized {
                status: RematerializedStatus::Failed,
                enabled: false,
            },
            TransitionOutcome::Rematerialized {
                status: RematerializedStatus::Failed,
                enabled: false,
            }
        );
    }
}
