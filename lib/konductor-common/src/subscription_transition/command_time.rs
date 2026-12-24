use serde_json::Value;

use crate::error::ControlPlaneError;

/// Epoch milliseconds at which API Gateway accepted a state command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct StateCommandTime(i64);

impl StateCommandTime {
    /// Builds a fence time from epoch milliseconds.
    pub fn from_epoch_ms(value: i64) -> Self {
        Self(value)
    }

    /// Returns the epoch-millisecond representation persisted in the fence.
    pub fn epoch_ms(self) -> i64 {
        self.0
    }
}

/// The trusted acceptance time of an update command, or a pre-fence message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandTime {
    /// A command accepted by API Gateway at the contained time.
    Accepted(StateCommandTime),
    /// A message without `RequestTimeEpoch`, ordered before every fence.
    Legacy,
}

impl CommandTime {
    /// Returns the accepted time, if this is not a legacy command.
    pub fn accepted(self) -> Option<StateCommandTime> {
        match self {
            Self::Accepted(time) => Some(time),
            Self::Legacy => None,
        }
    }

    /// Returns the wire source used in transition log records.
    pub fn source(self) -> &'static str {
        match self {
            Self::Accepted(_) => "request",
            Self::Legacy => "legacy",
        }
    }
}

fn invalid(reason: impl Into<String>) -> ControlPlaneError {
    ControlPlaneError::InvalidCommandTime {
        reason: reason.into(),
    }
}

fn epoch_attribute<'a>(record: &'a Value, container: &str, name: &str) -> Option<&'a str> {
    let value = record.get(container)?.get(name)?;
    if container == "messageAttributes" {
        value.get("stringValue")?.as_str()
    } else {
        value.as_str()
    }
}

/// Reads `RequestTimeEpoch` and `SentTimestamp` from a raw SQS record.
///
/// An absent `RequestTimeEpoch` denotes a legacy command. A missing or
/// malformed `SentTimestamp`, malformed request time, overflowing upper-bound
/// calculation, or request time more than five seconds after sending is
/// rejected rather than converted into an ordering fence.
pub fn command_time(record: &Value) -> Result<CommandTime, ControlPlaneError> {
    let sent = epoch_attribute(record, "attributes", "SentTimestamp")
        .ok_or_else(|| invalid("SentTimestamp is missing or is not a string"))?
        .parse::<i64>()
        .map_err(|_| invalid("SentTimestamp is not epoch milliseconds"))?;
    let latest = sent
        .checked_add(5_000)
        .ok_or_else(|| invalid("SentTimestamp upper bound overflows epoch milliseconds"))?;
    let Some(request) = epoch_attribute(record, "messageAttributes", "RequestTimeEpoch") else {
        return Ok(CommandTime::Legacy);
    };
    let request = request
        .parse::<i64>()
        .map_err(|_| invalid("RequestTimeEpoch is not epoch milliseconds"))?;
    if request > latest {
        return Err(invalid(
            "RequestTimeEpoch is more than five seconds after SentTimestamp",
        ));
    }
    Ok(CommandTime::Accepted(StateCommandTime(request)))
}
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
            record(
                Some(i64::MAX.to_string().as_str()),
                Some(i64::MAX.to_string().as_str()),
            ),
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
