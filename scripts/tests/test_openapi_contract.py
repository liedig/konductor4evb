#!/usr/bin/env python3
"""Structural checks for standalone OAuth OpenAPI and SAM authorizer routing."""
import copy
import unittest
from pathlib import Path
from urllib.parse import parse_qsl

import yaml

REPO = Path(__file__).resolve().parent.parent.parent
OPENAPI = REPO / "api" / "openapi-oauth.yaml"
IAM_OPENAPI = REPO / "api" / "openapi-iam.yaml"
TEMPLATE = REPO / "konductor-core-stack.yaml"
HTTP_METHODS = {"get", "put", "post", "delete", "options", "head", "patch", "trace"}


class CfnLoader(yaml.SafeLoader):
    pass


def cfn_tag(loader, suffix, node):
    if isinstance(node, yaml.ScalarNode):
        return {suffix: loader.construct_scalar(node)}
    if isinstance(node, yaml.SequenceNode):
        return {suffix: loader.construct_sequence(node, deep=True)}
    return {suffix: loader.construct_mapping(node, deep=True)}


CfnLoader.add_multi_constructor("!", cfn_tag)


def load_yaml(path):
    return yaml.load(path.read_text(), Loader=CfnLoader)


def operations(document):
    for path, path_item in document["paths"].items():
        for method, operation in path_item.items():
            if method in HTTP_METHODS:
                yield path, method, operation


class OpenApiContractTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.document = load_yaml(OPENAPI)
        cls.iam_document = load_yaml(IAM_OPENAPI)
        cls.template = load_yaml(TEMPLATE)

    def test_subscription_state_commands_carry_request_time_epoch(self):
        for surface, document in (
            ("oauth", self.document),
            ("iam", self.iam_document),
        ):
            with self.subTest(surface=surface):
                integration = document["paths"]["/subscriptions/state"]["post"][
                    "x-amazon-apigateway-integration"
                ]
                request_template = integration["requestTemplates"]["application/json"]
                parameters = dict(
                    parse_qsl(request_template, keep_blank_values=True)
                )
                indexes = [
                    key.split(".")[1]
                    for key, value in parameters.items()
                    if key.endswith(".Name") and value == "RequestTimeEpoch"
                ]
                self.assertEqual(len(indexes), 1)
                index = indexes[0]
                self.assertEqual(
                    parameters[f"MessageAttribute.{index}.Value.StringValue"],
                    "$context.requestTimeEpoch",
                )
                self.assertEqual(
                    parameters[f"MessageAttribute.{index}.Value.DataType"],
                    "String",
                )

    def test_every_raw_security_requirement_declares_its_scheme(self):
        declared = self.document.get("components", {}).get("securitySchemes", {})
        referenced = {
            scheme
            for _, _, operation in operations(self.document)
            for requirement in operation.get("security", [])
            for scheme in requirement
        }
        self.assertEqual(referenced - set(declared), set())
        self.assertIn("PublishOAuthRequestAuthorizer", referenced)

    def test_publish_scheme_omits_gateway_authorizer_configuration(self):
        operation = self.document["paths"]["/publish"]["post"]
        scheme = self.document["components"]["securitySchemes"][
            "PublishOAuthRequestAuthorizer"
        ]

        self.assertEqual(
            operation["security"], [{"PublishOAuthRequestAuthorizer": []}]
        )
        self.assertEqual(
            scheme,
            {
                "type": "apiKey",
                "name": "Authorization",
                "in": "header",
                "x-amazon-apigateway-authtype": "custom",
            },
        )

    def assert_postman_publish_request_inherits_collection_oauth(self, guide):
        postman = guide.split("## Using Postman", 1)[1]

        for instruction in (
            "POST /publish",
            "Authorization",
            "Change **Auth Type** from **API Key** to **Inherit auth from parent**.",
            "API-key placeholder",
            "collection's Cognito OAuth access token",
        ):
            self.assertIn(instruction, postman)

    def test_postman_publish_request_inherits_collection_oauth(self):
        guide = (REPO / "docs" / "guides" / "api-clients.md").read_text()
        self.assert_postman_publish_request_inherits_collection_oauth(guide)

    def test_postman_publish_auth_instruction_rejects_deletion_and_reversal(self):
        guide = (REPO / "docs" / "guides" / "api-clients.md").read_text()
        instruction = (
            "Change **Auth Type** from **API Key** to **Inherit auth from parent**."
        )
        reversed_instruction = (
            "Change **Auth Type** from **Inherit auth from parent** to **API Key**."
        )
        mutations = {
            "deleted": guide.replace(instruction, ""),
            "reversed": guide.replace(instruction, reversed_instruction),
        }
        for name, mutated_guide in mutations.items():
            with self.subTest(mutation=name):
                with self.assertRaises(AssertionError):
                    self.assert_postman_publish_request_inherits_collection_oauth(
                        mutated_guide
                    )

    def test_sam_transform_preserves_publish_and_management_authorizer_separation(self):
        auth = self.template["Resources"]["KonductorOAuthApi"]["Properties"]["Auth"]
        self.assertEqual(auth["DefaultAuthorizer"], "OAuthRequestAuthorizer")
        self.assertEqual(
            auth["Authorizers"]["OAuthRequestAuthorizer"]["FunctionPayloadType"],
            "REQUEST",
        )
        self.assertEqual(
            auth["Authorizers"]["OAuthRequestAuthorizer"]["FunctionArn"],
            {"GetAtt": "OAuthAuthorizerFunction.Arn"},
        )
        self.assertEqual(
            auth["Authorizers"]["PublishOAuthRequestAuthorizer"]["FunctionPayloadType"],
            "REQUEST",
        )
        self.assertEqual(
            auth["Authorizers"]["PublishOAuthRequestAuthorizer"]["FunctionArn"],
            {"GetAtt": "PublishOAuthAuthorizerFunction.Arn"},
        )

        transformed = copy.deepcopy(self.document)
        for _, _, operation in operations(transformed):
            operation.setdefault(
                "security", [{auth["DefaultAuthorizer"]: []}]
            )

        for path, method, operation in operations(transformed):
            expected = (
                "PublishOAuthRequestAuthorizer"
                if (path, method) == ("/publish", "post")
                else "OAuthRequestAuthorizer"
            )
            with self.subTest(path=path, method=method):
                self.assertEqual(operation["security"], [{expected: []}])


if __name__ == "__main__":
    unittest.main()
