# Authorization write paths

[Documentation home](../../README.md)

Dated records from the [side-effects audit](README.md). These are rationale and failure analysis, not proof that the present code still has this shape.

## `entitlement-admin`

- **Committed writes:** one `TransactWriteItems` per route—conditional entitlement put + audit record (create), or conditional delete + audit record (revoke).
- **Side effects:** none in the handler; revocation fan-out rides the entitlements-table stream (the rubric's first application).
- **Decision:** STAY. **Rationale:** already satisfies the principle—the commit is the only synchronous step, and the stream carries the rest.

## `binding-admin`

- **Committed writes:** one `TransactWriteItems` per route—conditional binding put/delete + audit record.
- **Side effects:** none; bindings gate nothing materialized, so no revocation machinery exists to migrate (that arrives with any future binding-gated materialization).
- **Decision:** STAY. **Rationale:** one atomic commit, zero side effects.

## `entitlement-stream-consumer`

- **Committed writes:** conditional marker-item put (idempotency claim on the stream event id, 7-day TTL); best-effort marker delete on forward failure.
- **Side effects:** SQS revocation message + `EntitlementRevoked` business event, both built entirely from the stream record's old image.
- **Failure walk:** crash after claim before both sends → retry skips (marker held); the hourly sweep converges the missed disablement, but a crash between the SQS send and the event emission loses `EntitlementRevoked` permanently (the audit record committed with the delete remains the durable history). Accepted in the original design ("a lost revocation is worse than a duplicate").
- **Decision:** reference implementation—exempt from judgment per this audit's charter. Recorded for completeness.

## `entitlement-revocation-worker`

Updated 2026-12-22 for change `pr17-review-wave4/T2`.

- **Committed writes:** for an uncovered candidate, one conditional `UpdateItem` sets `environments.{env}.enabled=false` and `updatedAt`, or finds the value already committed. The fence is unchanged. Candidates include ACTIVE and FAILED environments on every stream that is not REMOVED.
- **Side effects:** `DisableRule` after the disabled-intent commit and also when intent was already disabled; covered ACTIVE environments on ACTIVE streams can be repaired with `EnableRule`. An entitlement-read failure causes fail-closed `DisableRule` without a desired-state commit. No business event is emitted.
- **Rubric:** (1) partly—the item has desired state but coverage lives in the entitlements table; (2) yes except F3 fail-closed disables, which only narrow delivery; (3) rule calls are idempotent by value; (4) no—revocation must disable promptly rather than wait for a stream consumer; (5) yes in principle; (6) yes—the revocation SQS message supplies three receives and a DLQ.
- **Failure walk:** a crash after commit and before a rule call is retried; redelivery still disables already-disabled intent. A late enable is corrected by the caller's reread, redelivery, or sweep. One candidate failure does not block other candidates or unrelated producers. If an entitlement read fails, each affected rule is disabled while at least four seconds remain and the record fails; desired state is kept so covered rules recover after reads recover. A failed corrective disable leaves the accepted V68 window until redelivery or sweep. Deadline aborts and semaphore failures become per-record batch item failures.
- **Decision:** ENVELOPE-DRIVEN.
- **Rationale:** the revocation envelope, idempotent bounded reconciliation, and hourly sweep provide recovery without delaying prompt disablement behind a second stream consumer.
- **Follow-up:** V21 (worker failure metric), V24 (rule-call headroom), V34 (fail-closed metric), V44 (self-subscription late-call gap), V68 (accepted incomplete-disable window), and V78 (queue receive/delete/purge policy).

## `entitlement-coverage-sweep`

Updated 2026-12-22 for change `pr17-review-wave4/T2`.

- **Committed writes:** after a fresh coverage read, one conditional `UpdateItem` disables stored intent for an uncovered environment and updates `updatedAt`; it leaves the command fence unchanged. The scan covers ACTIVE and FAILED environments on every stream that is not REMOVED.
- **Side effects:** `DescribeRule` on every candidate; `DisableRule` or, only for a covered ACTIVE environment on an ACTIVE stream after fresh coverage, `EnableRule` when actual state differs from effective state. Fail-closed `DisableRule` follows a failed read after the sweep's own enable. Structured drift, repair, and terminal summary logs feed CloudWatch alarms.
- **Rubric:** (1) partly—the item has desired state but coverage lives in the entitlements table; (2) yes except drift repairs, which apply stored state, and fail-closed disables; (3) rule calls are idempotent by value; (4) not applicable to a scheduled reconciliation; (5) not applicable; (6) no inbound envelope—the hourly schedule is the backstop and asynchronous Lambda retries are disabled.
- **Failure walk:** drift is repaired and counted; no drift makes no rule call. A missing rule converges only when effective state is disabled. Describe and candidate failures are logged and the scan continues, then returns an error. An entitlement-read failure aborts without an intent write or enable, after correcting any rule the run enabled. A failed corrective disable or the deadline aborts with a terminal summary; the next hourly or manual run retries. A crash after commit and before a rule call, or a late enable from another producer, is repaired by the next sweep or command.
- **Decision:** STAY.
- **Rationale:** the sweep is the reconciliation backstop on which the command paths rely; there is no upstream transition or envelope from which to drive its full-table scan.
- **Follow-up:** V6 (alarm routing beyond C3), V25 and V28 (resumable scan), V34 (fail-closed metric), V44 (self-subscription late-call gap), and V68 (accepted incomplete-disable window).
