# Tune the publish path: dedicated throttle, batching, throttle recovery, and liveness caching

[Documentation home](../README.md)

- Recorded date: 2026-11-02
- Change ID: `tune-publish-path`
- Status: recorded decision; code, template, and live re-benchmark evidence named below.

## Context

[Issue #6](https://github.com/liedig/konductor4evb/issues/6) benchmarked the
publish path at 1,000 messages per second after warm-up. It reported delivery
latency of 164.7 ms median / 295.7 ms p99 for the existing SQS and two-Lambda
path, 99.2 ms / 166.2 ms for the inline one-Lambda experiment, and
74.7 ms / 142.6 ms for native EventBridge publishing. During warm-up, 294 requests were
throttled at the admission reserved-concurrency cap of 100, and the queued
path hit EventBridge throttling with queue-wait spikes of up to 150 seconds.

Reading the code showed the platform set its own limits below the AWS quotas:
one `PutEvents` call per record in delivery, an uncached domain `GetItem` per
event in both admission and delivery, a single stage-wide API Gateway throttle
of 50 rps / 100 burst shared by `/publish` and every control-plane route, a
fixed admission cap of 100, no delivery concurrency bound, and throttled
messages waiting out the full 30-second visibility timeout with a
`maxReceiveCount` of 3 — enough for sustained throttling to dead-letter valid
events.

## Decision and rationale

Five levers. Publish limits are operator-tunable through the
[platform configuration](../reference/configuration.md):

1. **Dedicated publish throttle.** Every OAuth and IAM environment stage
   gives `POST /publish` a 1,000-rps / 500-burst method throttle by default.
   The default three environments therefore cap aggregate publish rate at
   6,000 rps, prioritizing peak throughput without allowing independent stage
   limits to exhaust the shared regional account bucket. Other routes keep
   50 rps / 100 burst.
2. **Aggregate quota enforcement and critical Lambda isolation.** Validation
   fails when `len(STAGE_APIS)` × environments × publish rate + 4,000 rps
   headroom exceeds the
   observed account quota; the default prerequisite is 10,000 rps. Existing
   five-second Service Quotas timeout/fallback remains non-fatal when the
   applied quota cannot be observed, with an explicit unverified warning that
   reports the configured requirement.
   Publish admission remains uncapped by default. Instead,
   `control_plane_reserved_concurrency` (default 10) applies to all 14
   non-publish API-backed handlers and the management OAuth authorizer.
   `POST /publish`
   uses a separate uncapped OAuth authorizer with the same validation code, so
   publish-originated JWKS misses cannot consume management authentication
   capacity. Domain disable
   calls only `DomainStateFunction`, whose disable action performs only the
   conditional DynamoDB transition; EventBridge emission belongs to
   retry-provisioning. Disable starts no workflow and invokes no other
   Lambda, so its complete call path is OAuth authorizer → domain-state handler.
   IAM callers have no disable route. The default 15 × 10 control-plane
   reservations total 150. Delivery adds 50. The entitlement stream consumer
   and coverage sweep each reserve one execution. The revocation worker reserves
   two executions, matched by its SQS mapping's `MaximumConcurrency` of two,
   so a second producer's batch can start while another producer's batch remains
   in flight. This improves independent-producer progress but does not guarantee
   strict per-producer fairness. All default reservations therefore total 204,
   and the minimum Regional account quota is 304, retaining 100 unreserved
   executions after every reservation in that account/Region.
   Reserving only the HTTP handler would leave OAuth authentication
   unprotected, while reserving admission would recreate the self-imposed
   publish cap this decision rejects.

3. **Domain liveness cache.** Admission and delivery share an ACTIVE-only
   cache (`domain_liveness_cache_seconds`, default 300, range 0–900, 0
   disables) held per warm Lambda instance. Only ACTIVE confirmations are
   cached; INACTIVE and missing domains are always re-read, so re-enabling a
   domain works on the next publish. The reads are strongly consistent, so a
   fresh confirmation cannot trail a disable that has just happened and the
   bounded-disable contract holds from the read itself. A confirmation's
   window starts when its read begins, so a slow read cannot extend it, and
   a read that takes the whole window or longer confirms nothing (admission
   answers `503`, delivery reports the message for retry), because its
   `ACTIVE` answer may already trail a disable. Admission re-checks before enqueueing and delivery re-confirms each
   chunk's domains immediately before its `PutEvents` request is
   dispatched; each check reads the store only for a confirmation that
   expired while the request was validated, the batch was prepared, another
   domain was checked, or a throttle backoff ran. A zero window disables reuse,
   not commit-boundary reads:
   admission re-reads immediately before every enqueue, and delivery re-reads
   immediately before the first and every later dispatch.
   Both admission's `SendMessage` and delivery's `PutEvents` run with
   SDK-level retries disabled (one attempt per call), because a delayed
   automatic retry would skip the liveness re-check; transient failures
   surface to the caller (admission 503) or the retry loop (delivery), both
   of which re-check. Store errors
   propagate and are never cached. A cached confirmation never bypasses
   authorization, which runs first. Admission also pre-warms its DynamoDB
   and SQS connections during Lambda init with best-effort calls (2-second
   total timeout). *Rejected alternatives:* a distributed cache or
   stream-driven invalidation (execution environments are not addressable),
   caching negative results (re-enable must take effect immediately).
4. **Batched delivery with per-entry failure mapping.** Delivery groups a
   batch by target bus into `PutEvents` requests of at most 10 entries and
   less than 1 MiB in total, sends them concurrently, and maps each failed
   entry back to its SQS message by index (Accepted / Throttled / Failed).
   Admission retains its separate 256 KiB per-entry cap; the larger budget
   applies only to the aggregate delivery request. Delivery uses
   `publish_delivery_max_concurrency` (default 50, range 2–1000)
   for both the event source mapping's `MaximumConcurrency` and Lambda
   `ReservedConcurrentExecutions`. The matched values leave messages queued
   when delivery saturates and prevent admission from consuming delivery's
   protected allocation. *Rejected alternatives:* one
   request per record sent concurrently (keeps 10× the `PutEvents` calls),
   reserved concurrency without a matched event-source maximum (the poller
   can invoke beyond the function's protected allocation).
5. **Throttle recovery.** Throttled entries are retried inside the
   invocation with full-jitter backoff (100 ms base, 1 s cap, up to 3
   retries, skipped when under 5 seconds remain before the deadline).
   Preparation runs under the same governance: after the first record gets
   an initial-send window above the response margin, subsequent parse,
   liveness-read, and envelope-build work starts only while the response
   margin plus a 4-second dispatch allowance remains (6 seconds in total).
   A record that misses the floor, or has less than one second available for
   preparation, is reported for retry unprepared so slow store reads cannot
   starve the dispatch checks and sends of entries already prepared. Every
   send round, retries included, is bounded by the remaining time minus a
   2-second response margin; a round that runs out reports only unresolved
   messages for retry, while preserving every completed chunk's accepted and
   failed outcomes. Slow `PutEvents` calls therefore cannot time out the
   invocation or discard same-round acknowledgements. Messages still throttled get `ChangeMessageVisibilityBatch` with backoff
   `d/2 + jitter(0, d/2)` where `d = min(60, 2^(n-1))` for receive count
   `n`, so retries spread out instead of waiting the full 30-second
   visibility timeout. Each visibility call is bounded by the invocation's
   remaining time minus the same 2-second response margin and skipped when
   none remains, so the best-effort change can never cost the batch its
   response or the acknowledgements of already accepted entries; the
   standard timeout is the fallback. The publish
   queue's `maxReceiveCount` rises from 3 to
   26, so even minimum-backoff redrives keep a message alive for over 600
   seconds of sustained throttling before the DLQ. *Rejected alternatives:*
   the visibility timeout alone with a larger receive budget (slow recovery,
   synchronized retry herd), and a separate retry queue (another queue to
   secure; re-sending would replace the `SentTimestamp` that sets
   `publishedAt`).

Latency observability comes with the change: the `PublishDelivered` log gains
`queue_wait_ms` and `enqueue_to_delivery_ms` — each captured inside its own
`PutEvents` task, so a slow request cannot inflate a fast one's latency —
surfaced as the `PublishQueueWait` and `PublishEnqueueToDelivery` metrics,
and new alarms fire on publish DLQ depth, on the oldest queued message
exceeding 300 seconds, and on at least one delivery retry in each of two
evaluated five-minute periods (the `PublishDeliveryRetry` metric, one data
point per message reported for retry). Missing periods may be skipped, so the
evaluated periods need not be adjacent. The retry alarm is not evidence of
continuous failure throughout the evaluated periods. Batch-level diagnostics
carry no message_id and stay out of the count; SQS stops counting repeatedly
received messages in the age metric after three receives, so the retry alarm
covers the window between the age alarm's blind spot and the DLQ.

## Operational constraints

AWS's 2,500-rps / 1,250-burst account-level API Gateway defaults in 13 Regions
cannot satisfy even the minimum supported validation requirement of 4,002 rps
(two stages at 1 rps plus 4,000 headroom). Lowering only the publish rate does
not make those defaults fit; request an applied quota that meets the configured
requirement. The default remains 10,000 rps elsewhere. See
[the publish throttle budget](../operations/service-quotas.md#the-publish-throttle-budget).

Accounts without temporary Lambda reservation headroom must release admission's
old reservation before upgrading and release the tuned control-plane, delivery,
and entitlement-enforcement reservations before rolling back. A rollback
checkout preserves the ignored `konductor-platform.toml`, so save the tuned file and restore a
previous-version-compatible file, or remove the six new publish settings,
before running the previous validator. The executable commands, verification,
and failure cautions are in
[Upgrade and rollback without temporary Lambda reservation headroom](../operations/service-quotas.md#upgrade-and-rollback-without-temporary-lambda-reservation-headroom).

## Trade-offs

- **Concurrent duplicate timing, not a new maximum.** The path stays
  at-least-once. The previous serial handler could also redeliver as many as
  nine accepted records if it crashed on the tenth, so batching does not raise
  a one-message duplicate bound to ten. Concurrent requests change how quickly
  entries can commit before a crash; consumers dedupe on `idempotencyKey` as before.
- **Disable is no longer immediate.** Disabling a domain stops admission and
  delivery within the liveness window (default 5 minutes), not on the next
  request. The window is configurable and 0 restores per-request reads.
- **Admission reserved concurrency is conditional.** It is omitted by
  default (cap 0), so admission draws from the account's shared pool. This
  removes the queue-starvation coupling between the reserved admission
  capacity and the delivery poller, but an uncapped scale-out multiplies
  cold `DescribeSchema` calls against the Schemas quota; the optional cap
  mitigates until a schema read model takes the registry off the publish
  path.
- **Non-throttle failures wait longer.** With `maxReceiveCount` 26, a
  malformed message takes about 13 minutes instead of about 90 seconds to
  reach the DLQ; the queue-age, delivery-retry, and DLQ alarms make this
  visible.

## Evidence

- `cargo test -p konductor-common` (liveness cache, backoff budget, entry
  chunking), `cargo test -p publish-events`, and
  `cargo test -p publish-events-admission` cover every behavior above with
  `aws-smithy-mocks` and deterministic jitter.
- Template and validator checks:
  `scripts/tests/test_publish_path_template.py` and
  `scripts/tests/test_validate_config.py`.
- The issue #6 load profile was re-run against a dev deployment of this
  change (domain `sales`, ap-southeast-2, runs `bench-20261102-134320`
  and `bench-20261102-135719`; harness:
  `konductor-benchmarks`, in-region Lambda driver, 1,000 events/s for
  450s, 200 in flight, plus a 100 events/s native `PutEvents` floor on a
  throwaway bus):
  - Publish API: 420,000 measured publishes, 100% accepted, **zero
    throttles** (issue #6 saw 294 at the same profile), p50 31.2 ms,
    p95 42.4 ms, p99 67.9 ms. These acknowledgement measurements stop at
    durable SQS storage, so they are not directly comparable with issue #6's
    delivery-latency baselines.
  - Stage breakdown: admission p50 12.1 ms / p99 37.9 ms, queue wait
    p50 38.1 ms / p99 94.2 ms, enqueue-to-delivery p50 50.5 ms /
    p99 133.6 ms. The enqueue-to-delivery figures are the equivalent endpoint
    comparison with issue #6's 164.7 ms median / 295.7 ms p99 queued-path
    baseline, not with its 99.2 ms / 166.2 ms inline experiment. The queue-wait
    p99 of ~94 ms against the 300-second
    queue-age alarm threshold confirms the threshold and the default
    delivery concurrency both hold at this rate; no retuning needed.
  - Native floor: p50 2.9 ms / p99 18.9 ms, so the tuned platform sits
    ~10x above raw `PutEvents` at the median — the admission +
    enqueue cost, with delivery no longer in the request path.
  - Reconciliation: 450,000 accepted publishes (warm-up included) =
    450,000 arrivals, DLQ depth delta 0, `matched: true` — no loss at
    1,000 events/s sustained.
  - Arrival-latency p95/p99 via the CloudWatch Logs probe read ~49s/59s;
    that path is batched log delivery, not bus delivery, so the
    enqueue-to-delivery stage metric is the authoritative figure.

[Decision index](README.md)
