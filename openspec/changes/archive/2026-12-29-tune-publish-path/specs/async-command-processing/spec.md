# Spec Delta

## ADDED Requirements

### Requirement: Subscription state command acceptance-time fence

API Gateway SHALL attach `RequestTimeEpoch` from `$context.requestTimeEpoch` to every enqueued `POST /subscriptions/state` command on both API surfaces. The handler SHALL conditionally commit each environment's desired state and acceptance time together. An older command, or an equal-time command with a different value, SHALL be superseded without a commit; an equal-time redelivery with the same value SHALL reapply its rule call.

#### Scenario: Older command is superseded

- **WHEN** a state command for an environment is processed whose acceptance time is older than the time recorded for that environment
- **THEN** the handler SHALL commit nothing for that environment
- **AND THEN** the command SHALL be reported as superseded

#### Scenario: Equal-time command with a different value is superseded

- **WHEN** a state command's acceptance time equals the recorded time but its requested value differs
- **THEN** the handler SHALL commit nothing for that environment
- **AND THEN** the command SHALL be reported as superseded

#### Scenario: Redelivered command reapplies its rule call

- **WHEN** a state command is redelivered whose acceptance time and requested value equal the recorded ones
- **THEN** the handler SHALL treat the environment as already desired
- **AND THEN** it SHALL reapply the corresponding EventBridge rule call

#### Scenario: Legacy message without an acceptance time

- **WHEN** a queued state command carries no `RequestTimeEpoch` attribute
- **THEN** it SHALL be superseded for every environment that has a recorded acceptance time
- **AND THEN** for every other environment it SHALL commit its value without recording a time

#### Scenario: Already-stored value still records the time

- **WHEN** a state command requests the value already stored for an environment
- **THEN** the handler SHALL still record the command's acceptance time for that environment

### Requirement: Subscription command timestamps are validated

The subscription command handler SHALL validate the command timestamps before any write. If `RequestTimeEpoch` is malformed, `SentTimestamp` is missing or malformed, or `RequestTimeEpoch` is later than `SentTimestamp` plus 5 seconds, the handler SHALL emit `UpdateSubscriptionFailed` with reason `invalid command time`, SHALL write nothing, and SHALL acknowledge the message.

#### Scenario: Malformed acceptance time

- **WHEN** a state command carries a `RequestTimeEpoch` that is not an epoch-millisecond value
- **THEN** the handler SHALL emit `UpdateSubscriptionFailed` with reason `invalid command time`
- **AND THEN** it SHALL make no write to the event-stream item
- **AND THEN** it SHALL acknowledge the message

#### Scenario: Acceptance time beyond the delivery bound

- **WHEN** a state command's `RequestTimeEpoch` is more than 5 seconds later than its `SentTimestamp`
- **THEN** the handler SHALL emit `UpdateSubscriptionFailed` with reason `invalid command time` and acknowledge the message

### Requirement: Subscription command outcome events for state updates

For `POST /subscriptions/state`, `UpdateSubscriptionSucceeded` SHALL report effective state, which can differ from the request. A partly applied command SHALL list only converged environments and omit and log superseded ones. A fully superseded command SHALL emit `UpdateSubscriptionFailed` with reason `superseded by a newer state change`. A rematerialized environment SHALL use the existing `materialization` payload key.

#### Scenario: Effective state can differ from the request

- **WHEN** a revocation or a newer command wins while a state command is being applied
- **THEN** `UpdateSubscriptionSucceeded` SHALL report the environment's effective state, not the requested value

#### Scenario: Partly superseded command reports converged environments only

- **WHEN** some environments of a state command are superseded and at least one other environment converges
- **THEN** the handler SHALL emit `UpdateSubscriptionSucceeded` listing only the converged environments

#### Scenario: Fully superseded command fails

- **WHEN** every requested environment of a state command is superseded
- **THEN** the handler SHALL emit `UpdateSubscriptionFailed` with reason `superseded by a newer state change` and acknowledge the message

#### Scenario: Superseded enable without coverage is not entitled

- **WHEN** every requested environment is superseded for an enable command and coverage is absent
- **THEN** the handler SHALL emit `UpdateSubscriptionFailed` with the existing not-entitled reason

#### Scenario: Enable without coverage is not entitled

- **WHEN** an enable command has no covering entitlement
- **THEN** the handler SHALL emit `UpdateSubscriptionFailed` with the existing not-entitled reason

#### Scenario: Redeliveries can produce multiple outcome events

- **WHEN** separate receives of a command produce outcome events
- **THEN** each event SHALL describe only the receive that produced it, and a redelivered older command MAY emit its outcome after a newer command's
- **AND THEN** consumers SHALL read the subscription for its current state rather than infer it from event order

#### Scenario: Retries exhausted on the final receive

- **WHEN** a state command fails retryably and its `ApproximateReceiveCount` has reached the queue's maximum receive count
- **THEN** the handler SHALL attempt to emit `UpdateSubscriptionFailed` with reason `retries exhausted`
- **AND THEN** because the count is approximate, that event MAY be missing or MAY precede a later attempt that succeeds
- **AND THEN** desired state MAY already be committed for some environments, which the sweep or a resent command converges

### Requirement: Superseded and not-entitled state commands still converge existing rules

A superseded or not-entitled state command SHALL still converge every requested environment that has a rule to its stored effective state on every delivery, applying stored state only and committing nothing. For an environment without a rule, such a command SHALL make no rule call.

#### Scenario: Superseded command repairs a late rule state

- **WHEN** a redelivered state command is superseded for an environment whose EventBridge rule state differs from its stored effective state
- **THEN** the handler SHALL apply the stored effective state to the rule
- **AND THEN** it SHALL commit nothing

#### Scenario: Not-entitled command narrows delivery

- **WHEN** an enable command is not entitled for an environment whose rule is enabled
- **THEN** the handler SHALL disable the rule, which the absent coverage caps to disabled, and commit nothing

### Requirement: Subscription command store read failures are retryable

When an authorization store read or a coverage read fails during a state command before any rule call, the handler SHALL treat the command as retryable through the queue's redrive policy and SHALL NOT report it as unauthorized. When the approximate receive count reaches the queue's maximum, the handler SHALL attempt to emit `UpdateSubscriptionFailed` with reason `retries exhausted`.

#### Scenario: Authorization store error is not unauthorized

- **WHEN** the entitlement or binding store read fails while the handler authorizes a state command
- **THEN** the command SHALL be returned for retry
- **AND THEN** no `UpdateSubscriptionFailed` event with an unauthorized reason SHALL be emitted

#### Scenario: Coverage read error retries without a rule call

- **WHEN** the coverage read fails before the handler has made any rule call
- **THEN** the command SHALL be returned for retry with no rule call made

### Requirement: Subscription command queue admission policy

`SubscriptionsQueue` and its DLQ SHALL deny `sqs:SendMessage` except to the API Gateway SQS role, matched by role and assumed-role ARNs. That role's trust SHALL allow only API Gateway, with no `aws:SourceAccount` or `aws:SourceArn` condition. The queue SHALL use a 180-second visibility timeout and keep three receives before dead-lettering. Replay SHALL be a new request to the command's original API route, not DLQ redrive.

#### Scenario: Non-API sender is denied

- **WHEN** any principal other than the API Gateway SQS role attempts `SendMessage` on the subscriptions queue or its dead-letter queue
- **THEN** the queue policy SHALL deny the call

#### Scenario: Replay goes through the API

- **WHEN** an operator replays a failed create or unsubscribe command from the dead-letter queue
- **THEN** the replay SHALL be sent as a new authenticated `POST /subscriptions` or `DELETE /subscriptions/{subscriptionId}` request respectively
- **AND THEN** console and CLI dead-letter redrive SHALL be denied

#### Scenario: State command replay gets a new acceptance time

- **WHEN** an operator replays a failed state command from the dead-letter queue
- **THEN** the replay SHALL be sent as a new `POST /subscriptions/state` request with the failed command's body
- **AND THEN** it SHALL receive a new acceptance time and its own outcome event
- **AND THEN** console and CLI dead-letter redrive SHALL be denied

#### Scenario: Visibility timeout outlives the handler

- **WHEN** the subscriptions queue is deployed
- **THEN** its visibility timeout SHALL be 180 seconds
- **AND THEN** the timeout SHALL outlast the handler's maximum runtime, so visibility expiry SHALL NOT redeliver a message while its first delivery is running
- **AND THEN** the standard queue MAY still deliver a duplicate during that time
