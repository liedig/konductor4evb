# Subscription write paths

[Documentation home](../../README.md)

Dated records from the [side-effects audit](README.md). These are rationale and failure analysis, not proof that the present code still has this shape.

## `subscriptions/subscribe.rs`

Updated 2026-12-30 for the interrupted-activation fix. The original audit classified this path as MIGRATE because a crash between the write and the workflow start left the subscription `PENDING` for good.

- **Committed writes:** one conditional write per command that starts an activation. A new subscription is a `PutItem` (`PENDING`, per-env entries, `requestId` = SQS message ID, `createCommandAt` = `SentTimestamp`, `workflowStartedAt` = now, `workflowHolder` = SQS message ID). Its condition refuses to replace an `ACTIVE` or `PENDING` record, a held one, or one with a create or unsubscribe accepted at or after this command. A stored `PENDING` subscription gets an `UpdateItem` that sets `workflowStartedAt`, `workflowHolder` and the newest create's `requestId` and `createCommandAt`, on the exact record that was read. An older create can start the activation, but does not replace the newer create's identity. The activation workflow writes the final status and ends the hold, if the record still names the command that started it.
- **Side effects:** `start_execution` of the activation workflow, then `SubscribeSucceeded` (`idempotent: true` for an existing record). The execution name is `activate-{messageId}`, and the input comes from the stored record, except `consumerAccountId`, which comes from the consumer's domain record. Denials, and creates not newer than the last unsubscribe, emit `SubscribeFailed` with no committed write.
- **Rubric:** (1) yes, except `consumerAccountId`; (2) success hangs on the commit, failures stay explicit; (3) yes, the execution name is the idempotency key; (4) yes, the command is asynchronous; (5) yes in principle; (6) yes, the SQS command supplies three receives and a DLQ.
- **Failure walk:** a crash after the commit and before the start is recovered by redelivery, or by any later create, which finds `PENDING`, holds the record and starts the activation. A crash after the start and before the event finds the status that the activation left. `ACTIVE`, or `FAILED` from this command, a newer create, or a create accepted at the same time, is reported as idempotent. If it is still `PENDING`, the start returns `ExecutionAlreadyExists`; the handler releases the hold and fails, so the command reaches the DLQ instead of reporting success. A new create has a new message ID and starts a new activation. A create that finds the record held, or loses the conditional write, fails and is redelivered. After three receives it is dead-lettered with no outcome event.
- **Decision:** STAY.
- **Rationale:** the workflow start is now derived from the committed record on every delivery, so the command envelope covers the partial state that a stream consumer was meant to cover. A consumer would add a second owner of activation and would still need the domain record.
- **Follow-up:** none. The `stream-subscription-outcomes` change named by the original audit is no longer needed for this path.
- **Original audit (2026-08-25, before this fix):** classified MIGRATE, follow-up `stream-subscription-outcomes`. The write was an unconditional `PutItem`, guarded only by a non-atomic read-before-write idempotency check. Failure walk: commit → crash before `start_execution` → redelivery hits the idempotency check, sees `PENDING`, emits an idempotent success and acks **without ever starting the workflow**—the subscription is stranded with no rule created, uncovered. Two concurrent subscribes can both pass the check-then-put (last-writer-wins on the item, two executions against one record). Post-start crash → covered (replay emits idempotent success).

## `subscriptions/update_state.rs`

Updated 2026-12-22 for change `pr17-review-wave4/T2`.

- **Committed writes:** one conditional commit per accepted environment sets `environments.{env}.enabled`, its `stateCommandAt.{env}` fence, and `updatedAt`. An equal-time idempotent redelivery writes nothing. Rematerialization separately merges materialization fields without writing `enabled`.
- **Side effects:** idempotent `EnableRule`/`DisableRule`, a rematerialize invoke for an enabled FAILED environment, and one aggregate `UpdateSubscriptionSucceeded` or `UpdateSubscriptionFailed`. A fail-closed `DisableRule` and the F8 reapply apply only stored effective state. Rejections without a commit stay on the explicit Failed event path.
- **Rubric:** (1) partly—the value and fence are present, but coverage remains in the entitlements table and no single item represents the aggregate event; (2) yes, except fail-closed disables and F8 reapplication, which only narrow or apply stored state; the rematerialize invoke follows the committed enable and creates only a DISABLED rule; (3) rule calls are idempotent by value; (4) the command is asynchronous, but stream-driven revocation would lag; (5) yes in principle; (6) yes—the SQS command supplies three receives and a DLQ, and F8 redelivery repairs late calls. Under C6 the **DLQ is terminal**: nothing redrives it, and replay is a new command through `POST /subscriptions/state`.
- **Failure walk:** a crash after commit and before a rule call is converged by redelivery. A late `EnableRule` after a newer disable is corrected by its own reread, a superseded redelivery, or the sweep. A failed or timed-out enable, or a read failure after an enable, triggers fail-closed disable. If that disable fails, `FailClosedIncomplete` leaves the accepted V68 window until redelivery or the sweep recovers. A timed-out rematerialize invoke leaves a DISABLED rule and is repeated by redelivery. A FAILED environment whose old rule stayed enabled is disabled by the worker or sweep when coverage is absent. Final-receive failure can emit `retries exhausted` after partial commits; the caller rereads and resends through the API.
- **Decision:** STAY.
- **Rationale:** the fenced commit and bounded reconciliation recover under the existing command envelope. A stream applier would still need entitlement reads, would lag revocation, and would race the handler's rule calls; N per-environment MODIFY records cannot reconstruct the aggregate outcome event.
- **Follow-up:** V34 (fail-closed metric and alarm), V44 (self-subscription late-call gap), V68 (accepted incomplete-disable window), V78 (queue receive/delete/purge policy), and outcome-event request correlation.

## `subscriptions/unsubscribe.rs`

Updated 2026-12-30 for the subscription-lifetime fix, which also completes `fix-unsubscribe-execution-idempotency`.

- **Committed writes:** one conditional `UpdateItem` that sets `workflowStartedAt`, `workflowHolder` and `removeCommandAt` on the exact record that was read (same `createdAt`, status and command times, not held by another workflow). The removal workflow later marks the record `REMOVED` with a 90-day TTL and ends the hold, if the record still names the command that started it.
- **Side effects:** `start_execution` of the removal workflow as `remove-{messageId}`, then `UnsubscribeSucceeded`. A record that is already `REMOVED`, or comes from a create that SQS accepted after this command, gets `UnsubscribeSucceeded` with `idempotent: true` and no write. Denials emit `UnsubscribeFailed`.
- **Rubric:** (1) no, the producer's environments come from the domain record; (2) yes, the removal starts only after the hold commits; (3) yes, the execution name is the idempotency key; (4) no, see the rationale; (5) yes in principle; (6) yes, the SQS command supplies three receives and a DLQ.
- **Failure walk:** the hold lasts 150 seconds and lapses before the 180-second visibility timeout redelivers the command ([how long the hold lasts](../../decisions/subscription-lifetimes.md#how-long-the-hold-lasts)). A crash after the hold and before the start is recovered by redelivery under the same name. A crash after the start and before the event finds `REMOVED` and reports idempotent success. If the removal ended early, redelivery gets `ExecutionAlreadyExists`, releases its hold and fails rather than reporting success; a new unsubscribe has a new message ID and starts a new removal. A command that arrives while the record is held fails and is redelivered. A status write that Step Functions retries after it had already succeeded finds its hold gone and changes nothing.
- **Decision:** STAY.
- **Rationale:** the hold must commit before the workflow deletes any rule, and a create must see it at once. A stream consumer would start the removal later without removing the need for the hold.
- **Follow-up:** the ordering limits, and the rules that an enable or a schema publish can recreate during a removal, described in the [decision](../../decisions/subscription-lifetimes.md#limits-that-remain).
- **Original audit (2026-08-25, before this fix):** classified STAY, follow-up `fix-unsubscribe-execution-idempotency`, now done. The handler committed no write. Failure walk: crash between start and event → redelivery re-reads the record (not yet `REMOVED`—the workflow just started) and starts a **second** execution: the execution name embeds a unix timestamp (`remove-{id}-{ts}`), defeating Step Functions name idempotency. Duplicate removal executions are possible; whether the workflow tolerates them is unverified.

## `materialize-subscription-env` (`follow-schema-promotion`, 2026-09-08; `mode: repin` added by `promote-schema-versions`, 2026-02-11; upgrade phase commits added by `domain-system-events`, 2026-10-20; create merge updated 2026-12-22 by `pr17-review-wave4/T2`)

- **Committed writes:** create mode first tries a conditional per-field merge of an existing environment entry under `attribute_exists(environments.#env)`, returning `ALL_NEW`; it never writes `enabled`. Only when no entry exists does it switch once to the whole-entry variant under `attribute_not_exists(environments.#env)`, using the input `enabled`. A second condition failure records FAILED. Repin and upgrade-phase writes remain as recorded below.
- **Side effects:** schema and entitlement reads, idempotent `PutRule` and `PutTargets`, and `PutMetricAlarm` precede the merge. When the existing-entry merge returns stored `enabled: false` after the input put an ENABLED rule, a corrective `PutRule` sets the same rule DISABLED. A stored true after a DISABLED put is left for the handler or sweep to converge.
- **Rubric:** (1) yes for the entry, but coverage remains in the entitlements table; (2) rule calls still precede the merge, while the corrective DISABLED put follows the merge that proves stored intent; (3) rule and target calls are idempotent by name and the two merge variants are conditional; (4) not applicable because the handler invokes materialize synchronously; (5) not applicable; (6) yes—the invoking handler's SQS command or Step Functions execution is the durable envelope.
- **Failure walk:** a concurrent newer command keeps ownership of `enabled` because variant 1 omits it, and the update handler converges after return. An extender or activation call with stale `enabled: true` can put ENABLED before the merge returns false; materialize then puts DISABLED, but a crash between those calls leaves the old rule enabled until the sweep or, for a self-subscription, the next command. A late invoke stops at `deadlineEpochMs` before `PutRule` or the merge. A timed-out update invoke can leave materialize running, but its deadline and idempotent calls bound the result and redelivery repeats it. A partial create can still leave a rule enabled when a later step fails; the worker and sweep disable an uncovered FAILED environment. A failed corrective `PutRule` DISABLED retains the accepted V68 outage window.
- **Decision:** ENVELOPE-DRIVEN.
- **Rationale:** the caller's command or execution supplies durability and retry policy. The conditional existing-entry merge makes the fenced command the sole owner of desired state while preserving the absent-entry path needed by activation and extension.
- **Follow-up:** materialize compensation after partial creation, the repin race, V44 (self-subscription late call), and V68 (accepted corrective-rule outage window).

`mode: repin` addendum: the re-pin path performs no schema lookup, entitlement check, target, or alarm write—one `DescribeRule` (to preserve the rule's current state) and one `PutRule` with the caller-supplied version list, then, only when `commitPin` is set, the narrow-phase record commit. A `PutRule` failure returns a per-entry FAILED outcome, and—again only when `commitPin` is set—also marks the entry `FAILED` with `errorDetail` on the record, so the failing subscriber is visible and re-enabling repairs it; during widen a failure leaves the old pattern delivering and the workflow retries instead. The invoking workflow (promotion or re-pin) is the durable envelope, exactly as for the create path; the REPIN item's generation condition (written by the caller, `schema-promotion-steps`) is the concurrency guard.

`mode: repin` upgrade-phase commits (2026-10-20): when the workflow enumerates entries with upgrade facts (system-event emission enabled), the record writes change shape:

- **Committed writes:** widen: a conditional `UpdateItem` committing the `STARTED` snapshot to `upgradeEvents.{env}` *before* any rule change, guarded by the generation-derived resource revision plus an eligibility re-check (entry exists and `ACTIVE`, stream not `REMOVED`). Narrow: one conditional `UpdateItem` landing the pin (`environments.{env}.pinnedVersion`) and the `TERMINAL` snapshot together; on rule failure, one conditional `UpdateItem` landing the `FAILED` marker and the terminal failure snapshot together. Without upgrade facts the writes stay exactly as before (`SET ... pinnedVersion` / `set_env_failed`).
- **Rubric:** (1) yes—the snapshot is self-contained: operation id, trigger, generation, revision, idempotency key, version facts, contract selectors, and enablement; the stream projector needs no other read; (2) yes—both phase commits hang on committed conditional transitions, and the terminal snapshot is atomic with the business state it describes; (3) yes—the idempotency key is operation- and phase-unique (`system-event/v1/` over org, subscription id, environment, operation id, phase), and a conditional-check failure rereads the record to classify `AlreadyCommitted`/`Superseded`/retry; (4) yes—seconds of stream latency are the design (consumers poll or subscribe to topics, never synchronously); (5) yes—the projector (group 3) is a standard stream consumer with per-record events well under shard limits; (6) yes—the invoking Step Functions execution remains the durable envelope.
- **Failure walk:** widen: snapshot commit rejected because a newer revision exists → step returns SUPERSEDED and the rule is untouched (the newer widen owns the entry); ambiguous conditional failure → reread: own key present → AlreadyCommitted → proceed (the retry-after-commit case loses no event); entry gone/removed → SUPERSEDED, no fabricated terminal. Narrow: pin+snapshot commit fails conditionally → same reread classification; duplicate commit after ambiguous failure → AlreadyCommitted → REPINNED. Rule failure → failure marker + terminal snapshot commit is *required and retriable* (it replaced the previous best-effort write): a write error now fails the step so the workflow retries instead of losing the failure record; a superseded record skips the marker without masking the FAILED outcome. A pin below the requested version commits `PARTIAL`/`REPLAY_PARTIAL` truthfully rather than claiming completion.
- **Decision:** ENVELOPE-DRIVEN (unchanged).

## `subscription-extender` (`follow-schema-promotion`, 2026-09-08; re-pin trigger added by `promote-schema-versions`, 2026-02-11; refreshed 2026-12-22 by `pr17-review-wave4/T2`)

- **Committed writes:** none—the invoked materialize function commits each merge. An AWAITING_PROMOTION entry uses materialize's existing-entry variant, which omits `enabled`; an absent entry uses the `attribute_not_exists(environments.#env)` whole-entry variant with the input value.
- **Side effects:** per eligible stream, a synchronous `lambda:InvokeFunction`; on SUCCEEDED, `SubscriptionEnvironmentExtended` on the control-plane bus.
- **Rubric:** (1) not applicable—the materialize merge is the durable record; (2) the extension event hangs on materialize's committed SUCCEEDED outcome; (3) replay finds an extended environment and skips it, while materialize's calls and merge variants are idempotent; (4) promotion extension tolerates asynchronous delivery; (5) not applicable; (6) yes—the bus rule retry/DLQ envelope drives the invocation, and the function's dead-letter queue keeps an event the extender keeps failing on.
- **Failure walk:** transient query, lookup, or invoke failure retries the event and eventually dead-letters to `konductor-lambda-failure-dlq` for replay. Materialize's stale `enabled` correction handles a newer disable that commits after the extender read an AWAITING_PROMOTION entry: variant 1 returns false and materialize puts the rule DISABLED. A crash before that correction leaves delivery enabled until the sweep or next command. Absent entries still use variant 2 because there is no stored owner of `enabled`. A materialization step failure is recorded as FAILED and healed by `update_state`; a missing consumer domain remains a non-retried data-integrity failure. A lost observational `SubscriptionEnvironmentExtended` emission remains accepted.
- **Re-pin addendum:** when the published environment is the authoring environment, the extender also starts `repin-schema-env` as `repin-{domain}-{eventName}-{env}-v{version}`. The execution name is the idempotency key, the committed schema version is durable, and start failure retries the event after extension has converged. Non-authoring environments advance through promotion.
- **Decision:** ENVELOPE-DRIVEN.
- **Rationale:** the bus envelope and materialize's conditional, idempotent merge provide durability without adding a second owner of desired state.
- **Follow-up:** V44 (self-subscription late-call gap), materialize compensation, and the repin race.

## `system-event-router` (updated by `domain-system-events`, 2026-10-21)

- **Committed writes:** one conditional `UpdateItem` on the domains table per
  routed event, setting `systemEventsLastEventAt`/`systemEventsLastEventType`
  (the console's unread-indicator marker). The write runs after the SNS
  publish it records and hangs on the same `konductor.system` bus event that
  drove the publish; the router performs no other writes.
- **Rubric:** (1) n/a — the marker is console-facing freshness metadata, not
  state a stream consumer needs (the domains table has no stream, so no
  consumer can react to it); (2) yes — the stamp hangs on the delivered
  system event, which the projector emitted from a committed snapshot
  transition; (3) yes — a retried delivery re-publishes the byte-identical
  event and re-stamps the same timestamp; the condition
  (`attribute_not_exists(...) OR ... <= :at`) makes superseded stamps a
  no-op; (4) yes — the marker may lag seconds without violating anything,
  and a lost stamp only means a stale unread dot; (5) n/a — no stream
  consumption; (6) yes — the bus rule's retry/DLQ envelope is the durable
  source (router failures dead-letter to `SystemEventTargetDlq` too), and the
  stamp is a pure function of that envelope's payload.
- **Failure walk:** conditional-check failure (an equal or newer marker
  already recorded) → silent no-op. Any other `UpdateItem` error (throttle,
  dispatch, timeout) → warn-only; the handler never fails or republishes an
  event over a marker, and the next event self-heals the timestamp.
- **Decision:** STAY. **Rationale:** the marker must land on the domain
  record the console already reads, synchronously with delivery; no stream
  exists on the domains table to drive it from, and adding one to carry
  cosmetic freshness would be complexity without a consumer. The write is
  idempotent, newer-wins, and strictly best-effort.
## `system-event-projector` (added by `domain-system-events`, 2026-07-30)

- **Committed writes:** none of its own — it consumes the event-streams table's
  stream (`NEW_AND_OLD_IMAGES`) and diffs old/new `upgradeEvents` snapshots.
  Its only effect is `PutEvents` of the public `konductor.system` envelope onto
  the system bus for snapshots whose idempotency key or resource revision
  advanced.
- **Rubric:** (1) yes — the stream image carries the complete snapshot the
  public event is built from; (2) yes — every event hangs on the committed
  conditional write in `materialize-subscription-env`, never on a workflow
  response; (3) yes — the event's deterministic `idempotencyKey` and
  `resourceRevision` are stable across retries, redrives, and replays, so a
  re-publication is byte-identical and consumers deduplicate on it; (4) yes —
  notification latency is seconds-tolerant by contract; (5) yes — the event
  source mapping bisects, retries boundedly (3 attempts, one-hour record age),
  reports partial batch failures, and delivers the full failed payload to an
  S3 bucket with 90-day retention, so a poison record cannot block the shard
  past the 24-hour stream window; (6) yes — the stream record itself is the
  durable envelope.
- **Failure walk:** bus throttled or an entry rejected → the record fails and
  retries, then bisects, then lands in the failure bucket with the original
  payload; the [recovery runbook](../../operations/system-events.md) re-invokes
  the projector with the extracted records and identity is preserved. A
  malformed snapshot entry fails the record loudly (never a silent skip). An
  out-of-order delivery whose old image already holds a newer resource
  revision emits nothing. REMOVE records and ordinary mutations without
  snapshot changes emit nothing.
- **Decision:** Reference (exempt). **Rationale:** a pure stream consumer in
  the pattern the rubric exists to promote; no synchronous fan-out on any
  write path.

## `system-event-notifier` (added by `domain-system-events`, 2026-07-30)

- **Committed writes:** none of its own — it is an EventBridge rule target on
  the system bus (consumer-facing events) and the control-plane bus
  (`SchemaPromotionFailed`). Its only effects are a `GetItem` for recipient
  lookup and `ses:SendEmail`.
- **Rubric:** (1) n/a — it writes nothing; (2) yes — both triggering events
  hang on committed state transitions (the conditional upgrade-phase write
  via the projector; the committed failure record for promotion); (3) yes —
  the event's deterministic `idempotencyKey` makes a redelivered email
  byte-identical, and Lambda's two asynchronous retries bound duplicates to
  transient windows; (4) yes — email is advisory, seconds of
  delay are within contract; (5) n/a — no stream consumption; (6) yes — the
  triggering event is the durable envelope: the rule's DLQ
  (`SystemEventTargetDlq`) holds one EventBridge cannot deliver, and
  `LambdaFailureDlq` holds one the function fails to process.
- **Failure walk:** transient SES failure (throttling) → the function fails,
  Lambda retries twice, then dead-letters the event to `LambdaFailureDlq` for
  manual recovery. The [operations guide](../../operations/system-events.md)
  does not yet cover redrive from this shared Lambda queue. Permanent SES
  failure (`MessageRejected`, `BadRequestException` — e.g., an unverified
  sender) is acknowledged without retry: retrying cannot help, and machine
  consumers are unaffected. A missing domain record skips the email with a
  log line. Emails are never sent for authoring-triggered upgrades.
- **Decision:** ENVELOPE-DRIVEN. **Rationale:** a read-plus-send consumer
  whose durability comes from the triggering event and its retry/DLQ envelope; identical
  event payloads make duplicate sends harmless to dedupe.
