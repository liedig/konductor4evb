#!/usr/bin/env python3
"""Remediation checks for isolated publish authentication and delivery capacity."""
from pathlib import Path

import yaml

REPO = Path(__file__).resolve().parent.parent.parent


class CfnLoader(yaml.SafeLoader):
    """SafeLoader that maps CloudFormation tags to their long-form values."""


def _cfn_tag(loader, suffix, node):
    if isinstance(node, yaml.ScalarNode):
        value = loader.construct_scalar(node)
        if suffix == "GetAtt" and "." in value:
            return {"Fn::GetAtt": value.split(".", 1)}
        return {suffix: value}
    if isinstance(node, yaml.SequenceNode):
        return {suffix: loader.construct_sequence(node, deep=True)}
    return {suffix: loader.construct_mapping(node, deep=True)}


CfnLoader.add_multi_constructor("!", _cfn_tag)


def load_yaml(path):
    return yaml.load(path.read_text(), Loader=CfnLoader)


def load_template():
    return load_yaml(REPO / "konductor-core-stack.yaml")


def load_oauth_api():
    return load_yaml(REPO / "api" / "openapi-oauth.yaml")


def test_remediation_publish_authorizer_reuses_code_without_reserved_capacity():
    resources = load_template()["Resources"]
    management = resources["OAuthAuthorizerFunction"]["Properties"]
    publish = resources["PublishOAuthAuthorizerFunction"]["Properties"]

    assert publish["CodeUri"] == management["CodeUri"]
    assert publish["Handler"] == management["Handler"]
    assert publish["Environment"] == management["Environment"]
    assert publish["FunctionName"] != management["FunctionName"]
    assert "ReservedConcurrentExecutions" not in publish
    assert management["ReservedConcurrentExecutions"] == {
        "Ref": "ControlPlaneReservedConcurrency"
    }


def test_remediation_only_publish_selects_the_uncapped_oauth_authorizer():
    template = load_template()
    auth = template["Resources"]["KonductorOAuthApi"]["Properties"]["Auth"]
    authorizers = auth["Authorizers"]

    assert auth["DefaultAuthorizer"] == "OAuthRequestAuthorizer"
    assert authorizers["OAuthRequestAuthorizer"]["FunctionArn"] == {
        "Fn::GetAtt": ["OAuthAuthorizerFunction", "Arn"]
    }
    publish_authorizer = authorizers["PublishOAuthRequestAuthorizer"]
    assert publish_authorizer["FunctionPayloadType"] == "REQUEST"
    assert publish_authorizer["FunctionArn"] == {
        "Fn::GetAtt": ["PublishOAuthAuthorizerFunction", "Arn"]
    }

    paths = load_oauth_api()["paths"]
    assert paths["/publish"]["post"]["security"] == [
        {"PublishOAuthRequestAuthorizer": []}
    ]
    for path, operations in paths.items():
        for method, operation in operations.items():
            if (path, method) != ("/publish", "post"):
                assert "PublishOAuthRequestAuthorizer" not in str(
                    operation.get("security", [])
                )


def test_remediation_delivery_reservation_matches_single_mapping_maximum():
    template = load_template()
    parameter = template["Parameters"]["PublishDeliveryMaxConcurrency"]
    delivery = template["Resources"]["PublishEventsFunction"]["Properties"]
    maximum = delivery["Events"]["SqsTrigger"]["Properties"]["ScalingConfig"][
        "MaximumConcurrency"
    ]

    assert parameter["Default"] == 50
    assert maximum == {"Ref": "PublishDeliveryMaxConcurrency"}
    assert delivery["ReservedConcurrentExecutions"] == maximum


def test_remediation_revocation_worker_reservation_matches_mapping_maximum():
    resources = load_template()["Resources"]
    worker = resources["EntitlementRevocationWorkerFunction"]["Properties"]
    maximum = worker["Events"]["RevocationQueue"]["Properties"]["ScalingConfig"][
        "MaximumConcurrency"
    ]

    assert worker["ReservedConcurrentExecutions"] == maximum == 2
    assert (
        resources["EntitlementStreamConsumerFunction"]["Properties"][
            "ReservedConcurrentExecutions"
        ]
        == 1
    )
    assert (
        resources["EntitlementCoverageSweepFunction"]["Properties"][
            "ReservedConcurrentExecutions"
        ]
        == 1
    )
    assert (
        "ReservedConcurrentExecutions"
        not in resources["PublishOAuthAuthorizerFunction"]["Properties"]
    )


def test_remediation_second_producer_starts_while_first_revocation_is_in_flight():
    worker = load_template()["Resources"]["EntitlementRevocationWorkerFunction"][
        "Properties"
    ]
    trigger = worker["Events"]["RevocationQueue"]["Properties"]
    mapping_maximum = trigger.get("ScalingConfig", {}).get("MaximumConcurrency", 1)
    configured_concurrency = min(
        worker["ReservedConcurrentExecutions"], mapping_maximum
    )
    queued_batches = ["producer-a-batch", "producer-b-batch"]

    in_flight = queued_batches[:configured_concurrency]

    assert in_flight == ["producer-a-batch", "producer-b-batch"]


def test_remediation_default_lambda_reservation_budget_is_204():
    template = load_template()
    resources = template["Resources"]
    control_plane_default = template["Parameters"]["ControlPlaneReservedConcurrency"][
        "Default"
    ]
    delivery_default = template["Parameters"]["PublishDeliveryMaxConcurrency"]["Default"]
    enforcement_reservations = [
        resources[logical_id]["Properties"]["ReservedConcurrentExecutions"]
        for logical_id in (
            "EntitlementStreamConsumerFunction",
            "EntitlementRevocationWorkerFunction",
            "EntitlementCoverageSweepFunction",
        )
    ]

    assert control_plane_default == 10
    assert delivery_default == 50
    assert resources["PublishEventsFunction"]["Properties"][
        "ReservedConcurrentExecutions"
    ] == {"Ref": "PublishDeliveryMaxConcurrency"}
    reserved_total = 15 * control_plane_default + delivery_default + sum(
        enforcement_reservations
    )
    assert reserved_total == 204
    assert reserved_total + 100 == 304


def test_remediation_capacity_runbook_covers_entitlement_enforcement():
    runbook = (REPO / "docs" / "operations" / "service-quotas.md").read_text()

    assert "15 × 10 + 50 + 1 + 2 + 1 = 204" in runbook
    assert "204 + 100 = 304" in runbook
    assert "does not guarantee strict per-producer fairness" in runbook
    for logical_id in (
        "EntitlementStreamConsumerFunction",
        "EntitlementRevocationWorkerFunction",
        "EntitlementCoverageSweepFunction",
    ):
        assert logical_id in runbook


def test_remediation_retry_alarm_describes_sparse_evaluation():
    alarm = load_template()["Resources"]["PublishDeliveryRetryAlarm"]["Properties"]

    assert alarm["Period"] == 300
    assert alarm["EvaluationPeriods"] == 2
    assert alarm["AlarmDescription"] == (
        "At least one publish delivery retry in each of two evaluated "
        "five-minute periods — missing periods may be skipped, so evaluated "
        "periods need not be adjacent; sustained EventBridge throttling, an "
        "inactive domain, or poison messages; the queue-age metric cannot see "
        "repeatedly received messages on standard queues"
    )
