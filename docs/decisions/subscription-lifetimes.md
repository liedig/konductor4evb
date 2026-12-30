# Create and unsubscribe act on the subscription they were sent for

[Documentation home](../README.md)

- Recorded date: 2026-12-30
- Area: Event contracts and delivery
- Status: accepted

## Decision

A subscription ID can be used again, so the ID alone does not say which
subscription a queued command was meant for. Three rules now decide that:

1. **One clock.** `createdAt` is the time SQS accepted the create. An
   unsubscribe removes a subscription only if it was accepted at or after that
   time. Otherwise it changes nothing and reports `UnsubscribeSucceeded` with
   `idempotent: true`.
2. **A hold during removal.** Before its workflow deletes any rule, an
   unsubscribe sets `removalStartedAt` on the exact record it read. While the
   hold is active, a create or another unsubscribe fails and SQS retries it. The
   workflow clears the hold when it marks the record `REMOVED`.
3. **Activation follows the record.** A create that finds a `PENDING`
   subscription starts its activation under the original execution name, with the
   stored settings, before it reports success.

## Why

A create used to store the record and then start the workflow. If it stopped in
between, the retry found the record, reported success, and nothing ever
activated the subscription.

An unsubscribe used to check only the ID. If it was retried after the consumer
had removed the subscription and subscribed again, it removed the new one.

The time check alone is not enough. A `FAILED` subscription can be replaced while
its removal is still deleting rules, and that removal would then delete the new
subscription's rules and mark it `REMOVED`. The hold closes that gap.

## How long the hold lasts

The hold lasts 150 seconds: the 30-second handler timeout plus the 120-second
timeout now set on the removal workflow. So no removal can still be running when
the hold lapses, and an abandoned removal never blocks a subscription for good.
The queue's 180-second visibility timeout is longer, so a retried unsubscribe is
not blocked by its own first attempt. A template test fails if these values stop
fitting together.

## Alternatives considered

- **Give each subscription a unique ID.** This removes the ambiguity completely,
  but it changes the public subscription ID, the table key and the EventBridge
  rule names.
- **Start activation from the table's stream.** The original audit suggested
  this. Redelivery of the SQS command now covers the same failure without a new
  consumer.
- **Report success for a `PENDING` subscription whose activation has ended.** It
  would hide the subscription that still needs attention. The command now fails
  and reaches the DLQ.

Step Functions makes this possible: a repeated start with the same name and input
succeeds while the execution runs and returns `ExecutionAlreadyExists` once it has
closed ([`StartExecution`](https://docs.aws.amazon.com/step-functions/latest/apireference/API_StartExecution.html)).

## Limits that remain

- SQS does not keep commands in order. If a create is processed before an
  unsubscribe that was accepted earlier, it finds the old `ACTIVE` subscription
  and reports idempotent success. The unsubscribe then removes that subscription.
- A create that is retried after a later unsubscribe has finished still creates
  the subscription, because a removed record does not say when its unsubscribe
  was accepted.
- Unsubscribing while activation is still running can end with the subscription
  `ACTIVE` or `FAILED`, because the activation workflow writes its status without
  checking for a removal. That write now also clears the removal's 90-day expiry.
  Otherwise DynamoDB would delete the record while its rules kept delivering.
  Unsubscribe again once activation has ended.
- A new unsubscribe request applies to the subscription that exists when it is
  accepted. An operator who repeats an old failed unsubscribe must first compare
  the subscription's `createdAt` with the failed message's `SentTimestamp`.

## Consequences

- Subscribing again right after unsubscribing takes about three minutes, because
  the create waits for a retry.
- A removal that takes longer than 120 seconds now times out. The subscription
  keeps its previous status, and a new unsubscribe repeats the removal.

## Evidence

The `create_*` and `unsubscribe_*` tests in
`event-streams/functions/subscriptions/src/handler.rs`,
`lib/konductor-common/src/streams_db/lifetime.rs`, and
`removal_hold_outlives_the_removal_and_lapses_before_redelivery` in
`lib/konductor-common/tests/api_surfaces.rs`. The failure analysis is in the
[side-effects records](../development/side-effects/subscriptions.md). These
changes have not been exercised in a deployed AWS account.

[Decision index](README.md)
