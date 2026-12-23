use anyhow::{anyhow, Result};
use serde_json::Value;
use std::env;

pub fn receive_count(record: &Value) -> Option<u32> {
    record
        .get("attributes")?
        .get("ApproximateReceiveCount")?
        .as_str()?
        .parse()
        .ok()
}

pub fn is_final_receive(record: &Value, max_receive_count: u32) -> bool {
    receive_count(record).is_some_and(|count| count >= max_receive_count)
}

pub fn parse_max_receive_count(value: Option<&str>) -> Result<u32> {
    let value = value.ok_or_else(|| anyhow!("SUBSCRIPTIONS_MAX_RECEIVE_COUNT not set"))?;
    let count = value
        .parse::<u32>()
        .map_err(|_| anyhow!("SUBSCRIPTIONS_MAX_RECEIVE_COUNT must be a positive integer"))?;
    if count == 0 {
        return Err(anyhow!(
            "SUBSCRIPTIONS_MAX_RECEIVE_COUNT must be a positive integer"
        ));
    }
    Ok(count)
}

pub fn configured_max_receive_count() -> Result<u32> {
    parse_max_receive_count(env::var("SUBSCRIPTIONS_MAX_RECEIVE_COUNT").ok().as_deref())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{is_final_receive, parse_max_receive_count, receive_count};

    #[test]
    fn receive_count_uses_the_sqs_attribute_and_detects_the_final_receive() {
        let mut record = json!({"attributes": {"ApproximateReceiveCount": "3"}});
        assert_eq!(receive_count(&record), Some(3));
        assert!(is_final_receive(&record, 3));
        assert!(!is_final_receive(&record, 4));

        record["attributes"]["ApproximateReceiveCount"] = json!("not-a-number");
        assert_eq!(receive_count(&record), None);
        assert!(!is_final_receive(&record, 3));
    }

    #[test]
    fn max_receive_count_must_be_a_positive_integer() {
        assert_eq!(parse_max_receive_count(Some("3")).unwrap(), 3);
        for value in [None, Some(""), Some("0"), Some("-1"), Some("three")] {
            assert!(
                parse_max_receive_count(value).is_err(),
                "accepted {value:?}"
            );
        }
    }
}
