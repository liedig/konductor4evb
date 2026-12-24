use std::time::Duration;

use serde_json::json;

use konductor_common::error::ControlPlaneError;
use konductor_common::subscription_transition::{
    MaterializeStatus, RematerializeRequest, Rematerializer,
};

pub struct LambdaRematerializer<'a> {
    client: &'a aws_sdk_lambda::Client,
    function_arn: String,
    consumer_account_id: String,
}

impl<'a> LambdaRematerializer<'a> {
    pub fn new(
        client: &'a aws_sdk_lambda::Client,
        function_arn: String,
        consumer_account_id: String,
    ) -> Self {
        Self {
            client,
            function_arn,
            consumer_account_id,
        }
    }
}

impl Rematerializer for LambdaRematerializer<'_> {
    async fn rematerialize(
        &self,
        request: RematerializeRequest,
        timeout: Duration,
    ) -> Result<MaterializeStatus, ControlPlaneError> {
        let environment = request.environment.clone();
        let failed = || ControlPlaneError::RematerializationFailed {
            environment: environment.clone(),
        };
        let payload = json!({
            "producerDomain": request.producer_domain,
            "consumerDomain": request.consumer_domain,
            "consumerAccountId": self.consumer_account_id,
            "source": request.source,
            "detailType": request.detail_type,
            "schemaName": request.schema_name,
            "ruleName": request.rule_name,
            "environment": request.environment,
            "enabled": request.enabled,
            "triggerId": request.trigger_id,
            "deadlineEpochMs": request.deadline_epoch_ms,
        });
        let payload = serde_json::to_vec(&payload).map_err(|_| failed())?;
        let response = self
            .client
            .invoke()
            .function_name(&self.function_arn)
            .payload(aws_sdk_lambda::primitives::Blob::new(payload))
            .customize()
            .config_override(
                aws_sdk_lambda::config::Builder::default()
                    .retry_config(
                        aws_sdk_lambda::config::retry::RetryConfig::standard().with_max_attempts(1),
                    )
                    .timeout_config(
                        aws_sdk_lambda::config::timeout::TimeoutConfig::builder()
                            .operation_timeout(timeout)
                            .build(),
                    ),
            )
            .send()
            .await
            .map_err(|_| failed())?;
        if response.function_error().is_some() {
            return Err(failed());
        }
        let payload = response
            .payload()
            .map(|blob| blob.as_ref())
            .unwrap_or(b"{}");
        let outcome: serde_json::Value = serde_json::from_slice(payload).map_err(|_| failed())?;
        outcome
            .get("status")
            .and_then(serde_json::Value::as_str)
            .and_then(|status| status.parse().ok())
            .ok_or_else(failed)
    }
}
