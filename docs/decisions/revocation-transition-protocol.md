# Subscription transition protocol: fenced commits, bounded reconciliation, fail-closed rules

[Documentation home](../README.md)

- Recorded date: 2026-12-22
- Change ID: `pr17-review-wave4/T2`
- Status: recorded decision; the design, its four review rounds, and the confirmed findings named below are the evidence. Implementation follows under the same change.

## Context

Three producers change the same per-environment subscription state — the
`enabled` flag in `environments.<env>` of an event-stream item, and the
EventBridge rule it controls: the queued `POST /subscriptions/state` handler,
the entitlement revocation worker, and the hourly coverage sweep. The
materialize function (a fourth writer, with repin as a fifth) creates rules and
merges environment entries. Review of the publish-path pull request found that
these writers race: the subscriptions queue is standard (at-least-once,
unordered) with a 30-second visibility timeout equal to the function timeout,
so two commands for one environment can run at once and an older redelivered
command can overwrite a newer one; the revocation worker and sweep only looked
at ACTIVE streams, while activation can mark a whole stream FAILED with rules
still enabled; an `EnableRule` whose result is unknown (timeout, read failure
immediately after) had no corrective path; and the sweep had no alarms. Neither
subscriptions queue had a resource policy, so any principal in the account with
a broad SQS grant could inject a command.

The requirements (F1–F9, Q1–Q7, C1–C6) and the four review rounds (confirmed
findings V1–V82) are recorded with the design in
[the revocation transition protocol design](../architecture/revocation-transition-protocol/design.md).

## Decision and rationale

Eight decisions, in the order the design reached them.

1. **Order commands with `updatedAt` plus a per-environment command fence.**
   Every `POST /subscriptions/state` command carries `RequestTimeEpoch` from
   API Gateway's `$context.requestTimeEpoch`. The handler conditionally commits
   the value together with `stateCommandAt.<env>`: an older command, or one
   accepted in the same millisecond with a different value, is superseded; an
   equal-time redelivery counts as already desired and reapplies its rule call;
   a message without the attribute (legacy) is older than any recorded command.
   Superseded and not-entitled commands commit nothing but still converge
   environments that have rules to their stored effective state. *Rejected:*
   per-environment lock items (leases add timeout and stale-owner failure
   modes), failing the command on any conflict (an unrelated environment of the
   same item would fail the user's command), last-delivered-wins (a redelivered
   older command overwrites a newer one), a FIFO queue (constraint C1 forbids a
   new queue), and `SentTimestamp` as the command time (it records the enqueue,
   not the acceptance, and redrive re-stamps it).
2. **Bound reconciliation by attempts and by time.** At most eight conflict or
   disagreement attempts per environment with full-jitter backoff (base 20 ms,
   cap 500 ms), inside the invocation deadline with a reserved 16-second slice
   for the work after the last check (a rule call, rereads, the fail-closed
   disable, the outcome event), SDK operation timeouts of 3 s, and a 22 s
   loop-back gate after the reconciler's own `EnableRule`. The fail-closed
   `DisableRule` is exempt from the deadline gate. *Rejected:* one post-call
   check, an unbounded loop, a deadline alone, the earlier 5 s margin (the
   gate would skip the fail-closed disable exactly when time is short), and
   gating the corrective disable after an own enable (same failure).
3. **Fail closed on the rule, not on the intent.** When coverage cannot be
   read, or an `EnableRule` result is unknown, change only the rule as each
   producer's policy says and keep the desired state the user set: the worker
   disables the affected rules without a commit and fails the record (each
   only with at least 4 s left); the sweep aborts the run with no write and no
   enable; any producer whose own enable has not converged ends in the exempt
   fail-closed disable. *Rejected:* committing disabled on a read error
   (nothing re-enables afterwards), failing without disabling (unauthorized
   delivery continues during the outage), the sweep disabling on a read error
   (one transient failure would disable subscriptions in bulk), and treating a
   failed `EnableRule` as not applied (EventBridge can apply a call whose
   response was lost).
4. **Process up to four worker records at a time.** Each record of a batch
   runs in its own Tokio task behind a semaphore of four, with a JoinSet cutoff
   one second before the invocation deadline; reserved concurrency and SQS
   `MaximumConcurrency` stay on one template anchor with value 2, so one
   producer's held record no longer blocks an unrelated producer's revocation.
   *Rejected:* `BatchSize: 1` (a held record blocks half the worker's
   capacity), unbounded concurrency (bursts EventBridge calls and conditional
   conflicts), and futures polled in one task (one blocked call stalls the
   records it polls).
5. **Caller-visible outcomes and the sweep's reach.** A partly applied command
   reports `UpdateSubscriptionSucceeded` listing only the converged
   environments, with superseded ones omitted and logged; a fully superseded
   command reports `UpdateSubscriptionFailed` with an exact reason; a coverage
   or authorization store read failure is retried through SQS (via
   `authorize_checked`, never acknowledged as "unauthorized") and ends in
   "retries exhausted" on the final receive; the sweep reaches user-disabled
   environments. *Rejected:* marking superseded environments in the event,
   failing at once on a store error, and leaving user-disabled environments
   alone.
6. **Repair late calls everywhere and make every repair visible.** A
   superseded or not-entitled command still converges every environment that
   has a rule to its stored effective state; enabling a FAILED environment
   rematerializes with `enabled: false` behind a 19 s gate (with
   `deadlineEpochMs` in the payload and one invoke attempt) and converges
   afterwards, so materialization never owns the flag again; the sweep reads
   each rule's actual state with `DescribeRule` and repairs only drift,
   logging, counting and alarming each repair; every run logs a summary with
   `scanComplete` on every exit, a 200 s duration alarm gives early warning,
   and the errors and missed-run alarms notify the platform notifications
   topic (with OK actions). *Rejected:* leaving superseded redeliveries
   without a rule call (self-subscriptions would never be repaired), fencing
   the materialize merge (it has no command time), an unconditional hourly
   `DisableRule` (repairs indistinguishable from no-ops), and alarm state only
   (the user chose routing).
7. **Restrict queue senders to the API role, and accept the residual outage
   window.** A queue policy on `SubscriptionsQueue` and `SubscriptionsDlq`
   denies `sqs:SendMessage` to every principal except `KonductorApiSqsRole`.
   That role's trust policy allows only API Gateway and carries no
   `aws:SourceAccount` or `aws:SourceArn` condition: API Gateway does not
   send these keys when it assumes integration credentials, so such a
   condition would fail every queued request (the user dropped it on
   2026-12-23 after a review found the AWS guidance). Console and CLI DLQ redrive is
   denied; replay is a resend through `POST /subscriptions/state`, which gets a
   new honest acceptance time. The window in which a fail-closed disable cannot
   finish while EventBridge or DynamoDB is unavailable is accepted: the handler
   reports `FailClosedIncomplete` and the retry or the next sweep repairs the
   rule. *Rejected:* an operator redrive role (a second trusted sender can set
   any command time), deferring the policy (the fence makes a forged command
   lock the owner out), and denying receive/delete/purge/move-task as well
   (outside the send-only scope; replay needs DLQ reads — follow-up V78).
8. **Close the fourth review's gaps in reach, authorization, and
   materialization.** The worker and sweep reach every cross-domain stream
   that is not REMOVED — activation can mark a whole stream FAILED while rules
   stay enabled — and only ever disable on a stream that is not ACTIVE or for a
   FAILED environment. Materialize may only call `UpdateItem`, so it tries the
   path merge of an existing entry first (keeping the stored `enabled`, and
   returning `ALL_NEW`) and the whole-entry write only when the entry is
   absent, switching at most once; when the merge shows the stored `enabled` is
   false but it put the rule ENABLED (a stale value from the extender or
   activation), it puts the rule again as DISABLED. *Rejected:* ACTIVE streams
   only, granting materialize `GetItem` (a read-then-write still races),
   granting it `DisableRule` (`PutRule` already sets the state), and changing
   `authorize` itself (its other callers rely on the fail-closed deny).

## Trade-offs

- **A new persisted field and request-template change.** `stateCommandAt` adds
  a top-level map to every event-stream item; both OpenAPI files gain a mapping
  line; every repeated identical command costs one more write. Ordering relies
  on API Gateway host clocks, which can differ slightly within a millisecond
  ordering.
- **Commands can end as retries instead of completing.** Under sustained
  contention or slow initial reads, a command exhausts its three receives and
  reports "retries exhausted"; the caller must read the subscription and resend
  if needed. The 3 s operation timeout fails calls a longer timeout would have
  finished.
- **Operators cannot redrive the subscriptions DLQ.** Replay goes through the
  API with a new acceptance time; runbook coverage replaces the console habit.
- **More reads per sweep run and more alarms to maintain.** One `DescribeRule`
  per environment with a rule per hour, four new alarms, and a topic policy
  statement.
- **Rematerialization takes two passes.** Enabling a FAILED environment uses
  more of the 30-second budget and more often ends as a retry.
- **A crash between materialize's rule call and its merge correction** can
  leave a rule enabled with a stored `enabled: false` until the sweep repairs
  it (or the next command, for a self-subscription).

## Limits and follow-ups

Sizing (four concurrent records, eight attempts, the 16 s slice, 3 s timeouts)
is estimated, not measured; production load may retune them. Known follow-ups:
notification routing for the remaining alarms (V6), a worker failure metric
(V21), rule-call headroom (V24), a resumable sweep cursor (V25/V28), a
fail-closed metric (V34), the self-subscription late-call gap (V44), queue
receive/purge policy (V78), the repin race, materialize compensation, the
outcome-event `code`/`requestId` carrier, and the untested assumption that the
DLQ's deny does not block SQS's own dead-letter move.

## Evidence

- Requirements F1–F9, Q1–Q7 and C1–C6, confirmed with the user on 2026-12-20
  and 2026-12-22, recorded in
  architecture working record `.architect/revocation-transition-protocol/requirements.jsonl`.
- The design document and its rendered diagrams:
  [design](../architecture/revocation-transition-protocol/design.md),
  architecture working record `.architect/revocation-transition-protocol/design.json`.
- Four review rounds over seven perspectives (security, failure handling,
  observability, API standards, side effects, testing standard, Rust
  conventions): confirmed findings V1–V82, all handled in the design except
  the follow-ups named above, recorded in
  architecture working record `.architect/revocation-transition-protocol/findings.jsonl`.

[Decision index](README.md)
