use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum ValidationExceptionReason {
    UnknownOperation,
    CannotParse,
    FieldValidationFailed,
    Other,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ValidationExceptionField {
    pub name: String,
    pub message: String,
}

#[derive(Debug, Error)]
pub enum ControlPlaneError {
    #[error("domain not found: {domain_name}")]
    DomainNotFound { domain_name: String },

    #[error("domain already exists: {domain_name}")]
    DomainAlreadyExists { domain_name: String },

    #[error("domain limit exceeded: deployment cap of {cap} domains reached")]
    DomainLimitExceeded { cap: u32 },

    #[error("{message}")]
    ValidationException {
        message: String,
        reason: ValidationExceptionReason,
        field_list: Option<Vec<ValidationExceptionField>>,
    },

    #[error("access denied")]
    AccessDenied,

    #[error("registration request not found: {request_id}")]
    RequestNotFound { request_id: String },

    #[error("binding not found: {binding_id}")]
    BindingNotFound { binding_id: String },

    #[error("binding conflict: {reason}")]
    BindingConflict { reason: String },
    #[error("entitlement not found: {entitlement_id}")]
    EntitlementNotFound { entitlement_id: String },
    #[error("entitlement conflict: {reason}")]
    EntitlementConflict { reason: String },

    #[error("schema not found: {schema_name}")]
    SchemaNotFound { schema_name: String },

    #[error("schema authoring is restricted to the '{authoring_environment}' environment; versions reach '{stage}' only through promotion")]
    AuthoringEnvironmentOnly {
        stage: String,
        authoring_environment: String,
    },

    #[error("schema already exists: {schema_name}")]
    SchemaAlreadyExists { schema_name: String },

    #[error("invalid state transition from {current} to {target}")]
    InvalidStateTransition { current: String, target: String },

    #[error("DynamoDB error: {0}")]
    DynamoDb(String),

    #[error("EventBridge error: {0}")]
    EventBridge(String),

    #[error("Step Functions error: {0}")]
    StepFunctions(String),

    #[error("Schemas error: {0}")]
    Schemas(String),

    #[error("no promotion recorded for {schema_name} in {environment} (domain {domain})")]
    PromotionNotFound {
        domain: String,
        schema_name: String,
        environment: String,
    },

    #[error("metadata generation failed: {reason}")]
    MetadataGenerationFailed { reason: String },

    #[error("metadata revision not found: {revision}")]
    MetadataRevisionNotFound { revision: u32 },

    #[error("metadata conflict: {reason}")]
    MetadataConflict { reason: String },

    #[error("metadata configuration unavailable: {reason}")]
    MetadataConfigurationUnavailable { reason: String },

    #[error("SQS error: {0}")]
    Sqs(String),

    #[error("invalid subscription command time: {reason}")]
    InvalidCommandTime { reason: String },

    #[error("failed to read authorization coverage for consumer domain {consumer_domain}")]
    EntitlementReadFailed { consumer_domain: String },

    #[error(
        "failed to read stream {producer_domain}/{schema_name} for consumer {consumer_domain}"
    )]
    StreamReadFailed {
        producer_domain: String,
        schema_name: String,
        consumer_domain: String,
    },

    #[error("subscription transition conflict for {environment} after {attempts} attempts")]
    SubscriptionTransitionConflict { environment: String, attempts: u32 },

    #[error("malformed command fence for environment {environment}")]
    MalformedCommandFence { environment: String },

    #[error("subscription transition rule not found for environment {environment}")]
    RuleMissing { environment: String },

    #[error("subscription transition deadline exceeded for environment {environment}")]
    DeadlineExceeded { environment: String },

    #[error("rematerialization failed for environment {environment}")]
    RematerializationFailed { environment: String },

    #[error("fail-closed disable incomplete for environment {environment}")]
    FailClosedIncomplete { environment: String },
}
