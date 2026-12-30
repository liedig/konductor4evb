# Spec Delta

## MODIFIED Requirements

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

## ADDED Requirements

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
