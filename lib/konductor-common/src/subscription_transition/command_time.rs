#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{command_time, CommandTime};
    use crate::error::ControlPlaneError;

    fn record(request_time: Option<&str>, sent_time: Option<&str>) -> serde_json::Value {
        let mut record = json!({"attributes": {}, "messageAttributes": {}});
        if let Some(value) = sent_time {
            record["attributes"]["SentTimestamp"] = json!(value);
        }
        if let Some(value) = request_time {
            record["messageAttributes"]["RequestTimeEpoch"] = json!({
                "dataType": "String",
                "stringValue": value,
            });
        }
        record
    }

    #[test]
    fn accepted_command_uses_request_time_epoch() {
        let actual = command_time(&record(Some("1700000001000"), Some("1700000001500")))
            .expect("valid command time");
        let CommandTime::Accepted(actual) = actual else {
            panic!("expected an accepted command time");
        };
        assert_eq!(actual.epoch_ms(), 1_700_000_001_000);
    }

    #[test]
    fn absent_request_time_is_legacy_but_sent_timestamp_is_still_required() {
        assert_eq!(
            command_time(&record(None, Some("1700000001500"))).unwrap(),
            CommandTime::Legacy
        );
        assert!(matches!(
            command_time(&record(None, None)),
            Err(ControlPlaneError::InvalidCommandTime { .. })
        ));
    }

    #[test]
    fn malformed_and_future_timestamps_are_rejected() {
        for record in [
            record(Some("not-a-number"), Some("1700000001500")),
            record(Some("1700000001000"), None),
            record(Some("1700000001000"), Some("not-a-number")),
            record(Some("1700000006501"), Some("1700000001500")),
            record(Some(i64::MAX.to_string().as_str()), Some(i64::MAX.to_string().as_str())),
        ] {
            assert!(matches!(
                command_time(&record),
                Err(ControlPlaneError::InvalidCommandTime { .. })
            ));
        }
    }

    #[test]
    fn request_time_exactly_five_seconds_after_sent_time_is_accepted() {
        assert!(matches!(
            command_time(&record(Some("10000"), Some("5000"))),
            Ok(CommandTime::Accepted(_))
        ));
    }
}
