#!/usr/bin/env python3
"""Tests for scripts/validate-config.py's drift guard (run: `python3 scripts/tests/test_validate_config.py`)."""

import importlib.util
import json
import sys
import tempfile
import unittest
from pathlib import Path

MODULE = Path(__file__).resolve().parent.parent / "validate-config.py"
spec = importlib.util.spec_from_file_location("validate_config", MODULE)
vc = importlib.util.module_from_spec(spec)
spec.loader.exec_module(vc)


def write_fixture(parameters):
    handle = tempfile.NamedTemporaryFile(
        mode="w", suffix=".json", delete=False
    )
    json.dump(
        {
            "Stacks": [
                {
                    "Parameters": [
                        {"ParameterKey": key, "ParameterValue": value}
                        for key, value in parameters.items()
                    ]
                }
            ]
        },
        handle,
    )
    handle.close()
    return handle.name


class DriftGuardTest(unittest.TestCase):
    def test_reordered_environment_list_is_refused(self):
        fixture = write_fixture({"Environments": "dev,staging,prod"})
        cfg = {"environments": ["staging", "dev", "prod"]}
        errors = vc.drift_guard(cfg, "konductor-core", "r", None, fixture, False)
        self.assertTrue(errors, "a reordered list must fail the drift guard")
        self.assertIn("fixed at setup", errors[0])

    def test_matching_environment_list_passes(self):
        fixture = write_fixture({"Environments": "dev,staging,prod"})
        cfg = {"environments": ["dev", "staging", "prod"]}
        self.assertEqual(vc.drift_guard(cfg, "konductor-core", "r", None, fixture, False), [])

    def test_fresh_installation_skips_the_guard(self):
        fixture = write_fixture({})
        cfg = {"environments": ["qa", "live"]}
        self.assertEqual(vc.drift_guard(cfg, "konductor-core", "r", None, fixture, False), [])


class BoolSettingTest(unittest.TestCase):
    def test_bool_settings_render_as_lowercase_parameter_values(self):
        cfg = dict(vc.DEFAULTS)
        cfg.update(
            {
                "organization": "acme",
                "aws_organization_arn": "arn:aws:organizations::123456789012:organization/o-abc123def4",
                "system_event_emission_enabled": True,
            }
        )
        overrides = vc.render_overrides(cfg)
        self.assertIn("SystemEventEmissionEnabled=true", overrides)

    def test_bool_settings_reject_string_values(self):
        import io
        from contextlib import redirect_stderr

        with tempfile.NamedTemporaryFile(mode="w", suffix=".toml", delete=False) as handle:
            handle.write(
                'organization = "acme"\n'
                'aws_organization_arn = "arn:aws:organizations::123456789012:organization/o-abc123def4"\n'
                'system_event_emission_enabled = "true"\n'
            )
            path = handle.name
        buffer = io.StringIO()
        with redirect_stderr(buffer):
            cfg = vc.load_config(path)
        self.assertIsNone(cfg)
        self.assertIn("must be a bool", buffer.getvalue())



class RenderStagesPublishThrottleTest(unittest.TestCase):
    """Every rendered stage keeps the /* control-plane throttle and gains the
    dedicated /~1publish POST throttle that references the parameters."""

    def test_rendered_stages_add_publish_method_throttle(self):
        block = vc.render_stages_block(["dev", "staging", "prod"])
        # 2 APIs x 2 rendered environments = 4 stages, each with both entries.
        self.assertEqual(block.count('ResourcePath: "/*"'), 4)
        self.assertEqual(block.count('ThrottlingRateLimit: 50'), 4)
        self.assertEqual(block.count('ThrottlingBurstLimit: 100'), 4)
        self.assertEqual(block.count('ResourcePath: "/~1publish"'), 4)
        self.assertEqual(block.count("HttpMethod: POST"), 4)
        self.assertEqual(
            block.count("ThrottlingRateLimit: { Ref: PublishThrottleRateLimit }"), 4
        )
        self.assertEqual(
            block.count("ThrottlingBurstLimit: { Ref: PublishThrottleBurstLimit }"), 4
        )

    def test_committed_rendered_block_matches_default_environments(self):
        from unittest import mock

        committed = vc.TEMPLATE_PATH.read_text()
        local = vc.RENDERED_STAGES_RE.sub(
            "  # konductor:rendered-stages-begin" + chr(10)
            + vc.render_stages_block(["qa"])
            + "  # konductor:rendered-stages-end",
            committed,
        )
        local_template = mock.Mock()
        local_template.read_text.return_value = local
        local_read = mock.patch.object(vc, "TEMPLATE_PATH", local_template)
        local_read.start()
        self.addCleanup(local_read.stop)
        git_show = mock.patch.object(vc.subprocess, "check_output", return_value=committed)
        git_mock = git_show.start()
        self.addCleanup(git_show.stop)
        template = vc.subprocess.check_output(
            ["git", "show", "HEAD:konductor-core-stack.yaml"],
            cwd=vc.REPO_ROOT,
            text=True,
        )
        match = vc.RENDERED_STAGES_RE.search(template)
        self.assertIsNotNone(match, "rendered-stages markers missing from template")
        expected = (
            "  # konductor:rendered-stages-begin\n"
            + vc.render_stages_block(vc.DEFAULTS["environments"])
            + "  # konductor:rendered-stages-end\n"
        )
        self.assertEqual(
            match.group(0),
            expected,
            "committed rendered block drifted — run make render-stages",
        )
        git_mock.assert_called_once()


def write_toml(extra_lines):
    handle = tempfile.NamedTemporaryFile(mode="w", suffix=".toml", delete=False)
    handle.write(
        'organization = "acme"\n'
        'aws_organization_arn = "arn:aws:organizations::123456789012:organization/o-abc123def4"\n'
        + extra_lines
    )
    handle.close()
    return handle.name


class PublishPathSettingsTest(unittest.TestCase):
    SETTINGS = {
        "publish_throttle_rate_limit": ("PublishThrottleRateLimit", 1000),
        "publish_throttle_burst_limit": ("PublishThrottleBurstLimit", 500),
        "control_plane_reserved_concurrency": ("ControlPlaneReservedConcurrency", 10),
        "publish_admission_concurrency_cap": ("PublishAdmissionConcurrencyCap", 0),
        "publish_delivery_max_concurrency": ("PublishDeliveryMaxConcurrency", 50),
        "domain_liveness_cache_seconds": ("DomainLivenessCacheSeconds", 300),
    }

    def valid_cfg(self, **overrides):
        cfg = dict(vc.DEFAULTS)
        cfg.update(
            {
                "organization": "acme",
                "aws_organization_arn": "arn:aws:organizations::123456789012:organization/o-abc123def4",
            }
        )
        cfg.update(overrides)
        return cfg

    def test_settings_are_updateable_and_render_under_parameter_names(self):
        cfg = self.valid_cfg(
            publish_throttle_rate_limit=3000,
            publish_throttle_burst_limit=1500,
            publish_admission_concurrency_cap=25,
            publish_delivery_max_concurrency=100,
            domain_liveness_cache_seconds=60,
        )
        overrides = vc.render_overrides(cfg)
        for key, (parameter, default) in self.SETTINGS.items():
            with self.subTest(setting=key):
                self.assertEqual(vc.SETTINGS[key], (parameter, "updateable"))
                self.assertIn(f"{parameter}={cfg[key]}", overrides)
        defaults = vc.render_overrides(self.valid_cfg())
        for key, (parameter, default) in self.SETTINGS.items():
            self.assertIn(f"{parameter}={default}", defaults)

    def test_non_integer_values_are_rejected(self):
        for key in self.SETTINGS:
            with self.subTest(setting=key):
                path = write_toml(f'{key} = "2000"\n')
                self.assertIsNone(vc.load_config(path))

    def test_boolean_values_are_rejected(self):
        for key in self.SETTINGS:
            with self.subTest(setting=key):
                path = write_toml(f"{key} = true\n")
                self.assertIsNone(vc.load_config(path))

    def test_out_of_range_values_are_rejected(self):
        cases = {
            "publish_throttle_rate_limit": (0, "1"),
            "publish_throttle_burst_limit": (-1, "0"),
            "publish_admission_concurrency_cap": (-1, "0"),
            "control_plane_reserved_concurrency": (0, "1"),
            "publish_delivery_max_concurrency": (1, "2-1000"),
            "domain_liveness_cache_seconds": (901, "0-900"),
        }
        for key, (bad, allowed) in cases.items():
            with self.subTest(setting=key):
                errors = vc.validate_publish_path(self.valid_cfg(**{key: bad}))
                self.assertTrue(errors, f"{key}={bad} must be rejected")
                self.assertIn(key, errors[0])
                self.assertIn(allowed, errors[0])
        extra = {
            "publish_delivery_max_concurrency": 1001,
            "domain_liveness_cache_seconds": -1,
        }
        for key, bad in extra.items():
            with self.subTest(setting=key):
                self.assertTrue(vc.validate_publish_path(self.valid_cfg(**{key: bad})))

    def test_boundary_values_are_accepted(self):
        cfg = self.valid_cfg(
            publish_throttle_rate_limit=1,
            publish_throttle_burst_limit=0,
            publish_admission_concurrency_cap=0,
            control_plane_reserved_concurrency=1,
            publish_delivery_max_concurrency=2,
            domain_liveness_cache_seconds=900,
        )
        self.assertEqual(vc.validate_publish_path(cfg), [])
        cfg["publish_delivery_max_concurrency"] = 1000
        cfg["domain_liveness_cache_seconds"] = 0
        self.assertEqual(vc.validate_publish_path(cfg), [])

    def test_bounds_follow_the_template_parameters(self):
        template = vc.TEMPLATE_PATH.read_text().replace(
            "    MinValue: 0\n    MaxValue: 900\n",
            "    MinValue: 0\n    MaxValue: 600\n",
        )
        errors = vc.validate_publish_path(
            self.valid_cfg(domain_liveness_cache_seconds=700), template
        )
        self.assertEqual(len(errors), 1)
        self.assertIn("domain_liveness_cache_seconds", errors[0])
        self.assertIn("0-600", errors[0])

    def test_bounds_match_the_template_read_as_yaml(self):
        import yaml

        class CfnLoader(yaml.SafeLoader):
            pass

        CfnLoader.add_multi_constructor("!", lambda loader, suffix, node: None)
        parameters = yaml.load(vc.TEMPLATE_PATH.read_text(), Loader=CfnLoader)["Parameters"]
        bounds = vc.publish_path_bounds()
        self.assertEqual(set(bounds), set(self.SETTINGS))
        for key, (parameter, _) in self.SETTINGS.items():
            with self.subTest(setting=key):
                expected = (parameters[parameter]["MinValue"], parameters[parameter].get("MaxValue"))
                self.assertEqual(bounds[key], expected)

    def test_a_publish_parameter_without_a_minimum_is_reported(self):
        template = vc.TEMPLATE_PATH.read_text().replace(
            "    Default: 50\n    MinValue: 2\n", "    Default: 50\n"
        )
        with self.assertRaisesRegex(ValueError, "PublishDeliveryMaxConcurrency"):
            vc.publish_path_bounds(template)
        errors = vc.validate_publish_path(self.valid_cfg(), template)
        self.assertEqual(len(errors), 1)
        self.assertIn("PublishDeliveryMaxConcurrency", errors[0])


class ThrottleBudgetTest(unittest.TestCase):
    def cfg(self, **overrides):
        cfg = dict(vc.DEFAULTS)
        cfg.update({
            "organization": "acme",
            "aws_organization_arn": "arn:aws:organizations::123456789012:organization/o-abc123def4",
        })
        cfg.update(overrides)
        return cfg

    def run_budget(self, cfg, quota):
        import io
        from contextlib import redirect_stderr
        buffer = io.StringIO()
        with redirect_stderr(buffer):
            errors = vc.throttle_budget(cfg, quota)
        return errors, buffer.getvalue()

    def test_default_aggregate_fits_exact_quota_boundary(self):
        errors, output = self.run_budget(self.cfg(), 10000)
        self.assertEqual(errors, [])
        self.assertNotIn("WARNING", output)
        for expected in ("6,000", "4,000", "10,000"):
            self.assertIn(expected, output)

    def test_publish_burst_alone_triggers_nonfatal_burst_warning(self):
        errors, output = self.run_budget(
            self.cfg(publish_throttle_burst_limit=6000), 10000
        )
        self.assertEqual(errors, [])
        self.assertIn("WARNING", output)
        self.assertIn("publish_throttle_burst_limit", output)
        self.assertIn("6,000", output)
        self.assertIn("5,000", output)
        self.assertIn("Lower the publish throttle burst or request a quota increase", output)
        self.assertNotIn("publish_throttle_rate_limit", output)

    def test_undersized_quota_fails_with_all_budget_values(self):
        errors, output = self.run_budget(self.cfg(), 9999)
        self.assertEqual(len(errors), 1)
        for expected in ("6,000", "10,000", "9,999"):
            self.assertIn(expected, errors[0])
        self.assertIn("publish_throttle_rate_limit", errors[0])
        self.assertIn("WARNING", output)

    def test_custom_environments_and_rate_use_both_api_surfaces(self):
        cfg = self.cfg(environments=["dev", "qa"], publish_throttle_rate_limit=750)
        errors, _ = self.run_budget(cfg, 7000)
        self.assertEqual(errors, [])
        errors, _ = self.run_budget(cfg, 6999)
        self.assertEqual(len(errors), 1)
        for expected in ("3,000", "7,000", "6,999"):
            self.assertIn(expected, errors[0])

    def test_undersized_quota_blocks_supported_validation_path(self):
        import subprocess
        result = subprocess.run([
            sys.executable, str(MODULE), write_toml(""), "--region", "us-east-1",
            "--skip-aws-checks", "--quota-fixture", "9999", "--render",
        ], capture_output=True, text=True)
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, "")
        for expected in ("6,000", "10,000", "9,999"):
            self.assertIn(expected, result.stderr)

    def test_applied_quota_is_preferred_over_the_aws_default(self):
        from unittest import mock
        calls = []
        def fake_run(cmd, **kwargs):
            calls.append(cmd)
            return mock.Mock(returncode=0, stdout=json.dumps({"Quota": {"Value": 7500.0}}))
        with mock.patch.object(vc.subprocess, "run", side_effect=fake_run):
            quota, quota_note = vc.account_throttle_quota("us-east-1", None, None, False, 10000)
        self.assertEqual(quota, 7500)
        self.assertIsNone(quota_note)
        subcommands = [cmd[2] for cmd in calls]
        self.assertIn("get-service-quota", subcommands)
        self.assertNotIn("get-aws-default-service-quota", subcommands)

    def test_service_quota_subprocesses_are_time_bounded_and_timeouts_fall_back(self):
        import subprocess
        from unittest import mock
        def fake_run(cmd, **kwargs):
            self.assertEqual(kwargs.get("timeout"), 5)
            raise subprocess.TimeoutExpired(cmd, kwargs["timeout"])
        for subcommand in ("get-service-quota", "get-aws-default-service-quota"):
            with self.subTest(subcommand=subcommand):
                with mock.patch.object(vc.subprocess, "run", side_effect=fake_run):
                    self.assertIsNone(vc.service_quota_value(subcommand, "us-east-1", None))

    def test_unobserved_quota_warns_unverified_without_new_failure(self):
        import io
        import subprocess
        from contextlib import redirect_stderr
        from unittest import mock
        with mock.patch.object(vc.subprocess, "run", side_effect=subprocess.TimeoutExpired("aws", 5)):
            quota, quota_note = vc.account_throttle_quota("us-east-1", None, None, False, 10000)
        self.assertIsNone(quota)
        self.assertIn("10,000", quota_note)
        self.assertIn("unverified", quota_note)
        buffer = io.StringIO()
        with redirect_stderr(buffer):
            errors = vc.throttle_budget(self.cfg(), quota)
        self.assertEqual(errors, [])
        self.assertIn("WARNING", buffer.getvalue())
        self.assertIn("unverified", buffer.getvalue())

    def test_skip_aws_checks_warns_that_quota_is_unverified(self):
        quota, quota_note = vc.account_throttle_quota("us-east-1", None, None, True, 10000)
        self.assertIsNone(quota)
        self.assertIn("10,000", quota_note)
        self.assertIn("unverified", quota_note)

    def test_supported_path_warns_unverified_quota_without_failing(self):
        import subprocess
        result = subprocess.run([
            sys.executable, str(MODULE), write_toml(""), "--region", "us-east-1",
            "--skip-aws-checks", "--render",
        ], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("WARNING", result.stderr)
        self.assertIn("10,000", result.stderr)
        self.assertIn("unverified", result.stderr)

    def test_quota_fixture_wins(self):
        quota, quota_note = vc.account_throttle_quota("us-east-1", None, 2500, False, 10000)
        self.assertEqual(quota, 2500)
        self.assertIsNone(quota_note)

    def test_aws_default_does_not_verify_the_observed_prerequisite(self):
        from unittest import mock
        def fake_run(cmd, **kwargs):
            if "get-service-quota" in cmd:
                return mock.Mock(returncode=1, stdout="", stderr="AccessDenied")
            return mock.Mock(returncode=0, stdout=json.dumps({"Quota": {"Value": 2500.0}}))
        with mock.patch.object(vc.subprocess, "run", side_effect=fake_run):
            quota, quota_note = vc.account_throttle_quota("us-east-1", None, None, False, 10000)
        self.assertIsNone(quota)
        self.assertIn("unverified", quota_note)
        self.assertIn("10,000", quota_note)


class RemediationTemplateDefaultsTest(unittest.TestCase):
    def test_remediation_defaults_match_mapped_template_parameters(self):
        import yaml

        class CfnLoader(yaml.SafeLoader):
            pass

        CfnLoader.add_multi_constructor("!", lambda loader, suffix, node: None)
        parameters = yaml.load(vc.TEMPLATE_PATH.read_text(), Loader=CfnLoader)["Parameters"]
        defaults = vc.publish_path_defaults()
        self.assertEqual(set(defaults), set(vc.PUBLISH_PATH_SETTINGS))
        for key in vc.PUBLISH_PATH_SETTINGS:
            with self.subTest(setting=key):
                parameter = vc.SETTINGS[key][0]
                self.assertEqual(defaults[key], parameters[parameter]["Default"])
                self.assertEqual(vc.DEFAULTS[key], parameters[parameter]["Default"])

    def test_remediation_defaults_read_the_template_path_directly(self):
        from unittest import mock

        local_template = mock.Mock()
        local_template.read_text.return_value = "template text"
        declared = {
            parameter: index
            for index, key in enumerate(vc.PUBLISH_PATH_SETTINGS, start=1)
            for parameter in [vc.SETTINGS[key][0]]
        }
        with mock.patch.object(vc, "TEMPLATE_PATH", local_template):
            with mock.patch.object(
                vc, "template_parameter_defaults", return_value=declared
            ) as parse_defaults:
                defaults = vc.publish_path_defaults()
        local_template.read_text.assert_called_once_with()
        parse_defaults.assert_called_once_with("template text")
        self.assertEqual(
            defaults,
            dict(zip(vc.PUBLISH_PATH_SETTINGS, range(1, len(vc.PUBLISH_PATH_SETTINGS) + 1))),
        )

    def test_remediation_explicit_values_override_template_defaults(self):
        path = write_toml(
            "publish_throttle_rate_limit = 1500\n"
            "publish_delivery_max_concurrency = 75\n"
        )
        cfg = vc.load_config(path)
        template_defaults = vc.publish_path_defaults()
        self.assertEqual(cfg["publish_throttle_rate_limit"], 1500)
        self.assertEqual(cfg["publish_delivery_max_concurrency"], 75)
        for key in vc.PUBLISH_PATH_SETTINGS:
            if key not in ("publish_throttle_rate_limit", "publish_delivery_max_concurrency"):
                self.assertEqual(cfg[key], template_defaults[key])


class RemediationStageInventoryTest(ThrottleBudgetTest):
    def test_remediation_quota_uses_the_renderer_stage_inventory(self):
        from unittest import mock

        third_surface = [("ThirdApi", "ThirdApiAccessLogGroup")]
        cfg = self.cfg(environments=["dev", "qa"], publish_throttle_rate_limit=750)
        with mock.patch.object(vc, "STAGE_APIS", vc.STAGE_APIS + third_surface):
            self.assertEqual(vc.required_account_quota(cfg), 8500)
            errors, output = self.run_budget(cfg, 8499)
        self.assertEqual(len(errors), 1)
        self.assertIn("4,500", errors[0])
        self.assertIn("8,500", errors[0])
        self.assertIn("6 stages", errors[0])


class RemediationUnobservedQuotaTest(unittest.TestCase):
    def run_validator(self, extra_lines):
        import subprocess

        return subprocess.run(
            [
                sys.executable,
                str(MODULE),
                write_toml(extra_lines),
                "--region",
                "us-east-1",
                "--skip-aws-checks",
                "--render",
            ],
            capture_output=True,
            text=True,
        )

    def test_remediation_custom_quota_and_rate_use_the_real_cli(self):
        import subprocess

        config = write_toml("publish_throttle_rate_limit = 1500\n")
        base = [sys.executable, str(MODULE), config, "--region", "us-east-1"]
        undersized = subprocess.run(
            base + ["--skip-aws-checks", "--quota-fixture", "12999"],
            capture_output=True,
            text=True,
        )
        self.assertEqual(undersized.returncode, 1)
        for expected in ("9,000", "13,000", "12,999"):
            self.assertIn(expected, undersized.stderr)

        accepted = subprocess.run(
            base + ["--skip-aws-checks", "--quota-fixture", "13000", "--render"],
            capture_output=True,
            text=True,
        )
        self.assertEqual(accepted.returncode, 0, accepted.stderr)
        self.assertIn("PublishThrottleRateLimit=1500", accepted.stdout)

    def test_remediation_six_fast_stages_warn_with_configured_requirement(self):
        result = self.run_validator("publish_throttle_rate_limit = 1500\n")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("13,000", result.stderr)
        self.assertIn("unverified", result.stderr)

    def test_remediation_two_environments_warn_with_configured_requirement(self):
        result = self.run_validator(
            'environments = ["dev", "qa"]\npublish_throttle_rate_limit = 750\n'
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("7,000", result.stderr)
        self.assertIn("unverified", result.stderr)


if __name__ == "__main__":
    unittest.main()
