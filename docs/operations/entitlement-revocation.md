# Entitlement revocation and transition recovery

[Documentation home](../README.md)

Use this runbook for subscription state commands, entitlement revocation, the
hourly coverage sweep, and EventBridge rules that disagree with stored state.
The protocol and its accepted limits are explained in the
[subscription transition design](../architecture/revocation-transition-protocol/design.md).

## Access, ownership, and escalation

Platform operators own the alarms and recovery procedures on this page. They
need read access to CloudWatch alarms and logs, Lambda, DynamoDB, SQS, Step
Functions executions, and CloudTrail. Changing an alarm for the notification check, redriving the
revocation DLQ, invoking the sweep, or removing a command-fence entry also
requires the corresponding write permission. Documentation does not grant that
access.

Escalate to the platform on-call operator when an alarm remains active after
the first recovery attempt. Escalate entitlement-data or fencing problems to
the Konductor maintainers, and suspected forged commands or unexpected rule
callers to the security incident owner. Include the consumer, producer, schema,
environment, SQS message ID or revocation ID, and the relevant alarm period.

## Alarm map

### SubscriptionsDlqDepthAlarm {#subscriptionsdlqdepthalarm}

A subscription command exhausted its receives. Follow
[Replay a failed subscription command](#replay-a-failed-subscription-command);
never DLQ-redrive it.

### EntitlementRevocationDlqDepthAlarm {#entitlementrevocationdlqdepthalarm}

A revocation record did not converge. Follow
[Redrive the revocation DLQ](#redrive-the-revocation-dlq).

### EntitlementRevocationWorkerErrorsAlarm {#entitlementrevocationworkererrorsalarm}

The worker invocation failed. Read
[Revocation worker failures](#revocation-worker-failures); per-record batch
failures do not increment this alarm.

### EntitlementStreamConsumerIteratorAgeAlarm {#entitlementstreamconsumeriteratoragealarm}

Revocation stream records are accumulating. Check consumer errors and shard
progress, then use [Revocation worker failures](#revocation-worker-failures)
and [Redrive the revocation DLQ](#redrive-the-revocation-dlq).

### EntitlementCoverageSweepDriftAlarm {#entitlementcoveragesweepdriftalarm}

The sweep disabled stored intent because coverage was absent. Inspect
`sweep disabled uncovered subscription environments` and [Coverage sweep failures](#coverage-sweep-failures).

### EntitlementCoverageSweepErrorsAlarm {#entitlementcoveragesweeperrorsalarm}

The sweep returned an error, including persistent candidate failures. Follow
[Coverage sweep failures](#coverage-sweep-failures).

### EntitlementCoverageSweepMissedRunAlarm {#entitlementcoveragesweepmissedrunalarm}

No complete scan summary arrived for two hours. Follow
[Coverage sweep failures](#coverage-sweep-failures) and
[rerun the sweep](#rerun-the-sweep).

### EntitlementCoverageSweepDurationAlarm {#entitlementcoveragesweepdurationalarm}

The hourly run exceeded 200 seconds and is approaching its timeout. Inspect
the summary and [rerun the sweep](#rerun-the-sweep) only after the current
invocation ends.

### EntitlementCoverageSweepRuleRepairsAlarm {#entitlementcoveragesweeprulerepairsalarm}

The sweep changed at least one EventBridge rule to match effective state.
Inspect `coverage sweep repaired rule` and
[Find a late rule caller](#find-a-late-rule-caller).

The errors and missed-run alarms publish both alarm and recovery notifications
through `AlarmActions` and `OKActions` when platform notifications are enabled.
The duration, rule-repair, and drift alarms change alarm state only.

For sweep alarms, query the sweep log group for `coverage sweep finished`,
`sweep disabled uncovered subscription environments`, or `coverage sweep repaired rule`. Preserve the JSON
fields `outcome`, `reason`, `scanComplete`, `durationMs`, `scanned`, `checked`,
`intentDisabled`, `ruleRepairs`, `ruleMissing`, and `failed` in the incident
record. The alarm descriptions include the corresponding Logs Insights query.

## Verify alarm notifications after deployment

After each deployment, confirm that the platform notifications topic and its
subscriptions still receive alarm transitions. First check the alarm's current state with `aws cloudwatch describe-alarms`; alarm actions fire only on a state change. If the errors alarm is already in ALARM, wait for its genuine recovery
or use the missed-run alarm instead of hiding an operational signal. In the
same account and Region as the stack, temporarily transition an alarm that is
currently OK, then restore it:

```bash
aws cloudwatch set-alarm-state \
  --alarm-name <EntitlementCoverageSweepErrorsAlarm-name> \
  --state-value ALARM \
  --state-reason "post-deployment notification check"
aws cloudwatch set-alarm-state \
  --alarm-name <EntitlementCoverageSweepErrorsAlarm-name> \
  --state-value OK \
  --state-reason "post-deployment notification check complete"
```

Confirm both messages at the platform notification destination. If either is
missing, check that notifications are enabled, the alarm has `AlarmActions`
and `OKActions`, the topic policy permits CloudWatch from the two routed alarm
ARNs, and the SNS subscription is confirmed. Repeat the check with
`EntitlementCoverageSweepMissedRunAlarm` if only one route failed. Restore the
real monitoring state before closing the deployment check.

## Subscription update failures

A state update is a queued command, not a synchronous rule change. Its outcome
arrives as `UpdateSubscriptionSucceeded` or `UpdateSubscriptionFailed` on the
lifecycle bus. Read the subscription before retrying: a failed command can
already have committed some environments.

| Failure or outcome | Operator action |
|---|---|
| `superseded by a newer state change` | A newer command won. The handler still converges any existing rule to stored effective state; do not replay merely because the event says Failed. |
| `no covering entitlement for consumer ...` | Restore the intended entitlement or leave delivery disabled. A superseded enable can produce this reason when coverage is absent. |
| `invalid command time` | The command was acknowledged without a write. Under the queue admission policy this indicates an API mapping defect; inspect `RequestTimeEpoch` and `SentTimestamp`, then escalate. |
| Retryable failure before the final receive | SQS redelivers the command. No outcome event is expected yet. Inspect logs by SQS message ID, `commandAt`, and environment. |
| `retries exhausted` | The final approximate receive emitted Failed and the message moves to the subscriptions DLQ. Desired state may be partially committed; follow [Replay a failed subscription command](#replay-a-failed-subscription-command). |
| Read failure or failed `EnableRule` after a rule change | The reconciler attempts a fail-closed disable. Redelivery or the sweep repairs the rule after dependencies recover. |
| `FailClosedIncomplete` | EventBridge or DynamoDB remained unavailable during the corrective disable. This is the accepted residual window: an enabled rule may remain until redelivery or the next sweep succeeds. |
| Rematerialization returns AWAITING or FAILED | The Succeeded event includes the `materialization` payload. Resolve promotion or materialization errors; do not treat AWAITING as ACTIVE. |
| Late `EnableRule`, `DisableRule`, or `PutRule` | The command reread, superseded redelivery, worker, or sweep narrows the rule to effective state. Use [Find a late rule caller](#find-a-late-rule-caller) if drift recurs. |
| `MalformedCommandFence` in logs | A stored command-fence value is malformed and cannot safely order commands. Follow [Clear a bad command-fence entry](#clear-a-bad-command-fence-entry) before replaying. |

The receive count is approximate, so `retries exhausted` can occasionally be
missing or can precede a later successful attempt. A resend has its own
acceptance time and outcome event.

## Replay a failed subscription command

`SubscriptionsQueue` and `SubscriptionsDlq` accept `SendMessage` only from
`KonductorApiSqsRole`. Console and CLI redrive are denied. **Replay means a new
request to the original API route; never redrive `SubscriptionsDlq`.**

The queue carries three commands. The message's `HttpMethod` and `Resource`
attributes show which one failed. The numbered steps below replay a state
update. For a create or an unsubscribe, first read the subscription's item in
`konductor-event-streams` with a strongly consistent `GetItem`, because the API
does not return the attributes used here
([item format](../reference/data-model.md)). `createCommandAt`,
`removeCommandAt`, and `SentTimestamp` are all epoch milliseconds. If
`workflowStartedAt` is less than 150 seconds old, a workflow may still be
running: wait and read the item again.

The item shows only commands that have been processed, so a queued one can
change the subscription after you read it. Before replaying a create or an
unsubscribe, confirm with the consumer that it has sent no other create or
unsubscribe for this subscription since the failed command, and ask it to send
none until the replay finishes. If it has sent one, do not replay.

- **Create:** a new request counts as newer than every earlier unsubscribe, so
  it can bring back a subscription that the consumer has since removed. If
  `removeCommandAt` is the same as or later than the message's `SentTimestamp`,
  do not replay. If the subscription is `REMOVED`, confirm with the consumer
  that it is still wanted. If it is `ACTIVE`, there is nothing to replay. If it
  is `FAILED` and `createCommandAt` is later than `SentTimestamp`, a newer create
  failed with its own settings: replay only if the consumer confirms that the
  message's settings are still wanted. Otherwise, send a new authenticated
  `POST /subscriptions` request with the value of the message's `body` field as
  the request body. For a `PENDING` subscription, this starts activation again
  with the stored settings. After its `SubscribeSucceeded`
  event, read the item again once `workflowStartedAt` is gone or more than
  150 seconds old. If it is still `PENDING`, escalate and include the
  `activate-<new SQS message ID>` execution from the
  `konductor-activate-subscription` state machine.
- **Unsubscribe:** a new request removes whatever subscription has that ID,
  including one created after the failed command. If the subscription is already
  `REMOVED`, there is nothing to replay. Compare the item's `createCommandAt`
  with the message's `SentTimestamp`. If `createCommandAt` is later, do not
  replay. If either value is missing, escalate; `createdAt` is not a substitute
  ([why](../decisions/subscription-lifetimes.md#limits-that-remain)). Otherwise,
  if removal is still wanted, send a new authenticated
  `DELETE /subscriptions/{subscriptionId}` request with the `subscriptionId`
  from the message's `body` field.

1. Inspect the DLQ message body and attributes. Record the consumer, producer,
   schema, requested environments, original message ID, and failure logs.
2. Read the current subscription. Decide whether any environments still need
   the requested state; do not assume the DLQ body was never committed.
3. The SQS body is an envelope shaped as `{"body": <request JSON>}`. Send a
   new authenticated `POST /subscriptions/state` request through the OAuth API,
   using the value of the DLQ message's `body` field as the request body, not
   the outer SQS envelope. Do not copy SQS attributes into the request: API
   Gateway creates a new acceptance-time fence.
4. Confirm the new SQS message ID and its outcome event. Check effective state,
   not just the requested value, and check `materialization` when present.
5. Delete the inspected DLQ message only through the authorized operator path
   after the new command has converged and the audit record is complete.

The same rule applies to a failed execution of the activate or remove
subscription state machine: do not redrive it. It could change the rules of a
newer subscription ([why](../decisions/subscription-lifetimes.md#limits-that-remain)).
Read the item and get the same confirmation from the consumer as above, then
send a new request through the API only as follows.
The execution's start time is not a substitute for `SentTimestamp`, because the
command may have been accepted well before the execution started.

- **Activation:** send the create again only if the item is still `PENDING` and
  `removeCommandAt` is absent or earlier than `createCommandAt`. The new request
  starts activation with the stored settings.
- **Removal:** `removeCommandAt` holds the `SentTimestamp` of the newest
  unsubscribe. If the item is `REMOVED`, there is nothing to send. If
  `createCommandAt` is later than `removeCommandAt`, do not send it. If either
  value is missing, escalate. Otherwise, if removal is still wanted, send the
  unsubscribe again.

## Entitlement store outage

An entitlement read failure is not proof of revocation. The update handler
returns a retryable failure when authorization storage fails. The worker SHALL disable affected rules without committing a new desired state and SHALL fail
the record. In contrast, the sweep SHALL abort with reason
`entitlement_read_failed`, with no write and no enable; it attempts a
fail-closed disable of only a rule that the same sweep run had just enabled.
This behavior can temporarily interrupt delivery while preserving the stored
intent needed for recovery, without a transient sweep read error disabling
subscriptions in bulk.

If a post-enable read fails, or an enable has an unknown result, the reconciler
attempts a corrective `DisableRule`. If that disable cannot finish, the named
outcome is `FailClosedIncomplete`; the accepted window remains until a retry or
the next sweep can reach EventBridge and DynamoDB. There is no procedure that
can guarantee convergence while those services are unavailable.

After the entitlement store recovers, allow queued redeliveries and the hourly
sweep to converge. Rerun the sweep if the missed-run or errors alarm remains
active. Covered ACTIVE environments on ACTIVE streams can be re-enabled from
kept intent; FAILED environments and non-ACTIVE streams are never enabled by
the worker or sweep.

## Revocation worker failures

The worker processes records concurrently, but returns per-record batch item
failures. Consequently `EntitlementRevocationWorkerErrorsAlarm` does not see
every failed record. Search the worker logs by revocation ID, entitlement ID,
consumer, producer, and environment for `fail_closed_disabled`,
`fail_closed_incomplete`, and candidate errors.

A failed candidate does not stop unrelated candidates in the record. SQS
redelivers failed records up to the queue limit, then moves them to the
revocation DLQ. Duplicate delivery is safe: the worker rereads coverage and
stored state, applies only the effective state, and still calls `DisableRule`
when intent is already disabled. `ResourceNotFoundException` on a disable is
already converged.

If iterator age also rises, inspect the entitlement stream consumer before
redriving the worker DLQ: a stalled shard can prevent new revocation commands
from reaching the queue. Do not acknowledge or delete a record merely to make
the queue empty.

## Redrive the revocation DLQ

The revocation DLQ is different from the subscriptions DLQ: redrive is the
supported recovery after the underlying failure is fixed.

1. Inspect representative messages and worker logs; confirm entitlement and
   EventBridge access has recovered.
2. Start an SQS message move task from `EntitlementRevocationDlq` to
   `EntitlementRevocationQueue` using the authorized operator role:

   ```bash
   aws sqs start-message-move-task \
     --source-arn <EntitlementRevocationDlq-ARN> \
     --destination-arn <EntitlementRevocationQueue-ARN>
   ```

3. Watch worker logs, queue depth, and the next sweep summary. Repeat only for
   messages whose failure cause has been resolved; redelivery re-evaluates
   current coverage and can legitimately leave a re-granted rule enabled.

## Coverage sweep failures

Read the one `coverage sweep finished` summary emitted on every exit:

| `reason` | `scanComplete` | Response |
|---|---|---|
| `completed` | true | No error; investigate individual repair or drift lines if their alarms fired. |
| `candidate_failures` | true | Fix the named candidate errors; the errors alarm stays active while failures persist. |
| `entitlement_read_failed` | false | Follow [Entitlement store outage](#entitlement-store-outage). |
| `fail_closed_incomplete` | false | Restore EventBridge/DynamoDB access and rerun after the current invocation ends. |
| `deadline` | false | Inspect duration and candidate counts; rerun only after the timed invocation ends. |
| `scan_failed` | false | Restore table-scan access or capacity before rerunning. |

The schedule is the only automatic retry layer; asynchronous Lambda retries
are disabled. A scan with candidate failures counts as a completed run for the
missed-run alarm, so use the errors alarm and `failed` count as well.

A missing rule increments `ruleMissing` in both cases: it is converged when
effective state is disabled, and fails the candidate only when effective state is enabled. A repair log includes the actual rule state, effective state,
stored value, and coverage; use it to distinguish entitlement drift from a
late rule writer.

## Rerun the sweep

Do not start a second sweep while the current invocation is running. After it
ends and the failure cause is fixed, invoke the function asynchronously:

```bash
aws lambda invoke \
  --function-name <EntitlementCoverageSweepFunction-name> \
  --invocation-type Event \
  /tmp/entitlement-coverage-sweep-response.json
```

Watch for exactly one new terminal summary and confirm `scanComplete=true`,
`outcome=ok`, and zero unexpected `failed` and `ruleMissing` counts. The hourly
schedule remains the backstop if a manual run is unnecessary.

## Find a late rule caller

Search CloudTrail management events in the Konductor platform account, in the
core stack's Region, for `EnableRule`, `DisableRule`, and `PutRule` around the
repair timestamp. Filter on the rule name `{consumer}-{detailType}` and bus
`{org}-{env}-{producer}-event-bus`. The rule lives on that platform-account
bus; a same-named bus in the domain account is a different resource. `PutRule`
matters because materialize uses it for both rule creation and the
stale-enabled correction.

Compare `userIdentity`, source IP, AWS service principal, request ID, and
`eventTime` with the reconciler logs. Update logs carry the SQS message ID,
command time, principal ID, and authentication mechanism; worker logs carry
the revocation and entitlement IDs; sweep logs carry the Lambda request ID.
Materialize logs carry the update's `triggerId`. Escalate an identity outside
the expected Konductor roles rather than deleting evidence.

## Clear a bad command-fence entry

Use this only when a stored `stateCommandAt.<env>` value is malformed or
incorrectly blocks valid commands. A normal superseded outcome is not a reason
to clear the fence.

1. Open a change or incident record. Add an **audit note** containing the
   stream key, environment, old fence value and type, evidence that it is bad,
   the principal requesting removal, and approval.
2. Read `konductor-event-streams` with a strongly consistent `GetItem` and save
   the complete before image, `updatedAt`, and affected environment.
3. As an authorized platform operator, run `UpdateItem` with
   `REMOVE stateCommandAt.#env`, a condition on the observed `updatedAt`, and
   an expression attribute name for `#env`. Supply the exact stream key and
   environment; do not remove the whole `stateCommandAt` map.
4. Read the item again, attach the after image to the same audit note, and send
   a new API command if stored desired state still needs to change. The next
   accepted command writes a fresh fence.

Removing the fence intentionally allows older in-flight commands to compete
again. Drain the queue first when possible and never perform this repair as a
routine response to a superseded event.

## Deploy, rollback, and roll-forward

Before the first protocol deployment, drain `SubscriptionsQueue`: stop new
subscribe, unsubscribe, and state-update callers, then wait until all
subscribe, unsubscribe, and state-update messages are gone and both visible and in-flight message counts are zero. Do not purge accepted customer
commands. Resume all subscription write callers only after the new API
mapping, queue policy, and handler are deployed together.

Before a roll-forward after a rollback, drain `SubscriptionsQueue` the same
way; older code ignores the fence and writes around it, so a fence recorded
before rollback can be older than a command accepted during rollback. An
in-flight message timed between those versions can then overwrite that command;
draining alone does not remove the accepted stale-command overwrite window.
Record that window in the deployment or incident notes and verify effective
state after roll-forward.

Legacy messages without `RequestTimeEpoch` commit only when no fence exists.
When a fence exists they are superseded; replay them through the API rather
than moving them directly between queues.
