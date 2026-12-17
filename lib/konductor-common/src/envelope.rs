use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::{ControlPlaneError, ValidationExceptionField, ValidationExceptionReason};

#[cfg(any(test, feature = "test-util"))]
thread_local! {
    static DETAIL_SERIALIZATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ENTRY_MEASUREMENTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Resets envelope accounting instrumentation for a production-path regression test.
#[cfg(any(test, feature = "test-util"))]
#[doc(hidden)]
pub fn reset_envelope_accounting_for_test() {
    DETAIL_SERIALIZATIONS.with(|count| count.set(0));
    ENTRY_MEASUREMENTS.with(|count| count.set(0));
}

/// Returns detail serialization and entry measurement counts for the current thread.
#[cfg(any(test, feature = "test-util"))]
#[doc(hidden)]
pub fn envelope_accounting_for_test() -> (usize, usize) {
    (
        DETAIL_SERIALIZATIONS.with(|count| count.get()),
        ENTRY_MEASUREMENTS.with(|count| count.get()),
    )
}

/// Maximum length EventBridge allows for a rule name.
pub const RULE_NAME_MAX_LEN: usize = 64;

/// Maximum size publish admission accepts for a single PutEvents entry.
pub const PUT_EVENTS_ENTRY_MAX_BYTES: usize = 256 * 1024;

/// Canonical `detail.metadata` stamped by the publish path. All three fields
/// are platform-owned: callers can neither supply nor override them.
/// `idempotency_key` and `published_at` are fixed at queue-acceptance time and
/// survive SQS retries and EventBridge replays.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EventMetadata {
    pub schema_version: i64,
    pub idempotency_key: String,
    #[serde(with = "iso8601_millis")]
    pub published_at: DateTime<Utc>,
}

/// The pre-stamping `detail.metadata` shape: exactly the three platform
/// built-ins. `deny_unknown_fields` keeps the untagged `MetadataBlock`
/// fallback fail-closed — a drifted or corrupt block errors instead of
/// silently parsing as legacy and dropping the extra fields.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LegacyMetadata {
    pub schema_version: i64,
    pub idempotency_key: String,
    #[serde(with = "iso8601_millis")]
    pub published_at: DateTime<Utc>,
}

/// The composed new-format metadata block: the legacy built-ins plus the
/// exact metadata revision and the frozen extension values admission
/// generated. Serializes as one flat metadata object.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ComposedMetadata {
    #[serde(flatten)]
    pub builtins: EventMetadata,
    pub metadata_revision: u32,
    #[serde(flatten)]
    pub values: serde_json::Map<String, Value>,
}

impl ComposedMetadata {
    /// Rejects frozen values that shadow a reserved built-in. Configuration
    /// already prevents redefinition; this re-check guards the queue format
    /// itself, so a corrupt or hand-built message fails closed at delivery.
    pub fn check_reserved(&self) -> Result<(), ControlPlaneError> {
        for reserved in crate::metadata::definition::RESERVED_ROOT_FIELDS {
            if self.values.contains_key(reserved) {
                return Err(validation_error(
                    "metadata",
                    format!("frozen metadata value '{reserved}' shadows a reserved built-in"),
                ));
            }
        }
        if self.metadata_revision == 0 {
            return Err(validation_error(
                "metadataRevision",
                "metadata revision must be a positive number".to_string(),
            ));
        }
        Ok(())
    }
}

/// The envelope's `detail.metadata` block. Composed blocks (which always
/// carry `metadataRevision`) are tried first, so only an actual legacy
/// three-field block parses as legacy.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum MetadataBlock {
    Composed(ComposedMetadata),
    Legacy(LegacyMetadata),
}

impl MetadataBlock {
    pub fn schema_version(&self) -> i64 {
        match self {
            MetadataBlock::Composed(block) => block.builtins.schema_version,
            MetadataBlock::Legacy(metadata) => metadata.schema_version,
        }
    }

    pub fn idempotency_key(&self) -> &str {
        match self {
            MetadataBlock::Composed(block) => &block.builtins.idempotency_key,
            MetadataBlock::Legacy(metadata) => &metadata.idempotency_key,
        }
    }
}

/// The canonical envelope `detail`: platform-owned `metadata` plus the
/// caller's business `data`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EnvelopeDetail {
    pub metadata: MetadataBlock,
    pub data: Value,
}

/// A fully constructed event ready for PutEvents: canonical identity,
/// envelope detail, and target bus.
#[derive(Debug, Clone, PartialEq)]
pub struct EventEnvelope {
    pub source: String,
    pub detail_type: String,
    pub event_bus_name: String,
    pub detail: EnvelopeDetail,
    detail_json: String,
    entry_size_bytes: usize,
}

impl EventEnvelope {
    /// Builds and validates an envelope. `source` is the domain's
    /// environment-independent namespace identity; `detail_type` is the event
    /// name; `data` is the caller's business payload, passed through
    /// unvalidated.
    pub fn new(
        source: String,
        detail_type: String,
        event_bus_name: String,
        schema_version: i64,
        idempotency_key: String,
        published_at: DateTime<Utc>,
        data: Value,
    ) -> Result<Self, ControlPlaneError> {
        let envelope = Self {
            source,
            detail_type,
            event_bus_name,
            detail: EnvelopeDetail {
                metadata: MetadataBlock::Legacy(LegacyMetadata {
                    schema_version,
                    idempotency_key,
                    published_at,
                }),
                data,
            },
            detail_json: String::new(),
            entry_size_bytes: 0,
        };
        let (detail_json, entry_size_bytes) = envelope.validate_and_measure()?;
        Ok(Self {
            detail_json,
            entry_size_bytes,
            ..envelope
        })
    }

    /// Builds the new-format envelope: the legacy built-ins plus the exact
    /// metadata revision and the frozen extension values admission stamped
    /// on the queue message. The values are delivered exactly as recorded —
    /// delivery never regenerates or extends them.
    #[allow(clippy::too_many_arguments)]
    pub fn new_composed(
        source: String,
        detail_type: String,
        event_bus_name: String,
        schema_version: i64,
        idempotency_key: String,
        published_at: DateTime<Utc>,
        metadata_revision: u32,
        values: serde_json::Map<String, Value>,
        data: Value,
    ) -> Result<Self, ControlPlaneError> {
        let composed = ComposedMetadata {
            builtins: EventMetadata {
                schema_version,
                idempotency_key,
                published_at,
            },
            metadata_revision,
            values,
        };
        composed.check_reserved()?;
        let envelope = Self {
            source,
            detail_type,
            event_bus_name,
            detail: EnvelopeDetail {
                metadata: MetadataBlock::Composed(composed),
                data,
            },
            detail_json: String::new(),
            entry_size_bytes: 0,
        };
        let (detail_json, entry_size_bytes) = envelope.validate_and_measure()?;
        Ok(Self {
            detail_json,
            entry_size_bytes,
            ..envelope
        })
    }

    /// Envelope and EventBridge entry constraints, checked before delivery.
    /// Successful validation refreshes the serialized detail and measured size.
    /// Business data is never validated against schema content.
    pub fn validate(&mut self) -> Result<(), ControlPlaneError> {
        if let MetadataBlock::Composed(metadata) = &self.detail.metadata {
            metadata.check_reserved()?;
        }
        let (detail_json, entry_size_bytes) = self.validate_and_measure()?;
        self.detail_json = detail_json;
        self.entry_size_bytes = entry_size_bytes;
        Ok(())
    }

    fn validate_and_measure(&self) -> Result<(String, usize), ControlPlaneError> {
        if self.source.is_empty() {
            return Err(validation_error(
                "source",
                "source must not be empty".to_string(),
            ));
        }
        if self.detail_type.is_empty() {
            return Err(validation_error(
                "detailType",
                "detail-type must not be empty".to_string(),
            ));
        }
        if self.event_bus_name.is_empty() {
            return Err(validation_error(
                "eventBusName",
                "event bus name must not be empty".to_string(),
            ));
        }
        if self.detail.metadata.schema_version() <= 0 {
            return Err(validation_error(
                "schemaVersion",
                format!(
                    "schema version must be a positive number, got {}",
                    self.detail.metadata.schema_version()
                ),
            ));
        }
        if self.detail.metadata.idempotency_key().is_empty() {
            return Err(validation_error(
                "idempotencyKey",
                "idempotency key must not be empty".to_string(),
            ));
        }
        #[cfg(any(test, feature = "test-util"))]
        DETAIL_SERIALIZATIONS.with(|count| count.set(count.get() + 1));
        let detail = serde_json::to_string(&self.detail).map_err(|e| {
            validation_error("detail", format!("envelope is not serializable: {e}"))
        })?;
        let entry_bytes = put_events_entry_bytes(
            &self.source,
            &self.detail_type,
            &self.event_bus_name,
            &detail,
        );
        if entry_bytes > PUT_EVENTS_ENTRY_MAX_BYTES {
            return Err(validation_error(
                "detail",
                format!(
                    "entry is {entry_bytes} bytes; publish admission allows at most {PUT_EVENTS_ENTRY_MAX_BYTES}"
                ),
            ));
        }
        Ok((detail, entry_bytes))
    }

    /// The detail JSON and entry size established by validation, reused by
    /// delivery preparation and request grouping without repeating either.
    pub fn validated_detail(&self) -> (&str, usize) {
        (&self.detail_json, self.entry_size_bytes)
    }

    /// The PutEvents entry shape: top-level envelope fields plus the
    /// serialized detail, mirroring the wire format for size validation.
    pub fn entry_json(&self) -> Value {
        put_events_entry_value(
            &self.source,
            &self.detail_type,
            &self.event_bus_name,
            &self.detail_json,
        )
    }
}

/// Maximum entries EventBridge accepts in one `PutEvents` request.
pub const PUT_EVENTS_MAX_ENTRIES_PER_REQUEST: usize = 10;

/// Exclusive aggregate size budget for all entries in one `PutEvents` request.
/// Admission separately retains [`PUT_EVENTS_ENTRY_MAX_BYTES`] per entry.
pub const PUT_EVENTS_REQUEST_MAX_BYTES: usize = 1024 * 1024;

/// The `PutEvents` entry shape: source, detail-type, bus, and the serialized
/// detail. One definition serves both the wire format ([`EventEnvelope::entry_json`])
/// and the size measurement ([`put_events_entry_bytes`]), so the two can
/// never disagree about what an entry carries.
fn put_events_entry_value(
    source: &str,
    detail_type: &str,
    event_bus_name: &str,
    detail: &str,
) -> Value {
    json!({
        "Source": source,
        "DetailType": detail_type,
        "EventBusName": event_bus_name,
        "Detail": detail,
    })
}

/// The size of a `PutEvents` entry as the publish path measures it: the
/// serialized entry envelope (source, detail-type, bus, and detail) in
/// bytes. This covers every field EventBridge's documented accounting counts
/// (source, detail-type, detail, and resources, of which the publish path
/// uses none) plus the JSON envelope overhead and the bus name, so it is
/// always at least as strict as the service-side check. Admission's
/// per-entry validation and delivery's request chunking both use this
/// measure, so the two never disagree about an entry's size.
pub fn put_events_entry_bytes(
    source: &str,
    detail_type: &str,
    event_bus_name: &str,
    detail: &str,
) -> usize {
    #[cfg(any(test, feature = "test-util"))]
    ENTRY_MEASUREMENTS.with(|count| count.set(count.get() + 1));
    serde_json::to_vec(&put_events_entry_value(
        source,
        detail_type,
        event_bus_name,
        detail,
    ))
    .map(|bytes| bytes.len())
    .unwrap_or(usize::MAX)
}

/// Splits prepared entries — `(size in bytes, entry)` pairs — into
/// `PutEvents` requests of at most [`PUT_EVENTS_MAX_ENTRIES_PER_REQUEST`]
/// entries and less than [`PUT_EVENTS_REQUEST_MAX_BYTES`] in total, keeping
/// entry order. An entry that fills the budget on its own forms its own
/// request.
pub fn chunk_put_events_entries<T>(entries: Vec<(usize, T)>) -> Vec<Vec<T>> {
    let mut requests: Vec<Vec<T>> = Vec::new();
    let mut current: Vec<T> = Vec::new();
    let mut current_bytes = 0usize;
    for (size, entry) in entries {
        if !current.is_empty()
            && (current.len() >= PUT_EVENTS_MAX_ENTRIES_PER_REQUEST
                || current_bytes + size >= PUT_EVENTS_REQUEST_MAX_BYTES)
        {
            requests.push(std::mem::take(&mut current));
            current_bytes = 0;
        }
        current.push(entry);
        current_bytes += size;
    }
    if !current.is_empty() {
        requests.push(current);
    }
    requests
}

/// ISO 8601 with exactly millisecond precision and a `Z` suffix, matching the
/// SQS `SentTimestamp` epoch-milliseconds origin of `publishedAt`.
pub(crate) mod iso8601_millis {
    use chrono::{DateTime, SecondsFormat, Utc};
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(dt: &DateTime<Utc>, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&dt.to_rfc3339_opts(SecondsFormat::Millis, true))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<DateTime<Utc>, D::Error> {
        DateTime::parse_from_rfc3339(&String::deserialize(d)?)
            .map(|dt| dt.with_timezone(&Utc))
            .map_err(serde::de::Error::custom)
    }
}

/// Converts an SQS `SentTimestamp` attribute (epoch milliseconds, as a string)
/// into the envelope's `publishedAt` timestamp.
pub fn published_at_from_sent_timestamp(
    sent_timestamp: &str,
) -> Result<DateTime<Utc>, ControlPlaneError> {
    let millis: i64 = sent_timestamp.parse().map_err(|_| {
        validation_error(
            "publishedAt",
            format!("SQS SentTimestamp '{sent_timestamp}' is not epoch milliseconds"),
        )
    })?;
    DateTime::from_timestamp_millis(millis).ok_or_else(|| {
        validation_error(
            "publishedAt",
            format!("SQS SentTimestamp '{sent_timestamp}' is out of range"),
        )
    })
}

/// Canonical event identity for a schema: `{source}@{detail-type}`.
///
/// `source` is the producing domain's environment-independent namespace
/// identity (e.g. `acme-orders`); `detail_type` is the event name. The schema
/// name alone encodes the full subscription filter — it is the same string in
/// every environment and round-trips to the AWS Schemas API.
#[derive(Debug, Clone, PartialEq)]
pub struct SchemaName {
    pub source: String,
    pub detail_type: String,
}

impl SchemaName {
    /// Derives the schema name for an event of a domain, using the domain's
    /// namespace identity as `source`. The platform derives `source`; it is
    /// never free-typed by producers.
    pub fn for_domain(namespace_identity: &str, detail_type: &str) -> Self {
        Self {
            source: namespace_identity.to_string(),
            detail_type: detail_type.to_string(),
        }
    }

    /// Parses `{source}@{detail-type}`, splitting on the first `@`.
    pub fn parse(schema_name: &str) -> Result<Self, ControlPlaneError> {
        match schema_name.split_once('@') {
            Some((source, detail_type)) if !source.is_empty() && !detail_type.is_empty() => {
                Ok(Self {
                    source: source.to_string(),
                    detail_type: detail_type.to_string(),
                })
            }
            _ => Err(validation_error(
                "schemaName",
                format!("schema name '{schema_name}' must be '{{source}}@{{detail-type}}' with non-empty source and detail-type"),
            )),
        }
    }

    /// The event pattern for a subscription rule pinned to `schema_version`.
    /// Filters on source, detail-type, and the numeric schema version stamped
    /// at `detail.metadata.schemaVersion`.
    pub fn rule_pattern(&self, schema_version: i64) -> Value {
        json!({
            "source": [self.source],
            "detail-type": [self.detail_type],
            "detail": { "metadata": { "schemaVersion": [schema_version] } }
        })
    }
}

impl std::fmt::Display for SchemaName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}@{}", self.source, self.detail_type)
    }
}

/// Derives the subscription rule name `{consumerDomain}-{detailType}` and
/// validates it against EventBridge constraints. The rule lives on the
/// producer's platform bus, so source is implied and the version is banned
/// from the name — migration must be a pattern update on the same rule.
pub fn rule_name(consumer_domain: &str, detail_type: &str) -> Result<String, ControlPlaneError> {
    let name = format!("{consumer_domain}-{detail_type}");
    if name.len() > RULE_NAME_MAX_LEN {
        return Err(validation_error(
            "detailType",
            format!(
                "rule name '{name}' is {} characters; EventBridge allows at most {RULE_NAME_MAX_LEN}",
                name.len()
            ),
        ));
    }
    if let Some(bad) = name
        .chars()
        .find(|c| !c.is_ascii_alphanumeric() && !matches!(c, '.' | '_' | '-'))
    {
        return Err(validation_error(
            "detailType",
            format!("rule name '{name}' contains '{bad}'; allowed characters are [A-Za-z0-9._-]"),
        ));
    }
    Ok(name)
}

fn validation_error(field: &str, message: String) -> ControlPlaneError {
    ControlPlaneError::ValidationException {
        message: message.clone(),
        reason: ValidationExceptionReason::FieldValidationFailed,
        field_list: Some(vec![ValidationExceptionField {
            name: field.to_string(),
            message,
        }]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_name_composes_from_domain_identity() {
        let schema = SchemaName::for_domain("acme-orders", "OrderNotification");
        assert_eq!(schema.to_string(), "acme-orders@OrderNotification");
    }

    #[test]
    fn schema_name_parses_on_first_at_sign() {
        let schema = SchemaName::parse("acme-orders@OrderNotification").unwrap();
        assert_eq!(schema.source, "acme-orders");
        assert_eq!(schema.detail_type, "OrderNotification");
    }

    #[test]
    fn schema_name_allows_dots_in_detail_type() {
        let schema = SchemaName::parse("acme-orders@order.notification.v2").unwrap();
        assert_eq!(schema.detail_type, "order.notification.v2");
    }

    #[test]
    fn schema_name_rejects_missing_at_sign() {
        assert!(SchemaName::parse("acme-orders-OrderNotification").is_err());
    }

    #[test]
    fn schema_name_rejects_empty_source_or_detail_type() {
        assert!(SchemaName::parse("@OrderNotification").is_err());
        assert!(SchemaName::parse("acme-orders@").is_err());
    }

    #[test]
    fn schema_name_round_trips_through_display() {
        let input = "acme-orders@OrderNotification";
        let schema = SchemaName::parse(input).unwrap();
        assert_eq!(schema.to_string(), input);
    }

    #[test]
    fn rule_pattern_pins_numeric_version() {
        let schema = SchemaName::parse("acme-orders@OrderNotification").unwrap();
        let pattern = schema.rule_pattern(3);
        assert_eq!(
            pattern,
            serde_json::json!({
                "source": ["acme-orders"],
                "detail-type": ["OrderNotification"],
                "detail": { "metadata": { "schemaVersion": [3] } }
            })
        );
    }

    #[test]
    fn rule_name_combines_consumer_and_detail_type() {
        assert_eq!(
            rule_name("checkout", "OrderNotification").unwrap(),
            "checkout-OrderNotification"
        );
    }

    #[test]
    fn rule_name_accepts_exactly_64_chars() {
        let detail_type = "a".repeat(RULE_NAME_MAX_LEN - "checkout-".len());
        assert!(rule_name("checkout", &detail_type).is_ok());
    }

    #[test]
    fn rule_name_rejects_65_chars() {
        let detail_type = "a".repeat(RULE_NAME_MAX_LEN - "checkout-".len() + 1);
        let err = rule_name("checkout", &detail_type).unwrap_err();
        assert!(err.to_string().contains("at most 64"));
    }

    #[test]
    fn rule_name_rejects_invalid_characters() {
        assert!(rule_name("checkout", "Order Notification").is_err());
        assert!(rule_name("checkout", "Order@Notification").is_err());
        assert!(rule_name("checkout", "Order/Notification").is_err());
    }

    #[test]
    fn rule_name_allows_dots_underscores_hyphens() {
        assert!(rule_name("checkout", "order.placed_v2-final").is_ok());
    }

    fn sample_envelope() -> EventEnvelope {
        EventEnvelope::new(
            "acme-orders".to_string(),
            "OrderNotification".to_string(),
            "acme-prod-orders-event-bus".to_string(),
            4,
            "key-123".to_string(),
            DateTime::from_timestamp_millis(1785407400123).unwrap(),
            json!({"orderId": 123, "amount": 99.50}),
        )
        .unwrap()
    }

    #[test]
    fn envelope_metadata_contains_exactly_the_publish_fields() {
        let envelope = sample_envelope();
        let detail = serde_json::to_value(&envelope.detail).unwrap();

        let metadata = detail["metadata"].as_object().unwrap();
        let mut keys: Vec<&String> = metadata.keys().collect();
        keys.sort();
        assert_eq!(keys, ["idempotencyKey", "publishedAt", "schemaVersion"]);
        assert_eq!(metadata["schemaVersion"], json!(4));
        assert_eq!(metadata["idempotencyKey"], json!("key-123"));
        assert_eq!(metadata["publishedAt"], json!("2026-07-30T10:30:00.123Z"));
        assert_eq!(detail["data"], json!({"orderId": 123, "amount": 99.50}));
    }

    #[test]
    fn envelope_entry_carries_canonical_identity() {
        let entry = sample_envelope().entry_json();
        assert_eq!(entry["Source"], json!("acme-orders"));
        assert_eq!(entry["DetailType"], json!("OrderNotification"));
        assert_eq!(entry["EventBusName"], json!("acme-prod-orders-event-bus"));
    }

    #[test]
    fn envelope_rejects_non_positive_schema_version() {
        for version in [0, -1] {
            let result = EventEnvelope::new(
                "acme-orders".into(),
                "OrderNotification".into(),
                "acme-prod-orders-event-bus".into(),
                version,
                "key-123".into(),
                Utc::now(),
                json!({}),
            );
            assert!(result.is_err(), "version {version} must be rejected");
        }
    }

    #[test]
    fn envelope_rejects_empty_idempotency_key() {
        let result = EventEnvelope::new(
            "acme-orders".into(),
            "OrderNotification".into(),
            "acme-prod-orders-event-bus".into(),
            1,
            String::new(),
            Utc::now(),
            json!({}),
        );
        assert!(result.is_err());
    }

    #[test]
    fn remediation_validated_detail_is_serialized_and_measured_once() {
        DETAIL_SERIALIZATIONS.with(|count| count.set(0));
        ENTRY_MEASUREMENTS.with(|count| count.set(0));

        let envelope = sample_envelope();
        let (detail, size) = envelope.validated_detail();
        let entry = envelope.entry_json();

        assert_eq!(entry["Detail"], json!(detail));
        assert_eq!(
            size,
            serde_json::to_vec(&entry).unwrap().len(),
            "validation and grouping must share the measured entry size"
        );
        assert_eq!(DETAIL_SERIALIZATIONS.with(|count| count.get()), 1);
        assert_eq!(ENTRY_MEASUREMENTS.with(|count| count.get()), 1);
    }

    #[test]
    fn validation_refreshes_serialized_detail_and_size_after_public_field_mutation() {
        let mut envelope = sample_envelope();
        envelope.source = "changed-source".to_string();
        envelope.detail_type = "ChangedDetail".to_string();
        envelope.event_bus_name = "changed-bus".to_string();
        envelope.detail.data = json!({"orderId": 456, "extra": "changed"});

        envelope.validate().unwrap();

        let (detail, size) = envelope.validated_detail();
        let entry = envelope.entry_json();
        assert_eq!(entry["Source"], json!("changed-source"));
        assert_eq!(entry["DetailType"], json!("ChangedDetail"));
        assert_eq!(entry["EventBusName"], json!("changed-bus"));
        assert_eq!(
            serde_json::from_str::<Value>(detail).unwrap()["data"],
            json!({"orderId": 456, "extra": "changed"})
        );
        assert_eq!(entry["Detail"], json!(detail));
        assert_eq!(size, serde_json::to_vec(&entry).unwrap().len());
    }

    #[test]
    fn envelope_rejects_oversized_entry() {
        let big_data = json!({ "blob": "x".repeat(PUT_EVENTS_ENTRY_MAX_BYTES) });
        let result = EventEnvelope::new(
            "acme-orders".into(),
            "OrderNotification".into(),
            "acme-prod-orders-event-bus".into(),
            1,
            "key-123".into(),
            Utc::now(),
            big_data,
        );
        let err = result.unwrap_err().to_string();
        assert!(err.contains("at most"), "unexpected error: {err}");
    }

    #[test]
    fn published_at_serializes_as_iso8601_millis() {
        let ts = DateTime::from_timestamp_millis(1785407400123).unwrap();
        let metadata = EventMetadata {
            schema_version: 1,
            idempotency_key: "k".to_string(),
            published_at: ts,
        };
        let value = serde_json::to_value(&metadata).unwrap();
        assert_eq!(value["publishedAt"], json!("2026-07-30T10:30:00.123Z"));

        let round_tripped: EventMetadata = serde_json::from_value(value).unwrap();
        assert_eq!(round_tripped.published_at, ts);
    }

    #[test]
    fn sent_timestamp_converts_to_published_at() {
        let ts = published_at_from_sent_timestamp("1785407400123").unwrap();
        assert_eq!(
            ts.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "2026-07-30T10:30:00.123Z"
        );
    }

    #[test]
    fn sent_timestamp_rejects_malformed_input() {
        assert!(published_at_from_sent_timestamp("not-a-number").is_err());
        assert!(published_at_from_sent_timestamp("").is_err());
    }

    #[test]
    fn composed_metadata_flattens_builtins_revision_and_values() {
        let envelope = composed_envelope().unwrap();
        let detail = serde_json::to_value(&envelope.detail).unwrap();
        let metadata = detail["metadata"].as_object().unwrap();

        assert_eq!(metadata["schemaVersion"], json!(4));
        assert_eq!(metadata["idempotencyKey"], json!("key-123"));
        assert_eq!(metadata["publishedAt"], json!("2026-07-30T10:30:00.123Z"));
        assert_eq!(metadata["metadataRevision"], json!(2));
        assert_eq!(metadata["traceId"], json!("trace-abc"));
        assert_eq!(detail["data"], json!({"orderId": 123}));

        let round_tripped: EnvelopeDetail = serde_json::from_value(detail).unwrap();
        assert_eq!(round_tripped, envelope.detail);
    }

    #[test]
    fn legacy_metadata_round_trips_as_legacy() {
        let detail = serde_json::to_value(&sample_envelope().detail).unwrap();
        let metadata = detail["metadata"].as_object().unwrap();
        let mut keys: Vec<&String> = metadata.keys().collect();
        keys.sort();
        assert_eq!(keys, ["idempotencyKey", "publishedAt", "schemaVersion"]);

        let round_tripped: EnvelopeDetail = serde_json::from_value(detail).unwrap();
        assert!(matches!(round_tripped.metadata, MetadataBlock::Legacy(_)));
    }

    #[test]
    fn legacy_metadata_with_unknown_fields_fails_closed() {
        // A drifted block (three legacy fields plus junk) must not parse as
        // legacy and silently drop the extra fields.
        let detail = json!({
            "metadata": {
                "schemaVersion": 4,
                "idempotencyKey": "key-123",
                "publishedAt": "2026-07-30T10:30:00.123Z",
                "traceId": "drifted-in"
            },
            "data": {"orderId": 123}
        });
        assert!(serde_json::from_value::<EnvelopeDetail>(detail).is_err());
    }

    #[test]
    fn composed_envelope_rejects_reserved_shadows() {
        let mut values = serde_json::Map::new();
        values.insert("publishedAt".to_string(), json!("hand-stamped"));
        let result = composed_envelope_with(values);
        let err = result.unwrap_err().to_string();
        assert!(err.contains("reserved"), "unexpected error: {err}");
    }

    #[test]
    fn composed_envelope_rejects_revision_zero() {
        let result = EventEnvelope::new_composed(
            "acme-orders".into(),
            "OrderNotification".into(),
            "acme-prod-orders-event-bus".into(),
            4,
            "key-123".into(),
            DateTime::from_timestamp_millis(1785407400123).unwrap(),
            0,
            serde_json::Map::new(),
            json!({}),
        );
        let err = result.unwrap_err().to_string();
        assert!(err.contains("positive"), "unexpected error: {err}");
    }

    #[test]
    fn composed_revalidation_rejects_revision_zero_without_refreshing_cache() {
        let mut envelope = composed_envelope().unwrap();
        let (cached_detail, cached_size) = envelope.validated_detail();
        let cached_detail = cached_detail.to_string();
        let MetadataBlock::Composed(metadata) = &mut envelope.detail.metadata else {
            panic!("expected composed metadata");
        };
        metadata.metadata_revision = 0;
        reset_envelope_accounting_for_test();

        let err = envelope.validate().unwrap_err().to_string();

        assert!(err.contains("positive"), "unexpected error: {err}");
        assert_eq!(
            envelope.validated_detail(),
            (cached_detail.as_str(), cached_size)
        );
        assert_eq!(envelope_accounting_for_test(), (0, 0));
    }

    #[test]
    fn composed_revalidation_rejects_reserved_extension_without_refreshing_cache() {
        let mut envelope = composed_envelope().unwrap();
        let (cached_detail, cached_size) = envelope.validated_detail();
        let cached_detail = cached_detail.to_string();
        let MetadataBlock::Composed(metadata) = &mut envelope.detail.metadata else {
            panic!("expected composed metadata");
        };
        metadata
            .values
            .insert("publishedAt".to_string(), json!("hand-stamped"));
        reset_envelope_accounting_for_test();

        let err = envelope.validate().unwrap_err().to_string();

        assert!(err.contains("reserved"), "unexpected error: {err}");
        assert_eq!(
            envelope.validated_detail(),
            (cached_detail.as_str(), cached_size)
        );
        assert_eq!(envelope_accounting_for_test(), (0, 0));
    }

    fn composed_envelope() -> Result<EventEnvelope, ControlPlaneError> {
        let mut values = serde_json::Map::new();
        values.insert("traceId".to_string(), json!("trace-abc"));
        composed_envelope_with(values)
    }

    fn composed_envelope_with(
        values: serde_json::Map<String, Value>,
    ) -> Result<EventEnvelope, ControlPlaneError> {
        EventEnvelope::new_composed(
            "acme-orders".to_string(),
            "OrderNotification".to_string(),
            "acme-prod-orders-event-bus".to_string(),
            4,
            "key-123".to_string(),
            DateTime::from_timestamp_millis(1785407400123).unwrap(),
            2,
            values,
            json!({"orderId": 123}),
        )
    }

    fn detail_string(envelope: &EventEnvelope) -> String {
        serde_json::to_string(&envelope.detail).unwrap()
    }

    #[test]
    fn entry_size_matches_the_per_entry_check_measure() {
        for envelope in [sample_envelope(), composed_envelope().unwrap()] {
            let measured = serde_json::to_vec(&envelope.entry_json()).unwrap().len();
            let size = put_events_entry_bytes(
                &envelope.source,
                &envelope.detail_type,
                &envelope.event_bus_name,
                &detail_string(&envelope),
            );
            assert_eq!(
                size, measured,
                "admission's per-entry check and delivery's chunking must count the same bytes"
            );
        }
    }

    #[test]
    fn entry_size_covers_every_field_eventbridge_accounts_for() {
        let base = put_events_entry_bytes("s", "t", "b", "d");
        assert_eq!(
            put_events_entry_bytes("sss", "t", "b", "d") - base,
            2,
            "source bytes count"
        );
        assert_eq!(
            put_events_entry_bytes("s", "ttt", "b", "d") - base,
            2,
            "detail-type bytes count"
        );
        assert_eq!(
            put_events_entry_bytes("s", "t", "bbb", "d") - base,
            2,
            "bus bytes count"
        );
        assert_eq!(
            put_events_entry_bytes("s", "t", "b", "ddd") - base,
            2,
            "detail bytes count"
        );
    }

    #[test]
    fn an_entry_at_the_size_limit_passes_and_one_byte_over_fails() {
        let build = |blob_len: usize| {
            EventEnvelope::new(
                "acme-orders".to_string(),
                "OrderNotification".to_string(),
                "acme-prod-orders-event-bus".to_string(),
                1,
                "key-123".to_string(),
                Utc::now(),
                json!({ "blob": "x".repeat(blob_len) }),
            )
        };
        let mut lo = 0usize;
        let mut hi = PUT_EVENTS_ENTRY_MAX_BYTES;
        while lo + 1 < hi {
            let mid = (lo + hi) / 2;
            if build(mid).is_ok() {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        let envelope = build(lo).unwrap();
        let size = put_events_entry_bytes(
            &envelope.source,
            &envelope.detail_type,
            &envelope.event_bus_name,
            &detail_string(&envelope),
        );
        assert_eq!(
            size, PUT_EVENTS_ENTRY_MAX_BYTES,
            "the boundary entry fills the budget exactly"
        );
        assert!(
            build(lo + 1).is_err(),
            "one byte over the budget is rejected"
        );
    }

    #[test]
    fn chunking_splits_at_ten_entries_keeping_order() {
        let entries: Vec<(usize, usize)> = (0..11).map(|i| (100, i)).collect();
        let chunks = chunk_put_events_entries(entries);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0], (0..10).collect::<Vec<_>>());
        assert_eq!(chunks[1], vec![10]);
    }

    #[test]
    fn chunking_uses_the_one_mebibyte_aggregate_request_budget() {
        let entries: Vec<(usize, usize)> = (0..10).map(|i| (90 * 1024, i)).collect();
        let chunks = chunk_put_events_entries(entries);
        assert_eq!(chunks, vec![(0..10).collect::<Vec<_>>()]);
    }

    #[test]
    fn chunking_splits_at_the_size_limit_keeping_order() {
        let entries: Vec<(usize, usize)> = vec![(500_000, 0), (500_000, 1), (500_000, 2)];
        let chunks = chunk_put_events_entries(entries);
        assert_eq!(chunks, vec![vec![0, 1], vec![2]]);
    }

    #[test]
    fn chunking_does_not_admit_an_aggregate_of_one_mebibyte() {
        let entries: Vec<(usize, usize)> = vec![(500_000, 0), (1024 * 1024 - 500_000, 1)];
        let chunks = chunk_put_events_entries(entries);
        assert_eq!(chunks, vec![vec![0], vec![1]]);
    }

    #[test]
    fn a_single_entry_at_the_aggregate_size_limit_gets_its_own_request() {
        let entries: Vec<(usize, usize)> = vec![(100, 0), (1024 * 1024, 1), (100, 2)];
        let chunks = chunk_put_events_entries(entries);
        assert_eq!(chunks, vec![vec![0], vec![1], vec![2]]);
    }
}
