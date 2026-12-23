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
            assert!(parse_max_receive_count(value).is_err(), "accepted {value:?}");
        }
    }
}
