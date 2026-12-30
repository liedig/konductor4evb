# Spec Delta

## ADDED Requirements

### Requirement: Dedicated publish throttle and aggregate capacity

Every OAuth and IAM environment stage SHALL give POST /publish a method-level throttle defaulting to 1,000 requests per second and burst 500. The default three environments SHALL therefore aggregate to 6,000 requests per second across six stages. Every other route SHALL keep its existing stage throttle.

#### Scenario: Default publish throttle

- **WHEN** the platform is deployed without publish throttle settings
- **THEN** every publish stage on both surfaces SHALL allow 1,000 requests per second with burst 500
- **AND THEN** their configured aggregate SHALL be 6,000 requests per second

#### Scenario: Throttled publish is not accepted

- **WHEN** a publish request exceeds the publish throttle
- **THEN** the API SHALL return 429 Too Many Requests
- **AND THEN** no SQS message SHALL be queued

### Requirement: Critical control-plane Lambda isolation

Every non-publish control-plane API Lambda and the management OAuth authorizer SHALL reserve the configured control-plane concurrency, defaulting to 10. POST /publish SHALL use a separate uncapped OAuth authorizer. Domain disable SHALL retain capacity through its management authorizer and domain-state handler. Publish admission SHALL remain uncapped by default. Regional quota planning SHALL retain at least 100 unreserved executions after all reservations.

#### Scenario: Operator disables a domain during publish saturation

- **WHEN** publish admission and publish authentication consume available unreserved concurrency, including repeated JWKS misses
- **THEN** the management OAuth authorizer and domain-state handler SHALL each retain 10 reserved executions by default
- **AND THEN** every other non-publish API handler SHALL have the same configured reservation
- **AND THEN** publish authentication SHALL use a separate uncapped authorizer rather than the management authorizer's reservation

### Requirement: Entitlement enforcement Lambda isolation

The entitlement stream consumer and coverage sweep SHALL each reserve one concurrent execution. The revocation worker SHALL reserve two concurrent executions, and its revocation queue event-source mapping SHALL set `MaximumConcurrency` to two. Default reservations SHALL total 204, requiring a Regional quota of at least 304 to retain 100 unreserved executions. Two concurrent revocation batches SHALL improve independent-producer progress without guaranteeing strict per-producer fairness.

#### Scenario: Entitlement enforcement continues during publish saturation

- **WHEN** publish admission and publish authentication consume available unreserved concurrency
- **THEN** the entitlement stream consumer and coverage sweep SHALL each retain one reserved execution
- **AND THEN** the revocation worker SHALL retain two reserved executions with a matching SQS mapping maximum
- **AND THEN** the default reservation budget SHALL be 204 with a minimum Regional quota of 304

#### Scenario: Independent producer revocation progresses concurrently

- **WHEN** one producer-scoped revocation batch remains in flight and another producer's batch is queued
- **THEN** the configured worker and mapping concurrency SHALL allow the second batch to start before the first completes
- **AND THEN** this capacity SHALL NOT be represented as strict per-producer fairness

### Requirement: Admission concurrency is uncapped by default

Publish admission SHALL NOT reserve or cap Lambda concurrency unless the operator configures an admission concurrency cap. A configured cap SHALL apply as the admission function's reserved concurrency. A request rejected by Lambda throttling SHALL NOT be queued, and the publisher SHALL own the event.

#### Scenario: Default deployment does not cap admission

- **WHEN** the platform is deployed without an admission concurrency cap
- **THEN** publish admission SHALL scale with the account's available Lambda concurrency

#### Scenario: Operator-configured cap

- **WHEN** the operator configures an admission concurrency cap of N
- **THEN** publish admission SHALL run at most N concurrent invocations
- **AND THEN** requests beyond the cap SHALL fail without being queued

### Requirement: Bounded delivery concurrency

The publish delivery consumer SHALL process the publish queue with at most the operator-configured number of concurrent invocations, defaulting to 50, and SHALL reserve the same number of executions. The reserved concurrency SHALL be greater than or equal to the total SQS maximum concurrency for the function. When delivery is saturated or admission consumes the unreserved pool, admitted events SHALL wait in the queue rather than fail without executing delivery.

#### Scenario: Saturated delivery builds a backlog, not failures

- **WHEN** admitted events arrive faster than the maximum delivery concurrency can deliver them
- **THEN** delivery SHALL NOT exceed the configured concurrency
- **AND THEN** the undelivered events SHALL remain queued and SHALL be delivered as capacity frees

#### Scenario: Default delivery concurrency

- **WHEN** the platform is deployed without a delivery concurrency setting
- **THEN** the publish delivery consumer SHALL run at most 50 concurrent invocations
- **AND THEN** delivery SHALL reserve 50 executions so admission cannot consume its invocation capacity

### Requirement: Batched delivery to domain buses

Delivery SHALL send admitted events bound for the same event bus in shared `PutEvents` requests, each within EventBridge's per-request entry-count and size limits, and SHALL send requests for different buses independently. Each entry SHALL equal the entry the event would produce if delivered alone. Only messages whose entries are not accepted SHALL be reported for retry.

#### Scenario: Same-bus batch shares one request

- **WHEN** a delivery batch holds 10 admitted events for the same bus whose entries fit one request
- **THEN** delivery SHALL make one `PutEvents` request with 10 entries
- **AND THEN** each entry SHALL carry its own message's source, detail-type, stamped schema version, idempotency key, `publishedAt`, metadata, and data

#### Scenario: Oversized group is split

- **WHEN** the entries for one bus together exceed the `PutEvents` per-request size limit
- **THEN** delivery SHALL split them across requests so that no request exceeds the entry-count or size limit

#### Scenario: Partial PutEvents failure

- **WHEN** `PutEvents` accepts some entries of a request and rejects others
- **THEN** only the messages of the rejected entries SHALL be reported for retry
- **AND THEN** the messages of the accepted entries SHALL be acknowledged

#### Scenario: Per-message failures stay isolated

- **WHEN** a delivery batch contains a malformed message or a message for a domain that is not `ACTIVE`
- **THEN** that message SHALL be reported for retry without being sent to EventBridge
- **AND THEN** the batch's other messages SHALL be delivered

#### Scenario: A stalled domain lookup does not block another bus

- **WHEN** one bus requires a domain read that stalls while another bus has a fresh confirmation
- **THEN** the healthy bus SHALL dispatch independently within the round budget
- **AND THEN** only the unresolved messages SHALL be reported for retry

### Requirement: Throttled delivery recovery

When EventBridge throttles delivery, the consumer SHALL retry the throttled entries within the same invocation with jittered backoff. A message still throttled SHALL become visible for redelivery after a jittered exponential backoff capped at 60 seconds, not the full visibility timeout. The publish queue's receive budget SHALL tolerate at least 10 minutes of sustained throttling before an event is dead-lettered.

#### Scenario: Transient throttling is absorbed in the invocation

- **WHEN** `PutEvents` throttles some entries and the in-invocation retry accepts them
- **THEN** their messages SHALL be acknowledged and none SHALL be reported for retry

#### Scenario: Persistent throttling shortens redelivery

- **WHEN** entries remain throttled after the in-invocation retries
- **THEN** their messages SHALL be reported for retry
- **AND THEN** each SHALL become visible again after a jittered backoff that grows with its receive count and does not exceed 60 seconds

#### Scenario: An out-of-time invocation keeps its response

- **WHEN** throttled entries remain and the invocation has no time left for the visibility change
- **THEN** their messages SHALL keep the queue's standard visibility timeout
- **AND THEN** the invocation SHALL still return its response, acknowledging every accepted entry and reporting the throttled messages for retry

#### Scenario: A slow send round keeps the invocation's response

- **WHEN** a `PutEvents` round is still running as the invocation nears its deadline
- **THEN** only messages without a completed outcome SHALL be reported for retry
- **AND THEN** the invocation SHALL still return its response, acknowledging every entry accepted in completed chunks from both earlier rounds and the timed-out round

#### Scenario: Sustained throttling does not dead-letter valid events

- **WHEN** EventBridge throttles delivery continuously for 10 minutes
- **THEN** no admitted event SHALL reach the publish DLQ because of throttling alone

#### Scenario: Backoff cannot cross the retry cutoff

- **WHEN** jittered backoff crosses the five-second retry cutoff
- **THEN** delivery SHALL NOT start another `PutEvents` attempt
- **AND THEN** the throttled messages SHALL use the visibility-backoff path while budget remains

#### Scenario: Preparation cannot consume the send reserve

- **WHEN** an in-flight preparation read crosses the preparation time floor
- **THEN** delivery SHALL stop preparing new records
- **AND THEN** already-prepared entries SHALL retain a send round while unprepared records are reported for retry

#### Scenario: Preparation reserves slow zero-window dispatch reads

- **WHEN** a full zero-window batch has successful strongly consistent dispatch reads that take 3.2 seconds
- **THEN** preparation SHALL retain a four-second dispatch allowance in addition to the two-second response reserve
- **AND THEN** already-prepared entries SHALL complete their dispatch checks and reach EventBridge

#### Scenario: Other failures keep standard retry timing

- **WHEN** an entry fails for a reason other than throttling, or a message fails before `PutEvents`
- **THEN** the message SHALL be reported for retry with the queue's standard visibility timeout

### Requirement: Bounded domain liveness caching on the publish path

Admission and delivery SHALL each reuse a confirmation that a domain is `ACTIVE` for no longer than the configured domain liveness window, defaulting to 300 seconds; a window of 0 SHALL disable reuse. `INACTIVE` and missing results SHALL NOT be reused. For a domain disabled at time t0, no liveness check that starts after t0 plus the window SHALL permit an enqueue or send. An enqueue or send permitted by an earlier check MAY complete after that point.

#### Scenario: Cached confirmation avoids a read

- **WHEN** a warm admission or delivery instance confirmed a domain `ACTIVE` within the window
- **THEN** it SHALL check that domain's liveness without reading the domain store

#### Scenario: Disable takes effect within the window

- **WHEN** a platform admin disables a domain at time t0
- **THEN** every publish request whose liveness check starts after t0 plus the window SHALL receive `404 Not Found`
- **AND THEN** every message for that domain whose pre-send liveness check starts after t0 plus the window SHALL be reported for retry without being sent, following the existing retry and DLQ handling

#### Scenario: A lapsed confirmation is re-checked before sending

- **WHEN** a domain's `ACTIVE` confirmation lapses while delivery prepares the rest of the batch or waits out a throttle backoff
- **THEN** delivery SHALL read the domain store again before that send round
- **AND THEN** entries for a domain that is no longer `ACTIVE` SHALL be reported for retry without being sent

#### Scenario: A lapsed confirmation is re-checked before enqueueing

- **WHEN** a domain's `ACTIVE` confirmation lapses while admission resolves metadata and the schema
- **THEN** admission SHALL read the domain store again before enqueueing
- **AND THEN** it SHALL return `404 Not Found` without enqueueing when the domain is no longer `ACTIVE`

#### Scenario: Negative results are never reused

- **WHEN** a publish observed a domain as `INACTIVE` or missing and the domain then becomes `ACTIVE`
- **THEN** the next publish for that domain SHALL read the domain store and SHALL be admitted when otherwise valid

#### Scenario: Zero window reads at commit boundaries

- **WHEN** the domain liveness window is configured as 0 and a domain is disabled after initial preparation
- **THEN** admission SHALL read the domain store again immediately before enqueueing and reject an inactive domain without queueing
- **AND THEN** delivery SHALL read the domain store again immediately before every dispatch and reject an inactive domain without sending

#### Scenario: Cached liveness does not bypass authorization

- **WHEN** a caller without a `publisher` binding publishes to a domain whose `ACTIVE` confirmation is cached
- **THEN** admission SHALL return `403 Forbidden`, exactly as without the cache

#### Scenario: Required read fails

- **WHEN** admission needs a domain read because no confirmation is reusable, and the domain store fails
- **THEN** the API SHALL return `503 Service Unavailable` and SHALL NOT queue the event

#### Scenario: A read slower than the window confirms nothing

- **WHEN** the window is above 0 and a domain read answers `ACTIVE` only after the whole window has passed
- **THEN** admission SHALL return `503 Service Unavailable` without queueing the event, and delivery SHALL report the message for retry without sending it

### Requirement: Publish latency observability

The platform SHALL publish metrics for admission latency, queue wait, and queue-to-EventBridge latency. Delivery logs SHALL include domain and environment for Logs Insights without adding metric dimensions. Alarms SHALL cover DLQ depth, queue age, and retries in two evaluated periods. Missing periods may be skipped, so evaluated periods need not be adjacent. Metrics and logs SHALL NOT carry payload data, principals, or tokens.

#### Scenario: Latency metrics are emitted

- **WHEN** an event is admitted and later accepted by EventBridge
- **THEN** the platform SHALL record its admission latency, its queue wait, and its queue-to-EventBridge latency as metrics

#### Scenario: Latency metrics measure each event's own request

- **WHEN** concurrent `PutEvents` requests deliver a batch and one request completes far later than another
- **THEN** the queue-to-EventBridge latency recorded for an event SHALL be measured by the request that accepted it, not by the slowest request of the batch

#### Scenario: Dead-lettered publish raises an alarm

- **WHEN** a message reaches the publish DLQ
- **THEN** the publish DLQ depth alarm SHALL enter the alarm state

#### Scenario: Aging backlog raises an alarm

- **WHEN** the oldest message in the publish queue exceeds the age threshold
- **THEN** the publish queue age alarm SHALL enter the alarm state

#### Scenario: Sparse delivery retry periods raise an alarm

- **WHEN** delivery reports at least one publish message for retry in the first and third five-minute periods while the second period has no retry data, and the queue age metric cannot see repeatedly received messages on a standard queue
- **THEN** the publish delivery retry alarm SHALL enter the alarm state after evaluating the two periods containing retries
- **AND THEN** the alarm SHALL NOT be described as proof of continuous failure throughout those periods
