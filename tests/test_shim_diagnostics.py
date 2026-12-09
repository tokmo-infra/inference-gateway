import unittest
from http import HTTPStatus

from shim.shim_diagnostics import BadRequestDiagnostic, Reason, Verified400Rule, diagnose_bad_request


class DiagnosticsTests(unittest.TestCase):
    def diagnose(self, body=None, status=400, **options):
        return diagnose_bad_request(status, body, **{
            "endpoint": "chat/completions", "request_id": "req_71a-2", **options,
        })

    def test_non_400_never_projects(self):
        for status in (200, 401, 403, 404, 413, 422, 429, 500, 503, "400", 400.0):
            with self.subTest(status=status):
                self.assertIsNone(self.diagnose({"error": {"param": "top_p"}}, status))
        self.assertEqual(self.diagnose(status=HTTPStatus.BAD_REQUEST),
                         BadRequestDiagnostic(None, "req_71a-2"))

    def test_prefers_explicit_param_and_preserves_its_spelling(self):
        body = {
            "error": {"param": "tools.0.function.name", "message": "private backend details"},
            "detail": [{"loc": ["body", "top_p"]}],
        }
        self.assertEqual(self.diagnose(body), BadRequestDiagnostic("tools.0.function.name", "req_71a-2"))
        self.assertEqual(body["error"]["message"], "private backend details")

    def test_structured_locations_across_protocols(self):
        for endpoint, loc, expected in (
            ("chat/completions", ["body", "messages", 0, "content", 1, "image_url", "url"],
             "messages[0].content[1].image_url.url"),
            ("responses", ["input", 2, "output", 3, "image_url"], "input[2].output[3].image_url"),
            ("responses", ["body", "previous_input_messages", 0, "content", 1],
             "previous_input_messages[0].content[1]"),
            ("messages", ["body", "messages", 1, "content", 2, "content", 3, "source", "data"],
             "messages[1].content[2].content[3].source.data"),
            ("messages/count_tokens", ["body", "messages", 0, "content"], "messages[0].content"),
        ):
            with self.subTest(endpoint=endpoint, path=expected):
                result = self.diagnose({"detail": [{"loc": loc, "input": "private request value"}]},
                                       endpoint=endpoint)
                self.assertEqual(result, BadRequestDiagnostic(expected, "req_71a-2"))
                self.assertEqual(self.diagnose({"error": {"param": expected}}, endpoint=endpoint), result)

    def test_detail_can_replace_an_unsafe_explicit_param(self):
        self.assertEqual(self.diagnose({
            "error": {"param": "metadata.api_key"}, "detail": [{"loc": ["body", "metadata"]}],
        }).param, "metadata")

    def test_multiple_locations_must_agree(self):
        same = [{"loc": ["body", "top_p"]}, {"loc": ["top_p"]}]
        self.assertEqual(self.diagnose({"detail": same}).param, "top_p")
        for other in ({"loc": ["body", "temperature"]}, {"msg": "missing location"},
                      {"loc": ["body", "metadata", "private"]}):
            for details in ([same[0], other], [other, same[0]]):
                with self.subTest(details=details):
                    self.assertIsNone(self.diagnose({"detail": details}).param)

    def test_parameters_do_not_echo_values_or_dynamic_keys(self):
        for param in (
            "unknownField", "top_p: 42", "messages[0].content\r\nAuthorization: secret",
            "https://internal.example/top_p", "metadata.private_key", "metadata.top_p",
            "tools[0].function.parameters.properties", "input[0].output[0].image_url", "tοp_p",
            "messages[-1].content", "messages[001].content", "messages[1000000].content",
            "messages.content", "messages[0]content", "messages.0.1", "messages.[0].content",
            "messages[0].content[1].image_url.url[0]", "a" * 10_000, [], True, "",
        ):
            with self.subTest(param=str(param)[:90]):
                self.assertEqual(self.diagnose({"error": {"param": param}}),
                                 BadRequestDiagnostic(None, "req_71a-2"))

    def test_locations_are_bounded_and_body_only(self):
        for loc in (
            ["query", "top_p"], ["body"], ["body", "messages", True],
            ["messages", -1], ["messages", "0"], ["messages", 10**5000],
            ["messages", 0, "content", 1, "text", {"secret": "v"}],
            ["body", "a" * 10_000], ["body"] * 50, "top_p",
        ):
            self.assertIsNone(self.diagnose({"detail": [{"loc": loc}]}).param)
        self.assertIsNone(self.diagnose({"detail": [{"loc": ["top_p"]}] * 17}).param)
        self.assertEqual(self.diagnose({"detail": [{"loc": ["messages", 999_999]}]}).param,
                         "messages[999999]")

    def test_request_id_only_comes_from_trusted_argument(self):
        body = {"request_id": "upstream_id", "error": {"request_id": "also_upstream"}}
        self.assertEqual(self.diagnose(body), BadRequestDiagnostic(None, "req_71a-2"))
        for request_id in (None, "", "req\nheader", "req/secret", "é", "a" * 129, 17):
            with self.subTest(request_id=request_id):
                self.assertEqual(self.diagnose(body, request_id=request_id), BadRequestDiagnostic(None, None))

    def test_generic_messages_are_not_diagnostic_evidence(self):
        for body in (None, "top_p invalid", {}, [], {"detail": "top_p unsupported"},
                     {"error": {"code": "top_p_unsupported", "message": "top_p unsupported"}}):
            with self.subTest(body=body):
                self.assertEqual(self.diagnose(body), BadRequestDiagnostic(None, "req_71a-2"))

    def test_cache_options_allow_only_fixed_public_paths(self):
        for endpoint in ('chat/completions', 'responses'):
            for parameter in ('prompt_cache_options', 'prompt_cache_options.mode', 'prompt_cache_options.ttl'):
                self.assertEqual(self.diagnose({'error': {'param': parameter}}, endpoint=endpoint).param,
                                 parameter)
            self.assertIsNone(self.diagnose(
                {'error': {'param': 'prompt_cache_options.private_key'}}, endpoint=endpoint).param)


class VerifiedFallbackTests(unittest.TestCase):
    def setUp(self):
        # Synthetic fixtures; neither rule describes a deployed model or endpoint policy.
        self.unsupported = Verified400Rule("local-v1", "fixture", "responses", "blocked",
                                           "top_p", Reason.UNSUPPORTED_PARAMETER)
        self.invalid = Verified400Rule("local-v1", "fixture", "responses", "bad_value",
                                       "top_p", Reason.INVALID_VALUE)

    def diagnose(self, body=None, **options):
        return diagnose_bad_request(400, body, **{
            "binding": "local-v1", "model": "fixture", "endpoint": "responses",
            "verified_signal": "blocked", "verified_rules": (self.unsupported, self.invalid),
            "request_id": "req_fixture", **options,
        })

    def test_verified_rules_distinguish_unsupported_from_invalid(self):
        body = {"error": {"type": "invalid_request_error", "param": None, "message": "Bad request"}}
        self.assertEqual(self.diagnose(body),
                         BadRequestDiagnostic("top_p", "req_fixture", Reason.UNSUPPORTED_PARAMETER))
        self.assertEqual(self.diagnose(body, verified_signal="bad_value"),
                         BadRequestDiagnostic("top_p", "req_fixture", Reason.INVALID_VALUE))

    def test_requires_exact_context_and_explicit_signal(self):
        for changes in ({"binding": "local-v2"}, {"model": "other"}, {"endpoint": "messages"},
                        {"endpoint": "unknown"}, {"verified_signal": "BLOCKED"},
                        {"verified_signal": None}, {"verified_rules": ()}):
            with self.subTest(changes=changes):
                body = {"model": "fixture", "binding": "local-v1", "error": {"code": "blocked"}}
                self.assertEqual(self.diagnose(body, **changes), BadRequestDiagnostic(None, "req_fixture"))

    def test_rule_never_overrides_structured_location_evidence(self):
        cases = (
            ({"error": {"param": "temperature"}}, "temperature"),
            ({"detail": [{"loc": ["body", "input", 0, "content"]}]}, "input[0].content"),
            ({"error": {"param": "metadata.secret"}}, None),
            ({"detail": [{"loc": ["body", "metadata", "secret"]}]}, None),
            ({"detail": [{"loc": ["top_p"]}, {"loc": ["temperature"]}]}, None),
            ({"detail": {"loc": ["top_p"]}}, None),
        )
        for body, expected in cases:
            with self.subTest(body=body):
                self.assertEqual(self.diagnose(body), BadRequestDiagnostic(expected, "req_fixture"))

    def test_ambiguous_unsafe_or_excessive_rules_fail_closed(self):
        unsafe = Verified400Rule("local-v1", "fixture", "responses", "blocked",
                                  "metadata.secret", Reason.INVALID_VALUE)
        for rules in ((self.unsupported, self.unsupported), (self.unsupported, self.invalid) * 33, (unsafe,)):
            self.assertEqual(self.diagnose(verified_rules=rules), BadRequestDiagnostic(None, "req_fixture"))


if __name__ == "__main__":
    unittest.main()
