#!/usr/bin/env python3
"""Reservation rollout tests with executable AWS and deployment mocks."""

import json
import os
import re
import shutil
import stat
import subprocess
import sys
from pathlib import Path

import pytest

REPO = Path(__file__).resolve().parent.parent.parent
RUNBOOK = REPO / "docs/operations/service-quotas.md"
HELPER = REPO / "scripts/reservation-rollout.sh"
PREVIOUS_VERSION_REF = "474091cc274f38c92db957f55b594b9514d9e2d7"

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
sequence = len(log_path.read_text().splitlines())
with log_path.open("a") as log:
    log.write(json.dumps({
        "kind": "aws",
        "sequence": sequence,
        "args": args,
        "profile": os.environ.get("AWS_PROFILE"),
        "region": os.environ.get("AWS_REGION"),
        "default_region": os.environ.get("AWS_DEFAULT_REGION"),
    }) + "\n")

operation = " ".join(args[:2])
key = None
if operation == "cloudformation describe-stack-resources":
    key = "discover:" + args[args.index("--logical-resource-id") + 1]
elif operation == "cloudformation describe-stacks":
    key = "stacks"
elif operation == "cloudformation list-stack-resources":
    key = "list"
elif operation == "lambda get-function-concurrency":
    key = "concurrency:" + args[args.index("--function-name") + 1]
elif operation == "lambda delete-function-concurrency":
    key = "delete:" + args[args.index("--function-name") + 1]
elif operation == "lambda put-function-concurrency":
    key = "put:" + args[args.index("--function-name") + 1]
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
elif key == "stacks":
    value = json.dumps({"Stacks": []})
elif key == "list":
    separator = "\n" if scenario.get("multiline") else "\t"
    value = separator.join(scenario.get("functions", []))
elif key.startswith("concurrency:"):
    function_name = key.split(":", 1)[1]
    if scenario.get("stateful"):
        if function_name not in state:
            values = scenario.get("concurrency", {}).get(function_name, [None])
            state[function_name] = values[0]
        value = state[function_name]
    else:
        values = state.get(function_name)
        if values is None:
            values = list(scenario.get("concurrency", {}).get(function_name, []))
        value = values.pop(0) if values else "None"
        state[function_name] = values
    state_path.write_text(json.dumps(state))
elif key.startswith("put:"):
    function_name = key.split(":", 1)[1]
    reservation = args[args.index("--reserved-concurrent-executions") + 1]
    state[function_name] = reservation if scenario.get("stateful") else [reservation]
    state_path.write_text(json.dumps(state))
    value = ""
else:
    if scenario.get("stateful"):
        function_name = key.split(":", 1)[1]
        state[function_name] = None
        state_path.write_text(json.dumps(state))
    value = ""

print("None" if value is None or value == "" and key.startswith("discover:") else value)
'''

DEPLOY_MOCK = r'''#!/usr/bin/env python3
import json
import os
import sys
from pathlib import Path

scenario = json.loads(Path(os.environ["MOCK_SCENARIO"]).read_text())
with Path(os.environ["MOCK_LOG"]).open("a") as log:
    log.write(json.dumps({
        "kind": "make",
        "args": sys.argv[1:],
        "profile": os.environ.get("AWS_PROFILE"),
        "region": os.environ.get("AWS_REGION"),
        "default_region": os.environ.get("AWS_DEFAULT_REGION"),
        "empty_change_set": scenario.get("empty_change_set", False),
    }) + "\n")
if "fail-" + sys.argv[1] in os.environ.get("MOCK_MAKE_FAILURES", "").split():
    sys.exit(1)
'''

REAL_DEPLOY_MAKE = r'''#!/usr/bin/env python3
import json
import os
import sys
from pathlib import Path

with Path(os.environ["MOCK_LOG"]).open("a") as log:
    log.write(json.dumps({"kind": "make", "args": sys.argv[1:]}) + "\n")
if sys.argv[1:] == ["deploy-core"]:
    repository = Path(os.environ["ROLLOUT_REPOSITORY"])
    make = os.environ["REAL_MAKE"]
    os.execv(make, [
        make,
        "--no-print-directory",
        "-f",
        str(repository / "Makefile"),
        "-f",
        os.environ["MOCK_BUILD_STUB"],
        "deploy-core",
    ])
'''

PYTHON_MOCK = r'''#!/usr/bin/env python3
import json
import os
import sys
import tomllib
from pathlib import Path

if len(sys.argv) > 1 and sys.argv[1].endswith("scripts/validate-config.py"):
    scenario = json.loads(Path(os.environ["MOCK_SCENARIO"]).read_text())
    if "rendered_admission_cap" in scenario:
        cap = scenario["rendered_admission_cap"]
    else:
        try:
            config = tomllib.loads(Path("konductor-platform.toml").read_text())
        except FileNotFoundError:
            cap = 0
        else:
            cap = config.get("publish_admission_concurrency_cap", 0)
    print(f"PublishAdmissionConcurrencyCap={cap}")
    sys.exit(0)
python = os.environ["REAL_PYTHON"]
os.execv(python, [python, *sys.argv[1:]])
'''

SAM_MOCK = r'''#!/usr/bin/env python3
import json
import os
import sys
from pathlib import Path

scenario = json.loads(Path(os.environ["MOCK_SCENARIO"]).read_text())
with Path(os.environ["MOCK_LOG"]).open("a") as log:
    log.write(json.dumps({"kind": "sam", "args": sys.argv[1:]}) + "\n")
if scenario.get("deployment_failure"):
    print("mock deployment failure", file=sys.stderr)
    sys.exit(1)
if scenario.get("empty_change_set") and "--no-fail-on-empty-changeset" not in sys.argv:
    print("No changes to deploy. Stack is up to date", file=sys.stderr)
    sys.exit(1)
'''


@pytest.fixture
def rollout(tmp_path):
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    direct_bin_dir = tmp_path / "direct-bin"
    direct_bin_dir.mkdir()
    for name, body in (("aws", AWS_MOCK), ("mock-make", DEPLOY_MOCK)):
        executable = bin_dir / name
        executable.write_text(body)
        executable.chmod(executable.stat().st_mode | stat.S_IEXEC)
    direct_make = direct_bin_dir / "make"
    direct_make.write_text(DEPLOY_MOCK)
    direct_make.chmod(direct_make.stat().st_mode | stat.S_IEXEC)
    make_checkout = tmp_path / "make-checkout"
    (make_checkout / "scripts").mkdir(parents=True)
    shutil.copy2(REPO / "Makefile", make_checkout / "Makefile")
    shutil.copy2(HELPER, make_checkout / "scripts" / HELPER.name)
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
    env.pop("STACK_NAME", None)

    def configure(**values):
        scenario.write_text(json.dumps(values))

    def run(
        mode="upgrade",
        helper=HELPER,
        direct=False,
        config=None,
        stack_name=None,
        real_deploy=False,
        repository=REPO,
        working_directory=None,
        use_python_mock=True,
    ):
        if direct and config is not None:
            config_directory = working_directory or tmp_path
            (config_directory / "konductor-platform.toml").write_text(config)
        run_env = env.copy()
        if use_python_mock:
            python_mock = bin_dir / "python3"
            python_mock.write_text(
                PYTHON_MOCK.replace(
                    "#!/usr/bin/env python3", f"#!{sys.executable}", 1
                )
            )
            python_mock.chmod(python_mock.stat().st_mode | stat.S_IEXEC)
        run_env["REAL_PYTHON"] = sys.executable
        if stack_name is not None:
            run_env["STACK_NAME"] = stack_name
        if direct:
            run_env["PATH"] = f"{direct_bin_dir}:{run_env['PATH']}"
            if real_deploy:
                direct_make.write_text(REAL_DEPLOY_MAKE)
                sam_mock = bin_dir / "sam"
                sam_mock.write_text(SAM_MOCK)
                sam_mock.chmod(sam_mock.stat().st_mode | stat.S_IEXEC)
                build_stub = tmp_path / "build-stub.mk"
                build_stub.write_text("render-stages lambda-binaries build:\n\t@:\n")
                run_env.update(
                    REAL_MAKE=shutil.which("make"),
                    REAL_PYTHON=sys.executable,
                    ROLLOUT_REPOSITORY=str(repository),
                    MOCK_BUILD_STUB=str(build_stub),
                )
            command = [str(helper), mode]
            cwd = working_directory or tmp_path
        else:
            command = [
                "make",
                "--no-print-directory",
                "reservation-rollout",
                f"MODE={mode}",
                f"MAKE={bin_dir / 'mock-make'}",
            ]
            cwd = make_checkout
            (cwd / "konductor-platform.toml").write_text(config or "")
        return subprocess.run(
            command, cwd=cwd, env=run_env, capture_output=True, text=True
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


def write_previous_checkout(path, reserve_admission):
    for relative_path in (
        "Makefile",
        "konductor-core-stack.yaml",
        "samconfig-core.toml",
        "scripts/validate-config.py",
    ):
        content = subprocess.check_output(
            ["git", "show", f"{PREVIOUS_VERSION_REF}:{relative_path}"],
            cwd=REPO,
            text=True,
        )
        if relative_path == "konductor-core-stack.yaml" and not reserve_admission:
            lines = content.splitlines(keepends=True)
            admission = lines.index("  PublishEventsAdmissionFunction:\n")
            reservation = lines.index(
                "      ReservedConcurrentExecutions: 100\n", admission
            )
            del lines[reservation]
            content = "".join(lines)
        target = path / relative_path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(content)
    (path / "konductor-platform.toml").write_text(
        'organization = "acme"\n'
        'aws_organization_arn = "arn:aws:organizations::123456789012:organization/o-abc123def4"\n'
    )


def test_make_dry_run_never_executes_rollout_helper(tmp_path):
    scripts = tmp_path / "scripts"
    scripts.mkdir()
    (tmp_path / "Makefile").write_bytes((REPO / "Makefile").read_bytes())
    sentinel = tmp_path / "helper-invoked"
    helper = scripts / "reservation-rollout.sh"
    helper.write_text("#!/bin/sh\necho invoked > \"$ROLLOUT_SENTINEL\"\nexit 97\n")
    helper.chmod(0o755)

    result = subprocess.run(
        [
            "make",
            "--no-print-directory",
            "-n",
            "reservation-rollout",
            "MODE=rollback",
            "AWS_REGION=ap-southeast-2",
            "PLATFORM_PROFILE=platform-profile",
        ],
        cwd=tmp_path,
        env={**os.environ, "ROLLOUT_SENTINEL": str(sentinel)},
        capture_output=True,
        text=True,
    )

    assert result.returncode == 0, result.stderr
    assert not sentinel.exists(), "make -n executed the destructive rollout helper"


def test_rollout_forwards_non_default_make_executable(tmp_path):
    make = shutil.which("make")
    if shutil.which("xcrun"):
        make = subprocess.run(
            ["xcrun", "-f", "make"], capture_output=True, text=True, check=True
        ).stdout.strip()
    custom_make = tmp_path / "custom-toolchain" / "gnu-make-custom"
    custom_make.parent.mkdir()
    custom_make.symlink_to(make)

    scripts = tmp_path / "scripts"
    scripts.mkdir()
    shutil.copy2(HELPER, scripts / HELPER.name)
    (tmp_path / "Makefile").write_text(
        f"include {REPO / 'Makefile'}\n"
        "render-stages lambda-binaries build:\n\t@:\n"
        "validate-config:\n"
        "\t@printf '%s\\n' validate-config >> \"$$MOCK_MAKE_TARGET_LOG\"\n"
        "deploy-core:\n"
        "\t@printf '%s\\n' deploy-core >> \"$$MOCK_MAKE_TARGET_LOG\"\n"
    )

    bin_dir = tmp_path / "isolated-bin"
    bin_dir.mkdir()
    (bin_dir / "bash").symlink_to(shutil.which("bash"))
    python_mock = bin_dir / "python3"
    python_mock.write_text(
        PYTHON_MOCK.replace("#!/usr/bin/env python3", f"#!{sys.executable}", 1)
    )
    python_mock.chmod(0o755)
    aws = bin_dir / "aws"
    aws.write_text(AWS_MOCK)
    aws.chmod(0o755)
    log = tmp_path / "calls.jsonl"
    log.touch()
    scenario = tmp_path / "scenario.json"
    scenario.write_text(json.dumps({
        "stateful": True,
        "discovery": {"PublishEventsAdmissionFunction": "admission"},
        "functions": ["admission"],
        "concurrency": {"admission": [None]},
    }))
    target_log = tmp_path / "make-targets.log"

    result = subprocess.run(
        [
            str(custom_make),
            "--no-print-directory",
            "reservation-rollout",
            "MODE=rollback",
        ],
        cwd=tmp_path,
        env={
            "PATH": str(bin_dir),
            "AWS_REGION": "ap-southeast-2",
            "MOCK_LOG": str(log),
            "MOCK_SCENARIO": str(scenario),
            "MOCK_STATE": str(tmp_path / "state.json"),
            "MOCK_MAKE_TARGET_LOG": str(target_log),
            "REAL_PYTHON": sys.executable,
        },
        capture_output=True,
        text=True,
    )

    assert result.returncode == 0, result.stderr
    assert "PublishEventsAdmissionFunction: None" in result.stdout
    assert target_log.read_text().splitlines() == ["validate-config", "deploy-core"]

def test_repeated_upgrade_preserves_tuned_admission_cap_with_empty_change_set(rollout):
    configure, run, calls = rollout
    configure(
        stateful=True,
        empty_change_set=True,
        discovery={
            "PublishEventsAdmissionFunction": "admission",
            "PublishEventsFunction": "delivery",
            "OAuthAuthorizerFunction": "authorizer",
        },
        concurrency={"admission": [50], "delivery": [50], "authorizer": [10]},
    )

    result = run(direct=True, config="publish_admission_concurrency_cap = 50\n")

    assert result.returncode == 0, result.stderr
    assert "PublishEventsAdmissionFunction: 50" in result.stdout
    deployments = [
        call for call in calls()
        if call["kind"] == "make" and call["args"] == ["deploy-core"]
    ]
    assert len(deployments) == 1
    assert deployments[0]["empty_change_set"] is True


def test_empty_sam_change_set_through_deploy_core_reaches_verification(rollout):
    configure, run, calls = rollout
    configure(
        stateful=True,
        empty_change_set=True,
        discovery={
            "PublishEventsAdmissionFunction": "admission",
            "PublishEventsFunction": "delivery",
            "OAuthAuthorizerFunction": "authorizer",
        },
        concurrency={"admission": [50], "delivery": [50], "authorizer": [10]},
    )

    result = run(
        direct=True,
        real_deploy=True,
        config="publish_admission_concurrency_cap = 50\n",
    )

    assert result.returncode == 0, result.stderr
    assert "PublishEventsAdmissionFunction: 50" in result.stdout
    sam_deploys = [call for call in calls() if call["kind"] == "sam"]
    assert len(sam_deploys) == 1
    assert sam_deploys[0]["args"][0] == "deploy"


def test_actual_sam_failure_through_deploy_core_stops_verification(rollout):
    configure, run, calls = rollout
    configure(
        stateful=True,
        deployment_failure=True,
        discovery={
            "PublishEventsAdmissionFunction": "admission",
            "PublishEventsFunction": "delivery",
            "OAuthAuthorizerFunction": "authorizer",
        },
        concurrency={"admission": [50], "delivery": [50], "authorizer": [10]},
    )

    result = run(
        direct=True,
        real_deploy=True,
        config="publish_admission_concurrency_cap = 50\n",
    )

    assert result.returncode != 0
    assert "mock deployment failure" in result.stderr
    assert len(aws_calls(calls(), "cloudformation describe-stack-resources")) == 1
    assert len(aws_calls(calls(), "lambda get-function-concurrency")) == 1
    assert not aws_calls(calls(), "lambda put-function-concurrency")


def test_upgrade_restores_admission_cap_lost_during_failed_rollback(rollout):
    configure, run, calls = rollout
    configure(
        stateful=True,
        empty_change_set=True,
        discovery={
            "PublishEventsAdmissionFunction": "admission",
            "PublishEventsFunction": "delivery",
            "OAuthAuthorizerFunction": "authorizer",
        },
        concurrency={"admission": [None], "delivery": [50], "authorizer": [10]},
    )

    result = run(direct=True, config="publish_admission_concurrency_cap = 50\n")

    assert result.returncode == 0, result.stderr
    assert "PublishEventsAdmissionFunction: 50" in result.stdout
    restores = aws_calls(calls(), "lambda put-function-concurrency")
    assert len(restores) == 1
    assert restores[0]["args"][restores[0]["args"].index("--function-name") + 1] == "admission"
    assert restores[0]["args"][
        restores[0]["args"].index("--reserved-concurrent-executions") + 1
    ] == "50"
    admission_reads = [
        call for call in aws_calls(calls(), "lambda get-function-concurrency")
        if call["args"][call["args"].index("--function-name") + 1] == "admission"
    ]
    assert len(admission_reads) == 4
    assert calls().index(restores[0]) < calls().index(admission_reads[-1])


def test_failed_admission_reconciliation_fails_rollout(rollout):
    configure, run, calls = rollout
    configure(
        stateful=True,
        empty_change_set=True,
        failures=["put:admission"],
        discovery={
            "PublishEventsAdmissionFunction": "admission",
            "PublishEventsFunction": "delivery",
            "OAuthAuthorizerFunction": "authorizer",
        },
        concurrency={"admission": [None], "delivery": [50], "authorizer": [10]},
    )

    result = run(direct=True, config="publish_admission_concurrency_cap = 50\n")

    assert result.returncode != 0
    assert "Failed to restore admission reservation 50 after deployment" in result.stderr
    assert len(aws_calls(calls(), "lambda put-function-concurrency")) == 1
    assert "PublishEventsAdmissionFunction: 50" not in result.stdout


@pytest.mark.parametrize(
    ("configured_cap", "live_reservation"),
    [(0, None), (50, 50)],
)
def test_matching_or_uncapped_admission_needs_no_reconciliation(
    rollout, configured_cap, live_reservation
):
    configure, run, calls = rollout
    configure(
        stateful=True,
        discovery={
            "PublishEventsAdmissionFunction": "admission",
            "PublishEventsFunction": "delivery",
            "OAuthAuthorizerFunction": "authorizer",
        },
        concurrency={
            "admission": [live_reservation],
            "delivery": [50],
            "authorizer": [10],
        },
    )

    result = run(
        direct=True,
        config=f"publish_admission_concurrency_cap = {configured_cap}\n",
    )

    assert result.returncode == 0, result.stderr
    assert not aws_calls(calls(), "lambda put-function-concurrency")


def test_inherited_stack_name_cannot_redirect_reservation_release(rollout):
    configure, run, calls = rollout
    configure(
        discovery={"PublishEventsAdmissionFunction": "admission"},
        functions=["admission"],
        concurrency={"admission": [10, None, 100]},
    )

    result = run("rollback", stack_name="another-stack")

    assert result.returncode == 0, result.stderr
    stack_calls = [
        call for call in aws_calls(calls())
        if call["args"][0] == "cloudformation"
    ]
    assert stack_calls
    assert all(
        call["args"][call["args"].index("--stack-name") + 1] == "konductor-core"
        for call in stack_calls
    )


def test_rollback_releases_and_verifies_every_multiline_discovery_result(rollout):
    configure, run, calls = rollout
    configure(
        multiline=True,
        discovery={"PublishEventsAdmissionFunction": "admission"},
        functions=["admission", "delivery", "sweep"],
        concurrency={
            "admission": [10, None, 100],
            "delivery": [20, None],
            "sweep": [30, None],
        },
    )

    result = run("rollback")

    assert result.returncode == 0, result.stderr
    deleted = {
        call["args"][call["args"].index("--function-name") + 1]
        for call in aws_calls(calls(), "lambda delete-function-concurrency")
    }
    assert deleted == {"admission", "delivery", "sweep"}
    lookups = aws_calls(calls(), "lambda get-function-concurrency")
    for function_name in deleted:
        assert sum(
            call["args"][call["args"].index("--function-name") + 1] == function_name
            for call in lookups
        ) >= 2
    assert deployed(calls())


def test_rollout_uses_one_make_executable_and_fixed_targets():
    script = HELPER.read_text()
    makefile = (REPO / "Makefile").read_text()

    assert "VALIDATE_COMMAND" not in script + makefile
    assert "DEPLOY_COMMAND" not in script + makefile
    assert "MAKE=${MAKE:-make}" in script
    assert script.count('"$MAKE" validate-config') == 1
    assert script.count('"$MAKE" deploy-core') == 1
    assert script.index('"$MAKE" validate-config') < script.index('"$MAKE" deploy-core')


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


def test_make_rollout_ignores_maintainer_positive_admission_cap(
    rollout, tmp_path, monkeypatch
):
    configure, run, calls = rollout
    maintainer = tmp_path / "maintainer-checkout"
    (maintainer / "scripts").mkdir(parents=True)
    shutil.copy2(REPO / "Makefile", maintainer / "Makefile")
    shutil.copy2(HELPER, maintainer / "scripts" / HELPER.name)
    (maintainer / "konductor-platform.toml").write_text(
        "publish_admission_concurrency_cap = 73\n"
    )
    monkeypatch.setattr(sys.modules[__name__], "REPO", maintainer)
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
    assert "PublishEventsAdmissionFunction: None" in result.stdout
    assert len(aws_calls(calls(), "lambda get-function-concurrency")) == 5
    assert not aws_calls(calls(), "lambda put-function-concurrency")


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

    result = run("rollback", helper=saved_helper, direct=True)

    assert result.returncode == 0, result.stderr
    assert deployed(calls())
    make_calls = [call for call in calls() if call["kind"] == "make"]
    assert [call["args"] for call in make_calls] == [["validate-config"], ["deploy-core"]]
    makefile = (REPO / "Makefile").read_text()
    target = makefile.split("reservation-rollout:", 1)[1].split("\n\ndeploy-core:", 1)[0]
    assert "ROLLOUT_HELPER" not in makefile
    assert "./scripts/reservation-rollout.sh" in target


def test_noop_rollback_restores_all_released_reservations_through_deploy_core(rollout, tmp_path):
    configure, run, calls = rollout
    configure(
        stateful=True,
        empty_change_set=True,
        rendered_admission_cap=50,
        discovery={"PublishEventsAdmissionFunction": "admission"},
        functions=["admission", "delivery", "authorizer"],
        concurrency={"admission": [50], "delivery": [50], "authorizer": [10]},
    )

    result = run("rollback", direct=True, real_deploy=True, config="")

    assert result.returncode == 0, result.stderr
    restores = aws_calls(calls(), "lambda put-function-concurrency")
    restored = {
        call["args"][call["args"].index("--function-name") + 1]:
        call["args"][call["args"].index("--reserved-concurrent-executions") + 1]
        for call in restores
    }
    assert restored == {"admission": "50", "delivery": "50", "authorizer": "10"}
    final_reads = {
        name: [
            call for call in aws_calls(calls(), "lambda get-function-concurrency")
            if call["args"][call["args"].index("--function-name") + 1] == name
        ][-1]
        for name in restored
    }
    for name, final_read in final_reads.items():
        restore = next(
            call for call in restores
            if call["args"][call["args"].index("--function-name") + 1] == name
        )
        assert calls().index(restore) < calls().index(final_read)
    assert json.loads((tmp_path / "state.json").read_text()) == restored
    assert "PublishEventsAdmissionFunction: 50" in result.stdout


def test_noop_upgrade_uses_configuration_authority_for_positive_admission(rollout):
    configure, run, calls = rollout
    configure(
        stateful=True,
        empty_change_set=True,
        rendered_admission_cap=73,
        discovery={
            "PublishEventsAdmissionFunction": "admission",
            "PublishEventsFunction": "delivery",
            "OAuthAuthorizerFunction": "authorizer",
        },
        concurrency={"admission": [None], "delivery": [50], "authorizer": [10]},
    )

    result = run(direct=True, real_deploy=True, config="")

    assert result.returncode == 0, result.stderr
    restores = aws_calls(calls(), "lambda put-function-concurrency")
    assert len(restores) == 1
    assert restores[0]["args"][
        restores[0]["args"].index("--reserved-concurrent-executions") + 1
    ] == "73"
    assert "PublishEventsAdmissionFunction: 73" in result.stdout


def test_saved_helper_rollback_uses_configuration_authority(rollout, tmp_path):
    configure, run, calls = rollout
    saved_helper = tmp_path / "previous-rollout-helper"
    saved_helper.write_text(HELPER.read_text())
    saved_helper.chmod(0o755)
    configure(
        stateful=True,
        empty_change_set=True,
        rendered_admission_cap=50,
        discovery={"PublishEventsAdmissionFunction": "admission"},
        functions=["admission"],
        concurrency={"admission": [None]},
    )

    result = run(
        "rollback", helper=saved_helper, direct=True, real_deploy=True, config=""
    )

    assert result.returncode == 0, result.stderr
    restores = aws_calls(calls(), "lambda put-function-concurrency")
    assert len(restores) == 1
    assert restores[0]["args"][
        restores[0]["args"].index("--reserved-concurrent-executions") + 1
    ] == "50"
    assert "PublishEventsAdmissionFunction: 50" in result.stdout


@pytest.mark.parametrize(
    ("reserve_admission", "expected_reservation"),
    [(True, "100"), (False, "None")],
)
def test_saved_helper_rollback_uses_real_previous_template(
    rollout, tmp_path, reserve_admission, expected_reservation
):
    configure, run, calls = rollout
    previous = tmp_path / "previous"
    write_previous_checkout(previous, reserve_admission)
    saved_helper = tmp_path / "previous-rollout-helper"
    saved_helper.write_text(HELPER.read_text())
    saved_helper.chmod(0o755)
    rendered = subprocess.run(
        [
            sys.executable,
            "scripts/validate-config.py",
            "--region",
            "ap-southeast-2",
            "--skip-aws-checks",
            "--render",
        ],
        cwd=previous,
        capture_output=True,
        text=True,
    )
    assert rendered.returncode == 0, rendered.stderr
    assert "PublishAdmissionConcurrencyCap=" not in rendered.stdout
    configure(
        stateful=True,
        discovery={"PublishEventsAdmissionFunction": "admission"},
        functions=["admission"],
        concurrency={"admission": [None]},
    )

    result = run(
        "rollback",
        helper=saved_helper,
        direct=True,
        real_deploy=True,
        repository=previous,
        working_directory=previous,
        use_python_mock=False,
    )

    assert result.returncode == 0, result.stderr
    assert deployed(calls())
    restores = aws_calls(calls(), "lambda put-function-concurrency")
    restored_values = [
        call["args"][
            call["args"].index("--reserved-concurrent-executions") + 1
        ]
        for call in restores
    ]
    assert restored_values == (
        [expected_reservation] if reserve_admission else []
    )
    assert f"PublishEventsAdmissionFunction: {expected_reservation}" in result.stdout
    expected_state = expected_reservation if reserve_admission else None
    assert json.loads((tmp_path / "state.json").read_text())["admission"] == expected_state
    if reserve_admission:
        admission_reads = aws_calls(calls(), "lambda get-function-concurrency")
        assert calls().index(restores[0]) < calls().index(admission_reads[-1])


def test_rollout_forwards_make_path_with_apostrophe_and_spaces(tmp_path):
    make = shutil.which("make")
    if shutil.which("xcrun"):
        make = subprocess.run(
            ["xcrun", "-f", "make"], capture_output=True, text=True, check=True
        ).stdout.strip()
    custom_make = tmp_path / "custom toolchain's" / "gnu make"
    custom_make.parent.mkdir()
    custom_make.symlink_to(make)

    scripts = tmp_path / "scripts"
    scripts.mkdir()
    shutil.copy2(HELPER, scripts / HELPER.name)
    (tmp_path / "Makefile").write_text(
        f"include {REPO / 'Makefile'}\n"
        "render-stages lambda-binaries build:\n\t@:\n"
        "validate-config:\n"
        "\t@printf '%s\\n' validate-config >> \"$$MOCK_MAKE_TARGET_LOG\"\n"
        "deploy-core:\n"
        "\t@printf '%s\\n' deploy-core >> \"$$MOCK_MAKE_TARGET_LOG\"\n"
    )
    bin_dir = tmp_path / "isolated-bin"
    bin_dir.mkdir()
    (bin_dir / "bash").symlink_to(shutil.which("bash"))
    python_mock = bin_dir / "python3"
    python_mock.write_text(
        PYTHON_MOCK.replace("#!/usr/bin/env python3", f"#!{sys.executable}", 1)
    )
    python_mock.chmod(0o755)
    aws = bin_dir / "aws"
    aws.write_text(AWS_MOCK)
    aws.chmod(0o755)
    log = tmp_path / "calls.jsonl"
    log.touch()
    scenario = tmp_path / "scenario.json"
    scenario.write_text(json.dumps({
        "stateful": True,
        "discovery": {"PublishEventsAdmissionFunction": "admission"},
        "functions": ["admission"],
        "concurrency": {"admission": [None]},
    }))
    target_log = tmp_path / "make-targets.log"
    env = {
        "PATH": str(bin_dir),
        "AWS_REGION": "ap-southeast-2",
        "MOCK_LOG": str(log),
        "MOCK_SCENARIO": str(scenario),
        "MOCK_STATE": str(tmp_path / "state.json"),
        "MOCK_MAKE_TARGET_LOG": str(target_log),
        "REAL_PYTHON": sys.executable,
    }

    dry_run = subprocess.run(
        [str(custom_make), "--no-print-directory", "-n", "reservation-rollout"],
        cwd=tmp_path,
        env=env,
        capture_output=True,
        text=True,
    )

    assert dry_run.returncode == 0, dry_run.stderr
    assert not target_log.exists()

    result = subprocess.run(
        [str(custom_make), "--no-print-directory", "reservation-rollout", "MODE=rollback"],
        cwd=tmp_path,
        env=env,
        capture_output=True,
        text=True,
    )

    assert result.returncode == 0, result.stderr
    assert target_log.read_text().splitlines() == ["validate-config", "deploy-core"]


def test_changelog_notes_noop_deployment_and_admission_recovery():
    changelog = (REPO / "CHANGELOG.md").read_text()
    entry = changelog.split("- Tune the publish path end to end", 1)[1]
    entry = entry.split("\n- Add `konductor-sdk`", 1)[0]

    assert "empty change set" in entry
    assert "missing positive admission reservation" in entry
    assert "[service quotas](docs/operations/service-quotas.md)" in entry

def test_runbook_distinguishes_automatic_and_operator_reservation_verification():
    rollout = RUNBOOK.read_text().split(
        "## Upgrade and rollback without temporary Lambda reservation headroom", 1
    )[1]
    rollout = " ".join(rollout.split("## Other platform-account limits", 1)[0].split())

    assert (
        "automatically verifies admission's configured reservation and prints the "
        "delivery and management OAuth authorizer reservations"
    ) in rollout
    assert (
        "Confirm the latter two match the configured values "
        "(`50` and `10` by default)"
    ) in rollout


def read_rollout_design(changes_dir=None):
    changes_dir = changes_dir or REPO / "openspec/changes"
    candidates = [
        changes_dir / "tune-publish-path/design.md",
        *sorted(
            (changes_dir / "archive").glob("*-tune-publish-path/design.md"),
            reverse=True,
        ),
    ]
    for candidate in candidates:
        if candidate.exists():
            return candidate.read_text()
    raise AssertionError("tune-publish-path design is neither active nor archived")


def assert_design_links_canonical_rollout_runbook(design):
    migration = design.split("## Migration Plan", 1)[1]
    migration = migration.split("## Open Questions", 1)[0]
    runbook_link = (
        "../../../docs/operations/service-quotas.md"
        "#upgrade-and-rollback-without-temporary-lambda-reservation-headroom"
    )

    assert migration.count(runbook_link) == 2
    assert "documented AWS CLI step" not in migration
    assert "release the new control-plane" not in migration


def assert_capacity_values(text, pattern, **expected):
    match = re.search(pattern, " ".join(text.split()))
    assert match is not None, f"missing capacity statement: {pattern}"
    for group, expected_value in expected.items():
        assert match.group(group) == expected_value


def assert_design_capacity(design):
    assert_capacity_values(
        design,
        r"Control-plane reservations total 150, delivery reserves 50, and entitlement "
        r"enforcement reserves 4 by default, for (?P<budget>\d+) total; the Regional "
        r"account quota must be at least (?P<quota>\d+) to retain Lambda's required "
        r"100 unreserved executions",
        budget="204",
        quota="304",
    )


def assert_runbook_capacity(runbook):
    assert_capacity_values(
        runbook,
        r"The default reserved-concurrency budget is "
        r"\*\*15 × 10 \+ 50 \+ 1 \+ 2 \+ 1 = (?P<budget>\d+)\*\*",
        budget="204",
    )
    assert_capacity_values(
        runbook,
        r"The minimum Regional quota is "
        r"\*\*(?P<budget>\d+) \+ 100 = (?P<quota>\d+)\*\*",
        budget="204",
        quota="304",
    )


def assert_capacity_documents_use_coordinated_revocation_reservation(design, runbook):
    wording = (
        "`EntitlementStreamConsumerFunction` and `EntitlementCoverageSweepFunction` "
        "reserve `1` each, while `EntitlementRevocationWorkerFunction` reserves `2`"
    )
    for text in (design, runbook):
        assert wording in text
    assert_design_capacity(design)
    assert_runbook_capacity(runbook)


def capacity_document(document_name):
    if document_name == "design":
        return read_rollout_design(), assert_design_capacity
    return RUNBOOK.read_text(), assert_runbook_capacity


CAPACITY_MUTATIONS = {
    "design": {
        "budget": ("for 204 total", "for 205 total"),
        "quota": ("at least 304", "at least 305"),
    },
    "runbook": {
        "budget": (
            "15 × 10 + 50 + 1 + 2 + 1 = 204",
            "15 × 10 + 50 + 1 + 2 + 1 = 205",
        ),
        "quota": ("204 + 100 = 304", "204 + 100 = 305"),
    },
}


def test_design_links_canonical_rollout_runbook_without_duplicate_procedure():
    assert_design_links_canonical_rollout_runbook(read_rollout_design())


def test_capacity_docs_use_coordinated_revocation_reservation():
    assert_capacity_documents_use_coordinated_revocation_reservation(
        read_rollout_design(), RUNBOOK.read_text()
    )


def test_archived_design_preserves_rollout_and_capacity_assertions(tmp_path):
    changes_dir = tmp_path / "changes"
    archived = changes_dir / "archive/2026-12-20-tune-publish-path"
    archived.mkdir(parents=True)
    (archived / "design.md").write_text(read_rollout_design())

    design = read_rollout_design(changes_dir)

    assert not (changes_dir / "tune-publish-path/design.md").exists()
    assert_design_links_canonical_rollout_runbook(design)
    assert_capacity_documents_use_coordinated_revocation_reservation(
        design, RUNBOOK.read_text()
    )


@pytest.mark.parametrize("document_name", ["design", "runbook"])
def test_capacity_checks_ignore_unrelated_dates_and_numbers(document_name):
    text, assert_capacity = capacity_document(document_name)

    assert_capacity(text + "\n\nHistorical 2038 review mentions 303 unrelated hosts.")


@pytest.mark.parametrize("document_name", ["design", "runbook"])
@pytest.mark.parametrize("statement", ["budget", "quota"])
def test_capacity_checks_reject_incorrect_explicit_values(document_name, statement):
    text, assert_capacity = capacity_document(document_name)
    original, replacement = CAPACITY_MUTATIONS[document_name][statement]
    mutated = text.replace(original, replacement, 1)

    assert mutated != text
    with pytest.raises(AssertionError):
        assert_capacity(mutated)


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
