# Proposal

## Why

Issue #6 benchmarked the publish path at 1,000 messages per second after warm-up. It measured a median delivery time of 164.7 ms, against 74.7 ms for native EventBridge publishing, and a version without the queue cut Konductor's overhead from about 90 ms to about 25 ms. During warm-up, 294 requests were throttled at the admission cap of 100 concurrent executions, and the queued path hit EventBridge throttling with delays of up to 150 seconds.

Reading the code shows where the time and the limits come from:

- **Delivery runs one record at a time.** `publish-events` handles a 10-record batch serially, with one `PutEvents` call per record.
- **The domain is read twice per event.** Admission and delivery each make an uncached `GetItem` on the domain.
- **Konductor sets its own low limits.** The API Gateway stage throttle (50 rps, burst 100) covers `/publish` together with every control-plane route. Admission also has a hard reserved-concurrency cap of 100.
- **Delivery has no concurrency bound.** Nothing stops it from scaling into EventBridge throttling.
- **Throttled records wait too long and can be lost to the DLQ.** They wait out the full 30-second visibility timeout, and three receives are enough to dead-letter a valid event.

The publish API should perform as well as the platform allows. Its limits should be AWS quotas that operators can raise, or Konductor settings that operators can tune. Those settings should be sized so that publish traffic cannot use up the API Gateway throttle that the account shares with every other route. The change keeps today's store-and-forward contract: after a `202`, Konductor owns delivery.

## What Changes

- **Aggregate publish capacity.** Every OAuth and IAM environment stage gives POST /publish a 1,000-rps / 500-burst method throttle. Six default stages aggregate to 6,000 rps. Validation requires that aggregate plus 4,000 rps of non-publish/control-plane headroom to fit the observed account quota (10,000 rps by default), and fails when undersized. An unobservable quota keeps the bounded non-fatal fallback with an explicit unverified warning.
- **Critical control-plane and entitlement enforcement isolation.** A reserved-concurrency setting defaults to 10 for every non-publish API Lambda and the management OAuth authorizer. A separate uncapped publish OAuth authorizer isolates management authentication from publish-originated JWKS misses. The entitlement stream consumer and coverage sweep each reserve one execution; the revocation worker reserves two with a matching SQS `MaximumConcurrency` so independent producers' revocation batches can progress concurrently. This improves independent-producer progress without guaranteeing strict per-producer fairness. Delivery reserves 50 executions by default in addition to the 150 control-plane and four enforcement reservations, so the default Regional account quota must be at least 304 to retain Lambda's minimum 100 unreserved executions.
- **No admission concurrency cap by default.** `publish-events-admission` loses its fixed reserved concurrency. An optional setting restores a cap.
- **Bounded and protected delivery concurrency.** The publish queue's event source mapping gets a configurable `MaximumConcurrency` (default 50), and delivery reserves the same number of executions. Admission cannot starve accepted events of delivery capacity, and the poller cannot invoke beyond delivery's protected allocation.
- **Batched delivery.** `publish-events` groups a batch by target bus into `PutEvents` requests within EventBridge's entry-count and request-size limits, sends the groups concurrently, and maps each failed entry back to its SQS message. The delivered envelope does not change.
- **Throttle recovery.**
  - Throttled entries are retried inside the invocation with backoff and jitter.
  - Messages still throttled after that become visible again after a short exponential backoff with jitter, instead of the full visibility timeout.
  - Fresh messages receive at least approximately ten minutes of minimum-backoff recovery during sustained throttling; longer outages can exhaust the receive budget and require DLQ recovery.
  - Failures for other reasons keep today's timing.
- **Domain liveness cache.** Admission and delivery share a cache in `konductor-common` that remembers only `ACTIVE` domains. Its lifetime is configurable, defaults to 5 minutes, and a value of 0 turns caching off. `INACTIVE` and missing domains are never cached. **Behavior change:** disabling a domain now stops publishing and delivery within the configured lifetime, instead of on the next request. Re-enabling still takes effect immediately.
- **Init pre-warm.** Admission opens its DynamoDB and SQS connections during Lambda init with best-effort calls, so the first request on a new instance doesn't pay for the TLS handshakes.
- **Latency observability.** New metrics for admission latency, queue wait, and enqueue-to-delivery time, plus alarms on publish DLQ depth and on the age of the oldest queued message.
- **Subscription state ordering and revocation repair.** Review of this change found that the queued `POST /subscriptions/state` handler, the entitlement revocation worker, and the hourly coverage sweep can race on the same subscription state. The change therefore also:
  - orders state commands by their API Gateway acceptance time, so an older redelivered command cannot overwrite a newer one,
  - converges EventBridge rules to the stored state; if the revocation worker cannot read entitlements, it disables the affected rules and keeps the stored state, while the sweep stops without disabling subscriptions in bulk,
  - extends revocation and the sweep to every cross-domain stream that is not `REMOVED`, and adds sweep alarms and a run summary,
  - allows only the API Gateway SQS role to send to the subscriptions queue and its DLQ, so replay goes through the API.

  The rationale is in `docs/decisions/revocation-transition-protocol.md`.
- **Documentation.**
  - A decision record for the publish path and one for the subscription transition protocol.
  - Updates to the publish-validation architecture page, the service-quotas page (which limits remain and how to size them), the configuration reference, the publishing guide, and the side-effects records.
  - A discrepancy entry for the undercounted activation burst in `service-quotas.md`.
  - A `CHANGELOG.md` entry.

## Capabilities

### New Capabilities

None. The behavior belongs to the existing capabilities listed below.

### Modified Capabilities

- `event-publishing`: adds requirements for:
  - publish-path capacity limits (a separate publish throttle, no admission cap by default, bounded delivery concurrency),
  - batched delivery,
  - throttled-delivery recovery,
  - bounded domain liveness caching,
  - latency observability.
- `domain-management`: platform-managed disable now stops publishing and delivery within the configured liveness window instead of immediately. Re-enable and subscription-activation behavior are unchanged.
- `system-architecture`:
  - the platform configuration contract gains the six publish-path settings as updateable settings,
  - pre-deployment validation range-checks them,
  - aggregate quota validation enforces the publish capacity prerequisite.
- `async-command-processing`: adds requirements for subscription state command ordering, timestamp validation, outcome events, rule convergence, retryable store read failures, and the queue sender policy.
- `subscriber-entitlements`: revocation processes records concurrently and reaches every cross-domain stream that is not `REMOVED`; the coverage sweep repairs rule drift and reports every run.

## Impact

- **Code:** `event-streams/functions/publish-events` (batching, throttle recovery, domain cache, latency fields), `event-streams/functions/publish-events-admission` (domain cache, init pre-warm), and a new shared liveness cache in `lib/konductor-common`. The transition protocol changes the subscription command handler, `materialize-subscription-env`, `entitlement-revocation-worker`, `entitlement-coverage-sweep`, and shared reconciliation code in `lib/konductor-common`.
- **Infrastructure:** `konductor-core-stack.yaml`:
  - new parameters,
  - publish method throttles on the authoring stages,
  - conditional admission reserved concurrency,
  - a separate uncapped publish OAuth authorizer selected only by POST /publish,
  - delivery `ScalingConfig` and matched reserved concurrency,
  - the publish queue's `maxReceiveCount`,
  - IAM changes: delivery gets `sqs:ChangeMessageVisibility`, admission gets `sqs:GetQueueAttributes`,
  - environment variables, metric filters, and alarms.
- **Configuration:** `scripts/validate-config.py`, `konductor-platform.toml.example`, and `docs/reference/configuration.md` gain six updateable settings. The rendered environment stages carry the publish throttle. `validate-config.py` reads the API Gateway account throttle quota (`L-8A5B8E43`) through the Service Quotas API with the operator's credentials. Validation enforces 2 × environments × rate + 4,000 <= observed quota. An undersized observed quota fails with aggregate, required, and observed values. An unavailable applied quota remains nonfatal and explicitly unverified; neither the AWS default nor the documented default is treated as an observation. A separate nonfatal burst advisory remains.
- **APIs:** request and response contracts are unchanged. `429` responses from API Gateway now start at the publish throttle rather than the shared 50 rps stage limit.
- **Operations:** the publish throttle setting, the account Lambda concurrency, the API Gateway account throttle, and the EventBridge `PutEvents` quota become the publish path's main limits.
  - Without a cap, admission can scale far beyond 100 instances. Each new instance fetches its schemas from the registry, so with a low Schemas API quota a sharp scale-out can trigger fail-closed `503`s. The optional cap mitigates this until a schema read model takes the registry off the publish path.
- **Out of scope** (separate changes or deferred):
  - rates per environment or per domain,
  - the schema read model,
  - copies of the metadata pointer and bindings to remove hot-item limits,
  - caching Allow decisions,
  - direct publishing with a queue fallback,
  - changing Lambda memory size.
