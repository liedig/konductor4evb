# Spec Delta

## MODIFIED Requirements

### Requirement: Entitlement revocation disables uncovered subscriptions asynchronously

Revocation SHALL take effect for new decisions synchronously with the entitlement delete. A revocation worker SHALL then process the queued revocation message, running each record of a batch in its own task with at most four records of a batch at a time: query candidate subscriptions through the producer reverse index across every cross-domain event stream that is not REMOVED, whatever the stream's status, re-evaluate each candidate's producer schema against the consumer domain's remaining current grants through the engine, and where no grant covers, commit disabled per-environment desired state and disable the Konductor-managed EventBridge rule in every environment that has a rule. The worker SHALL reach environments on streams of any non-REMOVED status, including FAILED, and SHALL only ever disable the rule of a FAILED environment or of an environment on a stream that is not ACTIVE; a covered ACTIVE environment on an ACTIVE stream whose stored state is enabled SHALL have its rule re-enabled to repair drift. The worker SHALL retain subscription records, rule identities, and pinned versions. Disablement SHALL be idempotent, and every retry SHALL re-read current grants and re-apply the rule call even when disabled intent is already stored. Worker failures SHALL be retried through the queue's redrive policy and surfaced via the dead-letter queue. When the entitlement read itself fails, the worker SHALL disable the affected rules without committing desired state, each only while enough invocation time remains, and SHALL fail the record so the redelivery completes the disablement. A scheduled reconciliation sweep SHALL re-evaluate subscriptions on every cross-domain stream that is not REMOVED against current coverage, commit disabled desired state where coverage is absent, read each rule's actual state with `DescribeRule`, and call a rule only when its actual state differs from the effective state: `DisableRule` for any environment, or `EnableRule` only for an ACTIVE environment on an ACTIVE stream after a fresh coverage read. The sweep SHALL log and count every repair. Revocation SHALL NOT automatically re-enable subscriptions after a later grant.

#### Scenario: Uncovered subscription is disabled in every environment

- **WHEN** the last entitlement covering an active subscription is revoked and the worker processes the message
- **THEN** the worker SHALL commit disabled desired state and disable the Konductor-managed rule in every environment that has a rule
- **AND THEN** the subscription record, rule identities, and pinned versions SHALL be retained

#### Scenario: Revocation reaches rules on failed streams

- **WHEN** an entitlement is revoked while a candidate's event stream is FAILED or PENDING and an environment's rule is enabled
- **THEN** the worker SHALL disable that rule
- **AND THEN** it SHALL NOT enable any rule on a stream that is not ACTIVE

#### Scenario: Alternative grant cancels disablement

- **WHEN** a candidate subscription remains covered by another current entitlement at evaluation time
- **THEN** the worker SHALL leave its desired state as stored
- **AND THEN** it SHALL re-enable the rule of a covered ACTIVE environment on an ACTIVE stream when the rule's actual state is disabled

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

- **WHEN** the scheduled reconciliation sweep runs
- **THEN** it SHALL read each rule's actual state for every environment that has a rule, including environments the subscriber disabled and environments on FAILED streams
- **AND THEN** where the actual state differs from the effective state it SHALL call the rule and log and count the repair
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

## ADDED Requirements

### Requirement: Coverage sweep run observability

The coverage sweep SHALL log one run summary on every exit, including errors and the invocation deadline, carrying the outcome, a stop reason, a `scanComplete` flag, the run duration, and the counts of scanned, checked, intent-disabled, repaired, missing-rule, and failed candidates as structured fields. Four alarms SHALL cover the sweep: an errors alarm on Lambda errors, a missed-run alarm that fires when no run completes its scan for two hours, a duration early-warning alarm at 200 seconds, and a rule-repairs alarm that fires on any repair. The errors and missed-run alarms SHALL notify the platform notifications topic when notifications are enabled, including when they return to OK; the duration and rule-repairs alarms SHALL change alarm state only. The sweep's schedule SHALL be its only retry layer: asynchronous invocation retries SHALL be disabled.

#### Scenario: Summary on every exit

- **WHEN** a sweep run ends for any reason, including an aborted scan or the invocation deadline
- **THEN** it SHALL log exactly one summary line with the outcome, reason, `scanComplete`, duration, and counts as structured fields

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
