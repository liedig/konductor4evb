#!/usr/bin/env python3
"""Reservation rollout tests with executable AWS and deployment mocks."""

import json
import os
import stat
import subprocess
from pathlib import Path

import pytest

REPO = Path(__file__).resolve().parent.parent.parent
RUNBOOK = REPO / "docs/operations/service-quotas.md"
HELPER = REPO / "scripts/reservation-rollout.sh"

AWS_MOCK = r'''#!/usr/bin/env python3
import json
import os
import sys
from pathlib import Path

scenario_path = Path(os.environ["MOCK_SCENARIO"])
state_path = Path(os.environ["MOCK_STATE"])
log_path = Path(os.environ["MOCK_LOG"])
scenario = json.loads(scenario_path.read_text())
state = json.loads(state_path.read_text()) if state_path.exists() else {}
args = sys.argv[1:]
with log_path.open("a") as log:
    log.write(json.dumps({
        "kind": "aws",
        "args": args,
        "profile": os.environ.get("AWS_PROFILE"),
        "region": os.environ.get("AWS_REGION"),
        "default_region": os.environ.get("AWS_DEFAULT_REGION"),
    }) + "\n")

operation = " ".join(args[:2])
key = None
if operation == "cloudformation describe-stack-resources":
    key = "discover:" + args[args.index("--logical-resource-id") + 1]
elif operation == "cloudformation list-stack-resources":
    key = "list"
elif operation == "lambda get-function-concurrency":
    key = "concurrency:" + args[args.index("--function-name") + 1]
elif operation == "lambda delete-function-concurrency":
    key = "delete:" + args[args.index("--function-name") + 1]
else:
    print("unexpected aws call: " + " ".join(args), file=sys.stderr)
    sys.exit(95)

if key in scenario.get("failures", []):
    print("mock failure: " + key, file=sys.stderr)
    sys.exit(254)

if key.startswith("discover:"):
    logical_id = key.split(":", 1)[1]
    assert args[args.index("--query") + 1] == "StackResources[0].PhysicalResourceId"
    value = scenario.get("discovery", {}).get(logical_id)
elif key == "list":
    value = "\t".join(scenario.get("functions", []))
elif key.startswith("concurrency:"):
    function_name = key.split(":", 1)[1]
    values = state.get(function_name)
    if values is None:
        values = list(scenario.get("concurrency", {}).get(function_name, []))
    value = values.pop(0) if values else "None"
    state[function_name] = values
    state_path.write_text(json.dumps(state))
else:
    value = ""

print("None" if value is None or value == "" and key.startswith("discover:") else value)
'''

DEPLOY_MOCK = r'''#!/usr/bin/env python3
import json
import os
import sys
from pathlib import Path

with Path(os.environ["MOCK_LOG"]).open("a") as log:
    log.write(json.dumps({
        "kind": "make",
        "args": sys.argv[1:],
        "profile": os.environ.get("AWS_PROFILE"),
        "region": os.environ.get("AWS_REGION"),
        "default_region": os.environ.get("AWS_DEFAULT_REGION"),
    }) + "\n")
if "fail-" + sys.argv[1] in os.environ.get("MOCK_MAKE_FAILURES", "").split():
    sys.exit(1)
'''


@pytest.fixture
def rollout(tmp_path):
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    for name, body in (("aws", AWS_MOCK), ("mock-make", DEPLOY_MOCK)):
        executable = bin_dir / name
        executable.write_text(body)
        executable.chmod(executable.stat().st_mode | stat.S_IEXEC)
    log = tmp_path / "calls.jsonl"
    log.touch()
    scenario = tmp_path / "scenario.json"
    env = {
        **os.environ,
        "PATH": f"{bin_dir}:{os.environ['PATH']}",
        "AWS_PROFILE": "unrelated-profile",
        "PLATFORM_PROFILE": "platform-profile",
        "AWS_REGION": "ap-southeast-2",
        "AWS_DEFAULT_REGION": "us-west-2",
        "MOCK_LOG": str(log),
        "MOCK_SCENARIO": str(scenario),
        "MOCK_STATE": str(tmp_path / "state.json"),
        "MOCK_MAKE_FAILURES": "",
    }

    def configure(**values):
        scenario.write_text(json.dumps(values))

    def run(mode="upgrade", helper=HELPER):
        command = [
            "make",
            "--no-print-directory",
            "reservation-rollout",
            f"MODE={mode}",
            f"MAKE={bin_dir / 'mock-make'}",
        ]
        if helper != HELPER:
            command.append(f"ROLLOUT_HELPER={helper}")
        return subprocess.run(
            command, cwd=REPO, env=env, capture_output=True, text=True
        )

    def calls():
        return [json.loads(line) for line in log.read_text().splitlines()]

    return configure, run, calls


def aws_calls(calls, operation=None):
    selected = [call for call in calls if call["kind"] == "aws"]
    if operation:
        selected = [
            call for call in selected if " ".join(call["args"][:2]) == operation
        ]
    return selected


def deployed(calls):
    return any(call["kind"] == "make" and call["args"] == ["deploy-core"] for call in calls)


def test_upgrade_releases_existing_reservation_then_deploys(rollout):
    configure, run, calls = rollout
    configure(
        discovery={
            "PublishEventsAdmissionFunction": "admission",
            "PublishEventsFunction": "delivery",
            "OAuthAuthorizerFunction": "authorizer",
        },
        concurrency={"admission": [100, None, None], "delivery": [50], "authorizer": [10]},
    )

    result = run()

    assert result.returncode == 0, result.stderr
    discovery = aws_calls(calls(), "cloudformation describe-stack-resources")
    assert all(
        call["args"][call["args"].index("--query") + 1]
        == "StackResources[0].PhysicalResourceId"
        for call in discovery
    )
    lookups = aws_calls(calls(), "lambda get-function-concurrency")
    assert len(lookups) == 5
    assert not aws_calls(calls(), "lambda get-function-configuration")
    assert len(aws_calls(calls(), "lambda delete-function-concurrency")) == 1
    assert deployed(calls())
    make_calls = [call for call in calls() if call["kind"] == "make"]
    assert [call["args"] for call in make_calls] == [["validate-config"], ["deploy-core"]]
    assert all(
        call["profile"] == "platform-profile"
        and call["region"] == "ap-southeast-2"
        and call["default_region"] == "ap-southeast-2"
        for call in calls()
    )


def test_upgrade_skips_delete_when_already_unreserved(rollout):
    configure, run, calls = rollout
    configure(
        discovery={
            "PublishEventsAdmissionFunction": "admission",
            "PublishEventsFunction": "delivery",
            "OAuthAuthorizerFunction": "authorizer",
        },
        concurrency={"admission": [None, None, None], "delivery": [50], "authorizer": [10]},
    )

    result = run()

    assert result.returncode == 0, result.stderr
    assert not aws_calls(calls(), "lambda delete-function-concurrency")
    assert len(aws_calls(calls(), "lambda get-function-concurrency")) == 5
    assert deployed(calls())


@pytest.mark.parametrize("physical_id", [None, ""])
def test_missing_discovery_blocks_upgrade_deployment(rollout, physical_id):
    configure, run, calls = rollout
    configure(discovery={"PublishEventsAdmissionFunction": physical_id})

    result = run()

    assert result.returncode != 0
    assert not deployed(calls())
    assert not aws_calls(calls(), "lambda delete-function-concurrency")


def test_failed_discovery_blocks_upgrade_deployment(rollout):
    configure, run, calls = rollout
    configure(failures=["discover:PublishEventsAdmissionFunction"])

    result = run()

    assert result.returncode != 0
    assert not deployed(calls())


def test_failed_initial_concurrency_lookup_blocks_deployment(rollout):
    configure, run, calls = rollout
    configure(
        discovery={"PublishEventsAdmissionFunction": "admission"},
        failures=["concurrency:admission"],
    )

    result = run()

    assert result.returncode != 0
    assert not deployed(calls())


def test_failed_release_verification_blocks_deployment(rollout):
    configure, run, calls = rollout
    configure(
        discovery={"PublishEventsAdmissionFunction": "admission"},
        concurrency={"admission": [100, 100]},
    )

    result = run()

    assert result.returncode != 0
    assert len(aws_calls(calls(), "lambda get-function-concurrency")) == 2
    assert not deployed(calls())


def test_failed_delete_blocks_verification_and_deployment(rollout):
    configure, run, calls = rollout
    configure(
        discovery={"PublishEventsAdmissionFunction": "admission"},
        concurrency={"admission": [100]},
        failures=["delete:admission"],
    )

    result = run()

    assert result.returncode != 0
    assert len(aws_calls(calls(), "lambda get-function-concurrency")) == 1
    assert not deployed(calls())


def test_rollback_releases_every_function_and_verifies_restored_admission(rollout):
    configure, run, calls = rollout
    configure(
        discovery={"PublishEventsAdmissionFunction": "admission"},
        functions=["admission", "delivery"],
        concurrency={"admission": [10, None, 100], "delivery": [None, None]},
    )

    result = run("rollback")

    assert result.returncode == 0, result.stderr
    assert len(aws_calls(calls(), "lambda delete-function-concurrency")) == 1
    assert len(aws_calls(calls(), "lambda get-function-concurrency")) == 5
    assert deployed(calls())


def test_rollback_failed_verification_blocks_deployment(rollout):
    configure, run, calls = rollout
    configure(
        functions=["admission", "delivery"],
        concurrency={"admission": [10, None], "delivery": [50, 50]},
    )

    result = run("rollback")

    assert result.returncode != 0
    assert not deployed(calls())


def test_empty_rollback_discovery_blocks_deployment(rollout):
    configure, run, calls = rollout
    configure(functions=[])

    result = run("rollback")

    assert result.returncode != 0
    assert not deployed(calls())


def test_saved_helper_supports_rollback_after_checkout(rollout, tmp_path):
    configure, run, calls = rollout
    saved_helper = tmp_path / "previous-rollout-helper"
    saved_helper.write_text(HELPER.read_text() if HELPER.exists() else "")
    saved_helper.chmod(0o755)
    configure(
        discovery={"PublishEventsAdmissionFunction": "admission"},
        functions=["admission"],
        concurrency={"admission": [None, None, 100]},
    )

    result = run("rollback", helper=saved_helper)

    assert result.returncode == 0, result.stderr
    assert deployed(calls())


def test_runbook_uses_helper_and_documents_sparse_retry_periods():
    text = RUNBOOK.read_text()
    rollout = text.split("## Upgrade and rollback without temporary Lambda reservation headroom", 1)[1]
    rollout = rollout.split("## Other platform-account limits", 1)[0]
    assert "StackResourceDetail" not in rollout
    assert "get-function-configuration" not in rollout
    assert "reservation-rollout" in rollout
    assert "cp scripts/reservation-rollout.sh" in rollout

    retry = text.split("and `konductor-publish-delivery-retry-alarm`.", 1)[1]
    retry = retry.split("The `PublishQueueWait`", 1)[0]
    assert "two evaluated periods" in retry
    assert "missing periods may be skipped" in retry
    assert "need not be adjacent" in retry
