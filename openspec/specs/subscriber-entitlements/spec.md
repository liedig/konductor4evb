# Capability: Subscriber Entitlements

## Purpose

How the platform grants and revokes consumer-domain access to producer event contracts: an entitlement store holding additive coverage grants, dual-authorized administration, coverage evaluation inside the grant engine, and the revocation pipeline that converges existing subscriptions when coverage is withdrawn.

## Requirements

### Requirement: Entitlement storage holds consumer-domain coverage grants

Konductor SHALL store entitlements in a dedicated entitlements table keyed by consumer domain with a stable entitlement identifier. An entitlement SHALL grant a consumer domain coverage of the producer schemas matched by exactly one scope pattern: a string in the EventBridge schema-name charset with an optional single trailing `*`. The pattern `*` SHALL cover all schemas from the producer domain including schemas created later; an exact name SHALL cover all versions of one schema including versions published later; a name prefix with a trailing `*` SHALL cover the matching family including matching schemas created later. Malformed patterns SHALL be rejected before any write. Every entitlement SHALL carry consumer domain, producer domain, scope pattern, creation metadata, and the trusted actor that created it. Entitlements SHALL be environment-agnostic: coverage SHALL be evaluated identically regardless of the environment the consumer works in, and per-environment control SHALL live in the subscription rather than the entitlement. Revocation SHALL delete the entitlement row; revoked history SHALL exist only in audit records, so current coverage is always an existence check.

#### Scenario: Domain-wide pattern covers future schemas

- **WHEN** a consumer domain holds an entitlement with scope pattern `*` for producer domain `orders`
- **AND WHEN** a publisher later creates a new schema in `orders`
- **THEN** the new schema SHALL be covered without any entitlement change

#### Scenario: Exact-name pattern covers future versions

- **WHEN** a consumer domain holds an entitlement whose scope pattern is the exact name of one producer schema
- **AND WHEN** a publisher later appends a new version to that schema
- **THEN** the new version SHALL be covered without any entitlement change

#### Scenario: Prefix pattern covers a family including future members

- **WHEN** a consumer domain holds an entitlement with scope pattern `Order*` for producer domain `orders`
- **THEN** existing and later-created `orders` schemas whose names begin with `Order` SHALL be covered
- **AND THEN** schemas whose names do not begin with `Order` SHALL NOT be covered

#### Scenario: Malformed pattern rejected

- **WHEN** an entitlement create carries a scope pattern outside the schema-name charset or with a wildcard other than a single trailing `*`
- **THEN** the request SHALL be rejected and no entitlement SHALL be created

#### Scenario: Coverage is environment-agnostic

- **WHEN** a subscription is created under a covering entitlement with per-environment directives
- **THEN** the entitlement SHALL cover every environment's directive identically
- **AND THEN** per-environment versions and enablement SHALL be governed by the subscription alone

#### Scenario: Revoked entitlement no longer covers

- **WHEN** an entitlement is revoked
- **THEN** the entitlement row SHALL cease to exist
- **AND THEN** subsequent coverage checks SHALL deny, with history available only in audit records

### Requirement: Entitlement administration is dual-authorized on the OAuth surface

Entitlement administration SHALL be exposed as flat-verb routes on the OAuth control-plane surface only: `POST /entitlements`, `GET /entitlements?consumerDomain=|producerDomain=`, and `DELETE /entitlements/{entitlementId}`. Create and revoke SHALL be authorized by the `platform-admin` global role or a `publisher` binding on the entitlement's producer domain. List SHALL additionally authorize a `subscriber` binding matching the queried consumer domain. The IAM surface SHALL NOT expose entitlement administration in this capability version.

#### Scenario: Producer self-service sharing

- **WHEN** a caller with a `publisher` binding for producer domain `orders` creates an entitlement covering `orders` schemas for a consumer domain
- **THEN** the API SHALL create the entitlement and commit its audit record with the mutation

#### Scenario: Producer cannot share another domain's schemas

- **WHEN** a caller with a `publisher` binding for `orders` attempts to create an entitlement covering producer domain `payments`
- **THEN** the API SHALL return `403 Forbidden`
- **AND THEN** no entitlement SHALL be created

#### Scenario: Platform-admin administers any entitlement

- **WHEN** an OAuth caller with the `platform-admin` global role creates, lists, or revokes entitlements for any domain pair
- **THEN** the API SHALL perform the operation

#### Scenario: Subscriber lists its own consumer entitlements

- **WHEN** a caller with a `subscriber` binding on consumer domain `checkout` lists entitlements filtered by `consumerDomain=checkout`
- **THEN** the API SHALL return that consumer domain's current entitlements

#### Scenario: IAM surface has no entitlement administration

- **WHEN** any caller requests entitlement administration on the IAM control-plane surface
- **THEN** no such route SHALL exist

### Requirement: Entitlement mutations are conditional with atomic audit

Entitlement creates SHALL be idempotent for the same consumer domain, producer domain, and scope via a not-exists condition. Revokes SHALL be conditioned on the entitlement's current existence. Every mutation SHALL commit a token-free audit record (mutation type, trusted actor, timestamp, scope summary) in the same transaction as the mutation itself. A committed revoke SHALL result in exactly one revocation message carrying the full revoked scope being enqueued to the revocation queue, produced from the entitlements table stream so the notification is atomic with the delete and cannot be lost by a post-commit handler failure. Duplicate stream deliveries SHALL NOT produce duplicate revocation messages. A committed revoke SHALL also emit an `EntitlementRevoked` business event on the control-plane bus.

#### Scenario: Identical re-create is idempotent

- **WHEN** an identical active entitlement already exists for a create request
- **THEN** the operation SHALL succeed without creating a duplicate
- **AND THEN** exactly one entitlement SHALL exist for that consumer, producer, and scope

#### Scenario: Mutation and audit commit atomically

- **WHEN** any entitlement mutation commits
- **THEN** its audit record SHALL exist in the same committed transaction
- **AND THEN** a failed mutation SHALL NOT leave an audit record, and a failed audit SHALL NOT leave a mutation

#### Scenario: Revoke enqueues the revocation workflow

- **WHEN** an entitlement revoke commits
- **THEN** exactly one revocation message carrying the revoked consumer domain, producer domain, and scope SHALL be enqueued for asynchronous subscription re-evaluation

#### Scenario: Revocation notification survives handler failure

- **WHEN** an entitlement revoke commits
- **AND WHEN** the administration handler fails before returning a response
- **THEN** the revocation message SHALL still be enqueued via the entitlements table stream
- **AND THEN** an `EntitlementRevoked` business event SHALL still be emitted

### Requirement: Subscribe authorization composes binding and coverage inside the grant engine

The grant engine SHALL evaluate subscribe-family actions against both authorization stores inside a single `authorize()` call, addressed through a composite resource of the form `{consumerDomain}/{producerDomain}/{eventName}` constructed by typed helpers. For `subscription:create` and `subscription:enable`, the engine SHALL allow only when the caller holds a `subscriber` binding on the consumer domain AND at least one current entitlement covers the producer schema; overlapping entitlements SHALL compose additively. For `subscription:disable` and `subscription:delete`, the engine SHALL require only the `subscriber` binding so subscribers retain lifecycle control after revocation. Self-subscription (consumer equals producer) SHALL be implicitly covered and require only the binding check. Malformed composite resources SHALL deny. Callers SHALL NOT compose binding and entitlement checks outside the engine.

#### Scenario: Covered subscribe is allowed

- **WHEN** a caller holds a `subscriber` binding on consumer domain `checkout` and `checkout` holds a covering entitlement for the target producer schema
- **THEN** the engine SHALL allow `subscription:create`

#### Scenario: Missing entitlement denies despite binding

- **WHEN** a caller holds a `subscriber` binding on `checkout` but no current entitlement covers the target producer schema
- **THEN** the engine SHALL deny
- **AND THEN** the API SHALL return `403 Forbidden`

#### Scenario: Alternative covering grant preserves access

- **WHEN** a consumer domain holds two overlapping entitlements covering a schema and one is revoked
- **THEN** the engine SHALL continue to allow subscribe and enable actions for that schema through the remaining entitlement

#### Scenario: Post-revocation lifecycle control retained

- **WHEN** an entitlement covering an existing subscription has been revoked
- **THEN** an authorized subscriber SHALL remain able to disable or delete the subscription
- **AND THEN** enable SHALL be denied

#### Scenario: Self-subscription is implicitly covered

- **WHEN** a caller with a `subscriber` binding on a domain subscribes that domain to one of its own schemas
- **THEN** the engine SHALL allow without any entitlement

#### Scenario: Malformed composite resource denies

- **WHEN** the engine receives a subscribe-family action with a resource that does not parse as `{consumerDomain}/{producerDomain}/{eventName}`
- **THEN** the engine SHALL deny and log the internal reason without tokens, claims, or payloads

### Requirement: Entitlement revocation disables uncovered subscriptions asynchronously

Revocation SHALL take effect for new decisions synchronously with entitlement deletion. A worker SHALL process queued records concurrently, up to four per batch, re-evaluate coverage on every non-REMOVED cross-domain stream, and commit disabled desired state and disable each uncovered rule. Retries SHALL re-read coverage and remain idempotent; exhausted retries SHALL reach the DLQ. Revocation SHALL NOT automatically re-enable subscriptions after a later grant.

#### Scenario: Uncovered subscription is disabled in every environment

- **WHEN** the last entitlement covering an active subscription is revoked and the worker processes the message
- **THEN** the worker SHALL commit disabled desired state and disable the Konductor-managed rule in every environment that has a rule
- **AND THEN** the subscription record, rule identities, and pinned versions SHALL be retained

#### Scenario: Revocation reaches rules on failed streams

- **WHEN** an entitlement is revoked while a candidate's event stream is FAILED or PENDING and an environment's rule is enabled
- **THEN** the worker SHALL disable that rule
- **AND THEN** it SHALL NOT enable any rule on a stream that is not ACTIVE
- **AND THEN** it SHALL NOT enable the rule of a FAILED environment

#### Scenario: Retry reapplies the disable when intent is already stored

- **WHEN** a revocation record is redelivered after disabled desired state was committed but its rule call failed
- **THEN** the worker SHALL call `DisableRule` again even though disabled intent is already stored

#### Scenario: Alternative grant cancels disablement

- **WHEN** a candidate subscription remains covered by another current entitlement at evaluation time
- **THEN** the worker SHALL leave its desired state as stored
- **AND THEN** it SHALL re-enable the rule of a covered ACTIVE environment on an ACTIVE stream only when its stored desired state is enabled and the rule's actual state is disabled

#### Scenario: Worker failure retries and surfaces

- **WHEN** disabling fails for a subset of candidates
- **THEN** the message SHALL be retried through the queue's redrive policy with current grants re-read
- **AND THEN** a message that exhausts retries SHALL land in the dead-letter queue with an alarm

#### Scenario: Entitlement read failure disables without committing

- **WHEN** the worker cannot read entitlements while processing a revocation message
- **THEN** it SHALL disable the affected rules without committing desired state, each only while at least 4 seconds of invocation time remain
- **AND THEN** it SHALL fail the record so the redelivery completes the disablement and later restores covered rules from the kept intent

#### Scenario: Independent revocation records progress concurrently

- **WHEN** one producer's revocation record is held in flight and another producer's record is in the same batch
- **THEN** the worker SHALL process the second record in its own task, up to four records of a batch at a time
- **AND THEN** a record that cannot start or finish in time SHALL be reported for retry

#### Scenario: Reconciliation sweep disables uncovered drift

- **WHEN** the scheduled reconciliation sweep runs on every cross-domain stream that is not REMOVED
- **THEN** it SHALL read each rule's actual state with `DescribeRule` for every environment that has a rule, including environments the subscriber disabled and environments on FAILED streams
- **AND THEN** where actual state differs from effective state it SHALL call `DisableRule`, or `EnableRule` only for a covered ACTIVE environment on an ACTIVE stream after a fresh coverage read, and log and count the repair
- **AND THEN** an uncovered environment SHALL have disabled desired state committed after a fresh coverage read

#### Scenario: Sweep read failure aborts without disabling

- **WHEN** the sweep cannot read entitlements during a run
- **THEN** it SHALL abort the run with an error
- **AND THEN** it SHALL NOT disable subscriptions in bulk and SHALL NOT write desired state

#### Scenario: Retry honors a newly added grant

- **WHEN** a retry runs after a new covering entitlement was created for a previously uncovered candidate
- **THEN** the retry SHALL evaluate the candidate as covered and skip disablement

#### Scenario: No automatic re-enablement

- **WHEN** a new entitlement is created after subscriptions were disabled for lack of coverage
- **THEN** those subscriptions SHALL remain disabled until an authorized subscriber deliberately enables them

### Requirement: Schema catalog visibility follows entitlement coverage

The consumer schema catalog SHALL expose exactly the schemas covered by the queried consumer domain's current entitlements, expanded across environments against the per-environment registries with overlapping coverage deduplicated. A consumer domain with no current entitlements SHALL receive an empty catalog list. Every catalog page and detail request SHALL re-evaluate current entitlements; continuation tokens SHALL be cursors only and SHALL NOT snapshot authorization state. `platform-admin` and `platform-auditor` SHALL receive the platform-wide catalog, unfiltered by entitlements, when they query no consumer domain, with `platform-auditor` read-only. No catalog table SHALL be introduced; registries remain the source of truth.

#### Scenario: Catalog expands current entitlements

- **WHEN** a caller with a `subscriber` binding on `checkout` requests the catalog for `checkout`
- **THEN** the response SHALL contain exactly the schemas matched by `checkout`'s current entitlement scope patterns, deduplicated, with latest version per environment

#### Scenario: Zero entitlements yields an empty catalog

- **WHEN** a caller queries the catalog for a consumer domain with no current entitlements
- **THEN** the response SHALL be an empty list
- **AND THEN** the response SHALL NOT indicate which producer domains or schemas exist

#### Scenario: Revocation takes effect on the next catalog request

- **WHEN** an entitlement is revoked between two catalog requests
- **THEN** the second request SHALL exclude the previously covered schemas

#### Scenario: Platform roles inspect the full catalog

- **WHEN** a `platform-admin` or `platform-auditor` caller requests the catalog without a consumer domain
- **THEN** the response SHALL span all discoverable schemas unfiltered by entitlements
- **AND THEN** `platform-auditor` SHALL NOT be able to perform any mutation
- **WHEN** a `platform-admin` or `platform-auditor` caller requests the catalog with a consumer domain
- **THEN** the response SHALL contain only the schemas covered by that consumer domain's current entitlements
- **AND THEN** no `subscriber` binding SHALL be required of the platform role

### Requirement: Coverage sweep run observability

The sweep SHALL log one structured summary on every exit with outcome, reason, `scanComplete`, duration, and candidate counts. Errors, missed-run, 200-second duration, and rule-repairs alarms SHALL cover the run. Errors and missed-run alarms SHALL notify the platform topic on ALARM and OK when enabled; duration and repair alarms SHALL only change state. The hourly schedule SHALL be the only retry layer.

#### Scenario: Summary on every exit

- **WHEN** a sweep run ends for any reason, including an aborted scan or the invocation deadline
- **THEN** it SHALL log exactly one summary line with the outcome, reason, `scanComplete`, duration, and the scanned, checked, intent-disabled, repaired, missing-rule, and failed counts as structured fields

#### Scenario: Missed runs alarm

- **WHEN** no sweep run completes its scan for two consecutive hours
- **THEN** the missed-run alarm SHALL notify the platform notifications topic
- **AND THEN** it SHALL notify again when a run completes its scan

#### Scenario: Rule repairs are visible

- **WHEN** a sweep run repairs at least one rule
- **THEN** the repair SHALL be logged with the identity, actual state, effective state, stored value, and coverage
- **AND THEN** the rule-repairs alarm SHALL fire

#### Scenario: Schedule is the only retry

- **WHEN** a scheduled sweep invocation fails
- **THEN** Lambda SHALL NOT retry it asynchronously
- **AND THEN** the next hourly schedule SHALL be the next run
