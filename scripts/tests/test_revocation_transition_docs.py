import re
from pathlib import Path


REPO = Path(__file__).resolve().parents[2]
RUNBOOK = REPO / "docs/operations/entitlement-revocation.md"
ALARMS = {
    "SubscriptionsDlqDepthAlarm": ("command exhausted", "#replay-a-failed-subscription-command"),
    "EntitlementRevocationDlqDepthAlarm": ("revocation record", "#redrive-the-revocation-dlq"),
    "EntitlementRevocationWorkerErrorsAlarm": ("worker invocation failed", "#revocation-worker-failures"),
    "EntitlementStreamConsumerIteratorAgeAlarm": ("records are accumulating", "#revocation-worker-failures"),
    "EntitlementCoverageSweepDriftAlarm": ("disabled stored intent", "#coverage-sweep-failures"),
    "EntitlementCoverageSweepErrorsAlarm": ("sweep returned an error", "#coverage-sweep-failures"),
    "EntitlementCoverageSweepMissedRunAlarm": ("two hours", "#rerun-the-sweep"),
    "EntitlementCoverageSweepDurationAlarm": ("200 seconds", "#rerun-the-sweep"),
    "EntitlementCoverageSweepRuleRepairsAlarm": ("changed at least one", "#find-a-late-rule-caller"),
}


def read(relative_path):
    return (REPO / relative_path).read_text()


def read_publish_path_change(relative_path):
    changes = REPO / "openspec/changes"
    candidates = [
        changes / "tune-publish-path" / relative_path,
        *sorted(
            (changes / "archive").glob(f"*-tune-publish-path/{relative_path}"),
            reverse=True,
        ),
    ]
    for candidate in candidates:
        if candidate.exists():
            return candidate.read_text()
    raise AssertionError(f"tune-publish-path {relative_path} is neither active nor archived")


def section(text, heading):
    headings = list(re.finditer(r"^(#{1,6}) +(.+?) *$", text, re.MULTILINE))
    for index, match in enumerate(headings):
        title = re.sub(r" +\{#[^}]+\}$", "", match.group(2))
        if title != heading:
            continue
        level = len(match.group(1))
        end = len(text)
        for following in headings[index + 1 :]:
            if len(following.group(1)) <= level:
                end = following.start()
                break
        return text[match.end() : end]
    raise AssertionError(f"missing section: {heading}")


def runbook_section(heading):
    return section(RUNBOOK.read_text(), heading)


def test_every_alarm_has_an_explicit_logical_id_section_and_first_response():
    text = RUNBOOK.read_text()
    alarm_map = section(text, "Alarm map")
    parsed = dict(
        re.findall(r"^### +([A-Za-z0-9]+) +\{#([a-z0-9]+)\} *$", alarm_map, re.MULTILINE)
    )

    assert set(parsed) == set(ALARMS)
    for alarm, (meaning, procedure_link) in ALARMS.items():
        assert parsed[alarm] == alarm.lower()
        alarm_section = section(alarm_map, alarm)
        assert meaning in alarm_section
        assert procedure_link in alarm_section


def test_access_and_notification_sections_cover_ownership_and_real_state_changes():
    access = runbook_section("Access, ownership, and escalation")
    assert "Platform operators" in access
    assert "Escalate" in access

    notification = runbook_section("Verify alarm notifications after deployment")
    for expected in (
        "check the alarm's current state",
        "actions fire only on a state change",
        "--state-value ALARM",
        "--state-value OK",
        "AlarmActions",
        "OKActions",
    ):
        assert expected in notification


def test_update_failure_section_maps_each_protocol_failure_to_recovery():
    failures = runbook_section("Subscription update failures")
    for expected in (
        "superseded by a newer state change",
        "no covering entitlement",
        "invalid command time",
        "retries exhausted",
        "FailClosedIncomplete",
        "materialization",
        "MalformedCommandFence",
        "#clear-a-bad-command-fence-entry",
    ):
        assert expected in failures


def test_replay_section_uses_the_nested_api_body_and_never_redrives():
    replay = runbook_section("Replay a failed subscription command")
    assert "POST /subscriptions/state" in replay
    assert "never redrive `SubscriptionsDlq`" in replay
    assert "value of the DLQ message's `body` field as the request body" in replay
    assert "new acceptance-time fence" in replay


def test_create_and_unsubscribe_replay_compare_command_acceptance_times():
    replay = flat(runbook_section("Replay a failed subscription command"))
    lifetime = (REPO / "lib/konductor-common/src/streams_db/lifetime.rs").read_text()
    hold_seconds = re.search(r"WORKFLOW_HOLD_SECONDS: i64 = (\d+);", lifetime).group(1)
    create = replay.split("**Create:**")[1].split("**Unsubscribe:**")[0]
    unsubscribe = replay.split("**Unsubscribe:**")[1].split("1. Inspect")[0]

    assert "strongly consistent `GetItem`" in replay
    assert "ask it to send none until the replay finishes" in replay.split("**Create:**")[0]
    assert f"`workflowStartedAt` is less than {hold_seconds} seconds old" in replay
    assert "If `removeCommandAt` is the same as or later than the message's `SentTimestamp`" in create
    assert "If it is `FAILED` and `createCommandAt` is later than `SentTimestamp`" in create
    assert "For a `PENDING` subscription, this starts activation again" in create
    assert "do not replay it" not in create
    assert "Compare the item's `createCommandAt` with the message's `SentTimestamp`" in unsubscribe
    assert "`createdAt` is not a substitute" in unsubscribe


def test_failed_execution_replay_never_orders_by_execution_start_time():
    replay = flat(runbook_section("Replay a failed subscription command"))
    executions = replay.split("failed execution of the activate or remove")[1]
    activation = executions.split("**Activation:**")[1].split("**Removal:**")[0]
    removal = executions.split("**Removal:**")[1]

    assert "execution's start time is not a substitute for `SentTimestamp`" in executions
    assert "get the same confirmation from the consumer" in executions
    assert "only if the item is still `PENDING`" in activation
    assert "If `createCommandAt` is later than `removeCommandAt`, do not send it" in removal
    assert "If either value is missing, escalate" in removal


def test_entitlement_outage_distinguishes_worker_and_sweep_fail_closed_behavior():
    outage = runbook_section("Entitlement store outage")
    for expected in (
        "worker SHALL disable",
        "without committing",
        "sweep SHALL abort",
        "entitlement_read_failed",
        "no write and no enable",
        "only a rule that the same sweep run had just enabled",
        "FailClosedIncomplete",
    ):
        assert expected in outage


def test_revocation_redrive_section_restores_only_the_revocation_queue():
    redrive = runbook_section("Redrive the revocation DLQ")
    assert "different from the subscriptions DLQ" in redrive
    assert "aws sqs start-message-move-task" in redrive
    assert "EntitlementRevocationDlq" in redrive
    assert "EntitlementRevocationQueue" in redrive


def test_sweep_sections_cover_missing_rule_counts_and_manual_rerun():
    failures = runbook_section("Coverage sweep failures")
    assert "increments `ruleMissing` in both cases" in failures
    assert "fails the candidate only when effective state is enabled" in failures

    rerun = runbook_section("Rerun the sweep")
    assert "Do not start a second sweep" in rerun
    assert "aws lambda invoke" in rerun
    assert "--invocation-type Event" in rerun
    assert "scanComplete=true" in rerun
    assert "outcome=ok" in rerun


def test_cloudtrail_section_searches_the_platform_account_and_core_region():
    cloudtrail = runbook_section("Find a late rule caller")
    for expected in (
        "CloudTrail management events",
        "Konductor platform account",
        "core stack's Region",
        "same-named bus in the domain account is a different resource",
        "EnableRule",
        "DisableRule",
        "PutRule",
    ):
        assert expected in cloudtrail


def test_fence_repair_and_deploy_sections_preserve_audit_and_drain_limits():
    repair = runbook_section("Clear a bad command-fence entry")
    assert "audit note" in repair
    assert "REMOVE stateCommandAt.#env" in repair
    assert "strongly consistent `GetItem`" in repair

    deploy = runbook_section("Deploy, rollback, and roll-forward")
    for expected in (
        "drain `SubscriptionsQueue`",
        "subscribe, unsubscribe, and state-update messages",
        "visible and in-flight message counts are zero",
        "older code ignores the fence",
        "draining alone does not remove the accepted stale-command overwrite window",
    ):
        assert expected in deploy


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


def test_update_subscription_event_payload_section_documents_transition_outcomes():
    payloads = section(
        read("docs/reference/lifecycle-events.md"), "Subscription state update payloads"
    )

    for event in ("UpdateSubscriptionSucceeded", "UpdateSubscriptionFailed"):
        assert event in payloads
    for expected in (
        "effective state",
        "Superseded environments are omitted",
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
    assert "included as enabled" not in payloads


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
    assert "PutRule` sets the same rule DISABLED" in materialize
    assert "fail-closed" not in materialize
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
        if call_site == "`subscriptions/update_state.rs`":
            assert "outcome-event request correlation" in row


def test_openspec_requirements_fit_strict_length_and_keep_named_scenarios():
    for relative_path in (
        "specs/async-command-processing/spec.md",
        "specs/subscriber-entitlements/spec.md",
    ):
        text = read_publish_path_change(relative_path)
        requirements = list(re.finditer(r"^### Requirement: .+$", text, re.MULTILINE))
        for index, requirement in enumerate(requirements):
            end = requirements[index + 1].start() if index + 1 < len(requirements) else len(text)
            body = text[requirement.end() : end].split("#### Scenario:", 1)[0]
            assert len(body.strip()) <= 500, requirement.group(0)

    entitlements = read_publish_path_change("specs/subscriber-entitlements/spec.md")
    assert "#### Scenario: Reconciliation sweep disables uncovered drift" in entitlements


def test_decision_uses_committed_design_and_plain_architect_working_record_references():
    decision = read("docs/decisions/revocation-transition-protocol.md")
    assert "[design](../architecture/revocation-transition-protocol/design.md)" in decision
    assert not re.search(r"\]\([^)]*\.architect/", decision)
    for line in decision.splitlines():
        if ".architect/" in line:
            assert "working record" in line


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


def flat(text):
    return " ".join(text.split())


def test_api_role_trust_documents_no_source_condition_keys():
    decision = flat(read("docs/decisions/revocation-transition-protocol.md"))
    design = flat(read("docs/architecture/revocation-transition-protocol/design.md"))
    admission = flat(
        section(
            read_publish_path_change("specs/async-command-processing/spec.md"),
            "Requirement: Subscription command queue admission policy",
        )
    )

    for text in (decision, design, admission):
        assert "gains `aws:SourceAccount`" not in text
        assert "only with `aws:SourceAccount`" not in text
    assert "no `aws:SourceAccount` or `aws:SourceArn` condition" in decision
    assert "API Gateway does not send these keys when it assumes integration credentials" in decision
    assert "no `aws:SourceAccount` or `aws:SourceArn` condition" in design
    assert "no `aws:SourceAccount` or `aws:SourceArn` condition" in admission


def test_openspec_worker_retry_reapplies_disable_and_never_enables_failed_environments():
    spec = read_publish_path_change("specs/subscriber-entitlements/spec.md")
    retry = flat(section(spec, "Scenario: Retry reapplies the disable when intent is already stored"))
    failed = flat(section(spec, "Scenario: Revocation reaches rules on failed streams"))

    assert "disabled desired state was committed but its rule call failed" in retry
    assert "call `DisableRule` again even though disabled intent is already stored" in retry
    assert "SHALL NOT enable the rule of a FAILED environment" in failed


def test_runbook_keeps_escalation_replay_denial_audit_fields_and_both_drains():
    access = flat(runbook_section("Access, ownership, and escalation"))
    replay = flat(runbook_section("Replay a failed subscription command"))
    repair = flat(runbook_section("Clear a bad command-fence entry"))
    deploy = flat(runbook_section("Deploy, rollback, and roll-forward"))

    assert "Konductor maintainers" in access
    assert "security incident owner" in access
    assert "Console and CLI redrive are denied." in replay
    for field in ("old fence value", "evidence that it is bad", "the principal requesting removal", "approval"):
        assert field in repair
    assert "Before the first protocol deployment, drain `SubscriptionsQueue`" in deploy
    assert "Before a roll-forward after a rollback, drain `SubscriptionsQueue`" in deploy


DOCS_SITE = "https://liedig.github.io/konductor4evb/"


def heading_ids(markdown):
    ids = set()
    for match in re.finditer(r"^#{1,6} +(.+?) *$", markdown, re.MULTILINE):
        title = match.group(1)
        explicit = re.search(r"\{#([^}]+)\}$", title)
        if explicit:
            ids.add(explicit.group(1))
            continue
        slug = re.sub(r"[^\w\s-]", "", title.replace("`", "")).strip().lower()
        ids.add(re.sub(r"[\s-]+", "-", slug))
    return ids


def docs_page(site_path):
    stem = site_path.strip("/")
    for candidate in (f"docs/{stem}.md", f"docs/{stem}/index.md", f"docs/{stem}/README.md"):
        if (REPO / candidate).exists():
            return REPO / candidate
    raise AssertionError(f"no docs page for {site_path}")


def test_every_template_runbook_link_resolves_to_a_heading_id():
    pattern = re.compile(re.escape(DOCS_SITE) + r"([a-z0-9/_-]+)/#([A-Za-z0-9_-]+)")
    links = []
    for template in sorted(REPO.glob("*.yaml")) + sorted((REPO / "api").glob("*.yaml")):
        for site_path, anchor in pattern.findall(template.read_text()):
            links.append((template.name, site_path, anchor))

    assert links
    for template, site_path, anchor in links:
        assert anchor in heading_ids(docs_page(site_path).read_text()), (template, site_path, anchor)
