# Design: Subscription transition protocol

Request: architecture working record `.architect/revocation-transition-protocol/architect.json`.
Requirements: F1–F9, Q1–Q7 and C1–C6 in the architecture working record `.architect/revocation-transition-protocol/requirements.jsonl`. The user confirmed F1, Q1–Q6 and C1–C2; added F2–F7 and C3 and revised F1, C1 and Q5 on 2026-12-20; and, on 2026-12-22, added F8, F9, Q7, C4 and C5, revised F7 and C3, then added C6 and accepted the residual outage window.
Diagrams: architecture working record `.architect/revocation-transition-protocol/design.json`.

> **Correction.** An earlier draft described `POST /subscriptions/state` as a direct Lambda call. It is a queued command: API Gateway sends it to `SubscriptionsQueue` and returns 202. The Before view shows API Gateway and the queue, and this document replaces every claim that rested on the direct-call premise.

## Goals and non-goals

- Goal: queued update commands, queued revocation and the hourly sweep converge stored desired state and EventBridge rule state, under overlapping transitions, redelivery, duplicate delivery and late rule calls.
- Goal: a read failure, a rule call with an unknown result, or a rematerialization never leaves a rule enabled without proven coverage (F3, F4, Q5). This holds for every environment that has a rule, ACTIVE or FAILED, on every stream that is not REMOVED (V56, V71), and for every caller of materialize (V75).
- Goal: among commands accepted after this change, an older queued update command never overwrites a newer one for the same environment, including a redelivered one. A message sent before the change follows the legacy rule in [Command fence](#command-fence) (F2).
- Goal: only `KonductorApiSqsRole` can send to `SubscriptionsQueue` and `SubscriptionsDlq`, so no other principal can forge a command or its command time (C6, V58). Only API Gateway can assume that role. Its trust policy carries no `aws:SourceAccount` or `aws:SourceArn` condition, because API Gateway does not send these keys when it assumes integration credentials (V77, reversed by the user on 2026-12-23).
- Goal: unrelated revocations keep progressing (Q6), and revocation concurrency keeps one template source with value 2 (C2).
- Goal: the work after the last deadline check, including the fail-closed disable, always fits in the Lambda timeout (C4, Q7).
- Goal: operators learn when the sweep fails, stops completing its scan, runs long or repairs a rule. The errors and missed-run alarms notify the platform notifications topic when notifications are enabled, and notify again when they clear. The run-time and rule-repair alarms change alarm state only (C3, C5, F7).
- Non-goal: a new queue, a FIFO queue, or a change to the public request or response schema (C1).
- Non-goal: distributed locks or leases.
- Non-goal: finishing a fail-closed disable while EventBridge or DynamoDB is unavailable. The user accepted this residual window on 2026-12-22 (V68); the handler reports `FailClosedIncomplete` and the retry or the next sweep repairs the rule.
- Non-goal: a resumable sweep scan (follow-up under C5).
- Non-goal: notification routing for alarms other than the sweep errors and missed-run alarms (follow-up under C3 and V6).
- Non-goal: compensating a partial materialization with `DisableRule`, and closing the repin race (follow-ups).
## Context

Three producers change the same per-environment state: the `enabled` flag in `environments.<env>` of an event-stream item, and the EventBridge rule it controls. A fourth writer, the materialize function, writes the whole environment entry when it creates the rule.

**Queued update command.** API Gateway turns `POST /subscriptions/state` into `SendMessage` on `SubscriptionsQueue`, with the trusted principal as message attributes, and returns 202 with `requestId` set to the SQS message ID (`api/openapi-oauth.yaml` 658–707, `api/openapi-iam.yaml` 515–567). `SubscriptionsFunction` consumes the queue with `BatchSize: 1` and batch item failures (`konductor-core-stack.yaml` 1945–1951) and has no reserved concurrency. The queue has `VisibilityTimeout: 30` and `maxReceiveCount: 3`, then `SubscriptionsDlq` with 14-day retention (608–622), and the function timeout is 30 s. The caller learns the result from `UpdateSubscriptionSucceeded` or `UpdateSubscriptionFailed` on the lifecycle bus (`update_state.rs` 64–75, 136–145). The queue is a standard queue: delivery is at least once and unordered, so two commands for one environment can arrive in either order, a command can be redelivered after a newer one has applied, and, because the visibility timeout equals the function timeout, a second copy can run while the first still runs. Only `KonductorApiSqsRole` is granted `sqs:SendMessage` (`konductor-core-stack.yaml` 967–994), but neither queue has a resource policy, so any principal in the account with a broad SQS grant can also send. The publish queue already closes the same gap with `PublishQueueAdmissionOnlyPolicy` (645–674).

**Rematerialization.** Enabling a FAILED environment commits the flag, then invokes the materialize function with `"enabled": true` (`update_state.rs` 169–182, 300–319). In create mode that function checks coverage, calls `PutRule` with state ENABLED, then `PutTargets` and `PutMetricAlarm`, and merges the whole environment entry with an unconditional `SET environments.#env = :entry` (`materialize-subscription-env/src/handler.rs` 110–177; `streams_db.rs` 183–204). It reports `SUCCEEDED`, `AWAITING` or `FAILED` (`handler.rs` 385–387), not the stored status `ACTIVE`. The merge writes `enabled` from its input, so it can overwrite a newer command's value. A step that fails after `PutRule` records FAILED while the rule stays enabled (`handler.rs` 133–168), so a FAILED environment can have an enabled rule. Today's revocation disables every enabled environment whatever its status (`revoke.rs` 299–316). Create mode has other callers: the subscription extender, which also materializes environments with no stored entry and defaults `enabled` to true (`subscription-extender/src/handler.rs` 142, 183–191), and the Step Functions workflows granted `lambda:InvokeFunction` on it (`konductor-core-stack.yaml` 2996, 3050, 4572). Repin mode reads the rule's state with `DescribeRule` and writes it back with `PutRule` (`repin.rs` 364–396), so it is a fifth rule-state writer. Materialize's role may only call `dynamodb:UpdateItem` on the streams table (`konductor-core-stack.yaml` 1986–1989), so it cannot read the stored entry first (V74). The extender re-materializes environments whose stored status is AWAITING_PROMOTION, passing the stored `enabled`, which a newer command may have changed by the time the merge lands (`subscription-extender/src/handler.rs` 141–150, 183–191); activation re-materializes PENDING entries the same way (V75).

**Stream status.** A stream has its own status besides each environment's. Activation can mark a whole stream FAILED while some of its environments keep rules. Today's worker and sweep consider only streams whose status is ACTIVE (`revoke.rs` 93; `entitlement-coverage-sweep/src/handler.rs` 93), so a revoked consumer keeps an enabled rule on a FAILED or PENDING stream (V71).

**Authorization.** The update handler authorizes through the grant engine, which turns an entitlement or binding store error into a deny (`grant_engine.rs` 245–252, 270–277). The handler then fails the command as "unauthorized" and acknowledges it (`update_state.rs` 369–382), so a transient store error ends the command instead of retrying it (V73).
**Queued revocation.** The entitlement stream consumer sends a revocation message to the revocation queue (`VisibilityTimeout: 120`, `maxReceiveCount: 3`). The worker consumes it with `BatchSize: 10`, `MaximumConcurrency` 2 and reserved concurrency 2 from one YAML anchor, and a 120 s timeout. It processes the records of a batch one after another (`entitlement-revocation-worker/src/handler.rs` 31–40).

**Hourly sweep.** The coverage sweep runs every hour with reserved concurrency 1 and a 300 s timeout (`konductor-core-stack.yaml` 3534–3569). Its schedule invokes it asynchronously, and it has no `EventInvokeConfig`, so Lambda retries a failed run up to two more times. It scans active cross-domain streams and must fail safe: an entitlement read error aborts the run rather than disabling subscriptions in bulk (`entitlement-coverage-sweep/src/handler.rs` 1–8). Its IAM policy allows `EnableRule` and `DisableRule` on `rule/${Organization}-*`.

**Alerting today.** `PlatformNotificationsTopic` and its policy exist only when `NotificationsEnabled` holds (`konductor-core-stack.yaml` 178, 3977–4000). The policy lets only `PlatformOperatorNotificationRule` publish. No CloudWatch alarm in the stack has `AlarmActions`.

Two repair rounds already commit desired state before each rule call and use the item's `updatedAt` as a conditional-write fence. The first review of this design confirmed faults V1–V5: stale overwrites, a worker read error that commits disabled, no error branch after an enable, sequential worker batches and no sweep alarms. The second review, over the revised design, confirmed V22–V54, the third confirmed V55–V70, and the fourth confirmed V71–V82, all listed in [Review findings](#review-findings).

## Containers and components

| Box | Before | After |
|---|---|---|
| `api-gateway` | Sends the command to `SubscriptionsQueue` with principal attributes; returns 202. | Also sends a `RequestTimeEpoch` message attribute from `$context.requestTimeEpoch`, in both OpenAPI files. `KonductorApiSqsRole`'s trust policy stays as it is, with no `aws:SourceAccount` or `aws:SourceArn` condition (V77 reversed). |
| `subscriptions-queue` | Standard queue, 30 s visibility, 3 receives, then DLQ; no resource policy. | `VisibilityTimeout: 180`, six times the function timeout (C4). A queue policy on `SubscriptionsQueue` and `SubscriptionsDlq` denies `sqs:SendMessage` unless `aws:PrincipalArn` is `KonductorApiSqsRole` or its assumed-role ARN (C6). Receive count and DLQ unchanged. |
| `subscriptions` | Commits each environment's flag, calls the rule, rereads once; rematerializes with `enabled: true`; a store error during authorization fails the command as unauthorized. | Authorizes with `authorize_checked`, so a store error is retryable (F6, V73); uses the reconciler's update entry point; applies the [Command fence](#command-fence); converges the rule also when superseded or not entitled (F8); rematerializes with `enabled: false` behind the deadline gate, then enables through phase 2 (F9, V55); emits the outcomes in [Outcomes of an update command](#outcomes-of-an-update-command). |
| `materialize` | Merges the whole environment entry, including `enabled`. | Two merge variants with no read: it tries the path merge of an existing entry first, which keeps the stored `enabled` and returns it, then the whole-entry write of an absent entry, switching at most once (F9, V57, V74). When the stored `enabled` is false but it put the rule ENABLED, it puts the rule again as DISABLED (V75). Accepts optional `triggerId` and `deadlineEpochMs`, and stops before `PutRule` or the merge once the deadline has passed (V76). Create mode moves to `create.rs` beside `repin.rs` (V82). |
| `subscription-extender`, activation and promotion workflows | Invoke materialize in create mode, or repin mode for promotion and repin. | Unchanged calls. The extender's calls take the path merge for AWAITING_PROMOTION entries and the whole-entry write for absent ones; activation's take the path merge for PENDING entries; promotion and repin use repin mode only (V81). The extender parses `MaterializeStatus` and counts an unknown value as failed (V82). |
| `revocation-worker` | Sequential records; Boolean coverage; considers ACTIVE streams only; disables enabled environments of any status. | Up to four records of a batch at a time, each in its own task, with a cutoff before the deadline; uses the reconciler's revocation entry point on every environment that has a rule, on every cross-domain stream that is not REMOVED (V56, V60, V71). |
| `coverage-sweep` | Considers ACTIVE streams only; aborts on a read error; reconciles covered enabled environments and disables uncovered ones. | Uses the reconciler's sweep entry point on every environment that has a rule, on every cross-domain stream that is not REMOVED (V71); reads each rule's actual state and repairs only drift (F7); isolates other failures per candidate; logs a summary with `scanComplete` on every exit (C5, V61); no asynchronous retries. |
| `transition-reconciler` | — | New shared component in `konductor-common`. |
| `streams` | Per-environment `enabled` flag and item-wide `updatedAt`. | Adds an optional top-level `stateCommandAt` map, read and written only by the reconciler's commit module. |
| `sweep-alarms` | — | New: errors, missed-run, run-time and rule-repair alarms with their metric filters (C3, C5, F7). The two routed alarms also send OK notifications. |
| `platform-notifications` | Topic for operator emails, when notifications are enabled. | Also receives the sweep errors and missed-run alarm and OK actions. |
| `entitlements`, `eventbridge`, `revocation-queue`, `entitlement-consumer` | — | Unchanged. |

An environment **has a rule** when its status is ACTIVE or FAILED. A FAILED environment may or may not have one, so a `ResourceNotFoundException` from `DescribeRule` or `DisableRule` is a normal answer, not an error (see [Failure handling](#failure-handling)). Worker and sweep only ever disable the rule of a FAILED environment, or of any environment on a stream whose status is not ACTIVE; they never enable it, because its target or alarm may be missing, or activation has not finished (V56, V71).

### Transition reconciler

The reconciler lives in `lib/konductor-common/src/subscription_transition/`, split by role: `mod.rs` (public types and the three entry points), `coverage.rs` (coverage reads), `commit.rs` (conditional commits and the fence entry), `converge.rs` (the attempt loop, backoff and deadlines), `command_time.rs` (`command_time` and `StateCommandTime`) and `rematerialize.rs` (the `Rematerializer` trait, `MaterializeStatus` and `RematerializedStatus`). `konductor-common` moves `tokio` from a dev-dependency to a production dependency, for `tokio::time::sleep` in the backoff (V82). Candidate discovery stays in the worker crate as the only content of `revoke.rs`, and the scan stays in the sweep crate. The sweep stops importing the worker's `revoke` module. The `Rematerializer` implementation, which owns the `aws-sdk-lambda` client, stays in the subscriptions crate, so `konductor-common` takes no Lambda SDK dependency. Public items carry `///` doc comments.

```rust
/// Epoch milliseconds at which API Gateway accepted a state command.
pub struct StateCommandTime(i64);

pub enum CommandTime { Accepted(StateCommandTime), Legacy }

/// Reads `RequestTimeEpoch` and `SentTimestamp` from the raw SQS record.
/// `Ok(Legacy)` when `RequestTimeEpoch` is absent. `Err(InvalidCommandTime { reason })`
/// when either value is malformed, `SentTimestamp` is missing, or `RequestTimeEpoch`
/// is later than `SentTimestamp` + 5 s (computed with `checked_add`).
pub fn command_time(record: &serde_json::Value) -> Result<CommandTime, ControlPlaneError>;

pub enum Coverage { Covered, Uncovered }

/// Time left before the Lambda deadline. Handlers pass one built from
/// `event.context.deadline`; tests pass a fixed or stepping source.
pub type RemainingTime<'a> = &'a (dyn Fn() -> Duration + Send + Sync);

/// What materialize reports, with the wire strings `SUCCEEDED`, `AWAITING`, `FAILED`.
/// Materialize's `Outcome.status` and the subscription extender use it; an unknown
/// wire value does not parse.
pub enum MaterializeStatus { Succeeded, Awaiting, Failed }

/// The stored status after a rematerialization that did not reach ACTIVE.
pub enum RematerializedStatus { AwaitingPromotion, Failed }

pub trait Rematerializer {
    /// Invokes materialize in create mode with `enabled: false`, so any rule it
    /// creates is DISABLED, with `timeout` as the client operation timeout and
    /// `deadlineEpochMs` in the payload. An invoke error, a function error, a
    /// timeout or an unknown status is `RematerializationFailed`.
    fn rematerialize(&self, request: RematerializeRequest, timeout: Duration)
        -> impl Future<Output = Result<MaterializeStatus, ControlPlaneError>> + Send;
}

pub enum TransitionOutcome {
    Converged { enabled: bool },
    Superseded { enabled: bool },   // no commit; rule converged to the stored effective state
    NotEntitled { enabled: bool },  // no commit; rule converged to the stored effective state
    Rematerialized { status: RematerializedStatus },
    Recorded { enabled: bool },
}

/// Update and revocation: every failure is retried through SQS.
pub struct RetryableFailure(pub ControlPlaneError);

/// Sweep only: a candidate failure lets the scan continue; an abort ends the run.
pub enum SweepFailure { CandidateFailed(ControlPlaneError), AbortRun(ControlPlaneError) }

pub async fn reconcile_update<R: Rematerializer>(.., rematerializer: &R, requested: bool,
    command_time: CommandTime, remaining: RemainingTime<'_>)
    -> Result<TransitionOutcome, RetryableFailure>;
pub async fn reconcile_revocation(.., remaining: RemainingTime<'_>)
    -> Result<TransitionOutcome, RetryableFailure>;
pub async fn reconcile_sweep(.., remaining: RemainingTime<'_>)
    -> Result<TransitionOutcome, SweepFailure>;
```

The three entry points share a private `Producer` enum that fixes the target rule and the coverage-failure policy, so no caller can pair an update without a command time, or a worker or sweep write that touches the fence. Each result type holds only the failures its producer can act on (V63):

| Producer | Entry point | Failure type | Handler mapping |
|---|---|---|---|
| Update | `reconcile_update` | `RetryableFailure` | Batch item failure; on the final receive, also `UpdateSubscriptionFailed` "retries exhausted" |
| Worker | `reconcile_revocation` | `RetryableFailure` | The candidate fails; the record reports a batch item failure once all its candidates finish |
| Sweep | `reconcile_sweep` | `SweepFailure::CandidateFailed` | Count the candidate as failed and continue the scan |
| Sweep | `reconcile_sweep` | `SweepFailure::AbortRun` | Stop the run with an error after logging the summary |

`Superseded` and `NotEntitled` on an environment without a rule carry the stored value and make no rule call. The trait uses a native `async fn`-compatible signature with an explicit `Send` future, because the worker spawns tasks; no `async-trait` dependency is added (V82).

The grant engine gains `authorize_checked`, which returns `Result<AuthorizationDecision, ControlPlaneError>` and reports a store error as `EntitlementReadFailed` instead of a deny. The existing `authorize` keeps its fail-closed deny for its other callers by mapping that error to `Deny` (V73).

`ControlPlaneError` gains:

- `SubscriptionTransitionConflict { environment, attempts }`: the attempt budget ran out.
- `EntitlementReadFailed { consumer_domain }`: a coverage read failed.
- `StreamReadFailed { producer_domain, schema_name, consumer_domain }`: a strong stream read failed.
- `MalformedCommandFence { environment }`: the stored `stateCommandAt.<env>` is not an epoch-millisecond Number (V59).
- `InvalidCommandTime { reason }`: the record's command time is malformed or out of bounds.
- `DeadlineExceeded { environment }`: less than the reserved slice remained before a rule call or an invoke.
- `RematerializationFailed { environment }`: the materialize invoke failed or timed out, so its result is unknown.
- `FailClosedIncomplete { environment }`: the fail-closed `DisableRule` itself failed.

Rule call failures keep the existing `EventBridge(String)` variant. Coverage reads return `Result<Coverage, ControlPlaneError>`; no shared helper collapses an error into a Boolean.

Each environment goes through two phases, sharing one budget of eight attempts and one deadline:

1. **Commit.** Strongly read the stream and read coverage. Derive the target from the producer: for an update, the requested value, where enable requires `Covered`; for revocation and sweep, disabled when `Uncovered` and the stored value otherwise. Conditionally commit the target. `Conflict` means another writer advanced `updatedAt` since the read: back off, reread and commit the same intent again, while the fence still admits it. `Committed` and `AlreadyDesired` move to phase 2. For an update command, `Superseded` and not entitled commit nothing; on an environment with a rule they still move to phase 2 (F8), and on any other environment they end with no rule call.
2. **Converge.** After its own commit, the producer never commits again. The effective state is the stored value, capped to disabled when coverage is absent; for a FAILED environment under revocation or sweep it is also capped to "no enable". The update and the worker call `EnableRule` or `DisableRule`, even when the stored value was already the target (Q1). The sweep first calls `DescribeRule` and calls a rule only when the actual state differs from the effective state (F7). Then the producer strongly rereads the stream and freshly reads coverage. If the effective state equals the state just applied, or found by `DescribeRule`, the environment has converged. Otherwise it applies the new effective state, which lets a newer committed transition win (Q3), and counts an attempt.

   **After an own enable (V72).** Once this reconciliation has issued an `EnableRule`, every exit other than converged-enabled goes to the fail-closed disable: a read error, a `DescribeRule` error, an uncovered reread, the deadline gate and the attempt budget. That corrective `DisableRule` is exempt from the gate. The loop back after an own enable runs only when at least 22 s remain: the 16 s slice plus a 3 s stream reread and a 3 s coverage read. Otherwise the reconciler disables the rule and returns retryable, so a redelivery or the sweep re-enables it from the kept intent.

Awaiting or pending environments only record the flag (`Recorded`).

**Rematerialization (update only, V55).** An enable of a FAILED environment, whether it commits or finds the value already stored, rematerializes:

1. The reconciler checks the deadline gate: at least 16 s plus a 3 s minimum invoke budget must remain, or it returns `DeadlineExceeded` with no invoke.
2. It invokes materialize through the `Rematerializer` with `enabled: false`, `triggerId` set to the SQS message ID, `deadlineEpochMs` set to when the caller stops waiting, and a client operation timeout of the remaining time minus 16 s. The Lambda client makes one attempt, so the SDK never starts a second materialization. Materialize skips its coverage check (it already does when `enabled` is false), creates or updates the rule as DISABLED, and merges the entry by path without `enabled`.
3. An invoke error, a function error, a timeout or an unknown status returns `RematerializationFailed` as retryable. Because materialize only creates a DISABLED rule, a late or repeated invoke never enables anything.
4. On success, the reconciler strongly rereads the entry and freshly reads coverage, because coverage can change during the invoke (V79). It branches on the stored status, not the payload. ACTIVE with coverage goes to phase 2, where the deadline gate applies again before `EnableRule` and the rule converges as for any environment with a rule. ACTIVE without coverage converges disabled with no rule call, since the rule is already DISABLED. AWAITING_PROMOTION or FAILED ends with `Rematerialized { status }` and no rule call. Any other stored status is `RematerializationFailed`.

The Succeeded event keeps today's `materialization` payload key for a `Rematerialized` environment, with the `MaterializeStatus` wire string.

#### Failure handling

A read failure follows the producer's policy, and a rule call failure is handled the same way for every producer:

| When it fails | Update | Worker | Sweep |
|---|---|---|---|
| Authorization store read, before any rule call | Retryable through `authorize_checked`; never "unauthorized" (F6, V73) | Not read | Not read |
| Coverage read, before any rule call | Retryable; rule unchanged (F6) | Disable the affected rules without a commit, then fail the record (F3) | Abort the run; no write, no enable (Q5) |
| Stream read, before any rule call | Retryable | Retryable | Abort the run |
| Stored fence entry does not parse | `MalformedCommandFence`, retryable; ends in the DLQ, where `SubscriptionsDlqDepthAlarm` fires | Not read | Not read |
| After this reconciliation issued an `EnableRule`: any read error, a `DescribeRule` error, an uncovered reread, the deadline gate or the attempt budget | Fail-closed disable, then retryable (F4, V72) | Same (F4, V72) | Fail-closed disable, then abort the run on a read error or fail the candidate otherwise (F4, Q5) |
| `EnableRule` fails or times out | Treat it as possibly applied: fail-closed disable, then retryable | Same | Same, then fail the candidate and continue |
| `DisableRule` fails | Retryable | Retryable | Fail the candidate and continue |
| `DescribeRule` fails | — | — | Fail the candidate and continue |
| `DescribeRule` or `DisableRule` returns `ResourceNotFoundException` | Converged when the effective state is disabled; an enable of an ACTIVE environment is retryable | Converged when the effective state is disabled | Count `ruleMissing`; converged when the effective state is disabled, a failed candidate otherwise |
| Materialize invoke fails, times out or returns an unknown status | `RematerializationFailed`, retryable | — | — |
| Any read, after rule calls that only disabled | Retryable | Retryable | Abort the run |

The fail-closed disable is a `DisableRule` with no commit. It runs in the reserved time slice and is exempt from the deadline gate. If it fails, the reconciler returns `FailClosedIncomplete`, logs it at error level and treats it as retryable (update, worker) or as a run error (sweep). A redelivery then reapplies the effective state (F8). While EventBridge or DynamoDB stays unavailable this cannot finish; the user accepted that window (V68).

An F3 disable runs only when at least 4 s remain (one 3 s operation plus a 1 s margin). An environment it cannot reach in time stays as it is and its record fails, so the redelivery disables it.
## Main flows

### Queued subscription state update (flow `update`)

1. The caller sends `POST /subscriptions/state`. API Gateway, as `KonductorApiSqsRole`, enqueues the body with the principal attributes and `RequestTimeEpoch`, and returns 202 with `requestId`. The queue policy rejects a `SendMessage` from any other principal (C6).
2. SQS delivers the message to `SubscriptionsFunction`, or redelivers it after a batch item failure or a 180 s visibility timeout.
3. The handler passes the raw record to `command_time`. An `InvalidCommandTime` ends the command with `UpdateSubscriptionFailed` reason "invalid command time", no write and acknowledgement.
4. The handler authorizes with `authorize_checked`, loads the stream strongly and reads coverage once if any environment is to be enabled. A store error during authorization is retryable, not "unauthorized" (F6, V73). Coverage depends on the consumer, producer and schema, not on the environment.
5. For each requested environment, the reconciler runs the two phases, and rematerialization for an enable of a FAILED environment. The commit also writes the command time to the environment's fence.
6. The handler emits one outcome event and acknowledges the message, or reports a batch item failure.

#### Command fence

The command time is `RequestTimeEpoch`, the epoch milliseconds at which API Gateway accepted the request. For each environment the fence compares it with the stored `stateCommandAt.<env>`, which `commit.rs` decodes from the raw strongly consistent `GetItem` (V59):

- **Accepted time `t`, no stored time or a stored time older than `t`:** the command commits its value and `t`.
- **Stored time equal to `t` and stored value equal to the command's value:** a redelivery of a command that already committed, or an identical command accepted in the same millisecond. It counts as `AlreadyDesired` and goes on to phase 2, so a redelivered command reapplies its rule call.
- **Stored time newer than `t`, or equal with a different value:** superseded.
- **No `RequestTimeEpoch` (a legacy message):** API Gateway adds the attribute to every command accepted after the template change, so a legacy message is older than any recorded command. It is superseded when `stateCommandAt.<env>` exists. Otherwise it commits its value without writing a fence. It never uses `SentTimestamp` for ordering.

A command whose value is already stored still writes `t`. Without that write, an even older command could arrive later and overwrite the value. Worker and sweep writes leave the fence alone: they carry no command time, and their coverage cap applies to every later command anyway.

**What protects the fence.** The queue policy does (C6): only `KonductorApiSqsRole`, which API Gateway uses, can send to `SubscriptionsQueue` or `SubscriptionsDlq`. The 5 s bound on `RequestTimeEpoch` against `SentTimestamp` only rejects a time API Gateway could not have produced. It does not stop a sender with `sqs:SendMessage`: a forged time within 5 s of `SentTimestamp` passes, and resending it keeps the owner's commands superseded (V58). A forged time in the past only makes the message superseded. If a bad entry is ever stored, the runbook gives the audited `REMOVE stateCommandAt.<env>` step that clears it.

**Replay.** The policy also denies console and CLI redrive of `SubscriptionsDlq`, as on the publish queue. A failed command is replayed by sending it again through `POST /subscriptions/state`, using the body kept in the DLQ. The resend is a new command with a new acceptance time and its own outcome event.

#### Outcomes of an update command

| Situation | Rule calls | Writes | Event | SQS |
|---|---|---|---|---|
| Every requested environment converged | As needed | Value and fence | `UpdateSubscriptionSucceeded` with each environment's effective state | Acknowledge |
| An enabled FAILED environment rematerialized to AWAITING or FAILED | None for it | Value and fence; materialize's fields | `UpdateSubscriptionSucceeded` with `materialization` set for it | Acknowledge |
| Some environments superseded, others converged | Converge every environment with a rule, superseded ones to their stored effective state | Converged environments only | `UpdateSubscriptionSucceeded` listing the converged environments; superseded environments omitted and logged (F5) | Acknowledge |
| Every requested environment superseded | Converge environments with a rule to their stored effective state (F8) | None | `UpdateSubscriptionFailed`, reason "superseded by a newer state change", or the not-entitled reason when the command was an enable and coverage is absent (V40) | Acknowledge |
| Enable requested without coverage | Converge environments with a rule to their stored effective state, which coverage caps to disabled (F8) | None | `UpdateSubscriptionFailed`, existing not-entitled reason | Acknowledge |
| Malformed or out-of-bounds command time | None | None | `UpdateSubscriptionFailed`, reason "invalid command time" | Acknowledge |
| Retryable failure, receive count below the queue's maximum | Fail-closed disable if needed | Whatever committed so far | None | Batch item failure |
| Retryable failure on the final receive | Fail-closed disable if needed | Whatever committed so far | `UpdateSubscriptionFailed`, reason "retries exhausted" | Batch item failure, then DLQ |

Each `reason` is an exact string, emitted by `UpdateFailureReason`'s `Display`:

| `reason` | Meaning | Caller's next action |
|---|---|---|
| `superseded by a newer state change` | A newer command already committed for every requested environment. | Read the subscription; send the command again only if the stored state is not what you want. |
| `no covering entitlement for consumer '<consumer>' on '<schema>'` (existing) | The enable lacks coverage. | Request an entitlement, then send the command again. |
| `retries exhausted` | The command did not finish; some environments may have committed. | Read the subscription and send the command again if needed; see the [contract](#contract-changes). |
| `invalid command time` | The message's timestamps are malformed or out of bounds. Under the queue policy only a defect in the API template causes it. | None for callers; operators follow the runbook. |

A command can produce more than one outcome event. The receive count is approximate, so "retries exhausted" can arrive before a final attempt that then succeeds, and a resend is a new command with its own event. The command fence orders writes, not outcome events, so a redelivered older command can report after a newer one. Until the events carry `requestId` (follow-up), callers cannot match an event to a request and read the subscription for its current state.

The handler converges superseded and not-entitled environments with a rule on every delivery, not only on redeliveries, because it cannot reliably tell them apart: `ApproximateReceiveCount` is approximate. The call is idempotent and only applies stored state.

The handler compares the record's `ApproximateReceiveCount` with the queue's `maxReceiveCount`, read from an environment variable that shares one template value with the redrive policy. The count is approximate, so the Failed event can occasionally be missing (the `SubscriptionsDlqDepthAlarm` still fires) or arrive before a final attempt that then succeeds.

The effective state can differ from the requested value when a revocation or a newer command wins during phase 2. The Succeeded event then reports the effective state, so it never reports enabled delivery while coverage is absent (Q4).

### Queued revocation and retry (flow `revocation`)

1. The worker receives up to ten records and spawns each into a `JoinSet` as its own Tokio task, with an owned context (`Arc` clients and tables), behind a semaphore of four. The record's `messageId` stays outside the task. A record that cannot get a slot while the reserved slice still fits before the invocation deadline is reported as a batch item failure.
2. For each record, the worker finds candidates on every cross-domain stream that is not REMOVED, whatever its stream status (V71), reads each candidate stream's coverage once, and runs the reconciler for every environment that has a rule, ACTIVE or FAILED (V56). One candidate's failure does not stop the others; the record fails at the end if any candidate failed.
3. An uncovered environment commits disabled intent, or finds it already committed, and calls `DisableRule` in both cases. A redrive after a failed `DisableRule` therefore disables the rule instead of skipping it (Q1). A `ResourceNotFoundException` means there is nothing to disable.
4. A covered ACTIVE environment on an ACTIVE stream whose stored value is enabled calls `EnableRule` to repair drift. A FAILED environment, or any environment on a stream that is not ACTIVE, is never enabled. A conflict caused by another environment of the same item makes the reconciler reread and continue; it is never counted as success (Q2).
5. If the entitlement read fails, the worker disables the affected rules without committing desired state, each only when at least 4 s remain, logs outcome `fail_closed_disabled` for each, and fails the record (F3). When reads recover, a redelivery or the next sweep restores covered rules from the intent that was kept.
6. At one second before the invocation deadline, the worker stops waiting: it aborts tasks still running and reports their records as batch item failures. A `JoinError` or a semaphore `AcquireError` also becomes a batch item failure for that record. The handler always returns the batch response (V60). The deadline gate means a task normally finishes before the cutoff; an aborted task's record is redelivered and converges.

Records of one batch now run at the same time, so a held record no longer blocks an unrelated producer's revocation (Q6). Reserved concurrency and `MaximumConcurrency` stay on one anchor with value 2 (C2). A record may use the whole invocation, as today, instead of a fixed per-record share.

### Hourly coverage sweep (flow `sweep`)

1. The sweep scans every cross-domain stream that is not REMOVED, whatever its stream status (V71), and reads each consumer domain's coverage, caching it for the run.
2. For every environment that has a rule (ACTIVE or FAILED) of every target stream, including ones the user disabled, it runs the reconciler's sweep entry point (V56). Before it commits disabled intent where coverage is absent, it reads coverage fresh instead of from the cache.
3. Phase 2 calls `DescribeRule` on the rule (`{org}-{env}-{producer}-event-bus`, `revoke.rs` 189). Only state `DISABLED` counts as disabled; `ENABLED` and any other value count as enabled. When the actual state differs from the effective state, it calls `DisableRule`, or, only for an ACTIVE environment on an ACTIVE stream and after a fresh coverage read, `EnableRule`. It logs `coverage sweep repaired rule` with the identity, actual state, effective state, stored value and coverage, and counts the repair (F7). With no drift it makes no call. A missing rule counts as `ruleMissing`: converged when the effective state is disabled, a failed candidate otherwise.
4. Coverage reads after a rule call bypass the run cache (V20).
5. An entitlement read failure aborts the run with an error and no write or enable, after a fail-closed disable of any rule this reconciliation enabled (Q5, F4). Reaching the deadline also stops the run with an error. Any other failure, including a `DescribeRule` failure, is logged with the candidate's identity and the scan continues; the run then ends with an error.
6. The run logs one drift line per stream only when its count is above zero (V14). The count includes only environments whose stored desired state the sweep changed to disabled because coverage was absent. The line feeds the existing `EntitlementCoverageSweepDriftAlarm` (`konductor-core-stack.yaml` 842–864).
7. On every exit, including errors and the deadline, the run logs `coverage sweep finished` with `outcome` (`ok` or `error`), `reason`, `scanComplete`, `durationMs` and the counts `scanned`, `checked`, `intentDisabled`, `ruleRepairs`, `ruleMissing` and `failed`, each a JSON field, not text in the message (C5, V61). `SweepOutcome` and `SweepStopReason` enums produce these values:

   | `reason` | `outcome` | `scanComplete` | Meaning |
   |---|---|---|---|
   | `completed` | `ok` | true | Every candidate converged |
   | `candidate_failures` | `error` | true | The scan finished; `failed` candidates did not converge |
   | `entitlement_read_failed` | `error` | false | Aborted on a coverage read (Q5) |
   | `fail_closed_incomplete` | `error` | false | Aborted because a fail-closed disable failed |
   | `deadline` | `error` | false | Stopped by the deadline gate |
   | `scan_failed` | `error` | false | The stream scan itself failed |

`EntitlementCoverageSweepFunction` gets `EventInvokeConfig` with `MaximumRetryAttempts: 0`, so the hourly schedule is the only retry layer (V29), and an IAM statement for `events:DescribeRule` on the same rule ARN pattern.

Self-subscriptions stay outside the sweep, as today. For them, the update handler's phase 2 and the F8 reapply on redelivery are the repair of late calls; the remaining gap is in [Unresolved questions](#unresolved-questions-and-follow-ups).

### Transition reconciliation (logic flow `transition`)

The logic flow draws both phases, the F8 reapply, rematerialization with its gate, invoke error and status branch, the sweep's drift check, every read-failure and rule-call-failure branch, the reserved-slice deadline gate, the loop-back gate and the fail-closed exit after an own enable (V72), the fresh coverage read after rematerialization (V79), and the four exits: converged, retryable error, sweep abort and a superseded or not-entitled environment without a rule. Its loop back runs through the attempt counter and backoff.
## Data

- **Event-stream item.** A new optional top-level map `stateCommandAt`, mapping an environment name to an epoch-millisecond Number. It sits outside `environments.<env>` because `merge_env_stream` replaces that whole sub-map (`streams_db.rs` 196); `upgradeEvents` sits outside it for the same reason. `EventStream`, `stream_to_item` and `item_to_stream` stay unchanged (V59). `item_to_stream` returns an `Option` and is shared by `collect_streams`, the system-event projector and `store.rs`, so it cannot report a malformed entry. Instead `commit.rs` decodes only its own environment's entry from the raw strongly consistent `GetItem`, and a value that is not a Number of epoch milliseconds is `MalformedCommandFence`, not a missing entry, because a dropped entry would admit an older command. The only whole-item writer, subscribe's fresh `put_stream` (`subscribe.rs` 122), starts with no fence, as today.
- **Update commits.** The strong read chooses the variant:

  | Case | Update expression | Condition |
  |---|---|---|
  | Accepted time, map exists | `SET environments.#env.enabled = :e, stateCommandAt.#env = :t, updatedAt = :now` | `updatedAt = :v AND (attribute_not_exists(stateCommandAt.#env) OR stateCommandAt.#env < :t)` |
  | Accepted time, map missing | `SET environments.#env.enabled = :e, stateCommandAt = :map, updatedAt = :now` | `updatedAt = :v AND attribute_not_exists(stateCommandAt)` |
  | Legacy message | `SET environments.#env.enabled = :e, updatedAt = :now` | `updatedAt = :v AND attribute_not_exists(stateCommandAt.#env)` |

  DynamoDB rejects a nested path under a missing map, hence the whole-map variant. If two first commands race on an item with no map, the loser's condition fails, it rereads, and it takes the nested variant or becomes superseded. An equal-time redelivery writes nothing.
- **Worker and sweep commits.** `SET environments.#env.enabled = :false, updatedAt = :now` with `updatedAt = :v`, as today.
- **Materialize merge (V57, V74).** Create mode keeps one owner of `enabled` without breaking callers that materialize a new environment. Its role may only call `UpdateItem`, so it reads nothing first:

  | Order | Case | Update expression | Condition | Returns |
  |---|---|---|---|---|
  | 1 | Stored entry | `SET environments.#env.status = :status, ...` for each field, `REMOVE` for absent optional fields, `updatedAt = :now`; never `enabled` (F9) | `attribute_exists(environments.#env)` | `ALL_NEW`, for the stored `enabled` |
  | 2 | No stored entry, after the first condition fails | `SET environments.#env = :entry, updatedAt = :now`, with `enabled` from the input | `attribute_not_exists(environments.#env)` | — |

  It switches at most once; a second condition failure reports FAILED with the reason. The merge lives in a new `streams_db` submodule for the environment merge.

  | Caller | Variant used |
  |---|---|
  | Rematerialization (update handler) | 1 |
  | Activation, for PENDING entries | 1 |
  | Subscription extender | 1 for AWAITING_PROMOTION entries, 2 for absent ones |
  | Promotion and repin | Neither: repin mode, unchanged |

  **Stale `enabled` (V75).** Create mode puts the rule before the merge, using the input `enabled`, and the extender and activation pass a stored value that a newer command can change. When variant 1 returns a stored `enabled` of false but materialize put the rule ENABLED, it calls `PutRule` again with the same definition and state DISABLED. Its role has `PutRule` but not `DisableRule`. When the stored value is true but the rule was put DISABLED, delivery is only narrowed, and the sweep or the next command enables it. For rematerialization the input is always false, so this never applies; the handler's reread and converge decide the rule state.
- **Existing items** need no migration: a missing map means no command has been recorded.
- **Rollback.** Older code ignores the map, because `item_to_stream` reads only the attributes it names (`streams_db.rs` 112–163). Older code also writes `enabled` without touching the fence, so after a rollback and roll-forward a stored fence can be older than a command made during the rollback. An in-flight message timed between the two can then overwrite that command, and a legacy message sent during the rollback is superseded when a fence exists. The design accepts this window, and the runbook says to drain `SubscriptionsQueue` before the roll-forward (V38).
- **Re-subscription.** Subscribe writes a fresh item with an unconditional put (`subscribe.rs` 122), so a re-subscribed stream starts with no fence, as today.
- **Update command message.** New String message attribute `RequestTimeEpoch`. The request body, the 202 response, the SDKs and the event schemas do not change.
- **CloudWatch.** Metric filters and alarms, described in [Observability](#observability).

## Contract changes

| Contract | Change | Classification |
|---|---|---|
| `POST /subscriptions/state` request and 202 response | None. API Gateway adds an internal message attribute. | Unchanged |
| `UpdateSubscriptionSucceeded.environments` | Reports each environment's effective state instead of echoing the request, so a requested enable can read `enabled: false` (Q4); omits superseded environments (F5). | Schema-compatible; changed meaning. Recorded in the CHANGELOG as a notable change for consumers that read the event as "my requested state applied". |
| `UpdateSubscriptionFailed.reason` | New values "superseded by a newer state change", "retries exhausted" and "invalid command time". `reason` is already free text. | Compatible |
| Subscribe, unsubscribe and update retries | `SubscriptionsQueue` visibility rises from 30 s to 180 s, so a failed subscribe or unsubscribe command is also retried after up to 180 s instead of 30 s. | Compatible; CHANGELOG entry |
| `SendMessage` to `SubscriptionsQueue` and `SubscriptionsDlq` | Denied to every principal except `KonductorApiSqsRole`; console and CLI DLQ redrive are denied. Replay goes through the API. | Operator-visible; CHANGELOG security entry and runbook |

**"Retries exhausted" contract (V39).** The event means the command did not finish. Desired state may already be committed for some of its environments. For cross-domain streams the sweep converges each rule to the stored state within the hour. For self-subscriptions a rule can stay different from the stored state until the next command. The caller's next action is to read the subscription and send the command again if the stored state is not what it wants.

**Correlation limits.** An SQS message carries at most 10 message attributes. The OAuth request template already sets 9, so `RequestTimeEpoch` makes 10. Adding `requestId` or a `code` to the outcome events later needs another carrier, such as consolidating attributes; that is the follow-up.

The change updates the contract documents in the same commit: an OpenSpec delta for `async-command-processing` ("Subscription command outcome events": effective state, superseded, partial, retries exhausted and invalid command time scenarios) and for `subscriber-entitlements` (revocation and sweep behaviour), a payload paragraph for the two events in `docs/reference/lifecycle-events.md`, and CHANGELOG entries under `Unreleased`.

## Time bounds and retries

- **SDK calls.** DynamoDB and EventBridge clients use the standard retry mode with an operation timeout of 3 s and an attempt timeout of 1 s (C4). A tested helper in `konductor-common` builds this timeout configuration, because no client in the repository sets one today. The SDK owns transient errors and throttling within that bound.
- **Remaining time.** Every gate reads a `RemainingTime` source. Handlers build it from `event.context.deadline`, as `publish-events` `send::deliver` does (`handler.rs` 122–130); tests inject one.
- **Reserved slice.** After the last deadline check, the reconciler may need a rule call, a stream reread, a coverage read, a fail-closed `DisableRule` and the outcome `PutEvents`: five operations of at most 3 s each, 15 s, plus 1 s for logging and the batch response. The reserved slice is therefore 16 s. The reconciler starts no rule call when less than 16 s remain. The fail-closed disable and the outcome event are exempt from this gate: they run inside the slice.
- **Q7 walk: a read hangs.** The update calls `EnableRule` with 16 s left. The coverage reread hangs and times out after 3 s, so at most 6 s are used. The fail-closed `DisableRule` takes at most 3 s, and the outcome event at most 3 s. The handler returns with at least 4 s left.
- **Q7 walk: a slow read answers uncovered (V72).** The update calls `EnableRule` with 16 s left, taking 3 s. The stream reread takes 3 s and the coverage read takes 3 s and returns Uncovered, leaving 7 s. The rule must go back to disabled, and 7 s fails the 16 s gate, so the corrective call is the exempt fail-closed `DisableRule` (3 s), then the outcome event (3 s). The handler returns with at least 1 s left, which the slice reserves for logging and the batch response.
- **Loop back.** After an own enable, the reconciler backs off and rereads only with at least 22 s left (V72).
- **Rematerialization.** The invoke starts only with at least 19 s left, and its Lambda client operation timeout is the remaining time minus 16 s, with one attempt. The payload's `deadlineEpochMs` is when the caller stops waiting; materialize checks it before `PutRule` and before the merge, and stops without either once it has passed. Materialize's own DynamoDB and EventBridge clients use the shared 3 s timeout helper (V76). After it returns, phase 2 checks the gate again before `EnableRule`; failing that gate leaves the new rule DISABLED and the command retryable. Materialize can run longer than its caller waits; a timed-out invoke is retried by redelivery and repeats idempotent `PutRule` and `PutTargets` calls.
- **F3 disables.** Each runs only when at least 4 s remain. Walk: the worker's coverage read fails with 60 s left; it disables each affected rule without a commit while at least 4 s remain, logs `fail_closed_disabled` for each, and fails the record; an environment it did not reach is disabled on redelivery; when reads recover, a redelivery or the next sweep re-enables covered rules from the kept intent (V81).
- **Deadlines by producer.** All three take the deadline from the Lambda context. The subscriptions function (30 s) can start its first rule call when its initial reads finish within 14 s. The worker applies the gate to every record against the invocation deadline (120 s) and stops waiting for tasks 1 s before it. The sweep (300 s) applies it to every environment and stops the run with `reason=deadline` when it fails.
- **Reconciler attempts.** Only conditional conflicts and post-call disagreement consume attempts: at most 8 per environment, with full-jitter backoff (base 20 ms, cap 500 ms), through `backoff.rs`'s `JitterSource` and `UuidJitter` with a new `retry_delay_with(base, cap)`.
- **SQS and Lambda.** `SubscriptionsQueue` visibility becomes 180 s, so a second copy no longer starts while the first may still run (V30). The revocation queue keeps 120 s, which equals its function timeout; its duplicates are tolerated because the worker only narrows to the effective state and rereads. Redelivery is the outer retry for update and revocation messages; the next hourly run is the only outer retry for the sweep.

## Side effects and durability

Each handler commits a DynamoDB write and calls EventBridge, so the rubric in `docs/development/side-effects/README.md` applies. The implementation replaces the current records in `subscriptions.md` (update_state, materialize) and `authorization.md` (worker, sweep) with records in the standard's shape: date 2026-12-22, change ID `pr17-review-wave4/T2`, committed writes, side effects, a failure walk per producer, the classification, the rationale and follow-up IDs. It also updates the README decision index rows in the style of the `publish-events` row, for example "STAY (confirmed 2026-12-22, `pr17-review-wave4/T2`: fenced commit and convergence)". The subscription extender's record is refreshed for the variant it takes and the stale-`enabled` correction (V81).

| Question | `update_state` | Revocation worker | Coverage sweep | Materialize |
|---|---|---|---|---|
| 1. Does the item carry what a stream consumer needs? | Partly: the value and fence, not coverage, which lives in the entitlements table. | Same. | Same. | Yes for the entry; not coverage. |
| 2. Does every side effect hang on a committed transition? | Yes, except the fail-closed `DisableRule` and the F8 reapply, which only apply stored state or narrow delivery. The rematerialize invoke follows the committed enable and can only create a DISABLED rule. Rejections stay on the Failed event path. | Yes, except the F3 and fail-closed `DisableRule`, which narrow delivery only. | Yes, except drift repairs, which apply stored state, and the fail-closed `DisableRule`. | The rule call precedes its merge, as today; F9 removes `enabled` from the merge of an existing entry, and a corrective `PutRule` DISABLED follows a merge that returns stored `enabled: false` (V75). |
| 3. Can it be idempotent on a stream event ID? | Rule calls are idempotent by value. | Same. | Same. | `PutRule` and `PutTargets` are idempotent by name. |
| 4. Does it tolerate seconds of stream latency? | The update is asynchronous, but revocation would lag. | No: revocation must disable promptly. | Not applicable: scheduled. | Not applicable: invoked by the handler. |
| 5. Can a consumer meet the 24-hour retention bar? | Yes in principle. | Yes in principle. | Not applicable. | Not applicable. |
| 6. Does an inbound envelope give durability? | Yes: the SQS command, 3 receives, DLQ; F8 makes a redelivery repair a late call. Under C6 the DLQ is terminal: nothing redrives it, and replay is a new command through the API. | Yes: the revocation message, 3 receives, DLQ. | No envelope; the schedule is the backstop. | The invoking handler's envelope. |
| Classification (index value) | STAY | ENVELOPE-DRIVEN | STAY | ENVELOPE-DRIVEN |

Failure walks recorded per producer: a crash after commit and before the rule call (redelivery converges); a late `EnableRule` after a newer disable (the late call's own reread converges, or a superseded redelivery reapplies, or the sweep repairs); a failed or timed-out `EnableRule` (fail-closed disable); a read failure after an enable (fail-closed disable); a failed fail-closed disable (`FailClosedIncomplete`, redelivery or sweep; unrecoverable while EventBridge or DynamoDB is down, accepted as V68); a timed-out rematerialize invoke (rule DISABLED, redelivery repeats it); a FAILED environment whose rule stayed enabled (the worker and sweep disable it when coverage is absent); and, for materialize, a concurrent newer command (the merge leaves its `enabled`, and the handler converges); an extender or activation call with a stale `enabled: true` (the merge returns false, and materialize puts the rule DISABLED; a crash between the two leaves the rule enabled until the sweep repairs it, or, for a self-subscription, the next command); a late materialize after its caller gave up (it stops at `deadlineEpochMs`); and the F3 walk in [Time bounds](#time-bounds-and-retries).

Follow-up IDs in the records: V6 (alarm routing beyond C3), V21 (worker failure metric), V24 (rule-call headroom), V25 and V28 (resumable sweep), V34 (fail-closed metric), V44 (self-subscription late call), V78 (queue receive and purge policy), materialize compensation and the repin race.

Rejected alternative: a stream-driven rule applier on the event-streams table. Coverage lives in another table, so the applier would need its own entitlement reads. Stream lag would delay revocation. And it would race the update handler's own rule calls instead of replacing them.

## Observability

- **Correlation.** Every reconciler log line carries the producer role, consumer, producer, schema, environment, attempt and outcome, plus the trigger: the SQS message ID (the caller's `requestId`) for updates, the revocation ID and entitlement ID for the worker, and the Lambda request ID for the sweep. Update lines also carry `commandAt` and `commandAtSource` (`request` or `legacy`). A superseded line adds `storedCommandAt` and the stored value, and every fence commit logs the time it wrote (V36). Fence-commit and superseded lines also carry the principal ID and authentication mechanism from the message attributes, so a forged or replayed command can be traced to its sender (V80). The update passes its SQS message ID to materialize as `triggerId`, which materialize logs.
- **Named outcomes.** `converged`, `superseded`, `not_entitled`, `recorded`, `rematerialized`, `rematerialization_failed`, `rule_missing`, `fail_closed_disabled` and `fail_closed_incomplete`. A metric and alarm on the fail-closed outcomes (V34) and a retry metric are follow-ups.
- **Structured fields.** The metric filters key on the message text and on JSON fields (`outcome`, `scanComplete`, counts), never on text inside the message. Log-capture tests assert both, so a rename breaks a test instead of an alarm.
- **`EntitlementCoverageSweepErrorsAlarm`.** `AWS/Lambda` `Errors` for the sweep function, at least 1 in a one-hour period. A persistent candidate failure keeps it in alarm until fixed, which is intended.
- **`EntitlementCoverageSweepMissedRunAlarm`.** A metric filter `{ $.fields.message = "coverage sweep finished" && $.fields.scanComplete IS TRUE }` in namespace `Konductor/Entitlements` publishes `EntitlementCoverageSweepCompleted`. The alarm uses Period 3600, EvaluationPeriods 2, DatapointsToAlarm 2, `LessThanThreshold` 1 and `TreatMissingData: breaching`, so it fires when no run finishes its scan for two hours. A run that finishes its scan with failed candidates counts as a run; the errors alarm reports it (V61).
- **`EntitlementCoverageSweepDurationAlarm`.** `AWS/Lambda` `Duration` maximum above 200 000 ms in a one-hour period: the early warning that the run is approaching its 300 s timeout (C5).
- **`EntitlementCoverageSweepRuleRepairsAlarm`.** A metric filter on `coverage sweep repaired rule` publishes `EntitlementCoverageSweepRuleRepairs`; the alarm fires at a sum of at least 1 in an hour (F7, V31).
- **Routing (C3).** The errors and missed-run alarms set `AlarmActions` and `OKActions` to `!If [NotificationsEnabled, [!Ref PlatformNotificationsTopic], !Ref AWS::NoValue]`. `PlatformNotificationsTopicPolicy` gains a statement that lets `cloudwatch.amazonaws.com` publish, with `aws:SourceArn` limited to those two alarm ARNs. The topic is not KMS-encrypted, so no key policy changes. The duration, rule-repair and drift alarms, and the existing alarms, stay without actions; their routing is a follow-up.
- **Alarm descriptions.** Each new alarm's `AlarmDescription` names the runbook section by URL and gives the Logs Insights query that lists the summary or repair lines, with the `reason` values from the sweep flow.
- **Existing alarms.** The revocation DLQ depth, worker errors, stream consumer iterator age and sweep drift alarms stay (`konductor-core-stack.yaml` 767–864). The worker errors alarm counts failed invocations only, so it does not see per-record failures reported as batch item failures (V21, follow-up). `SubscriptionsDlqDepthAlarm`'s description changes from "inspect and replay" to point at the runbook section (V35).
- **Owners and runbook.** Platform operators own the new alarms, the revocation alarms and `SubscriptionsDlqDepthAlarm`. A new operations page, `docs/operations/entitlement-revocation.md`, covers each alarm: what it means, which log lines to read, and what to do. It also covers: who has access and whom to escalate to; checking after each deploy that a test alarm state reaches the topic; an "Entitlement store outage" section (what fails closed, what recovers by itself, the accepted `FailClosedIncomplete` window); redriving the revocation DLQ; rerunning the sweep; replaying a `SubscriptionsDlq` message by resending its body through the API, since redrive is denied; finding a late rule caller in CloudTrail; clearing a bad `stateCommandAt` entry with an audit note; draining `SubscriptionsQueue` before the first deploy and before a roll-forward after a rollback; and the rollback note from [Data](#data). It is linked from the operations index and from `docs/architecture/entitlements.md`.
## Test impact

Every behaviour below starts as a failing test (`docs/development/testing.md`). Existing assertions that the change contradicts are changed first, so they fail for the expected reason, never loosened to pass.

- **Preparatory refactors (no behaviour), first.** Handler tests build `LambdaContext::default()`, whose deadline is 0. Change the test helpers of the three handlers to a future deadline, like `sqs_event_with_deadline` in publish-events, and keep every existing test green (V47). Split `update_state` and add the `streams_db` merge submodule with the tests unchanged.
- **Mocks.** Tests use request matchers that check expressions, conditions and values, and a stateful DynamoDB mock that evaluates the condition against its current item, so race and conflict tests exercise the real conditions.
- **Shared helpers:** the SDK timeout helper sets a 3 s operation and 1 s attempt timeout; a `StalledHttpClient` test, modelled on `publish-events-admission` `handler.rs` 2991–3060, shows a hung call ends at the operation timeout.
- **Reconciler:** a conflict retries the same intent and commits after a reread; eight conflicts return `SubscriptionTransitionConflict`; post-call disagreement converges to a newer stored state; a read failure after an enable disables without a commit; a failed or timed-out `EnableRule` disables; a failed fail-closed disable returns `FailClosedIncomplete`; with an injected `RemainingTime`, less than 16 s left makes no rule call while the fail-closed disable still runs; backoff stays within its bounds, using an injected `JitterSource`; `ResourceNotFoundException` on a disable converges; a malformed stored fence entry returns `MalformedCommandFence`.
- **Command time:** `command_time` returns `Accepted` for a valid value and `Legacy` without the attribute, and `InvalidCommandTime` for a malformed `RequestTimeEpoch`, a missing or malformed `SentTimestamp`, an overflowing sum and a value more than 5 s after `SentTimestamp` (V49a, V52).
- **Update handler:** an older command is superseded, and a single-environment command emits Failed and acknowledges; a superseded or not-entitled command on an environment with a rule applies the stored effective state (F8), and on a non-active environment without a rule makes no call; a superseded enable with absent coverage reports not entitled (V40); an equal-time redelivery reapplies its rule call; an equal time with a different value is superseded; an already-stored value still writes the fence; a multi-environment command omits its superseded environment; an invalid command time emits Failed with no write; a legacy message is superseded when a fence exists and commits without one otherwise; a coverage read failure before any rule call returns the record with no rule call; a read failure after an enable disables, fails the record, and on the final receive emits Failed "retries exhausted", with the receive-count limit read from its environment variable (V46); a revocation during phase 2 makes Succeeded carry `enabled: false` (Q4, V49b); a missing map uses the whole-map variant, and two first commands racing on a missing map end with one nested-path commit or a superseded outcome (V49c).
- **Rematerialization (V55):** the invoke request carries `enabled: false`, `triggerId` and `deadlineEpochMs`, on a client with one attempt; with less than 19 s left there is no invoke; an invoke error or timeout is retryable with no rule call; a stored status of ACTIVE after the invoke leads to a gated `EnableRule` after a coverage reread; AWAITING_PROMOTION or FAILED ends with `Rematerialized` and the `materialization` key; an enable of a FAILED environment whose value is already stored still rematerializes; a newer disable committed during the invoke is not overwritten (F9).
- **Materialize (V57, V74–V76):** the path merge is tried first with no read, under `attribute_exists`, without `enabled`, returning `ALL_NEW`; on its condition failure the whole entry is written with `enabled` under `attribute_not_exists`; a second failure reports FAILED without a third call; a stored `enabled: false` after a rule put ENABLED issues `PutRule` with state DISABLED; a passed `deadlineEpochMs` stops before `PutRule`, and one that passes after `PutRule` stops before the merge; `enabled: false` creates the rule DISABLED and skips coverage; `Outcome.status` round-trips through `MaterializeStatus`. The assertions at `streams_db.rs` 630–675 and the `merge_rule` matcher at `handler.rs` 563–572 change first. Extender tests cover the absent-entry path, an AWAITING_PROMOTION entry whose stored value turned false, and an unknown status counted as failed. Activation tests cover a PENDING entry whose stored value turned false.
- **Authorization (V73):** a store error in `authorize_checked` makes the update retryable with no write and no "unauthorized" event; `authorize` still denies on a store error for its other callers.
- **Stream status (V71):** worker and sweep disable an uncovered rule on a FAILED and on a PENDING stream, never enable a rule on a stream that is not ACTIVE, and skip REMOVED streams.
- **After an own enable (V72):** an uncovered reread with less than 16 s left, a `DescribeRule` error, the attempt budget and a deadline before the loop back each end in the fail-closed disable; the slow-read walk ends with the rule disabled and time left.
- **Rematerialization coverage (V79):** coverage lost during the invoke converges disabled with no `EnableRule`; an unknown stored status is `RematerializationFailed`.
- **Logging (V80):** fence-commit and superseded log lines carry the principal fields.
- **Worker:** `redrive_disables_an_environment_whose_disabled_intent_already_committed` replaces the assertion at `handler.rs` 353; an entitlement read failure disables without a commit and fails the record, reading coverage once per candidate stream; an F3 disable with less than 4 s left is skipped and the record fails; a FAILED environment with an uncovered rule is disabled and is never enabled; a missing rule converges; a read failure after an enable disables and fails the record while the other candidates finish (V46); a conflict from another environment rereads and continues; one candidate's failure leaves the others reconciled; more than four records wait for a slot and a record that cannot get one in time fails; a task still running at the cutoff is aborted and reported; a panicking task becomes a batch item failure for its own `messageId`. The Q6 test sends both producers' records in one batch and holds one record's call; it passes because each record runs in its own spawned task (V48). The tests at lines 276 and 975 need fixtures that change between reads, not looser call counts.
- **Sweep:** `DescribeRule` with no drift makes no rule call; drift on a user-disabled environment calls `DisableRule` and logs the repair; state `ENABLED_WITH_ALL_CLOUDTRAIL_MANAGEMENT_EVENTS` counts as enabled; a FAILED environment's enabled rule is disabled when uncovered and never enabled; a missing rule counts `ruleMissing`; a `DescribeRule` failure fails the candidate and the scan continues; coverage is read fresh before an `EnableRule` and before a disabled-intent commit; a read failure after an enable disables, then aborts; a non-read failure continues the scan and fails the run; drift is logged only when the count is above zero; log-capture tests check the summary line's fields for each `reason`.
- **Templates:** Python template tests check `RequestTimeEpoch` in both OpenAPI request templates. The Rust surface tests in `lib/konductor-common/tests/api_surfaces.rs` (beside 1464–1497) check `SubscriptionsQueue` visibility 180; the shared receive-count value; the queue policy on both queues and its two principal ARNs; the four sweep alarms and three metric filters with the missed-run parameters; the conditional `AlarmActions` and `OKActions` on the errors and missed-run alarms and no actions on the others; the alarm descriptions' runbook links; the topic policy statement and its source ARNs; the sweep's `EventInvokeConfig` and `DescribeRule` permission; the new `SubscriptionsDlqDepthAlarm` description; and that `KonductorApiSqsRole`'s trust policy allows only `apigateway.amazonaws.com` with no `Condition` (V77 reversed).

## Code layout

`update_state.rs` has about 527 production lines. It becomes `update_state/mod.rs` (orchestration), `update_state/command.rs` (`command_time` use, receive count and request checks) and `update_state/report.rs` (mapping `TransitionOutcome` and `UpdateFailureReason` to events). The crate already has `outcome.rs` and `validate.rs`, so the new modules avoid those names (V54, V70). `UpdateFailureReason` is an enum covering every reason the handler emits, including the new ones; its `Display` gives the exact strings in [Outcomes of an update command](#outcomes-of-an-update-command) (V53). The `Rematerializer` implementation lives in `update_state/rematerialize.rs`. In `konductor-common`, `streams_db.rs` gains a submodule for the materialize merge variants, and `grant_engine.rs` gains `authorize_checked`. The materialize `handler.rs` has about 410 production lines; create mode moves to `create.rs` beside `repin.rs`, leaving routing in `handler.rs` (V82).
## Perspectives

| Perspective | Applies | Why |
|---|---|---|
| Security | yes | Controls cross-domain delivery authorization, a trust boundary on queued commands and shared rule state. |
| Data and privacy | no | Adds no personal data collection, storage, logging or deletion. |
| Failure handling | yes | Changes conditional writes, network calls, retries, deadlines and recovery. |
| Observability | yes | Adds alarms, routing and diagnostics for conflicts, exhaustion, repairs and sweep runs. |
| Agent experience | no | Adds no agent-facing tool or workspace. |
| API standards | yes | Changes the queued command's request template and the outcome events callers rely on. |
| Side-effects durability standard | yes | Changes DynamoDB and EventBridge ordering and recovery, including materialization's merge. |
| Testing standard | yes | Requires test-first interleaving, deadline control and retry regressions. |
| Rust repository conventions | yes | Changes Rust handlers and adds shared reconciliation code and types. |

## Decisions summary

### Iteration 1: order commands with `updatedAt` plus a per-environment command fence

- Choice: keep `updatedAt` as the conditional-write fence, and add the per-environment command time described in [Command fence](#command-fence).
  - Drivers: F1, F2, Q1, Q2, Q3, C1.
  - Rejected: per-environment lock items, because leases add timeout and stale-owner failures and serialize work that optimistic writes do independently.
  - Rejected: failing the command on any conflict, because a change to an unrelated environment of the same item would fail the user's command.
  - Rejected: last delivered wins, because a redelivered or late older command overwrites a newer one (V1).
  - Rejected: a FIFO queue, because C1 forbids a new queue and changing the queue type replaces it.
  - Rejected: `SentTimestamp` as the command time, because it records the enqueue, not the acceptance, and AWS documents that a DLQ redrive gives a message a new enqueue time, so a redriven old command would look new if redrive were ever allowed again (V37).
  - Drawback: a new persisted field, a request-template change in two OpenAPI files, a new superseded outcome, a write for every repeated identical command, and ordering by millisecond timestamps from API Gateway hosts whose clocks can differ slightly.
  - Assumes: `$context.requestTimeEpoch` is the request's acceptance time in epoch milliseconds, as API Gateway documents; DynamoDB conditional `UpdateItem` and strongly consistent `GetItem` behave as documented and as the code already uses them. Since C6 denies DLQ redrive, the design no longer depends on whether a redrive keeps message attributes.

### Iteration 2: bound reconciliation by attempts and by time

- Choice: at most eight conflict or disagreement attempts per environment with full-jitter backoff, inside a per-invocation deadline with a reserved 16 s slice, and SDK operation timeouts of 3 s.
  - Drivers: Q3, Q4, Q6, Q7, C4.
  - Rejected: one post-call check, because a third transition can complete between that check and a corrective call.
  - Rejected: an unbounded loop, because sustained writes could use up the Lambda lifetime with no controlled outcome.
  - Rejected: a deadline alone, because a hot conflict loop would burn calls until the deadline.
  - Rejected: the earlier 5 s margin with 5 s operation timeouts, because the work after the check can take 20 s or more, and the gate would skip the fail-closed disable exactly when time is short (V27).
  - Drawback: under sustained contention, or when the initial reads are slow, a command ends as a retry or as Failed "retries exhausted" instead of completing; a 3 s operation timeout fails calls that a longer timeout would have finished.
  - Assumes: `EnableRule` and `DisableRule` are idempotent by value, as their existing use relies on. The attempt count, timeouts and slice are estimates, not measurements.

### Iteration 3: fail closed on the rule, not on the intent

- Choice: when coverage cannot be read, or an `EnableRule` result is unknown, change only the rule, as each producer's policy says, and keep desired state as the user set it.
  - Drivers: F1, F3, F4, Q5.
  - Rejected: committing disabled on a read error, because nothing re-enables the subscription afterwards (V2; `docs/operations/access-administration.md` line 164).
  - Rejected: failing without disabling, because unauthorized delivery would continue during an entitlement-store outage.
  - Rejected: the sweep disabling on a read error, because one transient failure would disable subscriptions in bulk.
  - Rejected: treating a failed `EnableRule` as not applied, because EventBridge can apply a call whose response the client never received (V26).
  - Drawback: during an entitlement-store outage, covered deliveries pause until a redelivery or the next sweep restores them.

### Iteration 4: process up to four worker records at a time

- Choice: the worker runs each record of a batch in its own task, at most four at a time.
  - Drivers: Q6, C2.
  - Rejected: `BatchSize: 1`, because with two concurrent invocations a single held record would block half of the worker's capacity.
  - Rejected: unbounded concurrency, because ten records in each of two invocations would burst EventBridge control-plane calls and conditional conflicts on shared items.
  - Rejected: futures polled in one task, because one blocked call then stalls the records polled by the same task, and the Q6 test could not show progress (V48).
  - Drawback: records of one batch can interleave on the same item, which raises conditional conflicts (the reconciler absorbs them), and four held records still block the rest of their batch.
  - Assumes: four is an estimate, not a measurement.

### Iteration 5: caller-visible outcomes and the sweep's reach

- Choice, made by the user on 2026-12-20: omit superseded environments from a partly applied command's Succeeded event (F5); retry a failed coverage read through SQS (F6); have the sweep reach user-disabled environments (F7, revised in Iteration 6).
  - Drivers: F2, F5, F6, F7, Q3.
  - Rejected: marking superseded environments in the Succeeded event, because it adds an event field for a case the logs already record.
  - Rejected: failing at once on a coverage read error, because it makes the caller resend after a brief outage. It was carried over from the wrong direct-call draft.
  - Rejected: leaving user-disabled environments alone, because a late `EnableRule` from a crashed handler would keep delivering until the user acts.
  - Drawback: callers cannot see from the event that an environment was skipped, and a coverage outage delays the outcome by up to three receives.

### Iteration 6: repair late calls everywhere, and make every repair visible

- Choice, made by the user on 2026-12-22:
  - F8: a superseded or not-entitled command still converges active environments to their stored effective state, with no commit and the same outcome event.
  - F9: rematerialization stops writing `enabled`; the handler converges after it returns.
  - F7 revised: the sweep reads each rule's actual state and calls only on drift, logging, counting and alarming each repair.
  - C4 and Q7: visibility 180 s, 3 s operation timeouts and a reserved slice for the work after the deadline check.
  - C5 and C3 revised: a summary on every exit, a 200 s run-time alarm, and routing of the errors and missed-run alarms to the platform notifications topic. I presented routing and alarm-state-only as equal options; the user chose routing.
  - Drivers: F7, F8, F9, Q3, Q7, C3, C4, C5.
  - Rejected: leaving superseded redeliveries without a rule call, because a late `EnableRule` followed by a crash is then never repaired for self-subscriptions, and only after up to an hour for others (V26, V44).
  - Rejected: fencing the materialize merge with the command time, because materialization does not receive the command time and its other callers have none; leaving `enabled` to the fenced commit gives one owner.
  - Rejected: an unconditional `DisableRule` on every user-disabled environment every hour, because repairs cannot be told apart from no-ops (V31) and it spends rule-call budget the worker needs (V24).
  - Rejected: alarm state only, by the user's choice.
  - Drawback: one extra `DescribeRule` per active environment per sweep run; up to four more alarms and a topic policy statement to maintain; materialization's merge becomes several attribute paths instead of one value.
- Choices I made while applying the second review: reject a command time later than `SentTimestamp` + 5 s (V22); treat a message without `RequestTimeEpoch` as older than any recorded command (V37); give the sweep no asynchronous retries (V29); let a worker record use the whole invocation instead of a fixed 30 s share (V28, partly); report not entitled instead of superseded when a superseded enable lacks coverage (V40).

### Iteration 7: close the third review's gaps

- Choice, made by the user on 2026-12-22: a queue policy on `SubscriptionsQueue` and `SubscriptionsDlq` that denies `sqs:SendMessage` to every principal except `KonductorApiSqsRole`, with replay through the API (C6, V58); and acceptance of the residual window in which a fail-closed disable cannot finish while EventBridge or DynamoDB is down (V68).
  - Drivers: F2, F4, C6, Q5.
  - Rejected: also allowing an operator redrive role, because it adds a second trusted sender that can set any command time, and a resend through the API already records an honest one.
  - Rejected: deferring the policy, because the fence makes a forged command worse than before: it locks the owner out instead of being overwritten by the owner's next command.
  - Drawback: operators cannot redrive `SubscriptionsDlq`; a replay needs the caller, or an operator acting for them, to resend through the API.
  - Assumes: SQS moves a message to the DLQ itself, so the DLQ's deny does not block that move. The publish queue policy is precedent for the source queue only; this is untested by a proof of concept.
- Choices I made while applying the third review:
  - Rematerialize with `enabled: false` behind the deadline gate, then enable through phase 2 (V55). Rejected: gating the existing `enabled: true` invoke, because a timed-out invoke can still enable the rule after the caller gave up, outside any fail-closed path.
  - Reach every environment with a rule, ACTIVE or FAILED, and only ever disable a FAILED one (V56). Rejected: ACTIVE only, because a FAILED environment can keep an enabled rule, and today's revocation already disables it.
  - Two materialize merge variants keyed on whether the entry exists (V57). Rejected: always requiring the entry, because the extender and the workflows materialize new environments.
  - Decode the fence in `commit.rs` from the raw item, leaving `EventStream` unchanged (V59). Rejected: adding the field to `EventStream`, because `item_to_stream` returns an `Option` shared by three readers and cannot report a malformed entry.
  - A worker cutoff 1 s before the deadline and gated F3 disables (V60); `scanComplete` for the missed-run alarm and OK notifications (V61); an injected `RemainingTime` and a shared SDK timeout helper (V62); separate failure types per producer (V63).
  - Drawback: rematerialization makes two passes, so enabling a FAILED environment needs more of the 30 s budget and more often ends as a retry.

### Iteration 8: close the fourth review's gaps

- Choices I made while applying the fourth review, within the user's requirements:
  - Reach every cross-domain stream that is not REMOVED and only disable on a stream that is not ACTIVE (V71). Rejected: ACTIVE streams only, because activation marks a whole stream FAILED while rules stay enabled.
  - Send every non-converged exit after an own enable to the exempt fail-closed disable, and loop back only with 22 s left (V72). Rejected: gating the corrective disable, because the gate then leaves an enabled rule exactly when time is short.
  - `authorize_checked` beside `authorize` (V73). Rejected: changing `authorize` for every caller, because its other callers rely on the fail-closed deny.
  - Try the path merge first with no read (V74). Rejected: granting materialize `GetItem`, because a read-then-write still races and the condition already tells the cases apart.
  - Correct a stale enable with `PutRule` DISABLED from the merge's `ALL_NEW` (V75). Rejected: granting materialize `DisableRule`, because `PutRule` already sets the state; and fencing the extender's call, because it has no command time.
  - `deadlineEpochMs` and one invoke attempt (V76); `aws:SourceAccount` (V77, later reversed because API Gateway does not send it for integration credentials); a fresh coverage read after the invoke (V79); principal fields in the fence logs (V80).
  - Not adopted: denying receive, delete, purge and move-task on the queues (V78), because C6 covers `SendMessage` only and replay needs DLQ reads. It is a follow-up.
  - Drawback: materialize gains a second `PutRule` and a deadline check; worker and sweep read more streams per run.
## Departures from existing patterns

- The worker's coverage helper returns a Boolean that treats errors as uncovered (`revoke.rs` 99). The design returns `Result<Coverage, ControlPlaneError>` so each producer applies its own policy.
- The other SQS handlers process records in sequence. The worker runs up to four at a time, for Q6.
- The current `update_state` record says a conflict fails the command for SQS retry. The design rereads and retries within the invocation, and fails only when the attempt budget or deadline runs out.
- The current sweep record says explicitly disabled environments stay untouched. The sweep now reads their rules and repairs drift.
- The fail-closed, F3, F8 and drift-repair rule calls happen without a commit, unlike rubric question 2. They only narrow delivery or apply stored state.
- Materialization stops owning the `enabled` flag of an existing entry; the fenced commit owns it.
- The worker and sweep reach FAILED environments, which other code treats as having no rule.
- `SubscriptionsQueue` joins the publish queue in denying senders other than its one writer, so its DLQ can no longer be redriven from the console.

## Review findings

| Finding | Status | Where the design addresses it |
|---|---|---|
| V1–V5, V7–V18, V20 | Handled | First review; see the sections above |
| V6 no AlarmActions | Partly: errors and missed-run alarms routed (C3) | Observability; the rest is a follow-up |
| V19 queue has no SendMessage policy | Handled (C6) | Containers: `subscriptions-queue`; Command fence |
| V21 worker failures never raise Lambda `Errors` | Open: follow-up | — |
| V22 forged future command time | Handled | Command fence: upper bound; runbook |
| V23 not-entitled redelivery leaves a late enable | Handled | F8; outcomes table |
| V24 shared rule-call budget | Partly: drift-only sweep calls | Remaining headroom is a follow-up |
| V25 sweep scale | Partly: duration alarm and summary (C5) | Resumable scan is a follow-up |
| V26 late enable plus superseded redelivery; failed `EnableRule` | Handled | F8; failure-handling table; logic flow edge `apply-enable-error` |
| V27 deadline margin | Handled | Time bounds: reserved slice, Q7 walk |
| V28 worker and sweep progress | Partly: whole-invocation records | Sweep cursor is a follow-up |
| V29 sweep asynchronous retries | Handled | Sweep flow: `MaximumRetryAttempts: 0` |
| V30 duplicate delivery | Handled | Visibility 180 s; F8 |
| V31 drift repairs invisible | Handled | Sweep flow step 3; rule-repair alarm |
| V32 alarms route nowhere | Handled | Observability: routing (C3) |
| V33 no summary on error | Handled | Sweep flow step 7; missed-run filter on `outcome=ok`; duration alarm |
| V34 fail-closed has no signal | Partly: named outcome in logs | Metric and alarm are a follow-up |
| V35 SubscriptionsDlq runbook | Handled | Observability: runbook and alarm description |
| V36 superseded lacks context | Handled | Observability: correlation fields |
| V37 legacy message redriven from the DLQ | Handled; C6 now also denies redrive | Command fence: legacy rule |
| V38 rollback with the fence | Handled | Data: rollback walk; runbook |
| V39 "retries exhausted" contract | Handled | Contract changes |
| V40 superseded reason misleads | Handled | Outcomes table |
| V41 contract classification and documents | Handled | Contract changes |
| V42 edge label "RejectEnable" | Handled | design.json edge `update-reconciler` |
| V43 materialize merge overwrites `enabled` | Handled | F9; Data: materialize merge |
| V44 self-subscription late call | Handled by F8, with a remaining gap | Unresolved questions |
| V45 side-effect record shape | Handled | Side effects and durability |
| V46 per-producer F4 tests | Handled | Test impact |
| V47 test deadlines | Handled | Test impact: preparatory refactor |
| V48 Q6 test mechanics | Handled | Iteration 4; test impact |
| V49 round-trip, Q4 payload and race tests | Handled | Test impact |
| V50 typed error gaps | Handled | Transition reconciler: errors and per-producer failure types |
| V51 `Producer` carries intent and policy | Handled | Transition reconciler |
| V52 `StateCommandTime` | Handled | Transition reconciler; Data |
| V53 outcome and reason types | Handled | Transition reconciler; Code layout |
| V54 split `update_state` | Handled | Code layout |
| V55 rematerialization enables outside F4 and the gate | Handled | Transition reconciler: rematerialization; Time bounds |
| V56 FAILED environment with an enabled rule skipped | Handled | Containers; revocation and sweep flows; failure-handling table |
| V57 materialize merge breaks absent entries | Handled | Data: materialize merge; Test impact |
| V58 forged command inside the 5 s bound | Handled | C6 queue policy; Command fence |
| V59 malformed fence entry dropped by `item_to_stream` | Handled | Data; `MalformedCommandFence` |
| V60 unbounded worker F3 disables | Handled | Revocation flow steps 5–6; Time bounds |
| V61 persistent candidate failures latch routed alarms | Handled | Sweep flow step 7; Observability |
| V62 deadline and timeouts untestable | Handled | `RemainingTime`; SDK timeout helper; Test impact |
| V63 `AbortRun` visible to every producer | Handled | Transition reconciler: per-producer failure types |
| V64 repin writer; `DISABLED` only; fresh coverage before enable | Handled; repin race is a follow-up | Context; sweep flow step 3 |
| V65 `DescribeRule` failure; multiple outcome events; fresh coverage before commit | Handled | Failure-handling table; Outcomes; sweep flow step 2 |
| V66 structured fields, runbook, `triggerId` | Handled; retry metric is a follow-up | Observability |
| V67 correlation limits, exact reasons, goal scope, visibility contract | Handled | Contract changes; Outcomes; Goals |
| V68 residual `FailClosedIncomplete` window; follow-up IDs | Accepted by the user; IDs added | Goals; Side effects |
| V69 missing tests, matchers, sequencing | Handled | Test impact |
| V70 command-time signature, backoff reuse, sweep enums, split, doc comments | Handled | Transition reconciler; Time bounds; Code layout |
| V71 FAILED and PENDING streams skipped | Handled | Context: stream status; Containers; revocation and sweep flows |
| V72 corrective disable after an own enable gated | Handled | Phase 2: after an own enable; failure-handling table; Q7 walks |
| V73 authorization store error acknowledged as unauthorized | Handled | `authorize_checked`; failure-handling table; update flow step 4 |
| V74 materialize cannot read the entry | Handled | Data: materialize merge |
| V75 extender and activation pass a stale `enabled` | Handled | Data: stale `enabled`; Containers; Side effects |
| V76 late materialize after the caller gives up | Handled | Rematerialization step 2; Time bounds |
| V77 trust policy lacks `aws:SourceAccount` | Reversed: the condition would block API Gateway, so the trust policy keeps no source condition (user, 2026-12-23) | Goals; Containers: `api-gateway`; Test impact |
| V78 deny receive, delete, purge and move-task | Open: follow-up, outside C6 | Unresolved questions |
| V79 coverage can change during the invoke | Handled | Rematerialization step 4 |
| V80 principal missing from fence logs | Handled | Observability: correlation |
| V81 variant table, F3 walk, extender record, terminal DLQ | Handled | Data; Time bounds; Side effects |
| V82 status types, change ID, tokio, native async, split | Handled | Transition reconciler; Side effects; Code layout |

## Unresolved questions and follow-ups

- Whether SQS's own move of a message to `SubscriptionsDlq` is unaffected by the DLQ's deny policy. AWS performs that move itself, not through a principal's `SendMessage`, but no proof of concept has confirmed it here.
- Denying `ReceiveMessage`, `DeleteMessage`, `PurgeQueue` and `StartMessageMoveTask` on the two queues to every principal except the consumer and operators (V78).
- Notification routing for the duration, rule-repair and drift alarms and the existing alarms (V6 remainder).
- A worker failure metric (V21), a metric and alarm on fail-closed outcomes (V34), and a retry metric.
- Rule-call headroom for the worker when update traffic or the sweep throttles EventBridge (V24 remainder).
- A resumable sweep scan with a saved cursor (C5 follow-up, V25 and V28 remainder).
- Self-subscriptions whose command ends in "retries exhausted" after a late `EnableRule`: the sweep skips them, so the rule stays different from the stored state until the next command (V44 remainder).
- The repin race: repin reads the rule's state and writes it back, so a disable between the two is undone until the next sweep or command.
- Materialize compensation: a `DisableRule` when a step after `PutRule` fails.
- A machine-readable `code` and the `requestId` on the update outcome events, which needs a carrier beyond the 10-attribute limit.
- Whether four concurrent records, eight attempts, the 16 s slice and the 3 s timeouts suit production load. Nothing here measures them, because this environment has no live AWS.
