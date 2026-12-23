use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use aws_sdk_dynamodb::config::retry::RetryConfig;
use aws_sdk_dynamodb::config::{BehaviorVersion, Credentials, Region};
use aws_sdk_dynamodb::types::AttributeValue;
use aws_smithy_runtime_api::client::http::{
    HttpClient, HttpConnector, HttpConnectorFuture, HttpConnectorSettings, SharedHttpConnector,
};
use aws_smithy_runtime_api::client::orchestrator::{HttpRequest, HttpResponse};
use aws_smithy_runtime_api::client::runtime_components::RuntimeComponents;
use aws_smithy_types::body::SdkBody;
use chrono::Utc;
use serde_json::{json, Value};

use crate::entitlement::{Entitlement, ScopePattern};
use crate::entitlement_store::entitlement_to_item;
use crate::streams::EventStream;
use crate::streams_db::stream_to_item;

#[derive(Clone, Debug, Default)]
pub(crate) struct CallCounter(Arc<AtomicUsize>);

impl CallCounter {
    pub(crate) fn num_calls(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }

    fn increment(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[derive(Debug)]
enum GetResponse {
    Item(Value),
    Missing,
    Error,
}

#[derive(Debug)]
enum QueryResponse {
    Items(Vec<Value>),
    Error,
}

#[derive(Debug, Default)]
struct State {
    item: Value,
    gets: VecDeque<GetResponse>,
    queries: VecDeque<QueryResponse>,
    forced_conflicts: usize,
    updates: Vec<Value>,
}

#[derive(Debug)]
pub(crate) struct DynamoFixture {
    state: Arc<Mutex<State>>,
    get_counter: CallCounter,
    query_counter: CallCounter,
    update_counter: CallCounter,
}

impl DynamoFixture {
    pub(crate) fn new(stream: &EventStream) -> Self {
        Self::from_item(stream_to_item(stream))
    }

    pub(crate) fn from_item(item: HashMap<String, AttributeValue>) -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                item: item_to_json(&item),
                ..State::default()
            })),
            get_counter: CallCounter::default(),
            query_counter: CallCounter::default(),
            update_counter: CallCounter::default(),
        }
    }

    pub(crate) fn client(&self) -> aws_sdk_dynamodb::Client {
        let config = aws_sdk_dynamodb::config::Builder::new()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new("us-east-1"))
            .credentials_provider(Credentials::new("test", "test", None, None, "test"))
            .retry_config(RetryConfig::disabled())
            .http_client(FixtureHttpClient {
                connector: SharedHttpConnector::new(FixtureConnector {
                    state: self.state.clone(),
                    get_counter: self.get_counter.clone(),
                    query_counter: self.query_counter.clone(),
                    update_counter: self.update_counter.clone(),
                }),
            })
            .build();
        aws_sdk_dynamodb::Client::from_conf(config)
    }

    pub(crate) fn get_stream(&mut self, stream: &EventStream) -> CallCounter {
        self.get_item(stream_to_item(stream))
    }

    pub(crate) fn get_item(&mut self, item: HashMap<String, AttributeValue>) -> CallCounter {
        self.state
            .lock()
            .unwrap()
            .gets
            .push_back(GetResponse::Item(item_to_json(&item)));
        self.get_counter.clone()
    }

    pub(crate) fn get_stream_with_command_at(
        &mut self,
        stream: &EventStream,
        command_at: i64,
    ) -> CallCounter {
        let mut item = stream_to_item(stream);
        item.insert(
            "stateCommandAt".to_string(),
            AttributeValue::M(HashMap::from([(
                "dev".to_string(),
                AttributeValue::N(command_at.to_string()),
            )])),
        );
        self.get_item(item)
    }

    pub(crate) fn get_error(&mut self) -> CallCounter {
        self.state
            .lock()
            .unwrap()
            .gets
            .push_back(GetResponse::Error);
        self.get_counter.clone()
    }

    pub(crate) fn get_missing(&mut self) -> CallCounter {
        self.state
            .lock()
            .unwrap()
            .gets
            .push_back(GetResponse::Missing);
        self.get_counter.clone()
    }

    pub(crate) fn coverage(&mut self, covered: bool) -> CallCounter {
        let items = covered.then(|| {
            vec![item_to_json(&entitlement_to_item(&Entitlement {
                entitlement_id: "entitlement-1".to_string(),
                consumer_domain: "checkout".to_string(),
                producer_domain: "orders".to_string(),
                scope: ScopePattern::new("OrderCreated").unwrap(),
                created_at: Utc::now(),
                created_by: "fixture".to_string(),
            }))]
        });
        self.state
            .lock()
            .unwrap()
            .queries
            .push_back(QueryResponse::Items(items.unwrap_or_default()));
        self.query_counter.clone()
    }

    pub(crate) fn coverage_error(&mut self) -> CallCounter {
        self.state
            .lock()
            .unwrap()
            .queries
            .push_back(QueryResponse::Error);
        self.query_counter.clone()
    }

    pub(crate) fn commit(&mut self) -> CallCounter {
        self.update_counter.clone()
    }

    pub(crate) fn conflict(&mut self) -> CallCounter {
        self.state.lock().unwrap().forced_conflicts += 1;
        self.update_counter.clone()
    }

    pub(crate) fn update_body(&self, index: usize) -> Value {
        self.state.lock().unwrap().updates[index].clone()
    }

    pub(crate) fn stored_json(&self) -> Value {
        self.state.lock().unwrap().item.clone()
    }

    pub(crate) fn set_stored_json(&mut self, item: Value) {
        self.state.lock().unwrap().item = item;
    }

    pub(crate) fn stored_fence(&self) -> Option<i64> {
        self.stored_json()["stateCommandAt"]["M"]["dev"]["N"]
            .as_str()
            .and_then(|value| value.parse().ok())
    }
}

#[derive(Debug)]
struct FixtureHttpClient {
    connector: SharedHttpConnector,
}

impl HttpClient for FixtureHttpClient {
    fn http_connector(
        &self,
        _settings: &HttpConnectorSettings,
        _components: &RuntimeComponents,
    ) -> SharedHttpConnector {
        self.connector.clone()
    }
}

#[derive(Debug)]
struct FixtureConnector {
    state: Arc<Mutex<State>>,
    get_counter: CallCounter,
    query_counter: CallCounter,
    update_counter: CallCounter,
}

impl FixtureConnector {
    fn respond(&self, request: HttpRequest) -> HttpResponse {
        let target = request
            .headers()
            .get("x-amz-target")
            .unwrap_or_default()
            .to_string();
        let body: Value =
            serde_json::from_slice(request.body().bytes().unwrap_or_default()).unwrap();
        let mut state = self.state.lock().unwrap();
        match target.as_str() {
            "DynamoDB_20120810.GetItem" => {
                self.get_counter.increment();
                match state.gets.pop_front() {
                    Some(GetResponse::Item(item)) => success(json!({ "Item": item })),
                    Some(GetResponse::Missing) => success(json!({})),
                    Some(GetResponse::Error) => error(500, "InternalServerError"),
                    None => success(json!({ "Item": state.item })),
                }
            }
            "DynamoDB_20120810.Query" => {
                self.query_counter.increment();
                match state.queries.pop_front() {
                    Some(QueryResponse::Items(items)) => {
                        success(json!({ "Items": items, "Count": items.len() }))
                    }
                    Some(QueryResponse::Error) => error(
                        400,
                        "com.amazonaws.dynamodb.v20120810#ResourceNotFoundException",
                    ),
                    None => success(json!({ "Items": [], "Count": 0 })),
                }
            }
            "DynamoDB_20120810.UpdateItem" => {
                self.update_counter.increment();
                state.updates.push(body.clone());
                if state.forced_conflicts > 0 {
                    state.forced_conflicts -= 1;
                    return error(
                        400,
                        "com.amazonaws.dynamodb.v20120810#ConditionalCheckFailedException",
                    );
                }
                if !condition_matches(&state.item, &body) {
                    return error(
                        400,
                        "com.amazonaws.dynamodb.v20120810#ConditionalCheckFailedException",
                    );
                }
                apply_update(&mut state.item, &body);
                success(json!({}))
            }
            other => panic!("unexpected DynamoDB operation {other}: {body}"),
        }
    }
}

impl HttpConnector for FixtureConnector {
    fn call(&self, request: HttpRequest) -> HttpConnectorFuture {
        HttpConnectorFuture::ready(Ok(self.respond(request)))
    }
}

fn success(body: Value) -> HttpResponse {
    HttpResponse::new(200.try_into().unwrap(), SdkBody::from(body.to_string()))
}

fn error(status: u16, kind: &str) -> HttpResponse {
    HttpResponse::new(
        status.try_into().unwrap(),
        SdkBody::from(json!({ "__type": kind, "message": kind }).to_string()),
    )
}

fn condition_matches(item: &Value, request: &Value) -> bool {
    let Some(condition) = request["ConditionExpression"].as_str() else {
        return true;
    };
    let values = &request["ExpressionAttributeValues"];
    if condition.contains("updatedAt = :version") && item["updatedAt"] != values[":version"] {
        return false;
    }
    if condition.contains("attribute_not_exists(stateCommandAt)")
        && item.get("stateCommandAt").is_some()
    {
        return false;
    }
    let environment = request["ExpressionAttributeNames"]["#env"]
        .as_str()
        .unwrap_or("dev");
    let fence = &item["stateCommandAt"]["M"][environment];
    let absent = fence.is_null();
    if condition.contains("attribute_not_exists(stateCommandAt.#env)")
        || condition.contains("stateCommandAt.#env < :time")
    {
        let older = match (fence["N"].as_str(), values[":time"]["N"].as_str()) {
            (Some(stored), Some(command)) => {
                stored.parse::<i64>().unwrap() < command.parse::<i64>().unwrap()
            }
            _ => false,
        };
        let nested_allowed =
            !condition.contains("attribute_not_exists(stateCommandAt.#env)") || absent;
        let older_allowed = !condition.contains("stateCommandAt.#env < :time") || older;
        if condition.contains(" OR ") {
            return absent || older;
        }
        return nested_allowed && older_allowed;
    }
    true
}

fn apply_update(item: &mut Value, request: &Value) {
    let expression = request["UpdateExpression"].as_str().unwrap();
    let environment = request["ExpressionAttributeNames"]["#env"]
        .as_str()
        .unwrap()
        .to_string();
    let values = &request["ExpressionAttributeValues"];
    item["environments"][&environment]["enabled"] = values[":enabled"].clone();
    item["updatedAt"] = values[":now"].clone();
    if expression.contains("stateCommandAt.#env = :time") {
        if item.get("stateCommandAt").is_none() {
            item["stateCommandAt"] = json!({ "M": {} });
        }
        item["stateCommandAt"]["M"][&environment] = values[":time"].clone();
    }
    if expression.contains("stateCommandAt = :map") {
        item["stateCommandAt"] = values[":map"].clone();
    }
}

fn item_to_json(item: &HashMap<String, AttributeValue>) -> Value {
    Value::Object(
        item.iter()
            .map(|(key, value)| (key.clone(), attribute_to_json(value)))
            .collect(),
    )
}

fn attribute_to_json(value: &AttributeValue) -> Value {
    match value {
        AttributeValue::S(value) => json!({ "S": value }),
        AttributeValue::N(value) => json!({ "N": value }),
        AttributeValue::Bool(value) => json!({ "BOOL": value }),
        AttributeValue::M(values) => Value::Object(
            [(
                "M".to_string(),
                Value::Object(
                    values
                        .iter()
                        .map(|(key, value)| (key.clone(), attribute_to_json(value)))
                        .collect(),
                ),
            )]
            .into_iter()
            .collect(),
        ),
        other => panic!("unsupported fixture attribute: {other:?}"),
    }
}
