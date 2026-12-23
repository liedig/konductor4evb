use std::fmt;

pub enum UpdateFailureReason<'a> {
    Superseded,
    NotEntitled {
        consumer: &'a str,
        detail_type: &'a str,
    },
    RetriesExhausted,
    InvalidCommandTime,
}

impl fmt::Display for UpdateFailureReason<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Superseded => formatter.write_str("superseded by a newer state change"),
            Self::NotEntitled {
                consumer,
                detail_type,
            } => write!(
                formatter,
                "no covering entitlement for consumer '{consumer}' on '{detail_type}'"
            ),
            Self::RetriesExhausted => formatter.write_str("retries exhausted"),
            Self::InvalidCommandTime => formatter.write_str("invalid command time"),
        }
    }
}

#[cfg(test)]
mod tests {
    use konductor_common::subscription_transition::{
        RematerializedStatus, TransitionOutcome,
    };
    use serde_json::json;

    use super::{environment_outcome, UpdateFailureReason};

    #[test]
    fn succeeded_environments_use_effective_state_and_keep_materialization() {
        assert_eq!(
            environment_outcome(TransitionOutcome::Converged { enabled: false }),
            Some(json!({"enabled": false}))
        );
        assert_eq!(
            environment_outcome(TransitionOutcome::Recorded { enabled: true }),
            Some(json!({"enabled": true}))
        );
        for (status, wire) in [
            (RematerializedStatus::AwaitingPromotion, "AWAITING"),
            (RematerializedStatus::Failed, "FAILED"),
        ] {
            assert_eq!(
                environment_outcome(TransitionOutcome::Rematerialized { status }),
                Some(json!({"enabled": true, "materialization": wire}))
            );
        }
        assert_eq!(
            environment_outcome(TransitionOutcome::Superseded { enabled: true }),
            None
        );
        assert_eq!(
            environment_outcome(TransitionOutcome::NotEntitled { enabled: false }),
            None
        );
    }

    #[test]
    fn failure_reasons_use_the_exact_contract_strings() {
        assert_eq!(
            UpdateFailureReason::Superseded.to_string(),
            "superseded by a newer state change"
        );
        assert_eq!(
            UpdateFailureReason::RetriesExhausted.to_string(),
            "retries exhausted"
        );
        assert_eq!(
            UpdateFailureReason::InvalidCommandTime.to_string(),
            "invalid command time"
        );
        assert_eq!(
            UpdateFailureReason::NotEntitled {
                consumer: "checkout",
                detail_type: "OrderNotification",
            }
            .to_string(),
            "no covering entitlement for consumer 'checkout' on 'OrderNotification'"
        );
    }
}
