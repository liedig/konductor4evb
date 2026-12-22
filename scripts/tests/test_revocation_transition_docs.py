from pathlib import Path


REPO = Path(__file__).resolve().parents[2]
RUNBOOK = REPO / "docs/operations/entitlement-revocation.md"


def read(relative_path):
    return (REPO / relative_path).read_text()


def test_revocation_runbook_covers_protocol_failure_recovery_and_alarms():
    text = RUNBOOK.read_text()

    for alarm in (
        "SubscriptionsDlqDepthAlarm",
        "EntitlementRevocationDlqDepthAlarm",
        "EntitlementRevocationWorkerErrorsAlarm",
        "EntitlementStreamConsumerIteratorAgeAlarm",
        "EntitlementCoverageSweepDriftAlarm",
        "EntitlementCoverageSweepErrorsAlarm",
        "EntitlementCoverageSweepMissedRunAlarm",
        "EntitlementCoverageSweepDurationAlarm",
        "EntitlementCoverageSweepRuleRepairsAlarm",
    ):
        assert alarm in text

    for required_guidance in (
        "POST /subscriptions/state",
        "never redrive `SubscriptionsDlq`",
        "Entitlement store outage",
        "FailClosedIncomplete",
        "CloudTrail",
        "stateCommandAt",
        "audit note",
        "drain `SubscriptionsQueue`",
        "older code ignores the fence",
        "rerun the sweep",
        "Platform operators",
        "escalate",
        "OKActions",
        "revocation DLQ",
    ):
        assert required_guidance in text


def test_revocation_runbook_and_design_are_linked_from_documentation_indexes():
    assert "[Entitlement revocation and transition recovery](entitlement-revocation.md)" in read(
        "docs/operations/README.md"
    )
    assert "[Entitlement revocation operations](../operations/entitlement-revocation.md)" in read(
        "docs/architecture/entitlements.md"
    )
    navigation = read("mkdocs.yml")
    assert "operations/entitlement-revocation.md" in navigation
    assert "architecture/revocation-transition-protocol/design.md" in navigation


def test_update_subscription_event_payloads_document_transition_outcomes():
    lifecycle = read("docs/reference/lifecycle-events.md")
    payloads = lifecycle.split("### Subscription state update payloads", 1)[1]
    payloads = payloads.split("\n## ", 1)[0]

    for event in ("UpdateSubscriptionSucceeded", "UpdateSubscriptionFailed"):
        assert event in payloads
    for expected in (
        "effective state",
        "superseded by a newer state change",
        "no covering entitlement",
        "retries exhausted",
        "invalid command time",
        "materialization",
        "Rematerialized",
        "AWAITING_PROMOTION",
        "FAILED",
    ):
        assert expected in payloads


def test_transition_side_effect_records_use_the_standard_shape():
    subscriptions = read("docs/development/side-effects/subscriptions.md")
    authorization = read("docs/development/side-effects/authorization.md")
    index = read("docs/development/side-effects/README.md")

    for text, headings in (
        (
            subscriptions,
            ("## `subscriptions/update_state.rs`", "## `materialize-subscription-env`"),
        ),
        (
            authorization,
            ("## `entitlement-revocation-worker`", "## `entitlement-coverage-sweep`"),
        ),
    ):
        for heading in headings:
            record = text.split(heading, 1)[1].split("\n## ", 1)[0]
            for field in (
                "2026-12-22",
                "pr17-review-wave4/T2",
                "Committed writes",
                "Side effects",
                "Rubric",
                "Failure walk",
                "Decision",
                "Rationale",
                "Follow-up",
            ):
                assert field in record, f"{heading} lacks {field}"

    update = subscriptions.split("## `subscriptions/update_state.rs`", 1)[1].split("\n## ", 1)[0]
    assert "STAY" in update
    assert "DLQ is terminal" in update
    materialize = subscriptions.split("## `materialize-subscription-env`", 1)[1].split("\n## ", 1)[0]
    assert "ENVELOPE-DRIVEN" in materialize
    extender = subscriptions.split("## `subscription-extender`", 1)[1].split("\n## ", 1)[0]
    assert "AWAITING_PROMOTION" in extender
    assert "attribute_not_exists" in extender
    assert "stale `enabled`" in extender
    worker = authorization.split("## `entitlement-revocation-worker`", 1)[1].split("\n## ", 1)[0]
    sweep = authorization.split("## `entitlement-coverage-sweep`", 1)[1].split("\n## ", 1)[0]
    assert "ENVELOPE-DRIVEN" in worker
    assert "STAY" in sweep

    for follow_up in ("V6", "V21", "V24", "V25", "V28", "V34", "V44", "V78"):
        assert follow_up in subscriptions + authorization + index
    for call_site, classification in (
        ("`subscriptions/update_state.rs`", "STAY (confirmed 2026-12-22"),
        ("`materialize-subscription-env`", "ENVELOPE-DRIVEN (confirmed 2026-12-22"),
        ("`entitlement-revocation-worker`", "ENVELOPE-DRIVEN (confirmed 2026-12-22"),
        ("`entitlement-coverage-sweep`", "STAY (confirmed 2026-12-22"),
    ):
        row = next(line for line in index.splitlines() if line.startswith(f"| {call_site} "))
        assert classification in row


def test_changelog_summarizes_transition_protocol_and_contract_changes():
    entry = read("CHANGELOG.md").split("- Add the subscription transition protocol", 1)[1]
    entry = entry.split("\n- ", 1)[0]
    for expected in (
        "command fence",
        "bounded reconciliation",
        "fail-closed",
        "FAILED",
        "rematerializ",
        "drift",
        "SendMessage",
        "KonductorApiSqsRole",
        "alarm",
        "UpdateSubscriptionSucceeded",
        "180 s",
    ):
        assert expected in entry
    assert "docs/operations/entitlement-revocation.md" in entry
    assert "docs/decisions/revocation-transition-protocol.md" in entry
