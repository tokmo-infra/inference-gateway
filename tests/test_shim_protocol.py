import copy
import unittest

from shim.shim_protocol import ProtocolError, adapt_ds_sampling, adapt_responses


CHAT = "/v1/chat/completions"
RESPONSES = "/v1/responses"
MESSAGES = "/v1/messages"
DS = "deepseek-v4.1-flash-1017"


class ResponsesTests(unittest.TestCase):
    def assert_adapts(self, raw, expected):
        before = copy.deepcopy(raw)
        normalized = adapt_responses(raw)
        self.assertEqual(normalized, expected)
        self.assertEqual(adapt_responses(normalized), normalized)
        self.assertEqual(raw, before)

    def test_tools_and_named_choice_keep_flat_and_nested_fields(self):
        schema = {"type": "object", "properties": {"function": {"type": "boolean"}}}
        flat = {"type": "function", "name": "flat", "strict": None}
        custom = {"type": "custom", "name": "text", "format": {"type": "text"}}
        nested = {"name": "paint", "parameters": schema, "strict": False,
                  "description": "A tool", "type": "function"}
        self.assert_adapts(
            {"tools": [flat, {"type": "function", "name": "paint", "strict": False,
                              "function": nested}, custom],
             "tool_choice": {"type": "function", "function": {"name": "paint"}}},
            {"tools": [flat, nested, custom],
             "tool_choice": {"type": "function", "name": "paint"}},
        )

    def test_conflicts_and_malformed_wrappers_report_exact_paths(self):
        for raw, param in (
            ({"tools": [None, {"type": "function", "name": "first",
                                "function": {"name": "second"}}]}, "tools[1].name"),
            ({"tools": [{"type": "function", "strict": False,
                         "function": {"strict": 0}}]}, "tools[0].strict"),
            ({"tools": [{"type": "function", "parameters": {"enum": [True]},
                         "function": {"parameters": {"enum": [1]}}}]}, "tools[0].parameters"),
            ({"tools": [{"type": "function", "strict": None,
                         "function": {"strict": False}}]}, "tools[0].strict"),
            ({"tool_choice": {"type": "function", "function": None}}, "tool_choice.function"),
            ({"tool_choice": {"type": "function", "function": {"function": {}}}},
             "tool_choice.function"),
            ({"tool_choice": {"type": "function", "name": "a", "function": {"name": "b"}}},
             "tool_choice.name"),
        ):
            with self.subTest(param=param, raw=raw):
                before = copy.deepcopy(raw)
                with self.assertRaises(ProtocolError) as err:
                    adapt_responses(raw)
                self.assertEqual(err.exception.param, param)
                self.assertEqual(err.exception.status, 400)
                self.assertEqual(err.exception.error["error"]["param"], param)
                self.assertEqual(raw, before)

    def test_only_qualified_assistant_history_gets_a_discriminator(self):
        parts = [{"type": "output_text", "text": "answer", "annotations": [{"type": "citation"}]},
                 {"type": "refusal", "refusal": "no"}]
        assistant = {"role": "assistant", "content": parts, "status": "completed", "id": "msg_1"}
        retained = [
            {**assistant, "type": "message"},
            {**assistant, "type": None},
            {**assistant, "role": "user"},
            {**assistant, "content": []},
            {**assistant, "content": "text"},
            {**assistant, "content": parts + [{"type": "input_text", "text": "keep"}]},
            {**assistant, "content": [None]},
            {"type": "reasoning", "id": "rs_1", "summary": []},
            {"type": "function_call", "call_id": "call_1", "arguments": '{ "n": 1 }'},
            {"type": "function_call_output", "call_id": "call_1",
             "output": [{"type": "input_text", "text": "result"}]},
        ]
        self.assert_adapts(
            {"input": [assistant, *retained], "previous_response_id": "resp_1", "store": True},
            {"input": [{**assistant, "type": "message"}, *retained],
             "previous_response_id": "resp_1", "store": True},
        )

    def test_other_wire_shapes_stay_for_upstream_validation(self):
        for value in (None, "input text", 3, {}):
            raw = {"input": value, "tools": value, "tool_choice": value}
            self.assert_adapts(raw, raw)
        raw = {"tools": [{"type": "custom", "function": None}], "tool_choice": "required"}
        self.assert_adapts(raw, raw)


class DeepSeekSamplingTests(unittest.TestCase):
    def assert_controls(self, endpoint, raw, expected):
        raw = {"model": DS, **raw}
        before = copy.deepcopy(raw)
        actual = adapt_ds_sampling(raw, endpoint)
        self.assertEqual(actual, {"model": DS, **expected})
        self.assertEqual(adapt_ds_sampling(actual, endpoint), actual)
        self.assertEqual(raw, before)

    def test_chat_explicit_toggle_wins_and_only_defaults_omitted_top_p(self):
        self.assert_controls(CHAT, {}, {"temperature": 1.0, "top_p": 0.95})
        for fields, expected in (
            ({"thinking": {"type": "enabled"}, "reasoning_effort": "none", "temperature": 0},
             {"chat_template_kwargs": {"thinking": True, "enable_thinking": True}, "temperature": 1.0, "top_p": 0.95}),
            ({"thinking": {"type": "disabled"}, "reasoning_effort": "high", "temperature": None,
              "top_p": None},
             {"chat_template_kwargs": {"thinking": False, "enable_thinking": False}, "temperature": None, "top_p": None}),
            ({"thinking": {"type": "disabled"}, "temperature": 0,
              "chat_template_kwargs": {"thinking": True, "other": "keep"}},
             {"chat_template_kwargs": {"thinking": False, "enable_thinking": False, "other": "keep"},
              "temperature": 0, "top_p": 0.95}),
            ({"reasoning_effort": "minimal", "temperature": 0, "top_p": 0.7},
             {"reasoning_effort": "minimal", "temperature": 1.0, "top_p": 0.7}),
            ({"reasoning_effort": None, "temperature": 0},
             {"chat_template_kwargs": {"enable_thinking": False}, "temperature": 0, "top_p": 0.95}),
            ({"reasoning_effort": "NONE", "temperature": 0},
             {"chat_template_kwargs": {"enable_thinking": False}, "temperature": 0, "top_p": 0.95}),
            ({"chat_template_kwargs": {"thinking": False, "enable_thinking": True}},
             {"chat_template_kwargs": {"thinking": False, "enable_thinking": True},
              "temperature": 1.0, "top_p": 0.95}),
            ({"chat_template_kwargs": {"thinking": False, "enable_thinking": True}, "temperature": 0},
             {"chat_template_kwargs": {"thinking": False, "enable_thinking": True},
              "temperature": 0, "top_p": 0.95}),
        ):
            with self.subTest(raw=fields):
                self.assert_controls(CHAT, fields, expected)

    def test_chat_null_kwargs_use_the_legacy_passthrough_precedence(self):
        raw = {"reasoning_effort": "none", "chat_template_kwargs": None, "temperature": 0}
        self.assert_controls(CHAT, raw, raw)
        raw = {**raw, "thinking": {"type": "enabled"}}
        self.assert_controls(CHAT, raw, {"chat_template_kwargs": {"thinking": True, "enable_thinking": True},
                                       "temperature": 1.0, "top_p": .95})
        raw = {"reasoning_effort": None, "chat_template_kwargs": None, "temperature": 0}
        self.assert_controls(CHAT, raw, {**raw, "temperature": 1.0})

    def test_chat_explicit_mode_removes_conflicting_template_effort(self):
        self.assert_controls(CHAT, {"thinking": {"type": "enabled"}, "reasoning_effort": "none",
                                   "chat_template_kwargs": {"reasoning_effort": "none", "thinking": False}},
                             {"chat_template_kwargs": {"thinking": True, "enable_thinking": True},
                              "temperature": 1.0, "top_p": .95})

    def test_responses_template_effort_and_flags(self):
        for controls, temperature in (
            ({}, 1.0),
            ({"reasoning": None}, 1.0),
            ({"reasoning": {"effort": None}, "chat_template_kwargs": {"thinking": False}}, 0),
            ({"reasoning": {"effort": "none"}, "chat_template_kwargs": {"thinking": True}}, 0),
            ({"reasoning": {"effort": "high"}, "chat_template_kwargs": {"thinking": False}}, 1.0),
            ({"reasoning": {"effort": "high"},
              "chat_template_kwargs": {"enable_thinking": False, "reasoning_effort": "none"}}, 0),
            ({"reasoning": {"effort": "high"},
              "chat_template_kwargs": {"reasoning_effort": "none"}}, 1.0),
            ({"chat_template_kwargs": {"thinking": False, "enable_thinking": True}}, 1.0),
            ({"chat_template_kwargs": {"thinking": None, "enable_thinking": False}}, 0),
        ):
            with self.subTest(controls=controls):
                self.assert_controls(RESPONSES, {**controls, "temperature": 0},
                                     {**controls, "temperature": temperature})

    def test_messages_none_spelling_preserves_output_config_and_explicit_mode(self):
        fmt = {"type": "json_schema", "schema": {"type": "object"}}
        for extra, expected_controls in (
            ({}, {"thinking": {"type": "disabled"}, "temperature": 0}),
            ({"thinking": None}, {"thinking": {"type": "disabled"}, "temperature": 0}),
            ({"thinking": {"type": "adaptive"}},
             {"thinking": {"type": "adaptive"}, "temperature": 1.0}),
            ({"thinking": {"type": "disabled"}},
             {"thinking": {"type": "disabled"}, "temperature": 0}),
            ({"thinking": {"type": "enabled", "budget_tokens": 1024}, "max_tokens": 2048},
             {"thinking": {"type": "enabled", "budget_tokens": 1024}, "max_tokens": 2048,
              "temperature": 1.0}),
        ):
            with self.subTest(extra=extra):
                self.assert_controls(MESSAGES, {**extra, "temperature": 0, "top_p": None,
                                               "output_config": {"effort": "none", "format": fmt}},
                                     {**expected_controls, "top_p": None,
                                      "output_config": {"format": fmt}})
        raw = {"thinking": {"type": "disabled"}, "output_config": {"effort": "high"}}
        self.assert_controls(MESSAGES, raw, raw)

    def test_null_and_omitted_sampling_are_distinct_when_thinking_is_off(self):
        for endpoint, control in (
            (CHAT, {"chat_template_kwargs": {"thinking": False}}),
            (RESPONSES, {"reasoning": {"effort": "none"}}),
            (MESSAGES, {"thinking": {"type": "disabled"}}),
        ):
            with self.subTest(endpoint=endpoint):
                self.assert_controls(endpoint, {**control, "temperature": None, "top_p": None},
                                     {**control, "temperature": None, "top_p": None})
                expected = {**control, "temperature": 1.0, "top_p": 0.95} if endpoint == CHAT else control
                self.assert_controls(endpoint, control, expected)
                self.assert_controls(endpoint, {"temperature": None, "top_p": None},
                                     {"temperature": 1.0, "top_p": None})

    def test_invalid_temperature_or_thinking_is_not_repaired(self):
        for endpoint in (CHAT, RESPONSES, MESSAGES):
            for value in (False, True, "0.5", [], {}, -0.1, 2.1, float("inf"), 10**400):
                with self.subTest(endpoint=endpoint, value=value):
                    self.assert_controls(endpoint, {"temperature": value}, {"temperature": value})
        for endpoint, fields in (
            (CHAT, {"thinking": {"type": "invalid"}, "reasoning_effort": "none"}),
            (CHAT, {"thinking": {"type": "disabled"}, "reasoning_effort": False}),
            (CHAT, {"chat_template_kwargs": {"thinking": 0}, "reasoning_effort": "none"}),
            (RESPONSES, {"reasoning": {"effort": "invalid"}}),
            (RESPONSES, {"reasoning": []}),
            (MESSAGES, {"thinking": {}, "output_config": {"effort": "none"}}),
            (MESSAGES, {"thinking": {"type": "enabled"}, "output_config": {"effort": "none"}}),
            (MESSAGES, {"output_config": {"effort": 0}}),
        ):
            with self.subTest(endpoint=endpoint, fields=fields):
                raw = {**fields, "temperature": 0}
                self.assert_controls(endpoint, raw, raw)

    def test_temperature_ranges_and_other_controls(self):
        for endpoint, limit in ((CHAT, 2), (RESPONSES, 2), (MESSAGES, 1)):
            with self.subTest(endpoint=endpoint):
                raw = {"temperature": limit, "top_p": 0, "seed": 3, "tool_choice": "none"}
                self.assert_controls(endpoint, raw, {**raw, "temperature": 1.0})
                raw = {**raw, "temperature": limit + 0.01}
                self.assert_controls(endpoint, raw, raw)

    def test_only_verified_routes_and_model_names_are_adapted(self):
        for model in (DS, "DEEPSEEK-4.1-FLASH", "deepseek-v4.1-flash"):
            self.assert_controls(RESPONSES, {"model": model}, {"model": model, "temperature": 1.0})
        for endpoint, model in ((MESSAGES + "/count_tokens", DS), ("/v1/completions", DS),
                                (RESPONSES, None), (CHAT, "deepseek-v4-flash"), (CHAT, False)):
            raw = {"model": model, "temperature": 0}
            self.assertEqual(adapt_ds_sampling(raw, endpoint), raw)
        self.assertEqual(adapt_ds_sampling({"temperature": 0}, CHAT), {"temperature": 0})

    def test_non_object_body_has_no_guessed_field_path(self):
        for adapter in (adapt_responses, lambda raw: adapt_ds_sampling(raw, CHAT)):
            with self.assertRaises(ProtocolError) as err:
                adapter([])
            self.assertIsNone(err.exception.param)


if __name__ == "__main__":
    unittest.main()
