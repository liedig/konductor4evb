//! Publish admission edge: the synchronous front door for `POST /publish`.
//!
//! Replaces the direct API Gateway → SQS integration. Each request is
//! authorized (publisher binding via the grant engine), checked against an
//! ACTIVE domain (a confirmation is reused for at most the configured
//! liveness window), resolved to the latest schema version in the stage-selected
//! environment's registry (through a per-instance TTL cache), and validated
//! against that draft-4 document — all before the immutable command is
//! enqueued for the delivery-only `publish-events` consumer.
//!
//! Outcomes: 202 once the command is durably queued (the new durability
//! boundary), 400 for malformed requests or envelopes that could never be
//! delivered (over EventBridge's entry size limit), 403 for missing publisher
//! binding, 404 for unknown/inactive domain or unregistered schema, 422 for
//! payload conformance failures, 503 for platform-side failures (domain store,
//! registry, unusable stored schema, enqueue). A 422 triggers a forced cache
//! refresh before rejecting, so a publish racing a schema append is never
//! rejected against a definition the caller could not have known.

use std::env;
use std::time::Instant;

use aws_sdk_sqs::config::retry::RetryConfig;
use lambda_runtime::{Error, LambdaEvent};
use serde_json::{json, Value};

use konductor_common::api;
use konductor_common::domain_liveness::{Clock, DomainLivenessCache, Liveness};
use konductor_common::dynamodb::{get_s, s};
use konductor_common::envelope::{EventEnvelope, SchemaName};
use konductor_common::error::{
    ControlPlaneError, ValidationExceptionField, ValidationExceptionReason,
};
use konductor_common::grant_engine::actions;
use konductor_common::metadata::admission::{
    freeze_extension_values, validate_frozen_block, MetadataAdmission, MetadataSelection,
};
use konductor_common::metadata::generation::UuidSource;
use konductor_common::models::{ApiError, DomainStatus, PublishRequest};
use konductor_common::namespace::NamespaceResolver;
use konductor_common::principal::{AuthorizationDecision, ResourceAuthorizer, TrustedPrincipal};
use konductor_common::principal_context::log_principal;
use konductor_common::publish_queue::{
    sqs_message_bytes, AdmissionIdentity, FrozenMetadata, VersionedAdmission,
    QUEUE_FORMAT_VERSIONED, SQS_MESSAGE_MAX_BYTES,
};
use konductor_common::schema_validation::{
    LatestSchema, SchemaCache, SchemaCacheError, ValidationError, ValidatorCache,
};

pub struct Clients {
    pub ddb: aws_sdk_dynamodb::Client,
    pub schemas: aws_sdk_schemas::Client,
    pub sqs: aws_sdk_sqs::Client,
}

impl Clients {
    pub fn new(config: &aws_config::SdkConfig) -> Self {
        Self {
            ddb: aws_sdk_dynamodb::Client::new(config),
            schemas: aws_sdk_schemas::Client::new(config),
            sqs: aws_sdk_sqs::Client::new(config),
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn handle<A: ResourceAuthorizer, C: Clock>(
    clients: &Clients,
    authorizer: &A,
    cache: &SchemaCache,
    validators: &ValidatorCache,
    liveness: &DomainLivenessCache<C>,
    metadata: &MetadataAdmission,
    uuid_source: &dyn UuidSource,
    event: LambdaEvent<Value>,
) -> Result<Value, Error> {
    let payload = &event.payload;
    let request_context = payload.get("requestContext").unwrap_or(&Value::Null);
    let principal = match log_principal(request_context) {
        Ok(p) => p,
        Err(_) => {
            return Ok(api::from_control_plane_error(
                &ControlPlaneError::AccessDenied,
            ))
        }
    };

    let method = payload
        .get("httpMethod")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let resource = payload
        .get("resource")
        .and_then(Value::as_str)
        .unwrap_or_default();

    match (method, resource) {
        ("POST", "/publish") => {
            admit(
                clients,
                authorizer,
                cache,
                validators,
                liveness,
                metadata,
                uuid_source,
                payload,
                &principal,
            )
            .await
        }
        _ => Ok(api::from_control_plane_error(
            &ControlPlaneError::SchemaNotFound {
                schema_name: format!("{method} {resource}"),
            },
        )),
    }
}

// The argument list mirrors the deployment wiring; bundling the platform
// collaborators would hide which store serves which concern.
#[allow(clippy::too_many_arguments)]
async fn admit<A: ResourceAuthorizer, C: Clock>(
    clients: &Clients,
    authorizer: &A,
    cache: &SchemaCache,
    validators: &ValidatorCache,
    liveness: &DomainLivenessCache<C>,
    metadata: &MetadataAdmission,
    uuid_source: &dyn UuidSource,
    payload: &Value,
    principal: &TrustedPrincipal,
) -> Result<Value, Error> {
    let started = Instant::now();
    let (request, raw_body) = match parse_publish_request(payload) {
        Ok(parsed) => parsed,
        Err(response) => return Ok(response),
    };

    tracing::info!(
        metric = "AdmissionReceived",
        mechanism = ?principal.authentication_mechanism(),
        domain = request.domain,
        "publish admission request received"
    );

    if let Err(response) =
        authorize_publish(clients, authorizer, liveness, &request, principal).await
    {
        return Ok(response);
    }

    let stage = match stage_of(payload) {
        Ok(s) => s,
        Err(e) => return Ok(api::from_control_plane_error(&e)),
    };
    let metadata_selection = match resolve_metadata(metadata, &stage).await {
        Ok(selection) => selection,
        Err(response) => return Ok(response),
    };
    // The generation scopes every downstream cache: an activation bumps it,
    // so the very next publish re-fetches under the new identity.
    let metadata_generation = metadata_selection
        .as_ref()
        .map_or(0, |selection| selection.generation);
    let organization = match env::var("ORGANIZATION") {
        Ok(o) => o,
        Err(_) => return Ok(internal_error("ORGANIZATION not set")),
    };
    let resolver = NamespaceResolver::default_pattern();
    let schema_name = SchemaName::for_domain(
        &resolver.namespace(&organization, &request.domain),
        &request.event_name,
    );
    let registry = resolver.schema_registry_name(&stage, &organization, &request.domain);

    let resolution = SchemaResolution {
        clients,
        cache,
        validators,
        generation: metadata_generation,
    };
    let latest = match validated_latest_schema(&resolution, &registry, &schema_name, &request).await
    {
        Ok(latest) => latest,
        Err(response) => return Ok(response),
    };

    let idempotency_key = resolved_idempotency_key(&request, payload);

    // A legacy pointer (revision 0) admits the legacy wrapper, byte-for-byte
    // as before the dual-format rollout. An active revision admits the
    // format-2 envelope with frozen generated values.
    let caller_account_id = payload
        .pointer("/requestContext/identity/accountId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let bus_name = resolver.event_bus_name(&stage, &organization, &request.domain);
    let message = match &metadata_selection {
        Some(selection) => {
            let context = AdmissionContext {
                selection,
                request: &request,
                schema_name: &schema_name,
                bus_name: &bus_name,
                stage: &stage,
                organization: &organization,
                schema_version: latest.version,
                idempotency_key: &idempotency_key,
                caller_account_id: &caller_account_id,
                uuid_source,
            };
            match format_two_message(&context) {
                Ok(message) => message,
                Err(response) => return Ok(response),
            }
        }
        None => match legacy_queue_message(
            &bus_name,
            &request,
            &raw_body,
            &schema_name,
            latest.version,
            &idempotency_key,
            &caller_account_id,
        ) {
            Ok(message) => message,
            Err(response) => return Ok(response),
        },
    };

    if let Err(response) = reconfirm_before_enqueue(clients, liveness, &request.domain).await {
        return Ok(response);
    }

    let command = AdmittedCommand {
        request: &request,
        message,
        stage: &stage,
        schema_version: latest.version,
        idempotency_key,
    };

    Ok(queue_admitted(clients, principal, &command, started).await)
}

/// Everything the format-2 builder needs, bundled to keep the message
/// construction readable.
struct AdmissionContext<'a> {
    selection: &'a MetadataSelection,
    request: &'a PublishRequest,
    schema_name: &'a SchemaName,
    bus_name: &'a str,
    stage: &'a str,
    organization: &'a str,
    schema_version: i64,
    idempotency_key: &'a str,
    caller_account_id: &'a str,
    uuid_source: &'a dyn UuidSource,
}

/// Builds the format-2 queue message: generates the extension values once
/// from trusted context, validates the composed metadata block against the
/// revision's exact compiled contract (with a fixed-width placeholder for
/// the late-bound `publishedAt`), preflights the composed envelope's final
/// size, and freezes identity, values, and the carried contract on the
/// message. Every platform-side failure is a 503 — nothing is queued.
fn format_two_message(context: &AdmissionContext<'_>) -> Result<Value, Value> {
    let region = match env::var("AWS_REGION") {
        Ok(region) if !region.trim().is_empty() => region,
        _ => return Err(temporarily_unavailable()),
    };
    let admission_instant = chrono::Utc::now();
    let values = match freeze_extension_values(
        &context.selection.revision,
        context.stage,
        context.organization,
        &region,
        admission_instant,
        context.uuid_source,
    ) {
        Ok(values) => values,
        Err(error) => {
            tracing::error!(
                metric = "PublishUnavailable",
                environment = context.stage,
                error = %error,
                "metadata generation failed"
            );
            return Err(temporarily_unavailable());
        }
    };

    let mut block = values.clone();
    block.insert(
        "schemaVersion".to_string(),
        serde_json::json!(context.schema_version),
    );
    block.insert(
        "idempotencyKey".to_string(),
        serde_json::json!(context.idempotency_key),
    );
    block.insert(
        "publishedAt".to_string(),
        serde_json::json!(admission_instant.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
    );
    block.insert(
        "metadataRevision".to_string(),
        serde_json::json!(context.selection.active_revision),
    );
    if let Err(violations) = validate_frozen_block(
        &context.selection.revision,
        &serde_json::Value::Object(block),
    ) {
        tracing::error!(
            metric = "PublishUnavailable",
            environment = context.stage,
            violations,
            "generated metadata block violates its revision contract"
        );
        return Err(temporarily_unavailable());
    }

    if let Err(error) = EventEnvelope::new_composed(
        context.schema_name.source.clone(),
        context.schema_name.detail_type.clone(),
        context.bus_name.to_string(),
        context.schema_version,
        context.idempotency_key.to_string(),
        admission_instant,
        context.selection.active_revision,
        values.clone(),
        context.request.data.clone(),
    ) {
        return Err(api::from_control_plane_error(&error));
    }

    let message = VersionedAdmission {
        format: QUEUE_FORMAT_VERSIONED,
        caller_account_id: context.caller_account_id.to_string(),
        body: context.request.clone(),
        admission: AdmissionIdentity {
            environment: context.stage.to_string(),
            schema_name: context.schema_name.to_string(),
            event_bus_name: context.bus_name.to_string(),
            schema_version: context.schema_version,
            idempotency_key: context.idempotency_key.to_string(),
            metadata: FrozenMetadata {
                metadata_revision: context.selection.active_revision,
                definition_digest: context.selection.revision.definition_digest.clone(),
                generation: context.selection.generation,
                values,
            },
            metadata_schema: context.selection.revision.metadata_schema.clone(),
        },
    };
    serde_json::to_value(&message).map_err(|_| temporarily_unavailable())
}

/// Resolves the stage environment's metadata selection. Authorization
/// has already passed; the pointer read is strongly consistent and fresh
/// on every publish, and a missing or unreadable pointer is a 503 — never
/// a stale-pointer fallback.
async fn resolve_metadata(
    metadata: &MetadataAdmission,
    stage: &str,
) -> Result<Option<konductor_common::metadata::admission::MetadataSelection>, Value> {
    match metadata.resolve(stage).await {
        Ok(selection) => {
            if let Some(selection) = &selection {
                tracing::info!(
                    metric = "MetadataSelection",
                    environment = %stage,
                    revision = selection.active_revision,
                    generation = selection.generation,
                    "resolved active metadata revision"
                );
            }
            Ok(selection)
        }
        Err(error) => {
            tracing::error!(
                metric = "PublishUnavailable",
                environment = %stage,
                error = %error,
                "metadata configuration unavailable"
            );
            Err(temporarily_unavailable())
        }
    }
}

/// The schema-resolution context threaded through the validate/refresh
/// path: the clients, the caches, and the metadata generation that scopes
/// every cache entry.
struct SchemaResolution<'a> {
    clients: &'a Clients,
    cache: &'a SchemaCache,
    validators: &'a ValidatorCache,
    generation: u64,
}

/// Parses and deserializes the publish request; anything malformed is a 400.
fn parse_publish_request(payload: &Value) -> Result<(PublishRequest, Value), Value> {
    let raw_body: Value =
        api::parse_body(payload).map_err(|e| api::from_control_plane_error(&e))?;
    let request: PublishRequest = serde_json::from_value(raw_body.clone()).map_err(|e| {
        api::from_control_plane_error(&api::parse_error(format!("Invalid request body: {e}")))
    })?;
    Ok((request, raw_body))
}

/// Publisher binding plus domain liveness: 403 without a binding, 404 for an
/// unknown/inactive domain. A domain-store outage is a platform-side
/// evaluation failure, not an answer about the domain: retryable 503, never
/// a 404/500.
async fn authorize_publish<A: ResourceAuthorizer, C: Clock>(
    clients: &Clients,
    authorizer: &A,
    liveness: &DomainLivenessCache<C>,
    request: &PublishRequest,
    principal: &TrustedPrincipal,
) -> Result<(), Value> {
    if authorizer
        .authorize(principal, actions::SCHEMA_PUBLISH, &request.domain)
        .await
        != AuthorizationDecision::Allow
    {
        tracing::warn!(
            metric = "AdmissionDenied",
            mechanism = ?principal.authentication_mechanism(),
            domain = request.domain,
            action = actions::SCHEMA_PUBLISH,
            "publisher authorization denied"
        );
        return Err(api::from_control_plane_error(
            &ControlPlaneError::AccessDenied,
        ));
    }

    domain_liveness_rejection(clients, liveness, &request.domain).await
}

/// Metadata and schema resolution can outlast the liveness confirmation
/// taken at authorization; re-reading an expired one before enqueueing keeps
/// admission inside the disable bound. A fresh confirmation costs no read,
/// and a zero window has already read the store for this request.
async fn reconfirm_before_enqueue<C: Clock>(
    clients: &Clients,
    liveness: &DomainLivenessCache<C>,
    domain: &str,
) -> Result<(), Value> {
    if !liveness.reuses_confirmations() {
        return Ok(());
    }
    domain_liveness_rejection(clients, liveness, domain).await
}

/// 404 for an unknown/inactive domain, retryable 503 when the domain store
/// cannot answer.
async fn domain_liveness_rejection<C: Clock>(
    clients: &Clients,
    liveness: &DomainLivenessCache<C>,
    domain: &str,
) -> Result<(), Value> {
    match require_active_domain(clients, liveness, domain).await {
        Ok(()) => Ok(()),
        Err(ControlPlaneError::DynamoDb(detail)) => {
            tracing::error!(
                metric = "PublishUnavailable",
                domain,
                error = detail,
                "domain store unavailable"
            );
            Err(temporarily_unavailable())
        }
        Err(other) => Err(api::from_control_plane_error(&other)),
    }
}

/// The caller's idempotency key when supplied, else the API Gateway request
/// ID: the retry-safety anchor SQS and delivery both carry.
fn resolved_idempotency_key(request: &PublishRequest, payload: &Value) -> String {
    request
        .idempotency_key
        .clone()
        .filter(|k| !k.is_empty())
        .or_else(|| {
            payload
                .pointer("/requestContext/requestId")
                .and_then(Value::as_str)
                .map(String::from)
        })
        .unwrap_or_else(uuid_v4)
}

/// Legacy pointer path: the legacy wrapper exactly as the pre-dual-format
/// admission produced it, still preflighted so an undeliverable envelope
/// answers 400 before anything is queued.
fn legacy_queue_message(
    bus_name: &str,
    request: &PublishRequest,
    raw_body: &Value,
    schema_name: &SchemaName,
    schema_version: i64,
    idempotency_key: &str,
    caller_account_id: &str,
) -> Result<Value, Value> {
    match ensure_deliverable_envelope(
        bus_name,
        request,
        schema_name,
        schema_version,
        idempotency_key,
    ) {
        Err(response) => Err(response),
        Ok(()) => Ok(json!({
            "callerAccountId": caller_account_id,
            "body": raw_body,
        })),
    }
}

/// A publish that can never be delivered must not be admitted: build the
/// envelope now so structural or size violations answer 400 here instead of
/// a 202 that retries deterministically into the DLQ. The placeholder
/// timestamp stands in for the queue-stamped SentTimestamp; the
/// ISO-8601-millis format is fixed-width, so the size check is exact.
fn ensure_deliverable_envelope(
    bus_name: &str,
    request: &PublishRequest,
    schema_name: &SchemaName,
    schema_version: i64,
    idempotency_key: &str,
) -> Result<(), Value> {
    EventEnvelope::new(
        schema_name.source.clone(),
        schema_name.detail_type.clone(),
        bus_name.to_string(),
        schema_version,
        idempotency_key.to_string(),
        chrono::Utc::now(),
        request.data.clone(),
    )
    .map(|_| ())
    .map_err(|e| {
        tracing::info!(
            metric = "AdmissionRejected",
            domain = request.domain,
            error = %e,
            "envelope would be undeliverable; refusing admission"
        );
        api::from_control_plane_error(&e)
    })
}

/// An admitted publish command, ready for the queue: the caller's request
/// plus everything admission derived on its behalf. The schema version is the
/// one the payload was validated against; the idempotency key is the caller's
/// or the API Gateway request ID.
struct AdmittedCommand<'a> {
    request: &'a PublishRequest,
    message: Value,
    stage: &'a str,
    schema_version: i64,
    idempotency_key: String,
}

/// Enqueues the admitted command and builds the 202 response; an enqueue
/// failure is a 503 (the command may or may not have landed — the publisher's
/// retry with the same idempotency key is safe under at-least-once delivery).
///
/// The message matches the envelope the delivery consumer parses: principal
/// attributes, `Environment`, `IdempotencyKey`, the admission-resolved
/// `SchemaVersion` (so the stamped version can never drift from the validated
/// definition), and a command body in whichever queue format the
/// environment's pointer selects.
async fn queue_admitted(
    clients: &Clients,
    principal: &TrustedPrincipal,
    command: &AdmittedCommand<'_>,
    started: Instant,
) -> Value {
    let Some(queue_url) = publish_queue_url() else {
        return temporarily_unavailable();
    };
    let message_body = command.message.to_string();
    let attribute_map = message_attributes(principal, command);
    if let Some(response) = queue_size_rejection(&message_body, &attribute_map, command) {
        return response;
    }

    let attributes = match build_message_attributes(command, &attribute_map) {
        Ok(attributes) => attributes,
        Err(response) => return response,
    };

    let mut send = clients
        .sqs
        .send_message()
        .queue_url(queue_url)
        .message_body(message_body);
    for (name, attribute) in attributes {
        send = send.message_attributes(name, attribute);
    }

    // Opaque SDK retries are disabled: the liveness check precedes this
    // call, and a delayed automatic retry could enqueue past a disable. A
    // failure is a 503; the caller's own retry re-runs the check.
    match send
        .customize()
        .config_override(
            aws_sdk_sqs::config::Builder::default()
                .retry_config(RetryConfig::standard().with_max_attempts(1)),
        )
        .send()
        .await
    {
        Ok(output) => {
            let message_id = output.message_id.unwrap_or_default();
            tracing::info!(
                metric = "AdmissionAccepted",
                domain = command.request.domain,
                environment = command.stage,
                schema_version = command.schema_version,
                latency_ms = started.elapsed().as_secs_f64() * 1000.0,
                "publish admitted and queued"
            );
            api::success_response(
                202,
                &json!({"requestId": message_id, "message": "Request accepted"}),
            )
        }
        Err(error) => {
            tracing::error!(
                metric = "PublishUnavailable",
                domain = command.request.domain,
                error = %error.into_service_error(),
                "enqueue failed after successful validation"
            );
            temporarily_unavailable()
        }
    }
}

/// Preflights the exact final SQS message size: the body plus every
/// attribute's name, data type, and value, including the format-2 descriptor.
/// An oversized message is a pre-queue 400 — SQS would never accept it, so
/// queueing a deterministically undeliverable command would only retry into
/// the DLQ.
fn queue_size_rejection(
    message_body: &str,
    attribute_map: &std::collections::HashMap<String, String>,
    command: &AdmittedCommand<'_>,
) -> Option<Value> {
    if sqs_message_bytes(message_body, attribute_map) <= SQS_MESSAGE_MAX_BYTES {
        return None;
    }
    tracing::info!(
        metric = "PublishRejected",
        domain = command.request.domain,
        environment = command.stage,
        "queue message exceeds the supported SQS size limit"
    );
    Some(api::from_control_plane_error(
        &ControlPlaneError::ValidationException {
            message: format!(
                "queue message exceeds the supported SQS limit of {SQS_MESSAGE_MAX_BYTES} bytes"
            ),
            reason: ValidationExceptionReason::FieldValidationFailed,
            field_list: Some(vec![ValidationExceptionField {
                name: "data".to_string(),
                message:
                    "publish with this metadata configuration exceeds the queue message size limit"
                        .to_string(),
            }]),
        },
    ))
}

/// Builds the SQS message attributes for an admitted command. A build
/// failure is a platform-side defect: answer 503 like any enqueue failure,
/// never panic in the request path.
fn build_message_attributes(
    command: &AdmittedCommand<'_>,
    attribute_map: &std::collections::HashMap<String, String>,
) -> Result<Vec<(String, aws_sdk_sqs::types::MessageAttributeValue)>, Value> {
    let mut attributes = Vec::new();
    for (name, value) in attribute_map {
        let attribute = aws_sdk_sqs::types::MessageAttributeValue::builder()
            .string_value(value)
            .data_type("String")
            .build()
            .map_err(|error| {
                tracing::error!(
                    metric = "PublishUnavailable",
                    domain = command.request.domain,
                    error = %error,
                    "message attribute build failed before enqueue"
                );
                temporarily_unavailable()
            })?;
        attributes.push((name.to_string(), attribute));
    }
    Ok(attributes)
}

/// The full message-attribute set the delivery consumer parses: the trusted
/// principal envelope plus the admission-stamped routing and idempotency
/// attributes.
///
/// SQS allows at most 10 attributes per message and the OAuth principal
/// envelope carries 7, leaving exactly the three routing stamps — there is no
/// headroom, so this set may not grow. (`HttpMethod` is deliberately absent:
/// unlike the multi-route command queues, this queue serves only `/publish`.)
fn message_attributes(
    principal: &TrustedPrincipal,
    command: &AdmittedCommand<'_>,
) -> std::collections::HashMap<String, String> {
    let mut attributes = principal.to_sqs_attributes();
    attributes.insert("Environment".to_string(), command.stage.to_string());
    attributes.insert(
        "IdempotencyKey".to_string(),
        command.idempotency_key.clone(),
    );
    attributes.insert(
        "SchemaVersion".to_string(),
        command.schema_version.to_string(),
    );
    attributes
}

/// Resolves the latest schema and validates the payload against it, mapping
/// every failure to its API response: absent schema → 404, unusable stored
/// schema or registry/refresh failure → 503, confirmed violations → 422.
async fn validated_latest_schema(
    resolution: &SchemaResolution<'_>,
    registry: &str,
    schema_name: &SchemaName,
    request: &PublishRequest,
) -> Result<LatestSchema, Value> {
    let latest = resolve_latest(resolution, registry, schema_name).await?;

    match resolution
        .validators
        .validate(&latest.content, &request.data)
    {
        Ok(()) => {
            tracing::info!(
                metric = "PublishValidated",
                domain = request.domain,
                schema_version = latest.version,
                "payload conforms to the latest schema"
            );
            Ok(latest)
        }
        Err(ValidationError::SchemaUnusable(reason)) => {
            tracing::error!(
                metric = "PublishUnavailable",
                domain = request.domain,
                schema_version = latest.version,
                reason,
                "stored schema does not compile as draft-4"
            );
            Err(schema_unusable())
        }
        Err(ValidationError::Violations(first_violations)) => {
            reject_or_refresh(resolution, registry, schema_name, request, first_violations).await
        }
    }
}

/// The 422 path: refresh-before-reject, then either admit against the newer
/// definition or reject with the confirmed violations. A failed refresh
/// refuses to reject on unverifiable grounds and degrades to 503.
async fn reject_or_refresh(
    resolution: &SchemaResolution<'_>,
    registry: &str,
    schema_name: &SchemaName,
    request: &PublishRequest,
    first_violations: String,
) -> Result<LatestSchema, Value> {
    match refresh_and_revalidate(resolution, registry, schema_name, &request.data).await {
        Ok(latest) => Ok(latest),
        Err(RefreshOutcome::StillViolating(message)) => {
            tracing::info!(
                metric = "PublishRejected",
                domain = request.domain,
                violations = message,
                "payload violates the latest schema"
            );
            Err(unprocessable(message))
        }
        Err(RefreshOutcome::RefreshFailed(error)) => {
            tracing::error!(
                metric = "SchemaCacheRefreshFailed",
                domain = request.domain,
                error = %error,
                violations = first_violations,
                "forced refresh failed; cannot reject with certainty"
            );
            Err(temporarily_unavailable())
        }
    }
}

/// Resolves the latest schema through the cache, mapping every failure to its
/// API response: absent schema → 404, everything else → 503 without registry
/// internals.
async fn resolve_latest(
    resolution: &SchemaResolution<'_>,
    registry: &str,
    schema_name: &SchemaName,
) -> Result<LatestSchema, Value> {
    resolution
        .cache
        .get_or_fetch(
            registry,
            &schema_name.to_string(),
            resolution.generation,
            || fetch_latest_schema(resolution.clients, registry, schema_name),
        )
        .await
        .map_err(|e| match e {
            SchemaCacheError::NotFound => {
                api::from_control_plane_error(&ControlPlaneError::SchemaNotFound {
                    schema_name: schema_name.to_string(),
                })
            }
            other => {
                tracing::error!(
                    metric = "PublishUnavailable",
                    error = %other,
                    "schema resolution failed"
                );
                temporarily_unavailable()
            }
        })
}

enum RefreshOutcome {
    StillViolating(String),
    RefreshFailed(SchemaCacheError),
}

/// Refresh-before-reject: a first validation failure forces a fresh registry
/// read, so a publish racing a schema append is judged against the newest
/// definition, never a stale cached one. Only a second failure rejects.
async fn refresh_and_revalidate(
    resolution: &SchemaResolution<'_>,
    registry: &str,
    schema_name: &SchemaName,
    data: &Value,
) -> Result<LatestSchema, RefreshOutcome> {
    let latest = resolution
        .cache
        .force_fetch(
            registry,
            &schema_name.to_string(),
            resolution.generation,
            || fetch_latest_schema(resolution.clients, registry, schema_name),
        )
        .await
        .map_err(RefreshOutcome::RefreshFailed)?;
    match resolution.validators.validate(&latest.content, data) {
        Ok(()) => {
            tracing::info!(
                metric = "PublishValidated",
                schema_version = latest.version,
                "payload conforms after forced refresh"
            );
            Ok(latest)
        }
        Err(ValidationError::Violations(message)) => Err(RefreshOutcome::StillViolating(message)),
        Err(ValidationError::SchemaUnusable(reason)) => Err(RefreshOutcome::RefreshFailed(
            SchemaCacheError::RegistryUnavailable(format!(
                "stored schema does not compile as draft-4: {reason}"
            )),
        )),
    }
}

/// The registry read the cache closures delegate to. A version-less
/// `DescribeSchema` returns the latest version.
async fn fetch_latest_schema(
    clients: &Clients,
    registry: &str,
    schema_name: &SchemaName,
) -> Result<LatestSchema, SchemaCacheError> {
    let started = Instant::now();
    let output = clients
        .schemas
        .describe_schema()
        .registry_name(registry)
        .schema_name(schema_name.to_string())
        .send()
        .await
        .map_err(|e| {
            let service_err = e.into_service_error();
            if service_err.is_not_found_exception() {
                SchemaCacheError::NotFound
            } else {
                SchemaCacheError::RegistryUnavailable(service_err.to_string())
            }
        })?;
    tracing::info!(
        metric = "RegistryFetchLatency",
        latency_ms = started.elapsed().as_secs_f64() * 1000.0,
        "schema fetched from registry"
    );
    let version = output
        .schema_version
        .and_then(|v| v.parse::<i64>().ok())
        .ok_or(SchemaCacheError::VersionUnparseable)?;
    let content = output.content.ok_or(SchemaCacheError::ContentMissing)?;
    Ok(LatestSchema { content, version })
}

/// Warms the DynamoDB and SQS connection pools during Lambda init so the
/// first real publish does not pay the connection-establishment cost. Both
/// calls are best-effort: errors are swallowed and the whole warmup gives up
/// after two seconds.
pub async fn prewarm(clients: &Clients) {
    let warm_domains = async {
        if let Ok(table) = env::var("DOMAINS_TABLE") {
            if let Err(e) = clients
                .ddb
                .get_item()
                .table_name(table)
                .key("domainName", s("#warmup"))
                .send()
                .await
            {
                tracing::debug!(error = %e, "prewarm domain read failed; continuing init");
            }
        }
    };
    let warm_queue = async {
        if let Ok(queue_url) = env::var("PUBLISH_QUEUE_URL") {
            if let Err(e) = clients
                .sqs
                .get_queue_attributes()
                .queue_url(queue_url)
                .send()
                .await
            {
                tracing::debug!(error = %e, "prewarm queue read failed; continuing init");
            }
        }
    };
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        tokio::join!(warm_domains, warm_queue);
    })
    .await;
}

/// Re-checks domain liveness, reusing a fresh `ACTIVE` confirmation from the
/// cache. `INACTIVE` and missing domains are never cached, so a re-enabled
/// domain admits on its next publish. A store failure propagates as
/// `DynamoDb` (503) and is never cached. The read is strongly consistent, so
/// a fresh confirmation cannot trail a disable.
async fn require_active_domain<C: Clock>(
    clients: &Clients,
    liveness: &DomainLivenessCache<C>,
    domain_name: &str,
) -> Result<(), ControlPlaneError> {
    let table = env::var("DOMAINS_TABLE")
        .map_err(|_| ControlPlaneError::DynamoDb("DOMAINS_TABLE not set".to_string()))?;
    let liveness = liveness
        .confirm_active(domain_name, || async {
            let output = clients
                .ddb
                .get_item()
                .table_name(&table)
                .key("domainName", s(domain_name))
                .consistent_read(true)
                .send()
                .await
                .map_err(|e| ControlPlaneError::DynamoDb(e.into_service_error().to_string()))?;
            let status = output
                .item
                .as_ref()
                .and_then(|item| get_s(item, "status"))
                .unwrap_or_default();
            Ok(status.parse::<DomainStatus>() == Ok(DomainStatus::Active))
        })
        .await?;
    match liveness {
        Liveness::Active => Ok(()),
        Liveness::NotActive => Err(ControlPlaneError::DomainNotFound {
            domain_name: domain_name.to_string(),
        }),
        Liveness::Unconfirmed => Err(ControlPlaneError::DynamoDb(
            "the domain read outlasted the liveness window".to_string(),
        )),
    }
}

fn stage_of(payload: &Value) -> Result<String, ControlPlaneError> {
    payload
        .pointer("/requestContext/stage")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .ok_or_else(|| api::validation_error("request context is missing the API stage"))
}

fn publish_queue_url() -> Option<String> {
    match env::var("PUBLISH_QUEUE_URL") {
        Ok(url) => Some(url),
        Err(_) => {
            tracing::error!("PUBLISH_QUEUE_URL not set");
            None
        }
    }
}

fn uuid_v4() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn unprocessable(message: String) -> Value {
    api::error_response(
        422,
        ApiError {
            code: "UnprocessableEntityException".to_string(),
            message,
            request_id: None,
            reason: None,
            field_list: None,
        },
    )
}

fn temporarily_unavailable() -> Value {
    api::error_response(
        503,
        ApiError {
            code: "ServiceUnavailableException".to_string(),
            message: "Publish admission is temporarily unavailable; retry the request".to_string(),
            request_id: None,
            reason: None,
            field_list: None,
        },
    )
}

fn schema_unusable() -> Value {
    api::error_response(
        503,
        ApiError {
            code: "ServiceUnavailableException".to_string(),
            message: "The registered schema could not be validated; contact the platform team"
                .to_string(),
            request_id: None,
            reason: None,
            field_list: None,
        },
    )
}

fn internal_error(detail: &str) -> Value {
    tracing::error!(detail, "platform configuration error");
    api::from_control_plane_error(&ControlPlaneError::DynamoDb(detail.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_smithy_mocks::{mock, mock_client, Rule, RuleMode};
    use chrono::Utc;
    use konductor_common::dynamodb::n;
    use konductor_common::grant::{BindingPrincipal, ResourceRole, RoleBinding};
    use konductor_common::grant_engine::InMemoryGrantEngine;

    const ISSUER: &str = "https://cognito-idp.us-east-1.amazonaws.com/us-east-1_TestPool";
    const QUEUE_URL: &str =
        "https://sqs.us-east-1.amazonaws.com/111122223333/konductor-publish-queue";
    const STRICT_SCHEMA: &str = r#"{
        "$schema": "http://json-schema.org/draft-04/schema#",
        "type": "object",
        "properties": {"orderId": {"type": "integer"}},
        "required": ["orderId"]
    }"#;
    const RELAXED_SCHEMA: &str =
        r#"{"$schema": "http://json-schema.org/draft-04/schema#", "type": "object"}"#;

    struct FixedUuidSource;
    impl UuidSource for FixedUuidSource {
        fn uuid_v4(&self) -> String {
            "123e4567-e89b-42d3-a456-426614174000".to_string()
        }
    }

    struct BrokenUuidSource;
    impl UuidSource for BrokenUuidSource {
        fn uuid_v4(&self) -> String {
            "not-a-uuid".to_string()
        }
    }

    fn set_env() {
        std::env::set_var("ORGANIZATION", "acme");
        std::env::set_var("DOMAINS_TABLE", "domains-test");
        std::env::set_var("PUBLISH_QUEUE_URL", QUEUE_URL);
        std::env::set_var("AWS_REGION", "us-east-1");
    }

    fn publisher_binding(group: &str, domain: &str) -> RoleBinding {
        RoleBinding::new(
            "rb-1",
            BindingPrincipal::cognito_group(ISSUER, group).unwrap(),
            ResourceRole::Publisher,
            domain,
            Utc::now(),
            "test",
        )
        .unwrap()
    }

    fn iam_publisher_binding(account: &str, domain: &str) -> RoleBinding {
        RoleBinding::new(
            "rb-2",
            BindingPrincipal::aws_account(account).unwrap(),
            ResourceRole::Publisher,
            domain,
            Utc::now(),
            "test",
        )
        .unwrap()
    }

    fn publish_body(data: Value) -> Value {
        json!({
            "domain": "orders",
            "eventName": "OrderNotification",
            "data": data
        })
    }

    fn oauth_event(body: Value) -> Value {
        json!({
            "httpMethod": "POST",
            "resource": "/publish",
            "requestContext": {
                "stage": "prod",
                "requestId": "req-1",
                "authorizer": {
                    "authenticationMechanism": "oauth",
                    "principalId": "sub-123",
                    "issuer": ISSUER,
                    "clientId": "client-1",
                    "globalRoles": "[]",
                    "teamGroups": "[\"team-orders\"]"
                }
            },
            "body": body.to_string()
        })
    }

    fn iam_event(body: Value) -> Value {
        json!({
            "httpMethod": "POST",
            "resource": "/publish",
            "requestContext": {
                "stage": "prod",
                "requestId": "req-1",
                "identity": {
                    "accountId": "111122223333",
                    "userArn": "arn:aws:iam::111122223333:role/publisher"
                }
            },
            "body": body.to_string()
        })
    }

    fn event(payload: Value) -> LambdaEvent<Value> {
        LambdaEvent::new(payload, Default::default())
    }

    fn status(resp: &Value) -> u16 {
        resp["statusCode"].as_u64().unwrap() as u16
    }

    fn response_body(resp: &Value) -> Value {
        serde_json::from_str(resp["body"].as_str().unwrap()).unwrap()
    }

    fn active_domain_rule() -> Rule {
        mock!(aws_sdk_dynamodb::Client::get_item)
            .match_requests(|req| {
                req.table_name() == Some("domains-test")
                    && req.key().and_then(|k| k.get("domainName")) == Some(&s("orders"))
            })
            .then_output(|| {
                aws_sdk_dynamodb::operation::get_item::GetItemOutput::builder()
                    .item("domainName", s("orders"))
                    .item("status", s("ACTIVE"))
                    .build()
            })
    }

    fn describe_rule(content: &'static str, version: &'static str) -> Rule {
        mock!(aws_sdk_schemas::Client::describe_schema)
            .match_requests(move |req| {
                req.registry_name() == Some("acme-prod-orders-schema-registry")
                    && req.schema_name() == Some("acme-orders@OrderNotification")
            })
            .then_output(move || {
                aws_sdk_schemas::operation::describe_schema::DescribeSchemaOutput::builder()
                    .schema_version(version)
                    .content(content)
                    .build()
            })
    }

    fn schema_not_found_rule() -> Rule {
        mock!(aws_sdk_schemas::Client::describe_schema).then_error(|| {
            aws_sdk_schemas::operation::describe_schema::DescribeSchemaError::NotFoundException(
                aws_sdk_schemas::types::error::NotFoundException::builder()
                    .message("not found")
                    .build(),
            )
        })
    }

    fn schema_unavailable_rule() -> Rule {
        mock!(aws_sdk_schemas::Client::describe_schema).then_error(|| {
            aws_sdk_schemas::operation::describe_schema::DescribeSchemaError::generic(
                aws_sdk_schemas::error::ErrorMetadata::builder()
                    .message("throttled")
                    .build(),
            )
        })
    }

    fn send_message_rule(
        expected_key: &'static str,
        mechanism: &'static str,
        expected_version: &'static str,
    ) -> Rule {
        mock!(aws_sdk_sqs::Client::send_message)
            .match_requests(move |req| {
                if req.queue_url() != Some(QUEUE_URL) {
                    return false;
                }
                let attrs = req.message_attributes().cloned().unwrap_or_default();
                let attr = |name: &str| attrs.get(name).and_then(|a| a.string_value());
                if attr("Environment") != Some("prod")
                    || attr("IdempotencyKey") != Some(expected_key)
                    || attr("AuthMechanism") != Some(mechanism)
                    || attr("PrincipalVersion") != Some("1")
                    || attr("SchemaVersion") != Some(expected_version)
                {
                    return false;
                }
                let body: Value = serde_json::from_str(req.message_body().unwrap_or_default())
                    .unwrap_or_default();
                body["body"]["domain"] == json!("orders")
                    && body["body"]["eventName"] == json!("OrderNotification")
            })
            .then_output(|| {
                aws_sdk_sqs::operation::send_message::SendMessageOutput::builder()
                    .message_id("sqs-msg-1")
                    .build()
            })
    }

    fn clients(mode: RuleMode, ddb: &[Rule], schemas: &[Rule], sqs: &[Rule]) -> Clients {
        Clients {
            ddb: mock_client!(aws_sdk_dynamodb, mode, ddb),
            schemas: mock_client!(aws_sdk_schemas, mode, schemas),
            sqs: mock_client!(aws_sdk_sqs, mode, sqs),
        }
    }

    fn cache() -> SchemaCache {
        SchemaCache::new(std::time::Duration::from_secs(60))
    }

    fn validators() -> ValidatorCache {
        ValidatorCache::new(konductor_common::schema_validation::DEFAULT_VALIDATOR_CACHE_CAPACITY)
    }

    fn metadata(rules: &[&Rule]) -> MetadataAdmission {
        MetadataAdmission::new(
            mock_client!(aws_sdk_dynamodb, RuleMode::MatchAny, rules),
            "metadata-test",
        )
    }

    fn pointer_rule(revision: i64, generation: i64) -> Rule {
        mock!(aws_sdk_dynamodb::Client::get_item)
            .match_requests(|req| {
                req.table_name() == Some("metadata-test")
                    && req.key().and_then(|k| k.get("PK")) == Some(&s("ENV"))
                    && req.key().and_then(|k| k.get("SK")) == Some(&s("prod"))
            })
            .then_output(move || {
                aws_sdk_dynamodb::operation::get_item::GetItemOutput::builder()
                    .item("PK", s("ENV"))
                    .item("SK", s("prod"))
                    .item("activeRevision", n(revision))
                    .item("generation", n(generation))
                    .item("definitionDigest", s("digest-2"))
                    .item("activatedBy", s("admin-sub"))
                    .item("activatedAt", s("2026-01-01T00:00:00.000Z"))
                    .build()
            })
    }

    fn legacy_pointer_rule() -> Rule {
        pointer_rule(0, 0)
    }

    fn revision_rule(revision: i64) -> Rule {
        let sort_key = format!("r{revision:010}");
        mock!(aws_sdk_dynamodb::Client::get_item)
            .match_requests(move |req| {
                req.table_name() == Some("metadata-test")
                    && req.key().and_then(|k| k.get("PK")) == Some(&s("REVISION"))
                    && req.key().and_then(|k| k.get("SK")) == Some(&s(&sort_key))
            })
            .then_output(move || {
                let sort_key = format!("r{revision:010}");
                aws_sdk_dynamodb::operation::get_item::GetItemOutput::builder()
                    .item("PK", s("REVISION"))
                    .item("SK", s(&sort_key))
                    .item("revision", n(revision))
                    .item("predecessor", n(revision - 1))
                    .item("definition", s("{}"))
                    .item("metadataSchema", s("{}"))
                    .item("definitionDigest", s("digest"))
                    .item("compilerFormat", n(1))
                    .item("createdBy", s("admin-sub"))
                    .item("createdAt", s("2026-01-01T00:00:00.000Z"))
                    .item("operationId", s("op"))
                    .build()
            })
    }

    #[tokio::test]
    async fn conforming_publish_is_admitted_and_queued() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        let mut body = publish_body(json!({"orderId": 123}));
        body["idempotencyKey"] = json!("key-1");
        let clients = clients(
            RuleMode::MatchAny,
            &[active_domain_rule()],
            &[describe_rule(STRICT_SCHEMA, "3")],
            &[send_message_rule("key-1", "oauth", "3")],
        );

        let resp = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &no_liveness_cache(),
            &metadata(&[&legacy_pointer_rule()]),
            &FixedUuidSource,
            event(oauth_event(body)),
        )
        .await
        .unwrap();

        assert_eq!(status(&resp), 202);
        assert_eq!(response_body(&resp)["requestId"], "sqs-msg-1");
    }

    #[tokio::test]
    async fn missing_idempotency_key_falls_back_to_the_request_id() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        let clients = clients(
            RuleMode::MatchAny,
            &[active_domain_rule()],
            &[describe_rule(STRICT_SCHEMA, "3")],
            &[send_message_rule("req-1", "oauth", "3")],
        );

        let resp = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &no_liveness_cache(),
            &metadata(&[&legacy_pointer_rule()]),
            &FixedUuidSource,
            event(oauth_event(publish_body(json!({"orderId": 1})))),
        )
        .await
        .unwrap();

        assert_eq!(status(&resp), 202);
    }

    #[tokio::test]
    async fn non_publisher_is_denied_without_any_resource_access() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![]);
        // Zero rules on every client, including the metadata resolver: any
        // DDB, Schemas, SQS, or metadata-configuration call panics, proving
        // authorization precedes all resource access.
        let clients = clients(RuleMode::MatchAny, &[], &[], &[]);

        let resp = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &no_liveness_cache(),
            &metadata(&[]),
            &FixedUuidSource,
            event(oauth_event(publish_body(json!({"orderId": 1})))),
        )
        .await
        .unwrap();

        assert_eq!(status(&resp), 403);
        assert_eq!(response_body(&resp)["code"], "AccessDeniedException");
    }

    #[tokio::test]
    async fn inactive_domain_is_a_404_before_schema_resolution() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        let inactive = mock!(aws_sdk_dynamodb::Client::get_item).then_output(|| {
            aws_sdk_dynamodb::operation::get_item::GetItemOutput::builder()
                .item("domainName", s("orders"))
                .item("status", s("PROVISIONING"))
                .build()
        });
        let clients = clients(RuleMode::MatchAny, &[inactive], &[], &[]);

        let resp = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &no_liveness_cache(),
            &metadata(&[]),
            &FixedUuidSource,
            event(oauth_event(publish_body(json!({"orderId": 1})))),
        )
        .await
        .unwrap();

        assert_eq!(status(&resp), 404);
    }

    #[tokio::test]
    async fn unregistered_schema_is_a_404_without_enqueue() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        // No SQS rule: an enqueue attempt panics.
        let clients = clients(
            RuleMode::MatchAny,
            &[active_domain_rule()],
            &[schema_not_found_rule()],
            &[],
        );

        let resp = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &no_liveness_cache(),
            &metadata(&[&legacy_pointer_rule()]),
            &FixedUuidSource,
            event(oauth_event(publish_body(json!({"orderId": 1})))),
        )
        .await
        .unwrap();

        assert_eq!(status(&resp), 404);
        assert_eq!(response_body(&resp)["code"], "ResourceNotFoundException");
    }

    #[tokio::test]
    async fn violating_payload_is_a_422_after_a_forced_refresh() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        // MatchAny: the initial fetch and the forced refresh both serve the
        // strict schema, so the rejection is certain. No SQS rule.
        let clients = clients(
            RuleMode::MatchAny,
            &[active_domain_rule()],
            &[describe_rule(STRICT_SCHEMA, "3")],
            &[],
        );

        let resp = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &no_liveness_cache(),
            &metadata(&[&legacy_pointer_rule()]),
            &FixedUuidSource,
            event(oauth_event(publish_body(json!({"amount": 9.5})))),
        )
        .await
        .unwrap();

        assert_eq!(status(&resp), 422);
        assert_eq!(response_body(&resp)["code"], "UnprocessableEntityException");
        assert!(
            response_body(&resp)["message"]
                .as_str()
                .unwrap()
                .contains("orderId"),
            "422 message must identify the violation"
        );
    }

    #[tokio::test]
    async fn violation_resolved_by_a_newer_schema_is_admitted() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        // Sequential: first fetch serves strict v3, the forced refresh serves
        // relaxed v4 (the append raced the publish) — admission proceeds.
        let clients = clients(
            RuleMode::Sequential,
            &[active_domain_rule()],
            &[
                describe_rule(STRICT_SCHEMA, "3"),
                describe_rule(RELAXED_SCHEMA, "4"),
            ],
            &[send_message_rule("key-1", "oauth", "4")],
        );
        let mut body = publish_body(json!({"amount": 9.5}));
        body["idempotencyKey"] = json!("key-1");

        let resp = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &no_liveness_cache(),
            &metadata(&[&legacy_pointer_rule()]),
            &FixedUuidSource,
            event(oauth_event(body)),
        )
        .await
        .unwrap();

        assert_eq!(status(&resp), 202);
    }

    #[tokio::test]
    async fn registry_outage_is_a_503_without_disclosure() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        let clients = clients(
            RuleMode::MatchAny,
            &[active_domain_rule()],
            &[schema_unavailable_rule()],
            &[],
        );

        let resp = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &no_liveness_cache(),
            &metadata(&[&legacy_pointer_rule()]),
            &FixedUuidSource,
            event(oauth_event(publish_body(json!({"orderId": 1})))),
        )
        .await
        .unwrap();

        assert_eq!(status(&resp), 503);
        assert_eq!(response_body(&resp)["code"], "ServiceUnavailableException");
        assert!(
            !response_body(&resp)["message"]
                .as_str()
                .unwrap()
                .contains("throttled"),
            "503 must not disclose registry internals"
        );
    }

    #[tokio::test]
    async fn unusable_stored_schema_is_a_503() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        let clients = clients(
            RuleMode::MatchAny,
            &[active_domain_rule()],
            &[describe_rule("not json", "3")],
            &[],
        );

        let resp = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &no_liveness_cache(),
            &metadata(&[&legacy_pointer_rule()]),
            &FixedUuidSource,
            event(oauth_event(publish_body(json!({"orderId": 1})))),
        )
        .await
        .unwrap();

        assert_eq!(status(&resp), 503);
    }

    #[tokio::test]
    async fn enqueue_failure_after_validation_is_a_503() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        let send_error = mock!(aws_sdk_sqs::Client::send_message).then_error(|| {
            aws_sdk_sqs::operation::send_message::SendMessageError::generic(
                aws_sdk_sqs::error::ErrorMetadata::builder()
                    .message("queue unavailable")
                    .build(),
            )
        });
        let clients = clients(
            RuleMode::MatchAny,
            &[active_domain_rule()],
            &[describe_rule(STRICT_SCHEMA, "3")],
            &[send_error],
        );

        let resp = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &no_liveness_cache(),
            &metadata(&[&legacy_pointer_rule()]),
            &FixedUuidSource,
            event(oauth_event(publish_body(json!({"orderId": 1})))),
        )
        .await
        .unwrap();

        assert_eq!(status(&resp), 503);
    }

    #[tokio::test]
    async fn a_throttled_enqueue_is_a_single_attempt_503() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        let send_error = mock!(aws_sdk_sqs::Client::send_message).then_error(|| {
            aws_sdk_sqs::operation::send_message::SendMessageError::generic(
                aws_sdk_sqs::error::ErrorMetadata::builder()
                    .code("ThrottlingException")
                    .message("rate exceeded")
                    .build(),
            )
        });
        let clients = clients(
            RuleMode::MatchAny,
            &[active_domain_rule()],
            &[describe_rule(STRICT_SCHEMA, "3")],
            &[send_error.clone()],
        );

        let resp = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &no_liveness_cache(),
            &metadata(&[&legacy_pointer_rule()]),
            &FixedUuidSource,
            event(oauth_event(publish_body(json!({"orderId": 1})))),
        )
        .await
        .unwrap();

        assert_eq!(status(&resp), 503);
        assert_eq!(
            send_error.num_calls(),
            1,
            "opaque SDK retries are disabled; a caller's retry re-runs the liveness check"
        );
    }

    #[tokio::test]
    async fn missing_stage_is_a_400() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        let mut payload = oauth_event(publish_body(json!({"orderId": 1})));
        payload["requestContext"]["stage"] = json!("");
        let clients = clients(RuleMode::MatchAny, &[active_domain_rule()], &[], &[]);

        let resp = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &no_liveness_cache(),
            &metadata(&[]),
            &FixedUuidSource,
            event(payload),
        )
        .await
        .unwrap();

        assert_eq!(status(&resp), 400);
    }

    #[tokio::test]
    async fn iam_caller_is_admitted_with_account_identity() {
        set_env();
        let authorizer =
            InMemoryGrantEngine::new(vec![iam_publisher_binding("111122223333", "orders")]);
        let send = mock!(aws_sdk_sqs::Client::send_message)
            .match_requests(|req| {
                let attrs = req.message_attributes().cloned().unwrap_or_default();
                let attr = |name: &str| attrs.get(name).and_then(|a| a.string_value());
                if attr("AuthMechanism") != Some("iam") || attr("AccountId") != Some("111122223333")
                {
                    return false;
                }
                let body: Value = serde_json::from_str(req.message_body().unwrap_or_default())
                    .unwrap_or_default();
                body["callerAccountId"] == json!("111122223333")
            })
            .then_output(|| {
                aws_sdk_sqs::operation::send_message::SendMessageOutput::builder()
                    .message_id("sqs-msg-9")
                    .build()
            });
        let clients = clients(
            RuleMode::MatchAny,
            &[active_domain_rule()],
            &[describe_rule(STRICT_SCHEMA, "3")],
            &[send],
        );

        let resp = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &no_liveness_cache(),
            &metadata(&[&legacy_pointer_rule()]),
            &FixedUuidSource,
            event(iam_event(publish_body(json!({"orderId": 1})))),
        )
        .await
        .unwrap();

        assert_eq!(status(&resp), 202);
    }

    #[tokio::test]
    async fn oauth_message_attributes_stay_within_the_sqs_limit() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        // SQS allows at most 10 message attributes per message; the OAuth
        // principal envelope carries 7, so the rule matches only while the
        // total stays within the limit.
        let send = mock!(aws_sdk_sqs::Client::send_message)
            .match_requests(|req| req.message_attributes().is_some_and(|a| a.len() <= 10))
            .then_output(|| {
                aws_sdk_sqs::operation::send_message::SendMessageOutput::builder()
                    .message_id("sqs-msg-1")
                    .build()
            });
        let clients = clients(
            RuleMode::MatchAny,
            &[active_domain_rule()],
            &[describe_rule(STRICT_SCHEMA, "3")],
            &[send],
        );

        let resp = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &no_liveness_cache(),
            &metadata(&[&legacy_pointer_rule()]),
            &FixedUuidSource,
            event(oauth_event(publish_body(json!({"orderId": 1})))),
        )
        .await
        .unwrap();

        assert_eq!(status(&resp), 202);
    }

    #[tokio::test]
    async fn an_undeliverable_envelope_is_a_400_without_queueing() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        // No SQS rule: an enqueue attempt panics. The relaxed schema accepts
        // any object, so only the envelope size check can reject.
        let clients = clients(
            RuleMode::MatchAny,
            &[active_domain_rule()],
            &[describe_rule(RELAXED_SCHEMA, "3")],
            &[],
        );
        let big = publish_body(json!({"blob": "x".repeat(270 * 1024)}));

        let resp = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &no_liveness_cache(),
            &metadata(&[&legacy_pointer_rule()]),
            &FixedUuidSource,
            event(oauth_event(big)),
        )
        .await
        .unwrap();

        assert_eq!(status(&resp), 400);
        assert!(
            response_body(&resp)["message"]
                .as_str()
                .unwrap()
                .contains("at most"),
            "400 must name the EventBridge size limit"
        );
    }

    #[tokio::test]
    async fn domain_store_outage_is_a_503() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        let ddb_error = mock!(aws_sdk_dynamodb::Client::get_item).then_error(|| {
            aws_sdk_dynamodb::operation::get_item::GetItemError::generic(
                aws_sdk_dynamodb::error::ErrorMetadata::builder()
                    .message("throttled")
                    .build(),
            )
        });
        let clients = clients(RuleMode::MatchAny, &[ddb_error], &[], &[]);

        let resp = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &no_liveness_cache(),
            &metadata(&[]),
            &FixedUuidSource,
            event(oauth_event(publish_body(json!({"orderId": 1})))),
        )
        .await
        .unwrap();

        assert_eq!(status(&resp), 503);
        assert_eq!(response_body(&resp)["code"], "ServiceUnavailableException");
    }

    #[tokio::test]
    async fn a_warm_cache_serves_the_second_publish_without_a_registry_call() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        // Sequential DescribeSchema with a single rule: a second registry call
        // would have no rule left and panic, proving the cache served it. The
        // domain and queue mocks stay MatchAny for both invocations.
        let clients = Clients {
            ddb: mock_client!(
                aws_sdk_dynamodb,
                RuleMode::MatchAny,
                &[active_domain_rule()]
            ),
            schemas: mock_client!(
                aws_sdk_schemas,
                RuleMode::Sequential,
                &[describe_rule(STRICT_SCHEMA, "3")]
            ),
            sqs: mock_client!(
                aws_sdk_sqs,
                RuleMode::MatchAny,
                &[send_message_rule("key-1", "oauth", "3")]
            ),
        };
        let cache = cache();

        for _ in 0..2 {
            let mut body = publish_body(json!({"orderId": 1}));
            body["idempotencyKey"] = json!("key-1");
            let resp = handle(
                &clients,
                &authorizer,
                &cache,
                &validators(),
                &no_liveness_cache(),
                &metadata(&[&legacy_pointer_rule()]),
                &FixedUuidSource,
                event(oauth_event(body)),
            )
            .await
            .unwrap();
            assert_eq!(status(&resp), 202);
        }
    }

    #[tokio::test]
    async fn authorized_publish_resolves_the_active_metadata_revision_with_a_fresh_pointer_read() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        let pointer = pointer_rule(2, 1);
        let revision = revision_rule(2);
        let clients = clients(
            RuleMode::MatchAny,
            &[active_domain_rule()],
            &[describe_rule(RELAXED_SCHEMA, "3")],
            &[
                send_message_rule("key-1", "oauth", "3"),
                send_message_rule("key-2", "oauth", "3"),
            ],
        );
        let metadata = metadata(&[&pointer, &revision]);

        let mut body_one = publish_body(json!({"orderId": 123}));
        body_one["idempotencyKey"] = json!("key-1");
        let mut body_two = publish_body(json!({"orderId": 123}));
        body_two["idempotencyKey"] = json!("key-2");

        handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &no_liveness_cache(),
            &metadata,
            &FixedUuidSource,
            event(oauth_event(body_one)),
        )
        .await
        .unwrap();
        handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &no_liveness_cache(),
            &metadata,
            &FixedUuidSource,
            event(oauth_event(body_two)),
        )
        .await
        .unwrap();

        assert_eq!(
            pointer.num_calls(),
            2,
            "the pointer is re-read on every publish"
        );
        assert_eq!(
            revision.num_calls(),
            1,
            "the immutable revision record is cached"
        );
    }

    #[tokio::test]
    async fn a_missing_metadata_pointer_is_a_503_without_a_stale_fallback() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        let missing = mock!(aws_sdk_dynamodb::Client::get_item)
            .match_requests(|req| req.table_name() == Some("metadata-test"))
            .then_output(|| {
                aws_sdk_dynamodb::operation::get_item::GetItemOutput::builder().build()
            });
        // Zero Schemas and SQS rules: the 503 must precede schema resolution
        // and enqueue, and the metadata read must answer 503, never a cached
        // or invented selection.
        let clients = clients(RuleMode::MatchAny, &[active_domain_rule()], &[], &[]);
        let metadata = metadata(&[&missing]);

        let resp = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &no_liveness_cache(),
            &metadata,
            &FixedUuidSource,
            event(oauth_event(publish_body(json!({"orderId": 1})))),
        )
        .await
        .unwrap();

        assert_eq!(status(&resp), 503);
    }

    #[tokio::test]
    async fn a_pointer_to_a_missing_revision_is_a_503() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        let pointer = pointer_rule(2, 1);
        let missing_revision = mock!(aws_sdk_dynamodb::Client::get_item)
            .match_requests(|req| req.table_name() == Some("metadata-test"))
            .then_output(|| {
                aws_sdk_dynamodb::operation::get_item::GetItemOutput::builder().build()
            });
        let clients = clients(RuleMode::MatchAny, &[active_domain_rule()], &[], &[]);
        let metadata = metadata(&[&pointer, &missing_revision]);

        let resp = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &no_liveness_cache(),
            &metadata,
            &FixedUuidSource,
            event(oauth_event(publish_body(json!({"orderId": 1})))),
        )
        .await
        .unwrap();

        assert_eq!(status(&resp), 503);
    }

    #[tokio::test]
    async fn a_metadata_activation_re_fetches_the_business_schema_on_a_warm_instance() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        // Sequential pointer rules: the first publish observes generation 1
        // (revision 2), the second observes generation 2 (the M1 -> M2
        // activation). The revision record itself is immutable and cached.
        let pointer_m1 = pointer_rule(2, 1);
        let pointer_m2 = pointer_rule(2, 2);
        let revision = revision_rule(2);
        // Sequential metadata reads: publish one reads pointer M1 then the
        // immutable revision record; publish two reads pointer M2 only,
        // because the revision is served from the bounded cache.
        let metadata = MetadataAdmission::new(
            mock_client!(
                aws_sdk_dynamodb,
                RuleMode::Sequential,
                [&pointer_m1, &revision, &pointer_m2]
            ),
            "metadata-test",
        );
        let schemas = describe_rule(RELAXED_SCHEMA, "3");
        let clients = Clients {
            ddb: mock_client!(
                aws_sdk_dynamodb,
                RuleMode::MatchAny,
                &[active_domain_rule()]
            ),
            schemas: mock_client!(aws_sdk_schemas, RuleMode::MatchAny, [&schemas]),
            sqs: mock_client!(
                aws_sdk_sqs,
                RuleMode::MatchAny,
                &[
                    send_message_rule("key-1", "oauth", "3"),
                    send_message_rule("key-2", "oauth", "3")
                ]
            ),
        };

        let mut body_one = publish_body(json!({"orderId": 123}));
        body_one["idempotencyKey"] = json!("key-1");
        let mut body_two = publish_body(json!({"orderId": 123}));
        body_two["idempotencyKey"] = json!("key-2");

        handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &no_liveness_cache(),
            &metadata,
            &FixedUuidSource,
            event(oauth_event(body_one)),
        )
        .await
        .unwrap();
        handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &no_liveness_cache(),
            &metadata,
            &FixedUuidSource,
            event(oauth_event(body_two)),
        )
        .await
        .unwrap();

        assert_eq!(
            schemas.num_calls(),
            2,
            "the generation bump re-fetches the schema; the old entry is unusable"
        );
        assert_eq!(
            revision.num_calls(),
            1,
            "the revision record is immutable and stays cached across the activation"
        );
    }

    /// A revision rule whose stored definition round-trips through
    /// definition validation and compiles to the exact metadata schema that
    /// `validate_frozen_block` accepts.
    fn format_two_revision_rule(definition: &str) -> Rule {
        let parsed: konductor_common::metadata::definition::MetadataDefinition =
            serde_json::from_str(definition).unwrap();
        let validated =
            konductor_common::metadata::definition::ValidatedMetadataDefinition::validate(parsed)
                .unwrap();
        let compiled = konductor_common::metadata::schema::compile_metadata_schema(
            konductor_common::metadata::selector::MetadataRevision::new(2).unwrap(),
            &validated,
        )
        .unwrap();
        let metadata_schema = compiled.document_string();
        let definition = definition.to_string();
        let sk = "r0000000002".to_string();

        mock!(aws_sdk_dynamodb::Client::get_item)
            .match_requests(move |req| {
                req.table_name() == Some("metadata-test")
                    && req.key().and_then(|k| k.get("PK")) == Some(&s("REVISION"))
                    && req.key().and_then(|k| k.get("SK")) == Some(&s(&sk))
            })
            .then_output(move || {
                aws_sdk_dynamodb::operation::get_item::GetItemOutput::builder()
                    .item("PK", s("REVISION"))
                    .item("SK", s("r0000000002"))
                    .item("revision", n(2))
                    .item("predecessor", n(1))
                    .item("definition", s(&definition))
                    .item("metadataSchema", s(&metadata_schema))
                    .item("definitionDigest", s("digest"))
                    .item("compilerFormat", n(1))
                    .item("createdBy", s("admin-sub"))
                    .item("createdAt", s("2026-01-01T00:00:00.000Z"))
                    .item("operationId", s("op"))
                    .build()
            })
    }

    fn uuid_definition() -> &'static str {
        r#"{"children":[{"kind":"field","name":"eventId","generator":"uuid-v4"}]}"#
    }

    fn capture_send_rule(captured: &std::sync::Arc<std::sync::Mutex<Option<String>>>) -> Rule {
        let captured = std::sync::Arc::clone(captured);
        mock!(aws_sdk_sqs::Client::send_message)
            .match_requests(move |req| {
                *captured.lock().unwrap() = req.message_body().map(String::from);
                req.queue_url() == Some(QUEUE_URL)
            })
            .then_output(|| {
                aws_sdk_sqs::operation::send_message::SendMessageOutput::builder()
                    .message_id("sqs-msg-1")
                    .build()
            })
    }

    fn captured_body(captured: &std::sync::Arc<std::sync::Mutex<Option<String>>>) -> Value {
        serde_json::from_str(&captured.lock().unwrap().clone().unwrap()).unwrap()
    }

    fn capture_all_send_rule(captured: &std::sync::Arc<std::sync::Mutex<Vec<String>>>) -> Rule {
        let captured = std::sync::Arc::clone(captured);
        mock!(aws_sdk_sqs::Client::send_message)
            .match_requests(move |req| {
                if let Some(body) = req.message_body() {
                    captured.lock().unwrap().push(body.to_string());
                }
                req.queue_url() == Some(QUEUE_URL)
            })
            .then_output(|| {
                aws_sdk_sqs::operation::send_message::SendMessageOutput::builder()
                    .message_id("sqs-msg-1")
                    .build()
            })
    }

    /// Valid UUIDs that differ per call, proving a client retry is a new
    /// admission with freshly generated metadata.
    struct SequencedUuidSource(std::sync::atomic::AtomicUsize);
    impl UuidSource for SequencedUuidSource {
        fn uuid_v4(&self) -> String {
            let index = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            format!("123e4567-e89b-42d3-a456-42661417400{index}")
        }
    }

    #[tokio::test]
    async fn format_two_publish_queues_a_versioned_command_with_frozen_metadata() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        let mut body = publish_body(json!({"orderId": 123}));
        body["idempotencyKey"] = json!("key-1");
        let pointer = pointer_rule(2, 4);
        let revision = format_two_revision_rule(
            r#"{"children":[
                {"kind":"field","name":"eventId","generator":"uuid-v4"},
                {"kind":"field","name":"emittedRegion","generator":"aws-region"}
            ]}"#,
        );
        let metadata_client = metadata(&[&pointer, &revision]);
        let captured: std::sync::Arc<std::sync::Mutex<Option<String>>> = std::sync::Arc::default();
        let clients = clients(
            RuleMode::MatchAny,
            &[active_domain_rule()],
            &[describe_rule(STRICT_SCHEMA, "3")],
            &[capture_send_rule(&captured)],
        );

        let resp = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &no_liveness_cache(),
            &metadata_client,
            &FixedUuidSource,
            event(oauth_event(body)),
        )
        .await
        .unwrap();

        assert_eq!(status(&resp), 202);
        let message = captured_body(&captured);
        assert_eq!(message["format"], json!(2));
        assert_eq!(message["body"]["domain"], json!("orders"));
        assert_eq!(message["body"]["eventName"], json!("OrderNotification"));
        assert_eq!(message["body"]["data"]["orderId"], json!(123));
        let admission = &message["admission"];
        assert_eq!(admission["environment"], json!("prod"));
        assert_eq!(
            admission["schemaName"],
            json!("acme-orders@OrderNotification")
        );
        assert_eq!(
            admission["eventBusName"],
            json!("acme-prod-orders-event-bus")
        );
        assert_eq!(admission["schemaVersion"], json!(3));
        assert_eq!(admission["idempotencyKey"], json!("key-1"));
        let metadata = &admission["metadata"];
        assert_eq!(metadata["metadataRevision"], json!(2));
        assert_eq!(metadata["generation"], json!(4));
        assert_eq!(
            metadata["values"]["eventId"],
            json!("123e4567-e89b-42d3-a456-426614174000")
        );
        assert_eq!(metadata["values"]["emittedRegion"], json!("us-east-1"));
        let carried = admission["metadataSchema"].as_str().unwrap();
        let carried: Value = serde_json::from_str(carried).unwrap();
        assert!(carried["properties"]["eventId"]["pattern"].is_string());
    }

    #[tokio::test]
    async fn format_two_with_a_legacy_pointer_queues_the_legacy_wrapper() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        let pointer = legacy_pointer_rule();
        let metadata_client = metadata(&[&pointer]);
        let captured: std::sync::Arc<std::sync::Mutex<Option<String>>> = std::sync::Arc::default();
        let clients = clients(
            RuleMode::MatchAny,
            &[active_domain_rule()],
            &[describe_rule(STRICT_SCHEMA, "3")],
            &[capture_send_rule(&captured)],
        );

        let resp = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &no_liveness_cache(),
            &metadata_client,
            &FixedUuidSource,
            event(oauth_event(publish_body(json!({"orderId": 123})))),
        )
        .await
        .unwrap();

        assert_eq!(status(&resp), 202);
        let message = captured_body(&captured);
        assert!(
            message.get("format").is_none(),
            "legacy pointer admits the legacy wrapper without a format key"
        );
        assert!(
            message.get("admission").is_none(),
            "legacy pointer admits nothing but callerAccountId + body"
        );
        assert_eq!(message["body"]["data"]["orderId"], json!(123));
    }

    #[tokio::test]
    async fn format_two_generator_failure_answers_503_without_queueing() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        let pointer = pointer_rule(2, 4);
        let revision = format_two_revision_rule(uuid_definition());
        let metadata_client = metadata(&[&pointer, &revision]);
        let clients = clients(
            RuleMode::MatchAny,
            &[active_domain_rule()],
            &[describe_rule(STRICT_SCHEMA, "3")],
            &[],
        );

        let resp = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &no_liveness_cache(),
            &metadata_client,
            &BrokenUuidSource,
            event(oauth_event(publish_body(json!({"orderId": 123})))),
        )
        .await
        .unwrap();

        assert_eq!(status(&resp), 503);
    }

    #[tokio::test]
    async fn format_two_unreadable_definition_answers_503_without_queueing() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        let pointer = pointer_rule(2, 4);
        // A revision record whose definition does not parse: compiled in the
        // helper is impossible, so hand-build the item directly.
        let sk = "r0000000002".to_string();
        let unreadable = mock!(aws_sdk_dynamodb::Client::get_item)
            .match_requests(move |req| {
                req.table_name() == Some("metadata-test")
                    && req.key().and_then(|k| k.get("PK")) == Some(&s("REVISION"))
                    && req.key().and_then(|k| k.get("SK")) == Some(&s(&sk))
            })
            .then_output(|| {
                aws_sdk_dynamodb::operation::get_item::GetItemOutput::builder()
                    .item("PK", s("REVISION"))
                    .item("SK", s("r0000000002"))
                    .item("revision", n(2))
                    .item("predecessor", n(1))
                    .item("definition", s("not json"))
                    .item("metadataSchema", s("{}"))
                    .item("definitionDigest", s("digest"))
                    .item("compilerFormat", n(1))
                    .item("createdBy", s("admin-sub"))
                    .item("createdAt", s("2026-01-01T00:00:00.000Z"))
                    .item("operationId", s("op"))
                    .build()
            });

        let metadata_client = metadata(&[&pointer, &unreadable]);
        let clients = clients(
            RuleMode::MatchAny,
            &[active_domain_rule()],
            &[describe_rule(STRICT_SCHEMA, "3")],
            &[],
        );

        let resp = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &no_liveness_cache(),
            &metadata_client,
            &FixedUuidSource,
            event(oauth_event(publish_body(json!({"orderId": 123})))),
        )
        .await
        .unwrap();

        assert_eq!(status(&resp), 503);
    }

    #[tokio::test]
    async fn oversized_queue_message_answers_400_before_enqueue() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        // The maximum definition (64 generated fields) plus a data blob sized
        // so the composed EventBridge entry still fits, but the queue message
        // — which also carries the compiled descriptor and attributes —
        // exceeds the SQS per-message bound.
        let children: Vec<Value> = (0..64)
            .map(|index| {
                json!({"kind": "field", "name": format!("field{index}"), "generator": "uuid-v4"})
            })
            .collect();
        let definition = json!({"children": children}).to_string();
        let pointer = pointer_rule(2, 4);
        let revision = format_two_revision_rule(&definition);
        let metadata_client = metadata(&[&pointer, &revision]);
        let blob = json!({"blob": "x".repeat(
            konductor_common::publish_queue::SQS_MESSAGE_MAX_BYTES - 5000
        )});
        let captured: std::sync::Arc<std::sync::Mutex<Option<String>>> = std::sync::Arc::default();
        let clients = clients(
            RuleMode::MatchAny,
            &[active_domain_rule()],
            &[describe_rule(RELAXED_SCHEMA, "3")],
            &[capture_send_rule(&captured)],
        );

        let resp = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &no_liveness_cache(),
            &metadata_client,
            &FixedUuidSource,
            event(oauth_event(publish_body(blob))),
        )
        .await
        .unwrap();

        assert_eq!(status(&resp), 400);
        let body = response_body(&resp);
        let message = body["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("SQS"),
            "the rejection names the queue bound, not the entry bound: {message}"
        );
        assert!(
            captured.lock().unwrap().is_none(),
            "nothing is enqueued when the queue message cannot fit"
        );
    }

    #[tokio::test]
    async fn publisher_retry_with_the_same_idempotency_key_generates_fresh_metadata() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        let pointer = pointer_rule(2, 4);
        let revision = format_two_revision_rule(uuid_definition());
        let metadata_client = metadata(&[&pointer, &revision]);
        let captured: std::sync::Arc<std::sync::Mutex<Vec<String>>> = std::sync::Arc::default();
        let clients = clients(
            RuleMode::MatchAny,
            &[active_domain_rule()],
            &[describe_rule(STRICT_SCHEMA, "3")],
            &[capture_all_send_rule(&captured)],
        );
        let mut body = publish_body(json!({"orderId": 123}));
        body["idempotencyKey"] = json!("key-1");
        let uuid_source = SequencedUuidSource(std::sync::atomic::AtomicUsize::new(0));

        for _ in 0..2 {
            let resp = handle(
                &clients,
                &authorizer,
                &cache(),
                &validators(),
                &no_liveness_cache(),
                &metadata_client,
                &uuid_source,
                event(oauth_event(body.clone())),
            )
            .await
            .unwrap();
            assert_eq!(status(&resp), 202);
        }

        let messages: Vec<Value> = captured
            .lock()
            .unwrap()
            .iter()
            .map(|body| serde_json::from_str(body).unwrap())
            .collect();
        assert_eq!(messages.len(), 2);
        let first = &messages[0]["admission"];
        let second = &messages[1]["admission"];
        assert_eq!(
            first["idempotencyKey"], second["idempotencyKey"],
            "the caller's retry anchors on the same application deduplication key"
        );
        assert_ne!(
            first["metadata"]["values"]["eventId"],
            second["metadata"]["values"]["eventId"],
            "a retry after an ambiguous outcome is a new admission: the platform generates fresh metadata and never deduplicates across requests"
        );
    }

    #[tokio::test]
    async fn caller_supplied_metadata_field_is_rejected() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        let mut body = publish_body(json!({"orderId": 123}));
        body["metadata"] = json!({"eventId": "caller-chosen"});
        let clients = clients(RuleMode::MatchAny, &[], &[], &[]);

        let resp = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &no_liveness_cache(),
            &metadata(&[]),
            &FixedUuidSource,
            event(oauth_event(body)),
        )
        .await
        .unwrap();

        assert_eq!(status(&resp), 400);
    }

    #[derive(Clone)]
    struct ManualClock(std::sync::Arc<std::sync::Mutex<std::time::Instant>>);

    impl ManualClock {
        fn new() -> Self {
            Self(std::sync::Arc::new(std::sync::Mutex::new(
                std::time::Instant::now(),
            )))
        }

        fn advance(&self, delta: std::time::Duration) {
            *self.0.lock().unwrap() += delta;
        }
    }

    impl Clock for ManualClock {
        fn now(&self) -> std::time::Instant {
            *self.0.lock().unwrap()
        }
    }

    #[tokio::test]
    async fn an_expired_confirmation_is_rechecked_before_enqueueing() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        let clock = ManualClock::new();
        let liveness =
            DomainLivenessCache::with_clock(std::time::Duration::from_secs(1), clock.clone());
        let domain_output = |status: &'static str| {
            move || {
                aws_sdk_dynamodb::operation::get_item::GetItemOutput::builder()
                    .item("domainName", s("orders"))
                    .item("status", s(status))
                    .build()
            }
        };
        let domain = mock!(aws_sdk_dynamodb::Client::get_item)
            .sequence()
            .output(domain_output("ACTIVE"))
            .output(domain_output("INACTIVE"))
            .build();
        let slow_schema_fetch =
            mock!(aws_sdk_schemas::Client::describe_schema).then_output(move || {
                clock.advance(std::time::Duration::from_secs(2));
                aws_sdk_schemas::operation::describe_schema::DescribeSchemaOutput::builder()
                    .schema_version("3")
                    .content(RELAXED_SCHEMA)
                    .build()
            });
        let send = send_message_rule("key-1", "oauth", "3");
        let clients = clients(
            RuleMode::MatchAny,
            std::slice::from_ref(&domain),
            &[slow_schema_fetch],
            std::slice::from_ref(&send),
        );

        let mut body = publish_body(json!({"orderId": 123}));
        body["idempotencyKey"] = json!("key-1");
        let resp = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &liveness,
            &metadata(&[&legacy_pointer_rule()]),
            &FixedUuidSource,
            event(oauth_event(body)),
        )
        .await
        .unwrap();

        assert_eq!(
            status(&resp),
            404,
            "the confirmation expired during validation and the domain was disabled meanwhile"
        );
        assert_eq!(
            send.num_calls(),
            0,
            "nothing is enqueued past the disable bound"
        );
        assert_eq!(
            domain.num_calls(),
            2,
            "the expired confirmation was re-read before enqueueing"
        );
    }

    #[tokio::test]
    async fn remediation_zero_window_disable_after_preparation_prevents_enqueue() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        let domain_output = |status: &'static str| {
            move || {
                aws_sdk_dynamodb::operation::get_item::GetItemOutput::builder()
                    .item("domainName", s("orders"))
                    .item("status", s(status))
                    .build()
            }
        };
        let domain = mock!(aws_sdk_dynamodb::Client::get_item)
            .sequence()
            .output(domain_output("ACTIVE"))
            .output(domain_output("INACTIVE"))
            .build();
        let send = send_message_rule("key-1", "oauth", "3");
        let clients = clients(
            RuleMode::MatchAny,
            std::slice::from_ref(&domain),
            &[describe_rule(RELAXED_SCHEMA, "3")],
            std::slice::from_ref(&send),
        );
        let mut body = publish_body(json!({"orderId": 123}));
        body["idempotencyKey"] = json!("key-1");

        let resp = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &no_liveness_cache(),
            &metadata(&[&legacy_pointer_rule()]),
            &FixedUuidSource,
            event(oauth_event(body)),
        )
        .await
        .unwrap();

        assert_eq!(status(&resp), 404);
        assert_eq!(send.num_calls(), 0, "the disabled domain is not enqueued");
        assert_eq!(
            domain.num_calls(),
            2,
            "zero disables reuse, not the immediate pre-enqueue read"
        );
    }

    #[tokio::test]
    async fn a_domain_read_that_outlasts_the_window_is_retryable_and_enqueues_nothing() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        let clock = ManualClock::new();
        let liveness =
            DomainLivenessCache::with_clock(std::time::Duration::from_secs(1), clock.clone());
        let slow_domain_read = mock!(aws_sdk_dynamodb::Client::get_item).then_output(move || {
            clock.advance(std::time::Duration::from_secs(2));
            aws_sdk_dynamodb::operation::get_item::GetItemOutput::builder()
                .item("domainName", s("orders"))
                .item("status", s("ACTIVE"))
                .build()
        });
        let send = send_message_rule("key-1", "oauth", "3");
        let clients = clients(
            RuleMode::MatchAny,
            &[slow_domain_read],
            &[describe_rule(RELAXED_SCHEMA, "3")],
            std::slice::from_ref(&send),
        );

        let mut body = publish_body(json!({"orderId": 123}));
        body["idempotencyKey"] = json!("key-1");
        let resp = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &liveness,
            &metadata(&[&legacy_pointer_rule()]),
            &FixedUuidSource,
            event(oauth_event(body)),
        )
        .await
        .unwrap();

        assert_eq!(
            status(&resp),
            503,
            "an ACTIVE answer older than the window cannot authorize the enqueue"
        );
        assert_eq!(send.num_calls(), 0);
    }

    fn no_liveness_cache() -> DomainLivenessCache {
        DomainLivenessCache::new(std::time::Duration::ZERO)
    }

    fn oauth_event_for_teams(body: Value, team_groups: &str) -> Value {
        let mut event = oauth_event(body);
        event["requestContext"]["authorizer"]["teamGroups"] = json!(team_groups);
        event
    }

    #[tokio::test]
    async fn a_warm_liveness_confirmation_skips_the_domain_read() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        let domain = active_domain_rule();
        let clients = clients(
            RuleMode::MatchAny,
            &[domain.clone()],
            &[describe_rule(RELAXED_SCHEMA, "3")],
            &[send_message_rule("key-1", "oauth", "3")],
        );
        let liveness = DomainLivenessCache::new(std::time::Duration::from_secs(300));

        for _ in 0..2 {
            let mut body = publish_body(json!({"orderId": 123}));
            body["idempotencyKey"] = json!("key-1");
            let resp = handle(
                &clients,
                &authorizer,
                &cache(),
                &validators(),
                &liveness,
                &metadata(&[&legacy_pointer_rule()]),
                &FixedUuidSource,
                event(oauth_event(body)),
            )
            .await
            .unwrap();
            assert_eq!(status(&resp), 202);
        }

        assert_eq!(
            domain.num_calls(),
            1,
            "the second publish reuses the confirmation"
        );
    }

    #[tokio::test]
    async fn an_inactive_result_is_not_reused_so_re_enable_admits_the_next_publish() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        let inactive = mock!(aws_sdk_dynamodb::Client::get_item).then_output(|| {
            aws_sdk_dynamodb::operation::get_item::GetItemOutput::builder()
                .item("domainName", s("orders"))
                .item("status", s("INACTIVE"))
                .build()
        });
        let clients = clients(
            RuleMode::Sequential,
            &[inactive, active_domain_rule()],
            &[describe_rule(RELAXED_SCHEMA, "3")],
            &[send_message_rule("key-1", "oauth", "3")],
        );
        let liveness = DomainLivenessCache::new(std::time::Duration::from_secs(300));

        let mut body = publish_body(json!({"orderId": 123}));
        body["idempotencyKey"] = json!("key-1");
        let first = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &liveness,
            &metadata(&[&legacy_pointer_rule()]),
            &FixedUuidSource,
            event(oauth_event(body.clone())),
        )
        .await
        .unwrap();
        assert_eq!(status(&first), 404);

        let second = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &liveness,
            &metadata(&[&legacy_pointer_rule()]),
            &FixedUuidSource,
            event(oauth_event(body)),
        )
        .await
        .unwrap();
        assert_eq!(
            status(&second),
            202,
            "a re-enabled domain is read again and admitted"
        );
    }

    #[tokio::test]
    async fn a_zero_liveness_window_reads_the_domain_on_every_publish() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        let domain = active_domain_rule();
        let clients = clients(
            RuleMode::MatchAny,
            &[domain.clone()],
            &[describe_rule(RELAXED_SCHEMA, "3")],
            &[send_message_rule("key-1", "oauth", "3")],
        );
        let liveness = DomainLivenessCache::new(std::time::Duration::ZERO);

        for _ in 0..2 {
            let mut body = publish_body(json!({"orderId": 123}));
            body["idempotencyKey"] = json!("key-1");
            let resp = handle(
                &clients,
                &authorizer,
                &cache(),
                &validators(),
                &liveness,
                &metadata(&[&legacy_pointer_rule()]),
                &FixedUuidSource,
                event(oauth_event(body)),
            )
            .await
            .unwrap();
            assert_eq!(status(&resp), 202);
        }

        assert_eq!(
            domain.num_calls(),
            2,
            "a zero window reads on every publish"
        );
    }

    #[tokio::test]
    async fn a_liveness_read_is_strongly_consistent() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        let consistent_reads = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = consistent_reads.clone();
        let domain = mock!(aws_sdk_dynamodb::Client::get_item)
            .match_requests(move |req| {
                recorded.lock().unwrap().push(req.consistent_read());
                req.table_name() == Some("domains-test")
            })
            .then_output(|| {
                aws_sdk_dynamodb::operation::get_item::GetItemOutput::builder()
                    .item("domainName", s("orders"))
                    .item("status", s("ACTIVE"))
                    .build()
            });
        let clients = clients(
            RuleMode::MatchAny,
            &[domain],
            &[describe_rule(RELAXED_SCHEMA, "3")],
            &[send_message_rule("key-1", "oauth", "3")],
        );
        let mut body = publish_body(json!({"orderId": 123}));
        body["idempotencyKey"] = json!("key-1");
        let resp = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &DomainLivenessCache::new(std::time::Duration::ZERO),
            &metadata(&[&legacy_pointer_rule()]),
            &FixedUuidSource,
            event(oauth_event(body)),
        )
        .await
        .unwrap();
        assert_eq!(status(&resp), 202);
        assert_eq!(
            *consistent_reads.lock().unwrap(),
            vec![Some(true)],
            "a liveness read seeds the cache, so it must not trail a disable"
        );
    }

    #[tokio::test]
    async fn a_cached_active_confirmation_does_not_bypass_authorization() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        let domain = active_domain_rule();
        let clients = clients(
            RuleMode::MatchAny,
            &[domain.clone()],
            &[describe_rule(RELAXED_SCHEMA, "3")],
            &[send_message_rule("key-1", "oauth", "3")],
        );
        let liveness = DomainLivenessCache::new(std::time::Duration::from_secs(300));

        let mut body = publish_body(json!({"orderId": 123}));
        body["idempotencyKey"] = json!("key-1");
        let admitted = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &liveness,
            &metadata(&[&legacy_pointer_rule()]),
            &FixedUuidSource,
            event(oauth_event(body.clone())),
        )
        .await
        .unwrap();
        assert_eq!(status(&admitted), 202);

        let denied = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &liveness,
            &metadata(&[&legacy_pointer_rule()]),
            &FixedUuidSource,
            event(oauth_event_for_teams(body, "[\"team-other\"]")),
        )
        .await
        .unwrap();
        assert_eq!(
            status(&denied),
            403,
            "cached liveness never grants a publisher binding"
        );
    }

    #[tokio::test]
    async fn a_domain_store_failure_without_a_reusable_confirmation_returns_503() {
        set_env();
        let authorizer = InMemoryGrantEngine::new(vec![publisher_binding("team-orders", "orders")]);
        let store_down = mock!(aws_sdk_dynamodb::Client::get_item).then_error(|| {
            aws_sdk_dynamodb::operation::get_item::GetItemError::generic(
                aws_sdk_dynamodb::error::ErrorMetadata::builder()
                    .message("unavailable")
                    .build(),
            )
        });
        let clients = clients(RuleMode::MatchAny, &[store_down], &[], &[]);
        let liveness = DomainLivenessCache::new(std::time::Duration::from_secs(300));

        let mut body = publish_body(json!({"orderId": 123}));
        body["idempotencyKey"] = json!("key-1");
        let resp = handle(
            &clients,
            &authorizer,
            &cache(),
            &validators(),
            &liveness,
            &metadata(&[&legacy_pointer_rule()]),
            &FixedUuidSource,
            event(oauth_event(body)),
        )
        .await
        .unwrap();

        assert_eq!(
            status(&resp),
            503,
            "a store failure is never cached and never queued"
        );
    }

    fn warmup_item_rule() -> Rule {
        mock!(aws_sdk_dynamodb::Client::get_item)
            .match_requests(|req| {
                req.table_name() == Some("domains-test")
                    && req.key().and_then(|k| k.get("domainName")) == Some(&s("#warmup"))
            })
            .then_output(|| aws_sdk_dynamodb::operation::get_item::GetItemOutput::builder().build())
    }

    fn queue_attributes_rule() -> Rule {
        mock!(aws_sdk_sqs::Client::get_queue_attributes)
            .match_requests(|req| req.queue_url() == Some(QUEUE_URL))
            .then_output(|| {
                aws_sdk_sqs::operation::get_queue_attributes::GetQueueAttributesOutput::builder()
                    .build()
            })
    }

    #[derive(Debug, Clone)]
    struct StalledHttpClient {
        inner: aws_sdk_dynamodb::config::SharedHttpClient,
        delay: std::time::Duration,
    }

    impl StalledHttpClient {
        fn new(delay: std::time::Duration) -> Self {
            Self {
                inner: aws_smithy_mocks::create_mock_http_client(),
                delay,
            }
        }
    }

    impl aws_smithy_runtime_api::client::http::HttpClient for StalledHttpClient {
        fn http_connector(
            &self,
            settings: &aws_smithy_runtime_api::client::http::HttpConnectorSettings,
            components: &aws_smithy_runtime_api::client::runtime_components::RuntimeComponents,
        ) -> aws_smithy_runtime_api::client::http::SharedHttpConnector {
            aws_smithy_runtime_api::client::http::SharedHttpConnector::new(StalledConnector {
                inner: self.inner.http_connector(settings, components),
                delay: self.delay,
            })
        }
    }

    #[derive(Debug)]
    struct StalledConnector {
        inner: aws_smithy_runtime_api::client::http::SharedHttpConnector,
        delay: std::time::Duration,
    }

    impl aws_smithy_runtime_api::client::http::HttpConnector for StalledConnector {
        fn call(
            &self,
            request: aws_smithy_runtime_api::client::orchestrator::HttpRequest,
        ) -> aws_smithy_runtime_api::client::http::HttpConnectorFuture {
            let inner = self.inner.clone();
            let delay = self.delay;
            aws_smithy_runtime_api::client::http::HttpConnectorFuture::new(async move {
                tokio::time::sleep(delay).await;
                inner.call(request).await
            })
        }
    }

    #[tokio::test]
    async fn prewarm_stops_waiting_for_stalled_sdk_responses_at_its_deadline() {
        set_env();
        let warmup = warmup_item_rule();
        let queue = queue_attributes_rule();
        let clients = Clients {
            ddb: mock_client!(
                aws_sdk_dynamodb,
                RuleMode::MatchAny,
                &[warmup.clone()],
                |conf| conf.http_client(StalledHttpClient::new(std::time::Duration::from_secs(10)))
            ),
            schemas: mock_client!(aws_sdk_schemas, RuleMode::MatchAny, &[]),
            sqs: mock_client!(aws_sdk_sqs, RuleMode::MatchAny, &[queue.clone()], |conf| {
                conf.http_client(StalledHttpClient::new(std::time::Duration::from_secs(10)))
            }),
        };

        let started = std::time::Instant::now();
        prewarm(&clients).await;

        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "prewarm returned at its two-second deadline instead of waiting for the ten-second SDK responses"
        );
        assert_eq!(warmup.num_calls(), 1);
        assert_eq!(queue.num_calls(), 1);
    }

    #[tokio::test]
    async fn prewarm_touches_the_domains_table_and_the_publish_queue() {
        set_env();
        let warmup = warmup_item_rule();
        let queue = queue_attributes_rule();
        let clients = clients(RuleMode::MatchAny, &[warmup.clone()], &[], &[queue.clone()]);

        prewarm(&clients).await;

        assert_eq!(
            warmup.num_calls(),
            1,
            "prewarm reads the sentinel domain item"
        );
        assert_eq!(queue.num_calls(), 1, "prewarm reads the queue attributes");
    }

    #[tokio::test]
    async fn prewarm_swallows_service_errors() {
        set_env();
        let warmup = mock!(aws_sdk_dynamodb::Client::get_item).then_error(|| {
            aws_sdk_dynamodb::operation::get_item::GetItemError::generic(
                aws_sdk_dynamodb::error::ErrorMetadata::builder()
                    .message("unavailable")
                    .build(),
            )
        });
        let queue = mock!(aws_sdk_sqs::Client::get_queue_attributes).then_error(|| {
            aws_sdk_sqs::operation::get_queue_attributes::GetQueueAttributesError::generic(
                aws_sdk_sqs::error::ErrorMetadata::builder()
                    .message("unavailable")
                    .build(),
            )
        });
        let clients = clients(RuleMode::MatchAny, &[warmup.clone()], &[], &[queue.clone()]);

        prewarm(&clients).await;

        assert_eq!(warmup.num_calls(), 1);
        assert_eq!(queue.num_calls(), 1);
    }
}
