"""Public HTTP -> actual Shim -> actual Dynamo HTTP -> scripted engine.

No inference/GPU assertions: model behavior is a separate acceptance gate.
"""
import asyncio
import json
import time

import pytest
from aiohttp.test_utils import TestClient, TestServer

from shim import shim as server

DS = "deepseek-v4.1-flash-1017"
PATHS = ("chat/completions", "responses", "messages")


def payload(path, stream=False):
    body = {"model": "deepseek-4.1-flash", "stream": stream, "temperature": 0.5}
    if path == "responses":
        body.update(input="ping", store=False, max_output_tokens=16)
    else:
        body.update(messages=[{"role": "user", "content": "ping"}], max_tokens=16)
    return body


def configure(tmp_path, monkeypatch, backend, **overrides):
    rules = tmp_path / "rules.json"
    rules.write_text(json.dumps({"model_alias": {"deepseek-4.1-flash": DS},
        "model_routes": {DS: backend["url"]}, "backend_bindings": {DS: {
            "target": "dynamo-contract", "namespace": "ds41-test", "profile": "compat-v1",
            "version": "1", "endpoints": list(PATHS), "measured_usage": True,
            "responses_history": "shim", **overrides}}}))
    key = tmp_path / "scope.key"
    key.write_bytes(b"synthetic-local-test-key-32-bytes!")
    monkeypatch.setenv("SHIM_BINDING_TENANT", "isolated-test-tenant")
    monkeypatch.setenv("SHIM_BINDING_KEY_FILE", str(key))
    monkeypatch.setattr(server, "RULES_PATH", str(rules))
    monkeypatch.setattr(server, "_rc", {"mtime": 0.0, "rules": {}})


def events(raw):
    return [json.loads(line[5:]) for line in raw.splitlines()
            if line.startswith("data:") and line[5:].strip() != "[DONE]"]


@pytest.mark.parametrize("path", PATHS)
@pytest.mark.parametrize("stream", (False, True))
def test_public_usage_and_backend_binding(dynamo_http, tmp_path, monkeypatch, path, stream):
    configure(tmp_path, monkeypatch, dynamo_http)
    (dynamo_http["root"] / "case.json").write_text("{}")

    async def run():
        async with TestClient(TestServer(server.create_app(), handler_cancellation=True)) as client:
            reply = await client.post("/v1/" + path, json=payload(path, stream), headers={
                "X-Tenant-ID": "spoofed", "X-Dynamo-Session-ID": "spoofed"})
            raw = await reply.text()
            assert reply.status == 200, raw
            if stream:
                values = events(raw)
                if path == "chat/completions":
                    assert raw.rstrip().endswith("data: [DONE]")
                    assert values[-1]["choices"][0]["finish_reason"] == "stop"
                    usage = values[-1]["usage"]
                elif path == "responses":
                    usage = values[-1]["response"]["usage"]
                else:
                    usage = values[0]["message"]["usage"]
                    assert usage is not None
            else:
                usage = json.loads(raw)["usage"]
            if path == "chat/completions":
                assert usage["prompt_cache_hit_tokens"] == 3
                assert usage["prompt_cache_miss_tokens"] == 7
            elif path == "messages":
                assert usage["input_tokens"] == 7
                assert usage["cache_read_input_tokens"] == 3
                assert usage["cache_creation_input_tokens"] == 0
            else:
                assert usage["input_tokens_details"]["cached_tokens"] == 3
                assert "reasoning_tokens" not in usage.get("output_tokens_details", {})
            seen = json.loads((dynamo_http["root"] / "requests.jsonl").read_text().splitlines()[-1])
            assert seen["temperature"] == 1.0
            assert seen["nvext"]["require_measured_usage"] is True
            assert seen["nvext"]["cache_salt"].startswith("v1.")
            assert "spoofed" not in str(seen)

    asyncio.run(run())


@pytest.mark.parametrize("stream", (False, True))
@pytest.mark.parametrize("matched", ("|UNUSED|", None, 2))
def test_messages_reports_engine_matched_stop(dynamo_http, tmp_path, monkeypatch, stream, matched):
    configure(tmp_path, monkeypatch, dynamo_http)
    (dynamo_http["root"] / "case.json").write_text(json.dumps({"stop_reason": matched}))
    body = payload("messages", stream)
    body["stop_sequences"] = ["|HALT|", "|UNUSED|"]

    async def run():
        async with TestClient(TestServer(server.create_app(), handler_cancellation=True)) as client:
            reply = await client.post("/v1/messages", json=body)
            raw = await reply.text()
            assert reply.status == 200, raw
            assert all("nvext" not in event for event in (events(raw) if stream else [json.loads(raw)]))
            value = next(e["delta"] for e in events(raw) if e["type"] == "message_delta") if stream else json.loads(raw)
            assert value["stop_reason"] == ("stop_sequence" if isinstance(matched, str) else "end_turn")
            assert value["stop_sequence"] == (matched if isinstance(matched, str) else None)
            seen = json.loads((dynamo_http["root"] / "requests.jsonl").read_text().splitlines()[-1])
            assert "stop_reason" in seen["nvext"]["extra_fields"]
            assert seen["stop"] == body["stop_sequences"]

    asyncio.run(run())


@pytest.mark.parametrize("path", PATHS)
@pytest.mark.parametrize("stream", (False, True))
@pytest.mark.parametrize("case", ({"cached": None}, {"cached": 11}, {"scenario": "eof"}))
def test_missing_invalid_usage_and_eof_fail_then_recover(dynamo_http, tmp_path, monkeypatch, path, stream, case):
    configure(tmp_path, monkeypatch, dynamo_http)
    casefile = dynamo_http["root"] / "case.json"
    casefile.write_text(json.dumps(case))

    async def run():
        async with TestClient(TestServer(server.create_app(), handler_cancellation=True)) as client:
            reply = await client.post("/v1/" + path, json=payload(path, stream))
            raw = await reply.text()
            assert reply.status >= 500 or '"error"' in raw or "response.failed" in raw, raw
            assert '"finish_reason":"stop"' not in raw
            assert "response.completed" not in raw and "message_stop" not in raw
            casefile.write_text("{}")
            recovered = await client.post("/v1/" + path, json=payload(path))
            assert recovered.status == 200, await recovered.text()
            await recovered.read()
    asyncio.run(run())


@pytest.mark.parametrize("path", PATHS)
@pytest.mark.parametrize("stream", (False, True))
def test_length_is_not_reported_as_normal_stop(dynamo_http, tmp_path, monkeypatch, path, stream):
    configure(tmp_path, monkeypatch, dynamo_http)
    (dynamo_http["root"] / "case.json").write_text('{"scenario":"length"}')

    async def run():
        async with TestClient(TestServer(server.create_app(), handler_cancellation=True)) as client:
            reply = await client.post("/v1/" + path, json=payload(path, stream))
            raw = await reply.text()
            assert reply.status == 200, raw
            expected = {"chat/completions": "length", "responses": "incomplete", "messages": "max_tokens"}[path]
            assert expected in raw, raw
    asyncio.run(run())


@pytest.mark.parametrize("path", PATHS)
@pytest.mark.parametrize("stream", (False, True))
def test_tools_schema_and_call_id_survive_http_roundtrip(dynamo_http, tmp_path, monkeypatch, path, stream):
    configure(tmp_path, monkeypatch, dynamo_http)
    (dynamo_http["root"] / "case.json").write_text('{"scenario":"tools"}')
    body = payload(path, stream)
    schema = {"type": "object", "properties": {"value": {"type": "integer"}}, "required": ["value"]}
    if path == "messages":
        body.update(tools=[{"name": "lookup", "input_schema": schema}], tool_choice={"type": "any"})
    else:
        # Public wrapped Responses definitions must be flattened by the Shim.
        body.update(tools=[{"type": "function", "function": {"name": "lookup", "parameters": schema}}],
                    tool_choice="required", parallel_tool_calls=False)

    async def run():
        async with TestClient(TestServer(server.create_app(), handler_cancellation=True)) as client:
            reply = await client.post("/v1/" + path, json=body)
            raw = await reply.text()
            assert reply.status == 200, raw
            assert "lookup" in raw, raw
            if path != "messages":
                assert "call_lookup" in raw, raw
            assert '"error"' not in raw or path == "responses", raw
            value = json.loads(raw) if not stream else None
            if value is not None:
                if path == "chat/completions":
                    item = value["choices"][0]["message"]["tool_calls"][0]
                    assert json.loads(item["function"]["arguments"]) == {"value": 42}
                elif path == "responses":
                    item = next(x for x in value["output"] if x["type"] == "function_call")
                    assert json.loads(item["arguments"]) == {"value": 42}
                else:
                    item = next(x for x in value["content"] if x["type"] == "tool_use")
                    assert item["input"] == {"value": 42}
            seen = json.loads((dynamo_http["root"] / "requests.jsonl").read_text().splitlines()[-1])
            assert seen["tools"][0]["function"]["parameters"] == schema
            if path == "messages":
                if stream:
                    frames = events(raw)
                    item = next(e["content_block"] for e in frames if e.get("type") == "content_block_start")
                    item["input"] = json.loads("".join(e["delta"]["partial_json"] for e in frames
                        if e.get("type") == "content_block_delta"))
                tool_id = item["id"]
                assert tool_id.startswith("toolu_")
                (dynamo_http["root"] / "case.json").write_text('{"answer":"RESULT-672"}')
                followup = payload(path)
                followup["tools"] = body["tools"]
                followup["messages"] += [{"role": "assistant", "content": [item]},
                    {"role": "user", "content": [{"type": "tool_result", "tool_use_id": tool_id,
                                                   "content": "RESULT-672"}]}]
                result = await client.post("/v1/messages", json=followup)
                assert result.status == 200, await result.text()
                await result.read()
                wire = json.loads((dynamo_http["root"] / "requests.jsonl").read_text().splitlines()[-1])
                messages = json.dumps(wire["messages"])
                assert messages.count(tool_id) == 2 and "RESULT-672" in messages
    asyncio.run(run())


@pytest.mark.parametrize("path", PATHS)
def test_thinking_off_and_stop_are_effective_controls(dynamo_http, tmp_path, monkeypatch, path):
    configure(tmp_path, monkeypatch, dynamo_http)
    (dynamo_http["root"] / "case.json").write_text("{}")
    body = payload(path)
    if path == "responses":
        body.update(reasoning={"effort": "none"}, stop=["END"])
    elif path == "messages":
        body.update(thinking={"type": "disabled"}, stop_sequences=["END"])
    else:
        body.update(thinking={"type": "disabled"}, stop=["END"])

    async def run():
        async with TestClient(TestServer(server.create_app(), handler_cancellation=True)) as client:
            reply = await client.post("/v1/" + path, json=body)
            raw = await reply.text()
            assert reply.status == 200, raw
            if path == "chat/completions":
                message = json.loads(raw)["choices"][0]["message"]
                assert "reasoning" not in message and "reasoning_content" not in message
            seen = json.loads((dynamo_http["root"] / "requests.jsonl").read_text().splitlines()[-1])
            assert seen["temperature"] == .5
            assert seen["stop"] == ["END"]
    asyncio.run(run())


@pytest.mark.parametrize("stream", (False, True))
@pytest.mark.parametrize("enabled", (False, True))
def test_ds_explicit_mode_wins_over_conflicting_effort(dynamo_http, tmp_path, monkeypatch, stream, enabled):
    configure(tmp_path, monkeypatch, dynamo_http)
    (dynamo_http["root"] / "case.json").write_text("{}")

    async def run():
        async with TestClient(TestServer(server.create_app())) as client:
            body = payload("chat/completions", stream)
            body.update(thinking={"type": "enabled" if enabled else "disabled"},
                        reasoning_effort="none" if enabled else "high",
                        chat_template_kwargs={"thinking": not enabled, "reasoning_effort": "none"})
            reply = await client.post("/v1/chat/completions", json=body)
            assert reply.status == 200, await reply.text()
            await reply.read()
            seen = json.loads((dynamo_http["root"] / "requests.jsonl").read_text().splitlines()[-1])
            args = seen["chat_template_args"]
            assert args["thinking"] is enabled and args["enable_thinking"] is enabled
            assert args.get("reasoning_effort") != "none"
            assert seen["temperature"] == (1 if enabled else .5)

    asyncio.run(run())


@pytest.mark.parametrize("stream", (False, True))
def test_local_history_continuation_branch_and_store_false(dynamo_http, tmp_path, monkeypatch, stream):
    configure(tmp_path, monkeypatch, dynamo_http, history_store="local")
    (dynamo_http["root"] / "case.json").write_text("{}")

    async def run():
        async with TestClient(TestServer(server.create_app(), handler_cancellation=True)) as client:
            first = payload("responses")
            first.pop("store")
            first["input"] = "remember CEDAR"
            r = await client.post("/v1/responses", json=first)
            parent = await r.json()
            assert r.status == 200, parent
            second = payload("responses", stream)
            second.update(previous_response_id=parent["id"], input="repeat it", store=False)
            r = await client.post("/v1/responses", json=second)
            raw = await r.text()
            assert r.status == 200, raw
            child = events(raw)[-1]["response"] if stream else json.loads(raw)
            assert child["previous_response_id"] == parent["id"]
            seen = json.loads((dynamo_http["root"] / "requests.jsonl").read_text().splitlines()[-1])
            wire = json.dumps(seen["messages"])
            assert "CEDAR" in wire and "repeat it" in wire and "OK" in wire
            missing = await client.post("/v1/responses", json={**second, "previous_response_id": child["id"]})
            assert missing.status == 404, await missing.text()
            branch = await client.post("/v1/responses", json={**second, "input": "branch", "stream": False})
            assert branch.status == 200, await branch.text()
    asyncio.run(run())


@pytest.mark.parametrize("path", PATHS)
@pytest.mark.parametrize("deadline", (False, True))
def test_streaming_progress_and_cancellation_reach_dynamo(dynamo_http, tmp_path, monkeypatch, path, deadline):
    configure(tmp_path, monkeypatch, dynamo_http, timeout_seconds=.4 if deadline else 10)
    root = dynamo_http["root"]
    (root / "case.json").write_text('{"scenario":"stall"}')
    cancel = root / "cancelled.jsonl"
    before = len(cancel.read_text().splitlines()) if cancel.exists() else 0

    async def run():
        async with TestClient(TestServer(server.create_app(), handler_cancellation=True)) as client:
            reply = await client.post("/v1/" + path, json=payload(path, True))
            assert reply.status == 200
            data = b""
            async def first_content():
                nonlocal data
                while b"OK" not in data:
                    data += await reply.content.readany()
            await asyncio.wait_for(first_content(), 2)
            assert b"message_stop" not in data and b"response.completed" not in data
            if deadline:
                data += await reply.read()
                assert b'"error"' in data
            else:
                reply.close()
            end = time.monotonic() + 3
            while time.monotonic() < end:
                if cancel.exists() and len(cancel.read_text().splitlines()) > before:
                    break
                await asyncio.sleep(.02)
            else:
                pytest.fail("Shim did not cancel the Dynamo request context")
    asyncio.run(run())


@pytest.mark.parametrize("path", PATHS)
@pytest.mark.parametrize("stream", (False, True))
@pytest.mark.parametrize("cached", (0, 10))
def test_known_zero_full_cache_and_late_usage(dynamo_http, tmp_path, monkeypatch, path, stream, cached):
    configure(tmp_path, monkeypatch, dynamo_http)
    (dynamo_http["root"] / "case.json").write_text(json.dumps({"cached": cached, "late_usage": True}))

    async def run():
        async with TestClient(TestServer(server.create_app())) as client:
            reply = await client.post("/v1/" + path, json=payload(path, stream))
            raw = await reply.text()
            assert reply.status == 200, raw
            values = events(raw) if stream else [json.loads(raw)]
            assert not any(v.get("error") or v.get("type") in ("error", "response.failed") for v in values), raw
            if not stream:
                usage = json.loads(raw)["usage"]
            elif path == "chat/completions":
                usage = events(raw)[-1]["usage"]
            elif path == "responses":
                usage = events(raw)[-1]["response"]["usage"]
            else:
                usage = events(raw)[0]["message"]["usage"]
            if path == "messages":
                assert usage["input_tokens"] == 10 - cached and usage["cache_read_input_tokens"] == cached
                if stream:
                    assert all("total_tokens" not in v.get("usage", {}) for v in values)
            else:
                key = "prompt_tokens_details" if path == "chat/completions" else "input_tokens_details"
                assert usage[key]["cached_tokens"] == cached
    asyncio.run(run())


@pytest.mark.parametrize("path", PATHS)
@pytest.mark.parametrize("variant", ("omitted", "off-zero", "high", "null"))
def test_effective_sampling_on_real_frontend(dynamo_http, tmp_path, monkeypatch, path, variant):
    configure(tmp_path, monkeypatch, dynamo_http)
    (dynamo_http["root"] / "case.json").write_text("{}")

    async def run():
        async with TestClient(TestServer(server.create_app())) as client:
            body = payload(path)
            if variant == "omitted":
                body.pop("temperature")
            elif variant == "off-zero":
                body["temperature"] = 0
                if path == "responses":
                    body["reasoning"] = {"effort": "none"}
                else:
                    body["thinking"] = {"type": "disabled"}
            elif variant == "high":
                if path == "chat/completions":
                    body["reasoning_effort"] = "high"
                else:
                    body["reasoning" if path == "responses" else "output_config"] = {"effort": "high"}
            else:
                body["temperature"] = None
            reply = await client.post("/v1/" + path, json=body)
            assert reply.status == 200, await reply.text()
            await reply.read()
            seen = json.loads((dynamo_http["root"] / "requests.jsonl").read_text().splitlines()[-1])
            assert seen["temperature"] == (0 if variant == "off-zero" else 1)
    asyncio.run(run())


@pytest.mark.parametrize("path", PATHS)
@pytest.mark.parametrize("stream", (False, True))
def test_reasoning_and_answer_remain_separate(dynamo_http, tmp_path, monkeypatch, path, stream):
    configure(tmp_path, monkeypatch, dynamo_http)
    (dynamo_http["root"] / "case.json").write_text('{"reasoning":true}')

    async def run():
        async with TestClient(TestServer(server.create_app())) as client:
            reply = await client.post("/v1/" + path, json=payload(path, stream))
            raw = await reply.text()
            assert reply.status == 200 and "synthetic reasoning" in raw and "OK" in raw, raw
            if stream:
                if path == "chat/completions":
                    delta = next(e["choices"][0]["delta"] for e in events(raw)
                                 if e.get("choices") and e["choices"][0]["delta"].get("reasoning_content"))
                    assert delta["reasoning_content"] == delta["reasoning"] == "synthetic reasoning"
                return
            value = json.loads(raw)
            if path == "chat/completions":
                message = value["choices"][0]["message"]
                assert message["content"] == "OK"
                assert message["reasoning_content"] == message["reasoning"] == "synthetic reasoning"
            elif path == "responses":
                assert any(x["type"] == "reasoning" for x in value["output"])
            else:
                assert [x["type"] for x in value["content"]] == ["thinking", "text"]
    asyncio.run(run())


@pytest.mark.parametrize("path", PATHS)
@pytest.mark.parametrize("choice", ("auto", "none", "required", "named"))
def test_tool_selection_reaches_native_frontend(dynamo_http, tmp_path, monkeypatch, path, choice):
    configure(tmp_path, monkeypatch, dynamo_http)
    (dynamo_http["root"] / "case.json").write_text("{}")

    async def run():
        async with TestClient(TestServer(server.create_app())) as client:
            body = payload(path)
            schema = {"type": "object", "properties": {"value": {"type": "integer"}}}
            if path == "messages":
                body["tools"] = [{"name": "lookup", "input_schema": schema}]
                body["tool_choice"] = ({"type": "tool", "name": "lookup"} if choice == "named"
                                       else {"type": "any" if choice == "required" else choice})
            else:
                body["tools"] = [{"type": "function", "function": {"name": "lookup", "parameters": schema}}]
                body["tool_choice"] = {"type": "function", "function": {"name": "lookup"}} if choice == "named" else choice
            reply = await client.post("/v1/" + path, json=body)
            assert reply.status == 200, await reply.text()
            await reply.read()
            seen = json.loads((dynamo_http["root"] / "requests.jsonl").read_text().splitlines()[-1])
            assert seen["tool_choice"] == ({"type": "function", "function": {"name": "lookup"}} if choice == "named" else choice)
    asyncio.run(run())
