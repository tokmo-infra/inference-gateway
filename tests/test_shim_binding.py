from dataclasses import FrozenInstanceError, replace
import unittest

from inference_gateway.shim_binding import (
    BackendBinding,
    BindingConfig,
    BindingNotAllowed,
    TrustedRequestContext,
    bind_request,
    strip_spoofed_headers,
)


KEY = b"0123456789abcdef0123456789abcdef"
PUBLIC_HEADERS = (("Accept", "application/json"), ("accept", "text/event-stream"))
SPOOFED_HEADERS = (
    ("x-dynamo-session-id", "attacker-session"),
    ("X-DYNAMO-SESSION-ID", "attacker-duplicate"),
    ("X-DYNAMO-SESSION-ID", "attacker-duplicate-again"),
    ("x_Dynamo_Session_Id", "attacker-underscore"),
    ("x-dynamo-extra", "attacker-internal"),
    ("x-tenant-id", "attacker-tenant"),
    ("X-Tenant-ID", "attacker-tenant-duplicate"),
    ("x_TENANT_id", "attacker-tenant-alias"),
    ("X-Request-ID", "attacker-request"),
    ("x-request-id", "attacker-request-duplicate"),
)


def dynamo_config():
    return BindingConfig(
        BackendBinding("ds-dynamo", "dynamo", "ds4.1-canonical", "chat", "r1", "ds4.1"),
        dynamo_enabled=True,
        dynamo_capable=True,
        hmac_key=KEY,
    )


class BindingTests(unittest.TestCase):
    def setUp(self):
        self.config = dynamo_config()
        self.context = TrustedRequestContext("tenant-01", "request-1", "conversation-会話")

    def test_dynamo_replaces_all_spoofs_with_one_trusted_header_each(self):
        # Wire vectors calculated with OpenSSL using the v1 UTF-8 payloads.
        cache_namespace = "v1.4fb03ed826d2bf29ef164507203ad1b3ebc399ec2233fdb00ab58c5116a4291b"
        session_id = "v1.ea6fcbd389807862ee05973062912313423c8ddad4126b56e2a7ae8d9ad846b1"
        client_headers = [PUBLIC_HEADERS[0], *SPOOFED_HEADERS, PUBLIC_HEADERS[1]]
        result = bind_request(self.config, self.context, iter(client_headers))

        self.assertEqual(
            result.headers,
            (*PUBLIC_HEADERS, ("X-Tenant-ID", cache_namespace), ("X-Dynamo-Session-ID", session_id)),
        )
        self.assertEqual(result.binding, self.config.binding)
        self.assertEqual(result.request_id, "request-1")
        self.assertEqual(result.cache_namespace, cache_namespace)
        self.assertEqual(result.session_id, session_id)
        self.assertEqual(client_headers[1:-1], list(SPOOFED_HEADERS))

    def test_ids_stay_stable_across_replicas_requests_and_binding_revisions(self):
        first = bind_request(self.config, self.context, ())
        replica = dynamo_config()
        replica = replace(replica, binding=replace(replica.binding, binding_id="ds-next", version="r2"))
        second = bind_request(replica, replace(self.context, request_id="request-2"), ())

        self.assertNotEqual(first.request_id, second.request_id)
        self.assertNotEqual(first.binding, second.binding)
        self.assertEqual(first.headers, second.headers)

    def test_tenant_namespace_and_key_each_isolate_cache_and_session(self):
        base = bind_request(self.config, self.context, ())
        cases = (
            (self.config, replace(self.context, tenant_id="tenant-02")),
            (replace(self.config, binding=replace(self.config.binding, namespace="other")), self.context),
            (replace(self.config, hmac_key=b"k" * 32), self.context),
        )
        for config, context in cases:
            with self.subTest(config=config, context=context):
                result = bind_request(config, context, ())
                self.assertNotEqual(result.cache_namespace, base.cache_namespace)
                self.assertNotEqual(result.session_id, base.session_id)

    def test_session_changes_without_changing_cache_namespace(self):
        base = bind_request(self.config, self.context, ())
        context = replace(self.context, logical_session_key="another-session")
        result = bind_request(self.config, context, ())
        self.assertEqual(result.cache_namespace, base.cache_namespace)
        self.assertNotEqual(result.session_id, base.session_id)

    def test_framing_separates_inputs_that_share_a_delimited_spelling(self):
        def bind(tenant, namespace):
            config = replace(self.config, binding=replace(self.config.binding, namespace=namespace))
            return bind_request(config, replace(self.context, tenant_id=tenant), ())

        first = bind("tenant", "A:B")
        second = bind("tenant:A", "B")
        self.assertNotEqual(first.cache_namespace, second.cache_namespace)
        self.assertNotEqual(first.session_id, second.session_id)

    def test_missing_trusted_session_does_not_use_request_id_or_client_header(self):
        base = bind_request(self.config, self.context, ())
        context = replace(self.context, logical_session_key=None)
        result = bind_request(self.config, context, (*PUBLIC_HEADERS, *SPOOFED_HEADERS))

        self.assertIsNone(result.session_id)
        self.assertEqual(result.cache_namespace, base.cache_namespace)
        self.assertEqual(result.headers, (*PUBLIC_HEADERS, ("X-Tenant-ID", base.cache_namespace)))

    def test_legacy_emits_no_internal_headers_or_dynamo_metadata(self):
        binding = replace(self.config.binding, backend="legacy", binding_id="ds-legacy")
        for config in (BindingConfig(binding), replace(self.config, binding=binding)):
            with self.subTest(config=config):
                result = bind_request(config, self.context, (*SPOOFED_HEADERS, *PUBLIC_HEADERS))
                self.assertEqual(result.headers, PUBLIC_HEADERS)
                self.assertEqual(result.binding, binding)
                self.assertEqual(result.request_id, self.context.request_id)
                self.assertIsNone(result.cache_namespace)
                self.assertIsNone(result.session_id)

    def test_disallowed_dynamo_fails_without_a_legacy_result(self):
        cases = (
            (BindingConfig(self.config.binding), "gate"),
            (replace(self.config, dynamo_enabled=False), "gate"),
            (replace(self.config, dynamo_capable=False), "capability"),
            (replace(self.config, hmac_key=None), "HMAC key"),
        )
        for config, reason in cases:
            with self.subTest(reason=reason), self.assertRaisesRegex(BindingNotAllowed, reason):
                bind_request(config, self.context, PUBLIC_HEADERS)

    def test_config_is_frozen_and_rejects_non_boolean_gate_and_weak_key(self):
        with self.assertRaises(FrozenInstanceError):
            self.config.dynamo_enabled = False
        with self.assertRaises(FrozenInstanceError):
            self.config.binding.backend = "legacy"
        with self.assertRaises(TypeError):
            replace(self.config, dynamo_enabled="true")
        with self.assertRaises(ValueError):
            replace(self.config, hmac_key=b"short")
        self.assertNotIn(KEY.decode(), repr(self.config))

    def test_rejects_client_mapping_and_blank_trusted_identity(self):
        with self.assertRaises(TypeError):
            bind_request(self.config, {"tenant_id": "client"}, ())
        for kwargs in ({"tenant_id": " "}, {"request_id": ""}, {"logical_session_key": ""}):
            with self.subTest(kwargs=kwargs), self.assertRaises(ValueError):
                replace(self.context, **kwargs)

    def test_rejects_invalid_names_and_header_injection_in_retained_values(self):
        cases = (("X-Tenant-ID ", "spoof"), ("Accept", "ok\r\nX-Tenant-ID: spoof"))
        for pair in cases:
            with self.subTest(pair=pair), self.assertRaises(ValueError):
                strip_spoofed_headers((pair,))


if __name__ == "__main__":
    unittest.main()
