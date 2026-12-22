# Spec Delta

## ADDED Requirements

### Requirement: Subscription state command acceptance-time fence

API Gateway SHALL attach a `RequestTimeEpoch` message attribute taken from `$context.requestTimeEpoch` to every `POST /subscriptions/state` command it enqueues, on both the OAuth and IAM surfaces. The subscription command handler SHALL conditionally commit each environment's desired state together with that acceptance time, recorded per environment in the event-stream item. A command whose acceptance time is older than the recorded time for an environment, or equal to it with a different requested value, SHALL be superseded: it SHALL commit nothing for that environment. A command whose acceptance time and requested value both equal the recorded ones SHALL count as already desired and SHALL reapply its rule call. A message without `RequestTimeEpoch` SHALL be treated as older than any recorded command: superseded when a recorded time exists for the environment, otherwise committed without recording a time. A command that requests the already-stored value SHALL still record its acceptance time.

#### Scenario: Older command is superseded

- **WHEN** a state command for an environment is processed whose acceptance time is older than the time recorded for that environment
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

For `POST /subscriptions/state`, the handler SHALL report each environment's effective state in `UpdateSubscriptionSucceeded`, which can differ from the requested value when a revocation or a newer command wins during processing. A partly applied command SHALL emit `UpdateSubscriptionSucceeded` listing only the converged environments; superseded environments SHALL be omitted from the event and logged. A command whose every requested environment is superseded SHALL emit `UpdateSubscriptionFailed` with reason `superseded by a newer state change`, or with the existing not-entitled reason when the command was an enable and coverage is absent. An enable requested without coverage SHALL emit `UpdateSubscriptionFailed` with the existing not-entitled reason. A command that fails retryably on its final receive SHALL also emit `UpdateSubscriptionFailed` with reason `retries exhausted`. A rematerialized environment SHALL be reported under the existing `materialization` payload key. A command MAY produce more than one outcome event across redeliveries; until the events carry a request correlation, consumers SHALL treat the latest event for a subscription as current.

#### Scenario: Effective state can differ from the request

- **WHEN** a revocation or a newer command wins while a state command is being applied
- **THEN** `UpdateSubscriptionSucceeded` SHALL report the environment's effective state, not the requested value

#### Scenario: Partly superseded command reports converged environments only

- **WHEN** some environments of a state command are superseded and at least one other environment converges
- **THEN** the handler SHALL emit `UpdateSubscriptionSucceeded` listing only the converged environments

#### Scenario: Fully superseded command fails

- **WHEN** every requested environment of a state command is superseded
- **THEN** the handler SHALL emit `UpdateSubscriptionFailed` with reason `superseded by a newer state change` and acknowledge the message

#### Scenario: Retries exhausted on the final receive

- **WHEN** a state command fails retryably on its final receive before the message dead-letters
- **THEN** the handler SHALL emit `UpdateSubscriptionFailed` with reason `retries exhausted`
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

When an authorization store read or a coverage read fails during a state command before any rule call, the handler SHALL treat the command as retryable through the queue's redrive policy and SHALL NOT report it as unauthorized. A command that exhausts its receives this way SHALL emit `UpdateSubscriptionFailed` with reason `retries exhausted`.

#### Scenario: Authorization store error is not unauthorized

- **WHEN** the entitlement or binding store read fails while the handler authorizes a state command
- **THEN** the command SHALL be returned for retry
- **AND THEN** no `UpdateSubscriptionFailed` event with an unauthorized reason SHALL be emitted

#### Scenario: Coverage read error retries without a rule call

- **WHEN** the coverage read fails before the handler has made any rule call
- **THEN** the command SHALL be returned for retry with no rule call made

### Requirement: Subscription command queue admission policy

`SubscriptionsQueue` and its dead-letter queue SHALL each carry a queue policy that denies `sqs:SendMessage` to every principal except the API Gateway SQS role, matched by role ARN and assumed-role ARN. That role's trust policy SHALL allow `apigateway.amazonaws.com` only with an `aws:SourceAccount` condition naming the platform account. `SubscriptionsQueue` SHALL have a visibility timeout of 180 seconds, six times the 30-second handler timeout, and SHALL keep its three-receive redrive policy and dead-letter queue. Console and CLI dead-letter redrive SHALL be denied as a consequence; replay SHALL be a new `POST /subscriptions/state` request carrying the failed command's body, which receives a new acceptance time and its own outcome event.

#### Scenario: Non-API sender is denied

- **WHEN** any principal other than the API Gateway SQS role attempts `SendMessage` on the subscriptions queue or its dead-letter queue
- **THEN** the queue policy SHALL deny the call

#### Scenario: Replay goes through the API

- **WHEN** an operator replays a failed state command from the dead-letter queue
- **THEN** the replay SHALL be sent as a new `POST /subscriptions/state` request with the failed command's body
- **AND THEN** it SHALL receive a new acceptance time and its own outcome event

#### Scenario: Visibility timeout outlives the handler

- **WHEN** the subscriptions queue is deployed
- **THEN** its visibility timeout SHALL be 180 seconds
- **AND THEN** a second copy of a message SHALL NOT become visible while its first delivery may still be running
