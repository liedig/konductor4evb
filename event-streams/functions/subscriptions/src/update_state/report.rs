#[cfg(test)]
mod tests {
    use super::UpdateFailureReason;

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
