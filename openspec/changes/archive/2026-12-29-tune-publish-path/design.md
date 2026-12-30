# Design

## Context

See proposal.md (Why) for the benchmark and the bottlenecks. The current shape that constrains the approach:

- **Admission** (`publish-events-admission`) is an `aws_proxy` Lambda on both API surfaces. It authorizes through the grant engine, reads the domain with an uncached `GetItem`, resolves the latest schema through `SchemaCache` (TTL ≤ 60 s, refresh before reject), and makes one `SendMessage`. It already logs `AdmissionAccepted` with `latency_ms`. It runs under `ReservedConcurrentExecutions: 100`.
- **Delivery** (`publish-events`) is an SQS consumer with `BatchSize: 10` and `ReportBatchItemFailures`, and no concurrency bound. It handles records in a serial loop: parse, uncached domain `GetItem`, build the envelope, validate composed metadata, then one single-entry `PutEvents`. Every failure is reported for retry.
- **Queue:** `PublishQueue` has `VisibilityTimeout: 30` and `maxReceiveCount: 3`, with `PublishDlq` as its dead-letter queue (no alarm). `PublishQueueAdmissionOnlyPolicy` denies `sqs:SendMessage` to everyone except admission. It does not affect `ChangeMessageVisibility`.
- **Stage throttles:** one `MethodSettings` entry (`/*`, `*`, 50 rps, burst 100) on each authoring stage, and on every rendered stage. `render_stages_block` in `scripts/validate-config.py` emits the rendered stages from the environment list alone.
- **Settings:** `SETTINGS` in `validate-config.py` maps each snake_case setting to a template parameter and a lifecycle class. `--render` prints the `sam deploy --parameter-overrides` value. The AWS checks (SES status, drift guard) call the `aws` CLI through `subprocess`, take fixture flags in tests, and are skipped with `--skip-aws-checks`. The script has `err()` and `note()` helpers but no warning level.
- **Global Lambda defaults:** a 30 s timeout and 256 MB of memory. The workspace already depends on `tokio` (full) and `uuid` (v4), and has no `futures` or `rand` crate. `envelope.rs` exposes `PUT_EVENTS_ENTRY_MAX_BYTES`.

## Goals / Non-Goals

**Goals:**

- Replace the fixed limits Konductor sets on itself with operator settings. The defaults keep publish traffic from using up the account's shared API Gateway throttle, and otherwise only operator-raisable AWS quotas bound the publish path.
- Cut per-event delivery cost and latency by batching, and cut admission latency by caching domain liveness and pre-warming connections.
- Under sustained EventBridge throttling, build a delayed backlog with at least approximately ten minutes of minimum-backoff recovery for fresh messages; longer outages can exhaust the receive budget and require DLQ recovery.
- Change no wire contract: the request and response bodies, the queue message format (legacy and format 2), and the delivered envelope all stay byte-for-byte the same.

**Non-Goals:**

- Admission-side changes beyond the domain liveness cache and pre-warm. The authorization path, the schema cache, and the metadata pointer read stay as they are.
- A distributed or shared cache (ElastiCache, DAX), or invalidating the cache when a domain is disabled.
- FIFO ordering or exactly-once delivery. The path stays at-least-once, and consumers dedupe on `idempotencyKey`.
- Re-tuning Lambda memory, delivery `BatchSize`, or the batching window.

## Decisions

### 1. Aggregate publish capacity

Each authoring and rendered stage retains its publish method setting through the two template parameters. Defaults are 1,000 rps and burst 500. Two API surfaces × three environments cap aggregate at 6,000 rps. Literal rendering and usage plans remain rejected. Independent 2,000-rps stages are rejected because six stages could exhaust the shared account bucket before authorization.

### 2. Admission concurrency cap is conditional, with 0 meaning uncapped

The new `PublishAdmissionConcurrencyCap` parameter (Number, default 0) drives a `HasPublishAdmissionConcurrencyCap` condition. `ReservedConcurrentExecutions` becomes `!If [HasPublishAdmissionConcurrencyCap, !Ref PublishAdmissionConcurrencyCap, !Ref AWS::NoValue]`. Removing the property makes CloudFormation delete the function's concurrency setting, so admission draws from the account's unreserved pool.

- *Alternative: raise the fixed cap, for example to 1,000.* Rejected. Reserved concurrency is subtracted from the shared pool even when idle, and any fixed number is a self-imposed limit.
- *Alternative: provisioned concurrency.* Rejected here. It adds cost and is out of scope.
- **Why 0:** Lambda reserved concurrency of 0 means "always throttle", so 0 can never be a useful cap. The validator rejects negative values. CloudFormation rejects caps above what the account can reserve.

### 3. Delivery concurrency pairs the event source maximum with reserved capacity

`SqsTrigger` gets `ScalingConfig: { MaximumConcurrency: !Ref PublishDeliveryMaxConcurrency }`, and `PublishEventsFunction` gets `ReservedConcurrentExecutions: !Ref PublishDeliveryMaxConcurrency`. The parameter defaults to 50, and the validator and the template both bound it to 2-1000, the AWS range. AWS recommends reserved concurrency greater than or equal to the total SQS maximum concurrency. Equality prevents the poller from invoking beyond the function's protected allocation, while uncapped admission cannot consume that allocation. Waiting messages remain in the queue instead of being throttled after receipt.

- *Alternative: reserved concurrency without an event-source maximum.* Rejected. The poller can receive work beyond the reserved allocation, Lambda throttles the invocations, and receive counts grow without delivery running.
- *Alternative: provisioned event pollers.* Rejected here. Provisioned mode cannot be combined with `MaximumConcurrency` and adds a separate polling-cost model.
- **Why 50:** with 10 entries per `PutEvents` and invocations of tens of milliseconds, 50 concurrent invocations deliver far more than the default `PutEvents` quota in most Regions. EventBridge throttling therefore remains the binding limit, and the backoff below absorbs it without an invocation storm. Operators tune the value against their Region's quota and include it in the Regional reservation budget.

`BatchSize` stays at 10, the `PutEvents` per-request entry limit, so a single-bus batch maps to one request. No batching window is added because it would add latency.

### 4. Batched delivery: prepare per record, send per bus, map failures by index

`handle` becomes three phases:

1. **Prepare.** For each record, run the existing parse, liveness check, envelope build, and composed-metadata validation, and produce either a ready entry (message ID, receipt handle, receive count, sent timestamp, bus name, domain, environment, `PutEventsRequestEntry`) or a per-message failure. The first record gets an initial-send window above the 2 s response reserve; subsequent in-flight preparation is bounded by the time remaining above a 6 s floor (the response reserve plus a 4 s dispatch allowance), and sub-second preparation attempts do not start, so a slow read cannot starve the dispatch checks and sends of entries that are already prepared. The validated detail serialization and size measurement are reused rather than recomputed. Liveness checks are deduplicated per domain within the batch, through the cache in decision 6. The legacy and format-2 paths stay as they are and differ only in how they build the envelope.
2. **Group.** Group ready entries by bus name, then chunk each group so that every request has at most 10 entries and less than `PUT_EVENTS_REQUEST_MAX_BYTES` (1 MiB) in total. Entry size uses EventBridge's documented accounting (time, source, detail-type, detail, and resources), which a shared helper in `envelope.rs` provides next to the separate 256 KiB admission cap.
3. **Send.** Run each chunk's liveness check and send independently through a `tokio::task::JoinSet` (the SDK clients are cheap `Arc` clones), so a stalled domain read for one bus cannot prevent another bus from dispatching. Map each response entry back to its message by index. A whole-request SDK error marks every entry of that chunk as failed with the error's code. On timeout, derive unresolved IDs from the authoritative outcome and lost-task vectors rather than maintaining a second completion index.

Each failure is then one of three outcomes:

- **Accepted:** the message is acknowledged (left out of `batchItemFailures`).
- **Throttled:** a request-level `ThrottlingException`, or an entry whose `ErrorCode` is `ThrottlingException`. These go to decision 5.
- **Other:** reported for retry with the standard timing.

- *Alternative: keep one request per record but send records concurrently.* Rejected. It keeps 10× the `PutEvents` calls against the quota, and the per-call overhead remains.
- *Alternative: add the `futures` crate for `join_all`.* Not needed, because `JoinSet` comes with the existing `tokio` dependency.

### 5. Throttle recovery: bounded in-invocation retry, then a visibility backoff, then a larger receive budget

- **In-invocation retry.** Only throttled entries are retried, grouped again by bus, up to 3 more attempts with full-jitter backoff (base 100 ms, cap 1 s). The retry stops once the invocation's remaining time drops below a safety margin (5 s). SDK-level retries on `PutEvents` are disabled, so each send round makes one attempt per call and request-level throttling takes the same recovery path as entry-level throttling; a delayed automatic retry could otherwise publish past a domain's disable window without a liveness re-check. Each send round, the first included, runs under a timeout of the remaining time minus a 2 s response margin, and a round with no budget left sends nothing; only messages without a completed outcome are reported for retry while every completed chunk outcome, including same-round acceptances, is kept. Each chunk re-confirms its domains' liveness immediately before its request is dispatched, inside the round's time bound, because preparing the batch, checking another domain, or a backoff can outlast a cached confirmation. A zero window disables reuse but never skips these commit-boundary checks. The retry margin is checked again after jittered backoff, so no retry starts with less than 5 s remaining. Admission re-checks before enqueueing for the same reason, and its `SendMessage` likewise runs without SDK retries — a failure is a 503 and the caller's retry re-runs the check.
- **Visibility backoff.** For messages still throttled, delivery calls `ChangeMessageVisibilityBatch` on `PUBLISH_QUEUE_URL`, in groups of up to 10. The new timeout is `d/2 + jitter(0, d/2)` seconds with `d = min(60, 2^(n-1))`, where `n` is the record's `ApproximateReceiveCount`. The messages are then reported in `batchItemFailures`. The event source mapping leaves the visibility of failed messages alone, so the shorter timeout holds. Each call is bounded by the invocation's remaining time minus the same 2 s response margin and skipped when none remains, so this best-effort change can never cost the invocation its response or the acknowledgements of already accepted entries. If the visibility call fails or runs out of time, delivery logs it and falls back to the standard 30 s, which is still correct, just slower.
- **Receive budget.** `maxReceiveCount` rises from 3 to 26. Only 25 redelivery delays precede the 26th and final receive. With minimum backoff rounded up to whole seconds, the first six delays total 32 s and the remaining 19 delays are at least 30 s each, giving 32 + 19 × 30 = 602 s before dead-lettering, plus invocation time. This meets the 10-minute bar in the spec.
- **Jitter source.** A small `JitterSource` trait in `konductor-common`, backed by eight uuid-v4 random bytes excluding the fixed version and variant bytes in production and by a deterministic value in tests. This avoids adding a `rand` dependency.
- *Alternative: rely on the visibility timeout alone, with a larger `maxReceiveCount`.* Rejected. A 30 s fixed retry gives a slow recovery and a synchronized retry herd.
- *Alternative: a separate retry queue with delay seconds.* Rejected. It is another queue to secure (the admission-only send policy), and the message would have to be re-sent, which breaks the queue-accepted `SentTimestamp` that sets `publishedAt`.

### 6. Shared, ACTIVE-only domain liveness cache

The new `konductor_common::domain_liveness` module provides `DomainLivenessCache`:

- **Storage:** a process-local `Mutex<HashMap<String, Instant>>` that records when each domain was last confirmed `ACTIVE`, with the window as a `Duration`.
- **API:** `confirm_active(domain, fetch)` returns the cached confirmation when it is younger than the window. Otherwise it calls `fetch`, which reads the domain and reports whether it is `ACTIVE`. It stores only positive results, timestamped when the read began so a slow read cannot extend the window. A positive read that takes the whole window or longer returns `Unconfirmed` and is not stored, so no caller commits on an answer that may trail a disable; a zero window reuses nothing, so there the read itself is the answer. It passes through the caller's error type, so admission keeps `ControlPlaneError` (404 or 503) and delivery keeps `anyhow`.
- **Window 0:** a window of 0 never stores anything, so every check reads the domain. Admission still checks immediately before enqueue and delivery checks immediately before every dispatch; zero disables reuse, not commit-boundary confirmation.
- **Consistency:** the underlying `GetItem` uses strongly consistent reads in both handlers, so a fresh `ACTIVE` confirmation cannot trail a disable that has just happened; the bounded-disable window starts from a true state.
- **Testing:** an injectable time source makes window expiry testable without sleeping.

Both functions read `DOMAIN_LIVENESS_CACHE_SECONDS`, set from the `DomainLivenessCacheSeconds` parameter (default 300, range 0-900). The cache sits in front of the existing `require_active_domain` reads in both handlers, and the authorization order and the response codes do not change.

- **Disable bound:** an instance can rely on a confirmation from before t0 only until that confirmation is one window old, so it stops admitting or delivering at t0 plus the window at the latest. This holds for admission and delivery separately, and that is the guarantee in the spec.
- *Alternative: invalidate on the domain-state change through the stream.* Rejected. Lambda execution environments cannot be addressed, so it would need polling or a shared cache.
- *Alternative: cache negative results too.* Rejected. A re-enabled or newly provisioned domain must work on the next publish.
- *Alternative: separate windows for admission and delivery.* Rejected. One setting is simpler and gives the same bound.

### 7. Best-effort init pre-warm in admission only

After building the clients, `main.rs` runs a `GetItem` on a reserved key that can never be a valid domain name, for example `#warmup`, on the domains table (the function already has `dynamodb:GetItem`). Concurrently, it runs `GetQueueAttributes(QueueArn)` on the publish queue, for which the role gains `sqs:GetQueueAttributes`. Both run under a 2 s `tokio::time::timeout`, and failures are logged and ignored, so init never fails or hangs on them. The pre-warm makes no Schemas API calls, to spare that quota.

- *Alternative: pre-warm delivery as well.* Not done. Delivery runs warm under a steady backlog, and its first-call cost is hidden by the time messages already spend in the queue.

### 8. Latency metrics from structured logs and metric filters

This follows the existing `metric = ...` and `AWS::Logs::MetricFilter` pattern, so no new SDK or IAM is needed. The metrics have no dimensions, so cardinality stays flat across up to 1,000 domains. Per-domain breakdowns come from Logs Insights on the same log lines.

| Metric (namespace `Konductor/EventStreams`) | Source | Value |
|---|---|---|
| `PublishAdmissionLatency` | Existing `AdmissionAccepted` log | `$.fields.latency_ms` |
| `PublishQueueWait` | New field on delivery's per-message `PublishDelivered` log | Invocation start minus `SentTimestamp` |
| `PublishEnqueueToDelivery` | Same log | EventBridge acceptance minus `SentTimestamp` |
| `PublishDeliveryRetry` | New `metric = "PublishDeliveryRetry"` field on every retry log line (throttled, failed, or rejected before send) | 1 (a count of messages reported for retry) |

The EventBridge acceptance time is captured inside each `PutEvents` task, so a
concurrently slow request never inflates another request's
`PublishEnqueueToDelivery`.

Alarms:

- `PublishDlqDepthAlarm`: `ApproximateNumberOfMessagesVisible` of 1 or more, in the same shape as `SubscriptionsDlqDepthAlarm`.
- `PublishQueueAgeAlarm`: `ApproximateAgeOfOldestMessage` with the Maximum statistic above 300 s over a 300 s period.
- `PublishDeliveryRetryAlarm`: the `PublishDeliveryRetry` log metric (each message delivery reports for retry) with the Sum statistic at 1 or more in each of two evaluated 300 s periods. Missing periods may be skipped, so the evaluated periods need not be adjacent. This is not proof of continuous failure throughout those periods. SQS stops counting repeatedly received, undeleted messages in the age metric after three receives, so this alarm covers the extended retry window between the age alarm's blind spot and the DLQ alarm.

The log lines carry domain and environment for Logs Insights correlation, but no data, principal, or token fields. Metric filters remain dimensionless.

### 9. Aggregate quota enforcement and critical control-plane isolation

Validation computes aggregate = `len(STAGE_APIS)` × environment count × per-stage publish rate, then requires aggregate + 4,000 rps <= observed account quota. The default is 6,000 + 4,000 = 10,000. Undersized observation returns a validation error naming all three values. The existing two Service Quotas calls each retain their five-second timeout. If the applied quota cannot be observed, validation returns no capacity error and warns with the configured requirement; neither an AWS default nor the documented default is treated as an observation.

ControlPlaneReservedConcurrency defaults to 10 and is referenced by all 14 non-publish API-backed functions and the management OAuthAuthorizerFunction. A separate uncapped publish OAuth authorizer uses the same validation code but only POST /publish selects it, so publish-originated JWKS misses cannot occupy management's reserved authorizer capacity. DomainStateFunction performs disable as a conditional DynamoDB transition only; EventBridge emission belongs to retry-provisioning. Disable starts no workflow and invokes no Lambda, so the management OAuth authorizer plus DomainStateFunction is the complete call path. IAM has no disable route. Publish admission and the publish authorizer are excluded from control-plane reservations. `EntitlementStreamConsumerFunction` and `EntitlementCoverageSweepFunction` reserve `1` each, while `EntitlementRevocationWorkerFunction` reserves `2` through literal `ReservedConcurrentExecutions` values; its SQS event source mapping also sets `MaximumConcurrency` to 2. These reservations protect entitlement stream consumption, rule disablement, and coverage reconciliation without adding a configuration parameter. Control-plane reservations total 150, delivery reserves 50, and entitlement enforcement reserves 4 by default, for 204 total; the Regional account quota must be at least 304 to retain Lambda's required 100 unreserved executions after all reservations. Two revocation-worker executions improve independent-producer progress during publish saturation without guaranteeing strict per-producer fairness.

### 10. Side-effects classification

**`publish-events` (delivery):**

- No DynamoDB write. The commits are now up to one `PutEvents` request per bus group, plus a `ChangeMessageVisibilityBatch` on messages that stay uncommitted.
- Rubric answers:
  1. Not applicable, because there is no DynamoDB write.
  2. Yes. Every `PutEvents` entry hangs on its inbound SQS command, and the visibility change only reschedules a command that did not commit.
  3. Yes. Entries carry the admission-fixed `idempotencyKey`. The previous serial path could also redeliver up to nine accepted records when it crashed on the tenth; concurrent batching changes commit timing, not the maximum duplicate count, which consumers dedupe as today.
  4. Yes, because delivery is asynchronous.
  5. Not applicable, because there is no stream.
  6. Yes, because the SQS command is the durable envelope.
- **Decision:** ENVELOPE-DRIVEN, unchanged. The concurrent commit timing goes into the failure walk.

**`publish-events-admission`:**

- The only commit is still the one `SendMessage`. The pre-warm `GetItem` and `GetQueueAttributes` are read-only and come before any request.
- Rubric answers: (4) the path is synchronous and exempt, and (6) the queued command is the downstream envelope.
- **Decision:** STAY, unchanged.

Both records in `docs/development/side-effects/publishing.md` get dated updates.

### 11. Subscription transition protocol

Review of this change found races between the writers of subscription state. The fix ships in the same change and has its own records, which this document does not repeat:

- **Decision and rejected alternatives:** `docs/decisions/revocation-transition-protocol.md`
- **Design:** `docs/architecture/revocation-transition-protocol/design.md`
- **Side-effects classification:** `docs/development/side-effects/subscriptions.md` (command handler and materialization) and `docs/development/side-effects/authorization.md` (revocation worker and sweep)

## Risks / Trade-offs

- [Uncapped admission scale-out multiplies cold `DescribeSchema` calls, and a low Schemas quota answers `503`] → The optional cap, the `PublishAdmissionUnavailableAlarm` that already exists, and `service-quotas.md` guidance on sizing the cap from the Schemas rate. The schema read model change removes the registry from the hot path.
- [Uncapped admission can consume account concurrency that other functions need] → Reserved concurrency protects every non-publish API handler, the management OAuth authorizer, delivery, and all three entitlement enforcement functions; a separate uncapped publish authorizer isolates management authentication. Operators must keep at least 100 unreserved executions after all Regional reservations.
- [Disable is no longer immediate, so publishes for up to one window (default 5 min) still deliver] → The window is configurable, and 0 restores per-request reads. The behavior change appears in the CHANGELOG, `domain-statuses.md`, `publish-validation.md`, and the publishing guide.
- [`maxReceiveCount` 26 makes non-throttle failures, such as a malformed or `INACTIVE` message, take about 13 min instead of about 90 s to reach the DLQ] → Accepted. Admission makes such messages rare, and the new queue-age and DLQ alarms make them visible.
- [Concurrent batching changes duplicate timing] → The previous serial handler could redeliver as many as nine accepted records when crashing on the tenth. Concurrent batching changes commit timing, not the maximum duplicate count; consumers deduplicate on `idempotencyKey`.
- [In-invocation retries lengthen invocations against a 30 s visibility timeout] → The retry budget stops 5 s before the invocation's deadline, and the remaining throttled entries move to the visibility backoff.
- [`ChangeMessageVisibility` fails] → It is logged, and the message falls back to the standard visibility timeout. No message is lost.
- [The publish throttle admits faster than the Region's `PutEvents` quota can deliver] → Admitted events queue up and drain at the EventBridge rate (`202` still means owned). The queue-age alarm signals a sustained deficit, and `service-quotas.md` explains how to size each limit.
- [The throttle budget check counts only Konductor's limits, but other APIs in the platform account share the same account throttle] → The note says so, and `service-quotas.md` tells operators to subtract other workloads' expected traffic when sizing the publish throttle.
- [The account burst is estimated as half the rate] → The estimate matches both published default pairs, and the warning labels it as an estimate. A wrong estimate only shifts when the warning fires, because the check never blocks a deployment.

## Migration Plan

1. **Deploy.** Validation enforces `len(STAGE_APIS)` × environments × rate + 4,000 <= observed quota and fails an undersized observation with aggregate, required, and observed values. Reading the quota needs `servicequotas:GetServiceQuota` and `servicequotas:GetAWSDefaultServiceQuota`. An unavailable applied quota remains nonfatal and explicitly unverified with the configured requirement; neither default is an observation. The independent burst advisory remains nonfatal. Every new parameter has a default, and `make build` re-renders stages, so rendered stages pick up the publish method setting. CloudFormation removes admission's reserved concurrency, adds matched delivery reservation and `ScalingConfig`, reserves one execution each for the entitlement stream consumer and coverage sweep, reserves two revocation-worker executions with SQS `MaximumConcurrency` 2, and updates the queue's redrive policy in place. No resource is replaced. On accounts without temporary reservation overlap, follow the [canonical upgrade rollout procedure](../../../../docs/operations/service-quotas.md#upgrade-and-rollback-without-temporary-lambda-reservation-headroom) to release and verify admission capacity before deployment; the final default configuration needs a Regional quota of at least 304.
2. **Compatibility.** The queue message format and the envelope do not change, so in-flight messages deliver identically before, during, and after the update. Request and response contracts stay unchanged; POST /publish selects the separate publish OAuth authorizer transparently.
3. **Validation.** Re-run the issue #6 load profile against a dev deployment. Compare median and p99 enqueue-to-delivery times, admission throttles, and DLQ arrivals. Exercise publish saturation with an uncached domain-disable request and confirm queued delivery continues while admission dependencies are slow.
4. **Rollback.** Save the tuned configuration and restore a previous-version-compatible file, or remove the six new publish settings, before building the previous version. On accounts without reservation overlap, follow the [canonical rollback rollout procedure](../../../../docs/operations/service-quotas.md#upgrade-and-rollback-without-temporary-lambda-reservation-headroom) to release and verify the new control-plane, delivery, and entitlement-enforcement reservations before deploying the old template. Messages with a receive count above 3 at rollback time go to the DLQ on their next receive, and are re-driven by re-publishing, as `PublishQueueAdmissionOnlyPolicy` requires.

## Open Questions

- ~~Should the `PublishDeliveryMaxConcurrency` default of 50 and the 300 s queue-age threshold be adjusted after the benchmark re-run?~~ Resolved: the re-run (decision record Evidence) held 1,000 events/s with a queue-wait p99 of ~94 ms against the 300 s threshold, so the default of 50 and the threshold both stand. Both remain tunable without changing the specs.
