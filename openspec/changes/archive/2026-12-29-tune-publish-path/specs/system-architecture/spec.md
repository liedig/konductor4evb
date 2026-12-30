# Spec Delta

## MODIFIED Requirements

### Requirement: Platform configuration contract

The platform SHALL classify every customer-supplied setting as fixed-at-setup or updateable. Organisation identifier, AWS Organization ARN, domain environment list, and resource namespace pattern SHALL be fixed at setup. Notification addresses, access-token validity, OAuth URLs, and publish-path capacity settings SHALL be updateable by redeployment. The environment list SHALL describe domain environments only, not separate platform instances.

#### Scenario: Fixed-at-setup change is rejected

- **WHEN** an operator deploys with an organisation identifier, environment list, namespace pattern, or AWS Organization ARN that differs from the deployed stack
- **THEN** deployment tooling SHALL refuse before any resource change
- **AND THEN** the refusal SHALL name the differing setting and state that changing it requires a new deployment
- **AND THEN** tooling SHALL NOT rename, replace, orphan, or delete existing resources

#### Scenario: Updateable setting changes by redeployment

- **WHEN** an operator redeploys with new notification addresses, token validity, or OAuth URLs
- **THEN** the new values SHALL be validated
- **AND THEN** the update SHALL apply without a fixed-at-setup rejection

#### Scenario: Publish-path capacity settings change by redeployment

- **WHEN** an operator redeploys with new publish throttle rate or burst, control-plane reserved concurrency, admission concurrency cap, delivery concurrency limit, or domain liveness window
- **THEN** the new values SHALL be validated
- **AND THEN** the update SHALL apply without a fixed-at-setup rejection

#### Scenario: Single organisation-level control plane

- **WHEN** the environment list is configured
- **THEN** it SHALL describe the environments approved domains are provisioned into
- **AND THEN** it SHALL NOT create additional platform instances or environment-qualified platform resource names

### Requirement: Pre-deployment validation with actionable feedback

The platform SHALL validate every contract setting before deployment and report actionable errors. Validation SHALL cover environment syntax, uniqueness, and count; namespace placeholders; organisation identifier syntax; AWS Organization ARN format; notification pairing and SES prerequisites; OAuth HTTPS rules outside local development; and publish-path capacity ranges. The supported deployment path SHALL NOT proceed when validation fails.

#### Scenario: Invalid environment entry fails before deploy

- **WHEN** the configuration contains an environment entry that violates the documented syntax
- **THEN** validation SHALL fail before any deployment
- **AND THEN** the error SHALL name the offending entry and the syntax rule

#### Scenario: Notifications are explicitly enabled or disabled

- **WHEN** exactly one notification address is configured, or a configured address is not verified in SES
- **THEN** validation SHALL fail with an actionable message
- **WHEN** both notification addresses are empty
- **THEN** validation SHALL pass and report that notifications are disabled

#### Scenario: Out-of-range publish-path setting fails before deploy

- **WHEN** a publish-path capacity setting is outside its documented range, for example a delivery concurrency limit below 2
- **THEN** validation SHALL fail before any deployment
- **AND THEN** the error SHALL name the setting and its allowed range

## ADDED Requirements

### Requirement: Aggregate publish quota enforcement

Validation SHALL fail unless aggregate publish rate across both API surfaces plus 4,000-rps headroom fits the observed Regional account throttle. Errors SHALL report aggregate, required, and observed quota. An unavailable bounded lookup SHALL remain non-fatal with an explicit unverified warning.

#### Scenario: Default configuration fits exact boundary

- **WHEN** six stages each publish at 1,000 requests per second and the observed quota is 10,000
- **THEN** validation SHALL accept 6,000 plus 4,000 headroom at the exact boundary

#### Scenario: Undersized observed quota fails

- **WHEN** the same default configuration observes a 9,999-rps quota
- **THEN** validation SHALL fail and report aggregate 6,000, required quota 10,000, and observed quota 9,999

#### Scenario: Custom environment count and rate

- **WHEN** two environments on both API surfaces use 750 rps per stage
- **THEN** aggregate SHALL be 3,000 and required quota SHALL be 7,000

#### Scenario: Quota cannot be observed

- **WHEN** neither Service Quotas lookup observes the applied quota, including timeout
- **THEN** validation SHALL preserve its non-fatal fallback and warn that the configured prerequisite is unverified
- **AND THEN** the warning SHALL report the requirement calculated from the deployed environment count and publish rate, using 10,000 rps only as the default-configuration example

#### Scenario: Custom prerequisite cannot be observed

- **WHEN** six stages use 1,500 rps or two environments on both surfaces use 750 rps and no applied quota can be observed
- **THEN** validation SHALL remain non-fatal and report a required quota of 13,000 rps or 7,000 rps respectively

### Requirement: Independent publish burst advisory

Independently of aggregate-rate enforcement, validation SHALL warn without failing when the configured publish burst exceeds half the observed Regional account rate quota, which is the estimated account burst. The warning SHALL report the configured burst and estimated account burst. An AWS default quota SHALL NOT be treated as an observed quota.

#### Scenario: Burst above the estimated account burst warns

- **WHEN** the configured burst is 6,000 and the observed rate quota is 10,000
- **THEN** validation SHALL exit successfully and warn that configured burst 6,000 exceeds the estimated account burst of 5,000

#### Scenario: Burst advisory requires an observed quota

- **WHEN** no applied Regional account rate quota is observed
- **THEN** validation SHALL NOT evaluate the configured burst against an AWS default or another unobserved value
