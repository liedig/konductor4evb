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
            assert_eq!(serde_json::to_string(&status).unwrap(), format!("\"{wire}\""));
            assert_eq!(serde_json::from_str::<MaterializeStatus>(&format!("\"{wire}\"")).unwrap(), status);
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
            TransitionOutcome::Rematerialized { status: RematerializedStatus::Failed },
            TransitionOutcome::Rematerialized { status: RematerializedStatus::Failed }
        );
    }
}
