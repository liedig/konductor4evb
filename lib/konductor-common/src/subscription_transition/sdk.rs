#[cfg(test)]
mod tests {
    use std::time::Duration;

    use aws_sdk_dynamodb::config::retry::RetryMode;
    use aws_sdk_dynamodb::types::AttributeValue;
    use aws_smithy_mocks::{mock, mock_client, RuleMode};

    use super::{transition_retry_config, transition_timeout_config};

    #[test]
    fn transition_sdk_configuration_bounds_standard_retries() {
        let retry = transition_retry_config();
        let timeout = transition_timeout_config();
        assert_eq!(retry.mode(), RetryMode::Standard);
        assert_eq!(timeout.operation_timeout(), Some(Duration::from_secs(3)));
        assert_eq!(timeout.operation_attempt_timeout(), Some(Duration::from_secs(1)));
    }

    #[derive(Debug, Clone)]
    struct StalledHttpClient {
        inner: aws_sdk_dynamodb::config::SharedHttpClient,
    }

    impl StalledHttpClient {
        fn new() -> Self {
            Self { inner: aws_smithy_mocks::create_mock_http_client() }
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
            })
        }
    }

    #[derive(Debug)]
    struct StalledConnector {
        inner: aws_smithy_runtime_api::client::http::SharedHttpConnector,
    }

    impl aws_smithy_runtime_api::client::http::HttpConnector for StalledConnector {
        fn call(
            &self,
            request: aws_smithy_runtime_api::client::orchestrator::HttpRequest,
        ) -> aws_smithy_runtime_api::client::http::HttpConnectorFuture {
            let inner = self.inner.clone();
            aws_smithy_runtime_api::client::http::HttpConnectorFuture::new(async move {
                tokio::time::sleep(Duration::from_secs(10)).await;
                inner.call(request).await
            })
        }
    }

    #[tokio::test]
    async fn stalled_sdk_call_ends_at_the_operation_timeout() {
        let rule = mock!(aws_sdk_dynamodb::Client::get_item)
            .then_output(|| aws_sdk_dynamodb::operation::get_item::GetItemOutput::builder().build());
        let ddb = mock_client!(aws_sdk_dynamodb, RuleMode::MatchAny, &[&rule], |conf| {
            conf.http_client(StalledHttpClient::new())
                .retry_config(transition_retry_config())
                .timeout_config(transition_timeout_config())
        });
        let started = tokio::time::Instant::now();
        let result = ddb
            .get_item()
            .table_name("streams")
            .key("PK", AttributeValue::S("orders".to_string()))
            .send()
            .await;
        assert!(result.is_err());
        assert_eq!(started.elapsed(), Duration::from_secs(3));
    }
}
