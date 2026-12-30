# Side effects and durability

[Documentation home](../../README.md)

Authoring rubric and dated write-path records. Use [AGENTS.md](../../../AGENTS.md#side-effects-and-durability) for the repository-wide requirement.

> **Snapshot, not a fresh audit:** The original audit is dated 2026-08-25, with named September additions and metadata records dated 2026-09-22. Preserve its failure walks and follow-up IDs. Before using a classification for changed code, verify it and record the new evidence. A `MIGRATE` row does not mean its follow-up shipped.

## Authoring rubric

> **Update (2026-09-16, `protect-domain-managed-resources`):** This change adds no handler write paths. It contains an organization-admin SCP template and UI presentation changes. No Lambda handler gained a DynamoDB write or synchronous side effect, so the audit classifications remain unchanged.

This audit covers every handler path that commits an Amazon DynamoDB write or performs a side effect. The rubric from `add-subscriber-entitlements` requires one synchronous commit. A table stream or an existing durable command envelope must drive other side effects.

Each record answers these questions:

1. Does the written item contain everything a stream consumer needs?
2. Does every side effect follow a committed state transition?
3. Can the side effect use a stream event ID for idempotency?
4. Can it tolerate seconds of stream latency?
5. Can a consumer meet the operational requirements for 24-hour retention and shard blocking?
6. Does an inbound command envelope already provide durability?

## Decision index

The index summarizes the classification and rationale for each write path.

| Call site | Decision | Follow-up |
|---|---|---|
| `register.rs`—registration path | MIGRATE | `stream-driven-domain-registration` |
| `register.rs`—collision-preflight path | MIGRATE | `stream-driven-domain-registration` |
| `update.rs` | MIGRATE | `stream-domain-lifecycle-events` |
| `update.rs` costCenter → retag workflow | STAY | Not applicable |
| `domain-state`—retry-provisioning | MIGRATE | `stream-domain-lifecycle-events` |
| `domain-state`—enable/disable | STAY | Not applicable |
| `finalize-approval` | STAY | Not applicable |
| `decide-registration` | STAY | Not applicable |
| `send-approval-request-notification` | STAY |—(risk noted) |
| Outcome/notification email handlers (5) | ENVELOPE-DRIVEN | Not applicable |
| `subscriptions/subscribe.rs` | STAY (was MIGRATE; updated 2026-12-30: record hold, and activation resumed from the stored record) | Not applicable |
| `subscriptions/update_state.rs` | STAY (confirmed 2026-12-22, `pr17-review-wave4/T2`: fenced commit and convergence) | V34, V44, V68, V78, outcome-event request correlation |
| `subscriptions/unsubscribe.rs` | STAY (updated 2026-12-30: record hold and message-derived execution name) | Ordering limits in the [decision](../../decisions/subscription-lifetimes.md#limits-that-remain) |
| `materialize-subscription-env` | ENVELOPE-DRIVEN (confirmed 2026-12-22, `pr17-review-wave4/T2`: conditional merge preserves stored intent) | V44, V68, materialize compensation, repin race |
| `subscription-extender` | ENVELOPE-DRIVEN (confirmed 2026-12-22, `pr17-review-wave4/T2`: merge variants and stale-enabled correction) | V44, materialize compensation, repin race |
| `publish-events` | ENVELOPE-DRIVEN (confirmed 2026-11-02, `tune-publish-path`: batching, throttle recovery, liveness cache) | Not applicable |
| `publish-events-admission` | STAY (confirmed 2026-11-02, `tune-publish-path`: liveness cache and pre-warm are read-only) | Not applicable |
| `schema-admin` | STAY | Not applicable |
| `schema-promotions` POST/GET | STAY | Not applicable |
| `entitlement-admin` | STAY | Not applicable |
| `binding-admin` | STAY | Not applicable |
| `entitlement-stream-consumer` | Reference (exempt) | Not applicable |
| `system-event-projector` | Reference (exempt) | Not applicable |
| `system-schema-bootstrap` | ENVELOPE-DRIVEN | Not applicable |
| `system-event-notifier` | ENVELOPE-DRIVEN | Not applicable |
| `system-event-router` marker stamp | STAY | Not applicable |
| `system-topic-manager` | ENVELOPE-DRIVEN | Not applicable |
| `entitlement-revocation-worker` | ENVELOPE-DRIVEN (confirmed 2026-12-22, `pr17-review-wave4/T2`: envelope retry and bounded reconciliation) | V21, V24, V34, V44, V68, V78 |
| `entitlement-coverage-sweep` | STAY (confirmed 2026-12-22, `pr17-review-wave4/T2`: scheduled drift and rule repair) | V6, V25, V28, V34, V44, V68 |
| `grant-benchmark` | STAY (non-production) | Not applicable |

## Records by topic

- [Domain management](domain-management.md)
- [Subscriptions](subscriptions.md)
- [Publishing](publishing.md)
- [Schemas](schemas.md)
- [Authorization](authorization.md)
- [Metadata](metadata.md)
- [Remaining inventory and rubric placement](inventory.md)

Keep new records with the affected topic. Record the date, change ID, committed writes, side effects, failure walk, classification, rationale, and any follow-up ID.
