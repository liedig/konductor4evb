use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_sdk_dynamodb::operation::get_item::GetItemOutput;
use aws_sdk_dynamodb::operation::query::QueryOutput;
use aws_sdk_dynamodb::operation::update_item::UpdateItemOutput;
use aws_sdk_dynamodb::types::AttributeValue;
use aws_sdk_eventbridge::config::{BehaviorVersion, Credentials, Region};
use aws_sdk_eventbridge::operation::disable_rule::DisableRuleOutput;
use aws_sdk_eventbridge::operation::enable_rule::EnableRuleOutput;
use aws_smithy_mocks::{mock, mock_client, Rule, RuleMode};
use chrono::Utc;
use lambda_runtime::{Context as LambdaContext, LambdaEvent};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, Semaphore};

use super::{handle, process_batch, Clients, InvocationDeadline, WorkerContext};
use crate::revoke::{
    is_revocation_target, process_revocation, RevocationContext, RevocationMessage,
};
use konductor_common::entitlement::{Entitlement, ScopePattern};
use konductor_common::entitlement_store::entitlement_to_item;
use konductor_common::streams::{EnvStream, EventStream, StreamStatus};
use konductor_common::streams_db::stream_to_item;

fn set_env() {
    std::env::set_var("EVENT_STREAMS_TABLE", "streams");
    std::env::set_var("ENTITLEMENTS_TABLE", "entitlements");
    std::env::set_var("ORGANIZATION", "acme");
}

fn message(producer: &str) -> Value {
    json!({
        "revocationId": "evt-1",
        "entitlementId": "ent-1",
        "consumerDomain": "checkout",
        "producerDomain": producer,
        "scopePattern": "OrderNotification",
        "revokedAt": "2026-01-01T00:00:00Z"
    })
}

fn sqs_record(id: &str, body: Value) -> Value {
    json!({ "messageId": id, "body": body.to_string() })
}

fn stream(status: StreamStatus, environments: &[(&str, StreamStatus, bool)]) -> EventStream {
    EventStream {
        producer_domain: "orders".to_string(),
        consumer_domain: "checkout".to_string(),
        source: "acme-orders".to_string(),
        detail_type: "OrderNotification".to_string(),
        schema_name: "acme-orders@OrderNotification".to_string(),
        status,
        error_detail: None,
        environments: environments
            .iter()
            .map(|(name, env_status, enabled)| {
                (
                    (*name).to_string(),
                    EnvStream {
                        pinned_version: Some(3),
                        rule_name: format!("checkout-{name}-OrderNotification"),
                        rule_arn: None,
                        enabled: *enabled,
                        status: *env_status,
                        error_detail: None,
                    },
                )
            })
            .collect(),
        upgrade_events: None,
        request_id: None,
        created_at: "2026-12-23T02:00:00Z".parse().unwrap(),
        updated_at: "2026-12-23T02:00:00Z".parse().unwrap(),
        removed_at: None,
        expires_at: None,
    }
}

fn active_stream(environments: &[(&str, bool)]) -> EventStream {
    stream(
        StreamStatus::Active,
        &environments
            .iter()
            .map(|(name, enabled)| (*name, StreamStatus::Active, *enabled))
            .collect::<Vec<_>>(),
    )
}

#[derive(Clone, Copy)]
enum CoverageReply {
    Covered,
    Uncovered,
    Error,
}

struct CoverageSequence {
    counter: Arc<AtomicUsize>,
}

impl CoverageSequence {
    fn new() -> Self {
        Self {
            counter: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn calls(&self) -> usize {
        self.counter.load(Ordering::SeqCst)
    }

    fn rules(&self, replies: Vec<CoverageReply>) -> Vec<Rule> {
        let counter = self.counter.clone();
        let counting = mock!(aws_sdk_dynamodb::Client::query)
            .match_requests(move |req| {
                if is_coverage_request(req, "checkout") {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
                false
            })
            .then_output(|| QueryOutput::builder().build());
        let mut rules = vec![counting];
        let last = replies.len() - 1;
        for (index, reply) in replies.into_iter().enumerate() {
            let counter = self.counter.clone();
            let rule = mock!(aws_sdk_dynamodb::Client::query).match_requests(move |req| {
                if !is_coverage_request(req, "checkout") {
                    return false;
                }
                let current = counter.load(Ordering::SeqCst);
                current == index + 1 || (index == last && current > index + 1)
            });
            let rule = match reply {
                CoverageReply::Error => rule.then_error(|| {
                    aws_sdk_dynamodb::operation::query::QueryError::generic(
                        aws_sdk_dynamodb::error::ErrorMetadata::builder()
                            .message("coverage unavailable")
                            .build(),
                    )
                }),
                CoverageReply::Covered | CoverageReply::Uncovered => {
                    let items = match reply {
                        CoverageReply::Covered => {
                            let entitlement = Entitlement::new(
                                "checkout",
                                "orders",
                                ScopePattern::new("*").unwrap(),
                                Utc::now(),
                                "test",
                            )
                            .unwrap();
                            vec![entitlement_to_item(&entitlement)]
                        }
                        _ => Vec::new(),
                    };
                    rule.then_output(move || {
                        QueryOutput::builder()
                            .set_items(Some(items.clone()))
                            .build()
                    })
                }
            };
            rules.push(rule);
        }
        rules
    }
}

fn is_coverage_request(
    req: &aws_sdk_dynamodb::operation::query::QueryInput,
    consumer: &str,
) -> bool {
    req.expression_attribute_values()
        .and_then(|values| values.get(":pk"))
        .and_then(|value| value.as_s().ok())
        .is_some_and(|value| *value == format!("CONSUMER#{consumer}"))
}

#[derive(Clone)]
enum ReadInterruption {
    Error(usize),
    Replace(usize, Box<EventStream>),
}

#[derive(Clone)]
struct StoredStream {
    item: Arc<Mutex<HashMap<String, AttributeValue>>>,
    updates: Arc<AtomicUsize>,
    interruption: Option<ReadInterruption>,
}

impl StoredStream {
    fn new(stream: &EventStream, interruption: Option<ReadInterruption>) -> Self {
        let mut item = stream_to_item(stream);
        item.insert(
            "updatedAt".to_string(),
            AttributeValue::S("2026-12-23T02:00:00.000Z".to_string()),
        );
        Self {
            item: Arc::new(Mutex::new(item)),
            updates: Arc::new(AtomicUsize::new(0)),
            interruption,
        }
    }

    fn key_matches(
        req: &aws_sdk_dynamodb::operation::get_item::GetItemInput,
        stream: &EventStream,
    ) -> bool {
        req.key()
            .and_then(|values| values.get("schemaConsumer"))
            .and_then(|value| value.as_s().ok())
            .is_some_and(|value| {
                *value == EventStream::sort_key(&stream.schema_name, &stream.consumer_domain)
            })
    }

    fn update_key_matches(
        req: &aws_sdk_dynamodb::operation::update_item::UpdateItemInput,
        stream: &EventStream,
    ) -> bool {
        req.key()
            .and_then(|values| values.get("schemaConsumer"))
            .and_then(|value| value.as_s().ok())
            .is_some_and(|value| {
                *value == EventStream::sort_key(&stream.schema_name, &stream.consumer_domain)
            })
    }

    fn rules(&self, stream: &EventStream) -> Vec<Rule> {
        let reads = Arc::new(AtomicUsize::new(0));
        let mut rules = Vec::new();
        if let Some(interruption) = self.interruption.clone() {
            let expected_key = stream.clone();
            let read_counter = reads.clone();
            let matcher_interruption = interruption.clone();
            let tracking = mock!(aws_sdk_dynamodb::Client::get_item).match_requests(move |req| {
                if !Self::key_matches(req, &expected_key) {
                    return false;
                }
                let read = read_counter.fetch_add(1, Ordering::SeqCst) + 1;
                match &matcher_interruption {
                    ReadInterruption::Error(at) | ReadInterruption::Replace(at, _) => read == *at,
                }
            });
            match interruption {
                ReadInterruption::Error(_) => rules.push(tracking.then_error(|| {
                    aws_sdk_dynamodb::operation::get_item::GetItemError::generic(
                        aws_sdk_dynamodb::error::ErrorMetadata::builder()
                            .message("stream read unavailable")
                            .build(),
                    )
                })),
                ReadInterruption::Replace(_, replacement) => {
                    let item = self.item.clone();
                    rules.push(tracking.then_output(move || {
                        let replacement_item = stream_to_item(&replacement);
                        *item.lock().unwrap() = replacement_item.clone();
                        GetItemOutput::builder()
                            .set_item(Some(replacement_item))
                            .build()
                    }));
                }
            }
        }
        let expected_key = stream.clone();
        let item = self.item.clone();
        rules.push(
            mock!(aws_sdk_dynamodb::Client::get_item)
                .match_requests(move |req| Self::key_matches(req, &expected_key))
                .then_output(move || {
                    GetItemOutput::builder()
                        .set_item(Some(item.lock().unwrap().clone()))
                        .build()
                }),
        );
        let expected_key = stream.clone();
        let item = self.item.clone();
        let updates = self.updates.clone();
        rules.push(
            mock!(aws_sdk_dynamodb::Client::update_item)
                .match_requests(move |req| {
                    if !Self::update_key_matches(req, &expected_key) {
                        return false;
                    }
                    let values = req.expression_attribute_values().unwrap();
                    let expected_version = values[":version"].as_s().unwrap();
                    let environment = req.expression_attribute_names().unwrap()["#env"].clone();
                    let enabled = values[":enabled"].as_bool().unwrap();
                    let now = values[":now"].clone();
                    let mut stored = item.lock().unwrap();
                    assert_eq!(
                        stored["updatedAt"].as_s().unwrap(),
                        expected_version,
                        "the conditional write must fence the exact stored timestamp"
                    );
                    let AttributeValue::M(environments) = stored.get_mut("environments").unwrap()
                    else {
                        panic!("environments is not a DynamoDB map")
                    };
                    let AttributeValue::M(environment) =
                        environments.get_mut(&environment).unwrap()
                    else {
                        panic!("environment is not a DynamoDB map")
                    };
                    environment.insert("enabled".to_string(), AttributeValue::Bool(*enabled));
                    stored.insert("updatedAt".to_string(), now);
                    true
                })
                .then_output(move || {
                    updates.fetch_add(1, Ordering::SeqCst);
                    UpdateItemOutput::builder().build()
                }),
        );
        rules
    }

    fn enabled(&self, environment: &str) -> bool {
        let item = self.item.lock().unwrap();
        let environments = item["environments"].as_m().unwrap();
        let environment = environments[environment].as_m().unwrap();
        *environment["enabled"].as_bool().unwrap()
    }

    fn update_count(&self) -> usize {
        self.updates.load(Ordering::SeqCst)
    }
}

#[derive(Default)]
struct EventCounters {
    enables: Arc<AtomicUsize>,
    disables: Arc<AtomicUsize>,
}

impl EventCounters {
    fn rules(&self) -> Vec<Rule> {
        let enables = self.enables.clone();
        let disables = self.disables.clone();
        vec![
            mock!(aws_sdk_eventbridge::Client::enable_rule).then_output(move || {
                enables.fetch_add(1, Ordering::SeqCst);
                EnableRuleOutput::builder().build()
            }),
            mock!(aws_sdk_eventbridge::Client::disable_rule).then_output(move || {
                disables.fetch_add(1, Ordering::SeqCst);
                DisableRuleOutput::builder().build()
            }),
        ]
    }

    fn enables(&self) -> usize {
        self.enables.load(Ordering::SeqCst)
    }

    fn disables(&self) -> usize {
        self.disables.load(Ordering::SeqCst)
    }
}

struct Harness {
    streams: Vec<StoredStream>,
    coverage: CoverageSequence,
    events: EventCounters,
    ddb_rules: Vec<Rule>,
    eb_rules: Vec<Rule>,
}

impl Harness {
    fn new(streams: Vec<EventStream>, replies: Vec<CoverageReply>) -> Self {
        let stored: Vec<_> = streams
            .iter()
            .map(|stream| StoredStream::new(stream, None))
            .collect();
        Self::from_stored(streams, stored, replies)
    }

    fn from_stored(
        streams: Vec<EventStream>,
        stored: Vec<StoredStream>,
        replies: Vec<CoverageReply>,
    ) -> Self {
        let items: Vec<_> = streams.iter().map(stream_to_item).collect();
        let query = mock!(aws_sdk_dynamodb::Client::query)
            .match_requests(|req| {
                req.expression_attribute_values()
                    .and_then(|values| values.get(":producer"))
                    .and_then(|value| value.as_s().ok())
                    .is_some_and(|value| value == "orders")
            })
            .then_output(move || {
                QueryOutput::builder()
                    .set_items(Some(items.clone()))
                    .build()
            });
        let coverage = CoverageSequence::new();
        let events = EventCounters::default();
        let mut ddb_rules = vec![query];
        for (stream, stored) in streams.iter().zip(&stored) {
            ddb_rules.extend(stored.rules(stream));
        }
        ddb_rules.extend(coverage.rules(replies));
        Self {
            streams: stored,
            coverage,
            eb_rules: events.rules(),
            events,
            ddb_rules,
        }
    }

    fn fail_disable(&mut self, rule_name: &'static str) {
        self.eb_rules.insert(
            0,
            mock!(aws_sdk_eventbridge::Client::disable_rule)
                .match_requests(move |req| req.name() == Some(rule_name))
                .then_error(|| {
                    aws_sdk_eventbridge::operation::disable_rule::DisableRuleError::generic(
                        aws_sdk_eventbridge::error::ErrorMetadata::builder()
                            .message("disable unavailable")
                            .build(),
                    )
                }),
        );
    }

    fn clients(&self) -> Clients {
        Clients {
            ddb: mock_client!(aws_sdk_dynamodb, RuleMode::MatchAny, &self.ddb_rules),
            eb: mock_client!(aws_sdk_eventbridge, RuleMode::MatchAny, &self.eb_rules),
        }
    }

    async fn run(&self) -> Value {
        set_env();
        handle(
            &self.clients(),
            LambdaEvent::new(
                json!({ "Records": [sqs_record("m-1", message("orders"))] }),
                lambda_context(Duration::from_secs(120)),
            ),
        )
        .await
        .unwrap()
    }
}

fn lambda_context(remaining: Duration) -> LambdaContext {
    let mut context = LambdaContext::default();
    context.deadline = (SystemTime::now() + remaining)
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    context
}

fn producer_stream(producer: &str) -> EventStream {
    let mut stream = active_stream(&[("prod", true)]);
    stream.producer_domain = producer.to_string();
    stream.source = format!("acme-{producer}");
    stream.schema_name = format!("acme-{producer}@OrderNotification");
    stream
}

async fn start_eventbridge_server() -> (String, Arc<Notify>, Arc<Semaphore>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let orders_started = Arc::new(Notify::new());
    let release_orders = Arc::new(Semaphore::new(0));
    let server_orders_started = orders_started.clone();
    let server_release_orders = release_orders.clone();
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let orders_started = server_orders_started.clone();
            let release_orders = server_release_orders.clone();
            tokio::spawn(async move {
                serve_eventbridge_request(socket, orders_started, release_orders).await;
            });
        }
    });
    (format!("http://{address}"), orders_started, release_orders)
}

async fn serve_eventbridge_request(
    mut socket: TcpStream,
    orders_started: Arc<Notify>,
    release_orders: Arc<Semaphore>,
) {
    let request = read_json_request(&mut socket).await;
    if request["EventBusName"] == "acme-prod-orders-event-bus" {
        orders_started.notify_one();
        release_orders.acquire().await.unwrap().forget();
    }
    let response = b"HTTP/1.1 200 OK\r\ncontent-type: application/x-amz-json-1.1\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}";
    socket.write_all(response).await.unwrap();
}

async fn read_json_request(socket: &mut TcpStream) -> Value {
    let mut bytes = Vec::new();
    let header_end = loop {
        let mut chunk = [0; 1024];
        let read = socket.read(&mut chunk).await.unwrap();
        assert!(read > 0, "connection closed before HTTP headers arrived");
        bytes.extend_from_slice(&chunk[..read]);
        if let Some(position) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
    };
    let headers = std::str::from_utf8(&bytes[..header_end]).unwrap();
    let content_length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().unwrap())
        })
        .unwrap();
    while bytes.len() < header_end + content_length {
        let mut chunk = [0; 1024];
        let read = socket.read(&mut chunk).await.unwrap();
        assert!(read > 0, "connection closed before HTTP body arrived");
        bytes.extend_from_slice(&chunk[..read]);
    }
    serde_json::from_slice(&bytes[header_end..header_end + content_length]).unwrap()
}
fn failed(result: &Value) -> bool {
    result["batchItemFailures"] == json!([{ "itemIdentifier": "m-1" }])
}

#[tokio::test]
async fn uncovered_environments_commit_disabled_intent_and_disable() {
    let harness = Harness::new(
        vec![active_stream(&[("dev", true), ("prod", true)])],
        vec![CoverageReply::Uncovered],
    );

    let result = harness.run().await;

    assert_eq!(result["batchItemFailures"], json!([]));
    assert_eq!(harness.events.disables(), 2);
    assert_eq!(harness.events.enables(), 0);
    assert_eq!(harness.streams[0].update_count(), 2);
    assert!(!harness.streams[0].enabled("dev"));
    assert!(!harness.streams[0].enabled("prod"));
}

#[tokio::test]
async fn redrive_disables_an_environment_whose_disabled_intent_already_committed() {
    let harness = Harness::new(
        vec![active_stream(&[("prod", false)])],
        vec![CoverageReply::Uncovered],
    );

    let result = harness.run().await;

    assert_eq!(result["batchItemFailures"], json!([]));
    assert_eq!(harness.events.disables(), 1);
    assert_eq!(harness.streams[0].update_count(), 0);
    assert!(!harness.streams[0].enabled("prod"));
}

#[tokio::test]
async fn covered_active_environment_with_stored_enabled_is_reenabled() {
    let harness = Harness::new(
        vec![active_stream(&[("prod", true)])],
        vec![CoverageReply::Covered],
    );

    let result = harness.run().await;

    assert_eq!(result["batchItemFailures"], json!([]));
    assert_eq!(harness.events.enables(), 1);
    assert_eq!(harness.events.disables(), 0);
    assert_eq!(harness.streams[0].update_count(), 0);
}

#[tokio::test]
async fn returning_coverage_never_reenables_stored_disabled_intent() {
    let harness = Harness::new(
        vec![active_stream(&[("prod", false)])],
        vec![CoverageReply::Covered],
    );

    let result = harness.run().await;

    assert_eq!(result["batchItemFailures"], json!([]));
    assert_eq!(harness.events.enables(), 0);
    assert_eq!(harness.events.disables(), 1);
    assert!(!harness.streams[0].enabled("prod"));
}

#[tokio::test]
async fn failed_environment_is_only_disabled_even_when_covered() {
    let harness = Harness::new(
        vec![stream(
            StreamStatus::Active,
            &[("prod", StreamStatus::Failed, true)],
        )],
        vec![CoverageReply::Covered],
    );

    let result = harness.run().await;

    assert_eq!(result["batchItemFailures"], json!([]));
    assert_eq!(harness.events.enables(), 0);
    assert_eq!(harness.events.disables(), 1);
}

#[tokio::test]
async fn uncovered_rules_on_failed_and_pending_streams_are_disabled() {
    for status in [StreamStatus::Failed, StreamStatus::Pending] {
        let harness = Harness::new(
            vec![stream(status, &[("prod", StreamStatus::Active, true)])],
            vec![CoverageReply::Uncovered],
        );

        let result = harness.run().await;

        assert_eq!(result["batchItemFailures"], json!([]));
        assert_eq!(harness.events.disables(), 1);
        assert_eq!(harness.streams[0].update_count(), 1);
        assert!(!harness.streams[0].enabled("prod"));
    }
}

#[tokio::test]
async fn non_active_streams_are_never_enabled() {
    for status in [StreamStatus::Failed, StreamStatus::Pending] {
        let target = stream(status, &[("prod", StreamStatus::Active, true)]);
        let harness = Harness::new(vec![target], vec![CoverageReply::Covered]);

        let result = harness.run().await;

        assert_eq!(result["batchItemFailures"], json!([]));
        assert_eq!(harness.events.enables(), 0);
        assert_eq!(harness.events.disables(), 1);
    }
}

#[tokio::test]
async fn removed_streams_are_not_reconciled() {
    let target = stream(
        StreamStatus::Removed,
        &[("prod", StreamStatus::Active, true)],
    );
    let harness = Harness::new(vec![target], vec![CoverageReply::Uncovered]);

    let result = harness.run().await;

    assert_eq!(result["batchItemFailures"], json!([]));
    assert_eq!(harness.coverage.calls(), 0);
    assert_eq!(harness.events.disables(), 0);
    assert_eq!(harness.events.enables(), 0);
}

#[tokio::test]
async fn entitlement_read_failure_disables_without_commit_and_fails_record() {
    let harness = Harness::new(
        vec![active_stream(&[("prod", true)])],
        vec![CoverageReply::Error],
    );

    let result = harness.run().await;

    assert!(failed(&result));
    assert_eq!(harness.events.disables(), 1);
    assert_eq!(harness.streams[0].update_count(), 0);
    assert!(harness.streams[0].enabled("prod"));
}

#[tokio::test]
async fn fail_closed_disable_is_skipped_with_less_than_four_seconds_remaining() {
    let target = active_stream(&[("prod", true)]);
    let stored = StoredStream::new(&target, None);
    let harness = Harness::from_stored(
        vec![target.clone()],
        vec![stored],
        vec![CoverageReply::Error],
    );
    let clients = harness.clients();
    let ctx = RevocationContext {
        ddb: &clients.ddb,
        eb: &clients.eb,
        streams_table: "streams",
        entitlements_table: "entitlements",
        organization: "acme",
    };
    let message: RevocationMessage = serde_json::from_value(message("orders")).unwrap();
    let remaining = || Duration::from_secs(3);

    let result = process_revocation(&ctx, &message, "m-1", &remaining).await;

    assert!(result.is_err());
    assert_eq!(harness.events.disables(), 0);
    assert_eq!(harness.streams[0].update_count(), 0);
}

#[tokio::test]
async fn initial_stream_read_failure_is_retryable_without_rule_calls() {
    let target = active_stream(&[("prod", true)]);
    let stored = StoredStream::new(&target, Some(ReadInterruption::Error(1)));
    let harness = Harness::from_stored(vec![target], vec![stored], vec![CoverageReply::Uncovered]);

    let result = harness.run().await;

    assert!(failed(&result));
    assert_eq!(harness.events.disables(), 0);
    assert_eq!(harness.events.enables(), 0);
    assert_eq!(harness.streams[0].update_count(), 0);
}

#[tokio::test]
async fn stream_read_failure_after_disable_fails_the_record() {
    let target = active_stream(&[("prod", true)]);
    let stored = StoredStream::new(&target, Some(ReadInterruption::Error(2)));
    let harness = Harness::from_stored(vec![target], vec![stored], vec![CoverageReply::Uncovered]);

    let result = harness.run().await;

    assert!(failed(&result));
    assert_eq!(harness.events.disables(), 1);
    assert_eq!(harness.streams[0].update_count(), 1);
}

#[tokio::test]
async fn read_failure_after_enable_disables_and_other_candidates_finish() {
    let target = active_stream(&[("a", true), ("b", true)]);
    let stored = StoredStream::new(&target, Some(ReadInterruption::Error(2)));
    let harness = Harness::from_stored(vec![target], vec![stored], vec![CoverageReply::Covered]);

    let result = harness.run().await;

    assert!(failed(&result));
    assert_eq!(
        harness.events.enables(),
        2,
        "the second candidate still enables"
    );
    assert_eq!(
        harness.events.disables(),
        1,
        "the first candidate fails closed"
    );
}

#[tokio::test]
async fn one_candidates_disable_failure_does_not_stop_the_other() {
    let harness = Harness::new(
        vec![active_stream(&[("a", true), ("b", true)])],
        vec![CoverageReply::Uncovered],
    );
    let mut harness = harness;
    harness.fail_disable("checkout-a-OrderNotification");

    let result = harness.run().await;

    assert!(failed(&result));
    assert_eq!(
        harness.events.disables(),
        1,
        "the other candidate is reconciled"
    );
    assert_eq!(harness.streams[0].update_count(), 2);
    assert!(!harness.streams[0].enabled("a"));
    assert!(!harness.streams[0].enabled("b"));
}

#[tokio::test]
async fn post_call_disagreement_converges_to_newer_stored_state() {
    let target = active_stream(&[("prod", true)]);
    let newer = active_stream(&[("prod", true)]);
    let stored = StoredStream::new(&target, Some(ReadInterruption::Replace(2, Box::new(newer))));
    let harness = Harness::from_stored(
        vec![target],
        vec![stored],
        vec![CoverageReply::Uncovered, CoverageReply::Covered],
    );

    let result = harness.run().await;

    assert_eq!(result["batchItemFailures"], json!([]));
    assert_eq!(harness.events.disables(), 1);
    assert_eq!(harness.events.enables(), 1);
    assert!(harness.streams[0].enabled("prod"));
}

#[tokio::test]
async fn multiple_candidate_environments_share_one_initial_coverage_read() {
    let harness = Harness::new(
        vec![active_stream(&[("a", true), ("b", true)])],
        vec![CoverageReply::Uncovered],
    );

    let result = harness.run().await;

    assert_eq!(result["batchItemFailures"], json!([]));
    assert_eq!(
        harness.coverage.calls(),
        3,
        "one initial read plus one fresh post-call read per environment"
    );
}

#[tokio::test]
async fn store_failure_reports_the_message_for_redrive() {
    set_env();
    let failing_query = mock!(aws_sdk_dynamodb::Client::query).then_error(|| {
        aws_sdk_dynamodb::operation::query::QueryError::generic(
            aws_sdk_dynamodb::error::ErrorMetadata::builder()
                .message("simulated outage")
                .build(),
        )
    });
    let clients = Clients {
        ddb: mock_client!(aws_sdk_dynamodb, RuleMode::MatchAny, &[&failing_query]),
        eb: mock_client!(aws_sdk_eventbridge, &[]),
    };

    let result = handle(
        &clients,
        LambdaEvent::new(
            json!({ "Records": [sqs_record("m-1", message("orders"))] }),
            lambda_context(Duration::from_secs(120)),
        ),
    )
    .await
    .unwrap();

    assert!(failed(&result));
}

#[test]
fn revocation_message_deserializes() {
    let parsed: RevocationMessage = serde_json::from_value(message("orders")).unwrap();
    assert_eq!(parsed.consumer_domain, "checkout");
    assert_eq!(parsed.scope_pattern, "OrderNotification");
}
#[tokio::test]
async fn domain_wide_revocation_queries_the_whole_producer_partition() {
    set_env();
    let query = mock!(aws_sdk_dynamodb::Client::query)
        .match_requests(|req| req.key_condition_expression() == Some("#pk = :producer"))
        .then_output(|| QueryOutput::builder().build());
    let clients = Clients {
        ddb: mock_client!(aws_sdk_dynamodb, RuleMode::MatchAny, &[&query]),
        eb: mock_client!(aws_sdk_eventbridge, &[]),
    };
    let mut body = message("orders");
    body["scopePattern"] = json!("*");

    let result = handle(
        &clients,
        LambdaEvent::new(
            json!({ "Records": [sqs_record("m-1", body)] }),
            lambda_context(Duration::from_secs(120)),
        ),
    )
    .await
    .unwrap();

    assert_eq!(result["batchItemFailures"], json!([]));
    assert_eq!(query.num_calls(), 1);
}

#[tokio::test]
async fn prefix_revocation_narrows_candidates_by_schema_prefix() {
    set_env();
    let query = mock!(aws_sdk_dynamodb::Client::query)
        .match_requests(|req| {
            req.expression_attribute_values()
                .and_then(|values| values.get(":prefix"))
                .and_then(|value| value.as_s().ok())
                .is_some_and(|value| value == "acme-orders@Order")
        })
        .then_output(|| QueryOutput::builder().build());
    let clients = Clients {
        ddb: mock_client!(aws_sdk_dynamodb, RuleMode::MatchAny, &[&query]),
        eb: mock_client!(aws_sdk_eventbridge, &[]),
    };
    let mut body = message("orders");
    body["scopePattern"] = json!("Order*");

    let result = handle(
        &clients,
        LambdaEvent::new(
            json!({ "Records": [sqs_record("m-1", body)] }),
            lambda_context(Duration::from_secs(120)),
        ),
    )
    .await
    .unwrap();

    assert_eq!(result["batchItemFailures"], json!([]));
    assert_eq!(query.num_calls(), 1);
}

#[test]
fn target_filter_accepts_every_non_removed_cross_domain_stream() {
    let message: RevocationMessage = serde_json::from_value(message("orders")).unwrap();
    for status in [
        StreamStatus::Active,
        StreamStatus::Pending,
        StreamStatus::Failed,
    ] {
        assert!(is_revocation_target(&stream(status, &[]), &message));
    }
    assert!(!is_revocation_target(
        &stream(StreamStatus::Removed, &[]),
        &message
    ));
    let mut other_consumer = stream(StreamStatus::Active, &[]);
    other_consumer.consumer_domain = "billing".to_string();
    assert!(!is_revocation_target(&other_consumer, &message));
    let mut self_subscription = stream(StreamStatus::Active, &[]);
    self_subscription.consumer_domain = "orders".to_string();
    assert!(!is_revocation_target(&self_subscription, &message));
}

fn controlled_records(count: usize) -> Vec<Value> {
    (0..count)
        .map(|index| json!({ "messageId": format!("m-{index}") }))
        .collect()
}

#[derive(Default)]
struct TaskControls {
    active: Arc<AtomicUsize>,
    maximum: Arc<AtomicUsize>,
    started: Arc<AtomicUsize>,
    completed: Arc<AtomicUsize>,
    changed: Arc<Notify>,
}

impl TaskControls {
    fn enter(&self) {
        self.started.fetch_add(1, Ordering::SeqCst);
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.maximum.fetch_max(active, Ordering::SeqCst);
        self.changed.notify_waiters();
    }

    fn leave(&self) {
        self.active.fetch_sub(1, Ordering::SeqCst);
        self.completed.fetch_add(1, Ordering::SeqCst);
        self.changed.notify_waiters();
    }

    async fn wait_for(&self, counter: &AtomicUsize, expected: usize) {
        tokio::time::timeout(Duration::from_secs(1), async {
            while counter.load(Ordering::SeqCst) < expected {
                self.changed.notified().await;
            }
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn more_than_four_records_wait_for_a_slot() {
    let controls = Arc::new(TaskControls::default());
    let gate = Arc::new(Semaphore::new(0));
    let processor_controls = controls.clone();
    let processor_gate = gate.clone();
    let run = tokio::spawn(async move {
        process_batch(
            controlled_records(5),
            InvocationDeadline::after(Duration::from_secs(120)),
            Arc::new(Semaphore::new(4)),
            move |_record, _id, _deadline| {
                let controls = processor_controls.clone();
                let gate = processor_gate.clone();
                async move {
                    controls.enter();
                    gate.acquire().await.unwrap().forget();
                    controls.leave();
                    Ok(())
                }
            },
        )
        .await
    });
    controls.wait_for(&controls.started, 4).await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    assert_eq!(controls.started.load(Ordering::SeqCst), 4);
    assert_eq!(controls.maximum.load(Ordering::SeqCst), 4);
    gate.add_permits(5);
    assert!(run.await.unwrap().is_empty());
}

#[tokio::test]
async fn waiting_record_fails_when_slot_window_expires() {
    let controls = Arc::new(TaskControls::default());
    let gate = Arc::new(Semaphore::new(0));
    let processor_controls = controls.clone();
    let processor_gate = gate.clone();

    let run = tokio::spawn(async move {
        process_batch(
            controlled_records(5),
            InvocationDeadline::after(Duration::from_millis(16_100)),
            Arc::new(Semaphore::new(4)),
            move |_record, id, _deadline| {
                let controls = processor_controls.clone();
                let gate = processor_gate.clone();
                async move {
                    controls.enter();
                    if id != "m-4" {
                        gate.acquire().await.unwrap().forget();
                    }
                    controls.leave();
                    Ok(())
                }
            },
        )
        .await
    });

    controls.wait_for(&controls.started, 4).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    gate.add_permits(4);

    assert_eq!(run.await.unwrap(), vec!["m-4"]);
}
#[tokio::test]
async fn unrelated_producers_progress_while_one_record_is_held() {
    let orders = producer_stream("orders");
    let billing = producer_stream("billing");
    let stored_orders = StoredStream::new(&orders, None);
    let stored_billing = StoredStream::new(&billing, None);
    let orders_items = vec![stream_to_item(&orders)];
    let billing_items = vec![stream_to_item(&billing)];
    let orders_query = mock!(aws_sdk_dynamodb::Client::query)
        .match_requests(|req| {
            req.expression_attribute_values()
                .and_then(|values| values.get(":producer"))
                .and_then(|value| value.as_s().ok())
                .is_some_and(|value| value == "orders")
        })
        .then_output(move || {
            QueryOutput::builder()
                .set_items(Some(orders_items.clone()))
                .build()
        });
    let billing_query = mock!(aws_sdk_dynamodb::Client::query)
        .match_requests(|req| {
            req.expression_attribute_values()
                .and_then(|values| values.get(":producer"))
                .and_then(|value| value.as_s().ok())
                .is_some_and(|value| value == "billing")
        })
        .then_output(move || {
            QueryOutput::builder()
                .set_items(Some(billing_items.clone()))
                .build()
        });
    let coverage = CoverageSequence::new();
    let mut ddb_rules = vec![orders_query, billing_query];
    ddb_rules.extend(stored_orders.rules(&orders));
    ddb_rules.extend(stored_billing.rules(&billing));
    ddb_rules.extend(coverage.rules(vec![CoverageReply::Uncovered]));
    let ddb = mock_client!(aws_sdk_dynamodb, RuleMode::MatchAny, &ddb_rules);
    let (endpoint, orders_started, release_orders) = start_eventbridge_server().await;
    let eventbridge_config = aws_sdk_eventbridge::config::Builder::new()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::new("us-east-1"))
        .credentials_provider(Credentials::new("test", "test", None, None, "test"))
        .endpoint_url(endpoint)
        .retry_config(aws_sdk_eventbridge::config::retry::RetryConfig::disabled())
        .build();
    let worker = WorkerContext {
        clients: Clients {
            ddb,
            eb: aws_sdk_eventbridge::Client::from_conf(eventbridge_config),
        },
        streams_table: "streams".into(),
        entitlements_table: "entitlements".into(),
        organization: "acme".into(),
    };
    let billing_done = Arc::new(Notify::new());
    let done = billing_done.clone();
    let run = tokio::spawn(async move {
        process_batch(
            vec![
                sqs_record("m-orders", message("orders")),
                sqs_record("m-billing", message("billing")),
            ],
            InvocationDeadline::after(Duration::from_secs(120)),
            Arc::new(Semaphore::new(4)),
            move |record, id, deadline| {
                let worker = worker.clone();
                let done = done.clone();
                async move {
                    let result = worker.process(record, &id, deadline).await;
                    if id == "m-billing" {
                        done.notify_one();
                    }
                    result
                }
            },
        )
        .await
    });

    tokio::time::timeout(Duration::from_secs(1), orders_started.notified())
        .await
        .expect("orders DisableRule must reach the EventBridge connector");
    tokio::time::timeout(Duration::from_secs(1), billing_done.notified())
        .await
        .expect("billing revocation must finish while orders is held");
    assert!(!run.is_finished());

    release_orders.add_permits(1);
    assert!(run.await.unwrap().is_empty());
}
#[tokio::test]
async fn task_running_at_the_cutoff_is_aborted_and_reported() {
    let gate = Arc::new(Semaphore::new(0));
    let failures = process_batch(
        controlled_records(1),
        InvocationDeadline::after(Duration::from_millis(16_100)),
        Arc::new(Semaphore::new(4)),
        move |_record, _id, _deadline| {
            let gate = gate.clone();
            async move {
                gate.acquire().await.unwrap().forget();
                Ok(())
            }
        },
    )
    .await;

    assert_eq!(failures, vec!["m-0"]);
}

#[tokio::test]
async fn panicking_task_becomes_its_own_batch_item_failure() {
    let failures = process_batch(
        controlled_records(2),
        InvocationDeadline::after(Duration::from_secs(120)),
        Arc::new(Semaphore::new(4)),
        |_record, id, _deadline| async move {
            if id == "m-0" {
                panic!("injected record panic");
            }
            Ok(())
        },
    )
    .await;

    assert_eq!(failures, vec!["m-0"]);
}

#[tokio::test]
async fn semaphore_acquisition_error_becomes_a_batch_item_failure() {
    let semaphore = Arc::new(Semaphore::new(1));
    semaphore.close();

    let failures = process_batch(
        controlled_records(1),
        InvocationDeadline::after(Duration::from_secs(120)),
        semaphore,
        |_record, _id, _deadline| async move { Ok(()) },
    )
    .await;

    assert_eq!(failures, vec!["m-0"]);
}

#[tokio::test]
async fn record_cannot_start_with_fewer_than_sixteen_seconds_remaining() {
    let called = Arc::new(AtomicUsize::new(0));
    let processor_called = called.clone();
    let failures = process_batch(
        controlled_records(1),
        InvocationDeadline::after(Duration::from_secs(15)),
        Arc::new(Semaphore::new(4)),
        move |_record, _id, _deadline| {
            processor_called.fetch_add(1, Ordering::SeqCst);
            async move { Ok(()) }
        },
    )
    .await;

    assert_eq!(failures, vec!["m-0"]);
    assert_eq!(called.load(Ordering::SeqCst), 0);
}
