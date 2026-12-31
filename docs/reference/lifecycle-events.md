# Lifecycle events

[Documentation home](../README.md)

Internal control-plane events, not the business events delivered to subscribers.

## Event bus and lifecycle events

The **konductor bus** (`konductor-bus`) carries all internal lifecycle events. It is a platform resource—a single bus per Konductor deployment, not per env. It is the backbone for workflow orchestration—events trigger Step Functions executions and EventBridge rules invoke notification Lambdas.

### Event catalog

| Detail type | Source | Emitted by | Triggers |
|------------|--------|-----------|----------|
| `RegisterDomainSucceeded` | `konductor.domain-management` | Command handler (register) | Not applicable |
| `RegisterDomainFailed` | `konductor.domain-management` | Command handler (register) | Registration-failed notification Lambda |
| `UpdateDomainSucceeded` | `konductor.domain-management` | Command handler (update) | Retag workflow (cost-center changes); system-topic-manager owner-email reconciliation (owner changes) |
| `UpdateDomainFailed` | `konductor.domain-management` | Command handler (update) | Not applicable |
| `DomainRegistrationApproved` | `konductor.domain-management` | Approval workflow | Provision-domain workflow (outer); approval-outcome notification Lambda |
| `DomainRegistrationRejected` | `konductor.domain-management` | Approval workflow | Rejection notification Lambda |
| `DomainApprovalNotificationFailed` | `konductor.domain-management` | Approval workflow | Registration-delayed notification Lambda (owner-facing, no technical detail) |
| `DomainProvisioningSucceeded` | `konductor.domain-management` | Provision-domain workflow | Provisioning-succeeded notification Lambda |
| `DomainProvisioningFailed` | `konductor.domain-management` | Provision-domain workflow | Provisioning-failed notification Lambda |
| `SubscribeSucceeded` / `SubscribeFailed` | `konductor.event-streams` | Subscription command handler | Not applicable |
| `UpdateSubscriptionSucceeded` / `UpdateSubscriptionFailed` | `konductor.event-streams` | Subscription command handler | Not applicable |
| `UnsubscribeSucceeded` / `UnsubscribeFailed` | `konductor.event-streams` | Subscription command handler | Not applicable |
| `SubscriptionActivated` | `konductor.event-streams` | Activate-subscription workflow | Not applicable |
| `SubscriptionActivationFailed` | `konductor.event-streams` | Activate-subscription workflow | Not applicable |
| `SubscriptionRemoved` | `konductor.event-streams` | Remove-subscription workflow | Not applicable |
| `SchemaVersionPublished` | `konductor.schema-management` | Schema-admin (after a committed create/append); promote-schema workflow (after a replayed prefix lands) | Subscription-extender Lambda |
| `SchemaPromotionStarted` | `konductor.schema-management` | Schema-promotion stream consumer (VALIDATING→REPLAYING) | Platform-operator notifications |
| `SchemaPromotionCompleted` | `konductor.schema-management` | Schema-promotion stream consumer (→COMPLETED) | Platform-operator notifications |
| `SchemaPromotionFailed` | `konductor.schema-management` | Schema-promotion stream consumer (→FAILED), system-event-notifier (producer email) | Platform-operator notifications |
| `SubscriptionEnvironmentExtended` | `konductor.event-streams` | Subscription-extender Lambda | Not applicable |

The `DomainProvisioningFailed` payload carries `failedEnvironment` (or `null` for domain-level failures), `failedStep`, `errorCode`, `errorMessage`, and an aggregated `compensationErrors` array from any rollback runs. `SubscriptionActivationFailed` carries `failedEnvironment`, `failedStep`, and `errorMessage` (no compensation errors—activation has no rollback; per-environment outcomes ride on both subscription lifecycle events).

All three promotion events share a base payload: `promotionId`, `domain`, `schemaName` (the event name, not the registry's full name), `sourceEnvironment`, `targetEnvironment`, and `toVersion`, plus `fromVersion` once the replay prefix is known. `SchemaPromotionCompleted` adds a `repin` summary (`matched`, `repinned`, `failed`) when the re-pin phase ran; `SchemaPromotionFailed` adds `reason` (`DIVERGED` or `REPLAY_FAILED`) and `failedVersion` when the replay produced a partial prefix. They are emitted by the stream consumer off committed promotions-table transitions, so they are at-least-once and can arrive seconds after the transition.

### Subscribe and unsubscribe payloads

`SubscribeSucceeded` with `idempotent: true` means the subscription already existed and keeps its settings; `status` reports the stored status. `SubscribeFailed` with the reason `superseded by a newer unsubscribe` means that an unsubscribe accepted after this create was processed first, so the create changed nothing.

`UnsubscribeSucceeded` with `idempotent: true` means the command changed nothing: the subscription was already `REMOVED`, or the current one was created after SQS accepted the command. Without that field, the removal has started, and `SubscriptionRemoved` reports its completion.

### Subscription state update payloads

`UpdateSubscriptionSucceeded.environments` reports each converged environment's **effective state**, not an echo of the requested state. A requested enable can therefore carry `enabled: false` when a revocation or newer command wins during reconciliation. Superseded environments are omitted when other environments converge; if every requested environment is superseded, the handler emits `UpdateSubscriptionFailed` instead.

Enabling a FAILED environment first rematerializes it with the rule disabled. When the reconciler outcome is `Rematerialized`, the Succeeded event reports the stored enabled intent and includes the existing `materialization` payload key for that environment. The key carries the `MaterializeStatus` wire string: `AWAITING` when the stored environment is AWAITING_PROMOTION, or `FAILED` when materialization failed. Neither means the environment is ACTIVE or its rule is enabled.

`UpdateSubscriptionFailed.reason` is free text with these transition-protocol values:

| Reason | Meaning |
|---|---|
| `superseded by a newer state change` | A newer command committed every requested environment. Existing rules are still converged to stored effective state. |
| `no covering entitlement for consumer '<consumer>' on '<schema>'` | An enable lacks coverage. This existing not-entitled reason also applies when a superseded enable has no covering entitlement. |
| `retries exhausted` | The command did not finish within the queue's approximate receive budget. Some environments may have committed; read the subscription and send a new API command only if its state still needs to change. |
| `invalid command time` | The internal SQS timestamps were malformed or outside the accepted bound, so the command made no write and was acknowledged. |

The receive count is approximate: `retries exhausted` can occasionally be missing or can arrive before a final attempt later succeeds, and separate attempts can emit more than one outcome event. A replay is a new `POST /subscriptions/state` command with a new outcome. Event order does not establish current state: a redelivered older command can emit `superseded by a newer state change` after the newer command's outcome. Read the subscription when you need its current state. For cross-domain streams the hourly sweep converges rules to stored state; a self-subscription rule can remain different until the next command.

Domain-management events use the source `konductor.domain-management`; subscription events use `konductor.event-streams`. The `DomainRegistrationApproved` event is the key orchestration trigger—it initiates the provisioning workflow via an EventBridge rule on the konductor bus.

**Platform operator notifications.** In addition to the per-event owner notifications above, platform operators get full lifecycle visibility through one subscription point. A single EventBridge rule with an input transformer forwards every lifecycle event on the konductor bus (any `source` with the `konductor.` prefix) to the `konductor-platform-notifications` SNS topic. `PlatformOperatorEmail` is subscribed at deploy time (one-time SNS confirmation required); future notification channel adapters (Slack, SMTP relays) attach as additional topic subscribers. The operator path is SNS-only and independent of SES—in particular, `DomainApprovalNotificationFailed` still reaches operators when SES delivery is the failed dependency.
