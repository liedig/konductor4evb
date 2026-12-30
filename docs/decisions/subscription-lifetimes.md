# Create and unsubscribe act on the subscription they were sent for

[Documentation home](../README.md)

- Recorded date: 2026-12-30
- Area: Event contracts and delivery
- Status: accepted

## Decision

A subscription ID can be used again, so the ID alone does not say which
subscription a queued command was meant for. Three rules now decide that:

1. **Commands are ordered by when SQS accepted them.** The record stores that
   time for the create (`createCommandAt`) and for the newest unsubscribe that
   acted on it (`removeCommandAt`). An unsubscribe that is older than the create
   changes nothing and reports `UnsubscribeSucceeded` with `idempotent: true`. A
   create that is older than the last unsubscribe changes nothing and reports
   `SubscribeFailed`.
2. **One workflow at a time.** A create or unsubscribe holds the exact record it
   read (`workflowStartedAt`) before it starts its workflow. Other creates and
   unsubscribes fail while the hold is active, and SQS retries them. The
   workflow's last status write releases the hold, and succeeds only if the
   record still carries that hold.
3. **A create never reports success for a missing activation.** A create that
   finds a `PENDING` subscription without an active hold starts its activation,
   with the stored settings, before it reports success.

## Why

A create used to store the record and then start the workflow. If it stopped in
between, the retry found the record, reported success, and nothing ever
activated the subscription.

An unsubscribe used to check only the ID. If it was retried after the consumer
had removed the subscription and subscribed again, it removed the new one.

Comparing times is not enough, because the workflows run after the command. A
removal could still be deleting rules when a create replaced a `FAILED`
subscription, and an activation could restore rules that a removal had just
deleted. The hold stops both. The check on the last status write covers a write
that is retried after its first attempt had already succeeded: by then, the
record may belong to a newer subscription.

## How long the hold lasts

The hold lasts 150 seconds, so nothing can still be changing rules when it
lapses:

| Workflow | Handler | Workflow timeout | Call that outlives the workflow | Total |
|---|---|---|---|---|
| Activation | 30 s | 90 s | 30 s (materialize function) | 150 s |
| Removal | 30 s | 120 s | None | 150 s |

An abandoned workflow therefore never blocks a subscription for good. The
queue's 180-second visibility timeout is longer than the handler timeout plus the
hold, so a retried command is not blocked by its own first attempt. A template
test fails if these values stop fitting together.

A command whose execution name was already used cannot start anything, so it
releases its hold before it fails. Otherwise its remaining retries could keep a
new command out.

## Alternatives considered

- **Give each subscription a unique ID.** This removes the ambiguity completely,
  but it changes the public subscription ID, the table key and the EventBridge
  rule names.
- **Use `createdAt` as the acceptance time.** Existing records hold the
  processing time there, which is later. An unsubscribe that is still queued
  during deployment could then be ignored by mistake. A separate attribute makes
  old records recognisable, and they count as older than any unsubscribe.
- **Hold the record only during a removal.** An activation could then finish
  after the removal and bring the subscription back.
- **Start activation from the table's stream.** The original audit suggested
  this. Redelivery of the SQS command now covers the same failure without a new
  consumer.
- **Report success for a `PENDING` subscription whose activation has ended.** It
  would hide the subscription that still needs attention.

Step Functions makes the retries safe: a repeated start with a name that belongs
to a closed execution returns `ExecutionAlreadyExists` instead of running it
again ([`StartExecution`](https://docs.aws.amazon.com/step-functions/latest/apireference/API_StartExecution.html)).

## Limits that remain

- SQS does not keep commands in order. If a create is processed before an
  unsubscribe that was accepted earlier, it finds the old `ACTIVE` subscription
  and reports idempotent success. The unsubscribe then removes that subscription.
- An unsubscribe that finds the subscription already `REMOVED` does not store its
  own time. A create that was accepted before it and is retried afterwards can
  still create the subscription.
- Acceptance times have millisecond precision. A create and an unsubscribe
  accepted in the same millisecond have no order that a caller could rely on, and
  the subscription is removed.
- A new unsubscribe request applies to the subscription that exists when it is
  accepted. An operator who repeats an old failed unsubscribe must first compare
  the subscription's `createdAt` with the failed message's `SentTimestamp`.
- A record without `createCommandAt` was written by an earlier release. Its last
  status write is not checked, because a workflow that the earlier handler
  started has no hold to present.

## Consequences

- A create or unsubscribe that arrives while a workflow is running takes about
  three minutes longer, because it waits for a retry. Examples are subscribing
  again right after unsubscribing, and unsubscribing right after subscribing.
- An activation that takes longer than 90 seconds, or a removal that takes longer
  than 120 seconds, now times out. The subscription keeps its previous status,
  and sending the request again repeats the work.

## Evidence

- The `create_*`, `redelivered_create_*` and `unsubscribe_*` tests in
  `event-streams/functions/subscriptions/src/handler.rs`.
- The tests in `lib/konductor-common/src/streams_db/lifetime.rs`, which pin each
  write condition.
- `workflow_hold_outlives_each_workflow_and_lapses_before_redelivery` and
  `subscription_workflows_finish_only_while_they_hold_the_record` in
  `lib/konductor-common/tests/api_surfaces.rs`.

The failure analysis is in the
[side-effects records](../development/side-effects/subscriptions.md). These
changes have not been exercised in a deployed AWS account.

[Decision index](README.md)
