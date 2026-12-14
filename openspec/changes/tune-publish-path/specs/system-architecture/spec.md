# Spec Delta

## MODIFIED Requirements

### Requirement: Platform configuration contract

The platform SHALL classify every customer-supplied setting as fixed-at-setup or updateable. Organisation identifier, AWS Organization ARN, domain environment list, and resource namespace pattern SHALL be fixed at setup. Notification addresses, access-token validity, OAuth URLs, and publish-path capacity settings SHALL be updateable by redeployment. The environment list SHALL describe domain environments only, not separate platform instances.

#### Scenario: Fixed-at-setup change is rejected

- **WHEN** an operator deploys with an organisation identifier, environment list, namespace pattern, or AWS Organization ARN that differs from the deployed stack
- **THEN** deployment tooling SHALL refuse before any resource change
- **AND THEN** the refusal SHALL name the differing setting and state that changing it requires a new deployment

#### Scenario: Updateable setting changes by redeployment

- **WHEN** an operator redeploys with new notification addresses, token validity, or OAuth URLs
- **THEN** the new values SHALL be validated
- **AND THEN** the update SHALL apply without a fixed-at-setup rejection

#### Scenario: Publish-path capacity settings change by redeployment

- **WHEN** an operator redeploys with new publish throttle rate or burst, admission concurrency cap, delivery concurrency limit, or domain liveness window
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

### Requirement: Publish throttle budget warning

Pre-deployment validation SHALL compare the configured API Gateway limits with the account's API Gateway throttle quota in the deployment Region, counting the stage-wide control-plane throttle per method bucket. It SHALL warn, without failing, when one stage's publish rate plus every stage's control-plane ceiling exceeds the account rate, or when the publish burst alone exceeds the estimated account burst. It SHALL also report the total of every stage's limits against the quota as a note.

#### Scenario: Control-plane capacity is counted per method bucket

- **WHEN** validation computes every stage's control-plane ceiling
- **THEN** it SHALL multiply the per-method stage-wide limit by the number of methods the API contracts define, because API Gateway applies the stage throttle to every method independently
- **AND THEN** the burst warning SHALL cover the publish setting alone, because the control-plane burst ceiling exceeds the estimated account burst for any environment count and a warning that always fires gets ignored

#### Scenario: Default configuration fits the default account quota

- **WHEN** validation runs with the default publish throttle, the default three environments, and an account throttle quota of 10,000 requests per second
- **THEN** validation SHALL NOT warn about the throttle budget
- **AND THEN** it SHALL report that all stages at their limits total 19,950 requests per second with a burst of 21,900, against an account quota of 10,000 with an estimated burst of 5,000

#### Scenario: One stage can exceed a lower account quota

- **WHEN** validation runs with the default publish throttle and three environments, and the account throttle quota is 2,500 requests per second
- **THEN** validation SHALL warn that one stage's publish rate plus every stage's control-plane ceiling (7,950 requests per second) exceeds the account rate quota of 2,500
- **AND THEN** the warning SHALL name the publish throttle settings, and validation SHALL NOT fail

#### Scenario: The publish burst alone exceeds the estimated account burst

- **WHEN** validation runs with a publish burst above half the account rate quota
- **THEN** validation SHALL warn that the publish burst setting alone can exceed the estimated account burst
- **AND** the account burst SHALL be estimated as half the account rate quota, because AWS derives the burst from the rate quota
- **AND THEN** the warning SHALL name the publish throttle settings, and validation SHALL NOT fail

#### Scenario: Quota cannot be read

- **WHEN** the account's applied throttle quota cannot be read but the AWS default quota is readable
- **THEN** validation SHALL compare against the AWS default quota and SHALL report that it fell back to it
- **AND THEN** when neither can be read, it SHALL compare against the documented default of 10,000 requests per second and report that it used the default

#### Scenario: Warnings do not block deployment

- **WHEN** validation finds only throttle budget warnings
- **THEN** validation SHALL succeed, and deployment through the supported path SHALL proceed
