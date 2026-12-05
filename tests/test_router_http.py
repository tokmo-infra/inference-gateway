"""Actual Shim HTTP -> pinned Router -> loopback simulated P/D, no model inference."""
import asyncio
import json

import pytest
from aiohttp.test_utils import TestClient, TestServer

from shim import shim as server
from test_dynamo_http import PATHS, events

KIMI = "kimi-k3.1-pro"


def configure(tmp_path, monkeypatch, router, **overrides):
    rules = tmp_path / "rules.json"
    rules.write_text(json.dumps({"model_alias": {"kimi-k3.1-pro-highspeed": KIMI},
        "model_routes": {KIMI: router.url}, "backend_bindings": {KIMI: {
            "target": "router-contract", "namespace": "k31-test", "profile": "official-first-v1",
            "version": "1", "endpoints": [*PATHS, "messages/count_tokens"],
            "router_media_disabled": True, **overrides}}}))
    key = tmp_path / "scope.key"
    key.write_bytes(b"synthetic-router-test-key-32bytes!")
    monkeypatch.setenv("SHIM_BINDING_TENANT", "isolated-test-tenant")
    monkeypatch.setenv("SHIM_BINDING_KEY_FILE", str(key))
    monkeypatch.setattr(server, "RULES_PATH", str(rules))
    monkeypatch.setattr(server, "_rc", {"mtime": 0.0, "rules": {}})


def payload(path, stream=False):
    body = {"model": "KIMI-K3.1-PRO-HIGHSPEED", "stream": stream, "temperature": 1.0, "top_p": .95}
    if path == "responses":
        body.update(input="ping", max_output_tokens=16, store=False)
    else:
        body.update(messages=[{"role": "user", "content": "ping"}], max_tokens=16)
    return body


@pytest.mark.parametrize('api,key', [('chat/completions', 'stop'), ('messages', 'stop_sequences')])
@pytest.mark.parametrize('stops,status', [
    (['one', 'two', 'three', 'four', 'five'], 200),
    (['中' * 10 + 'xy'], 200),  # 32 UTF-8 bytes, not 32 characters.
    (['x' * 33], 400), (['中' * 11], 400),
    (['one', 'two', 'three', 'four', 'five', 'six'], 400),
])
def test_kimi_stop_boundaries(router_http, tmp_path, monkeypatch, api, key, stops, status):
    configure(tmp_path, monkeypatch, router_http)

    async def run():
        async with TestClient(TestServer(server.create_app())) as client:
            body = payload(api)
            body[key] = stops
            before = len(router_http.calls)
            response = await client.post('/v1/' + api, json=body)
            raw = await response.text()
            assert response.status == status, raw
            if status == 400:
                assert len(router_http.calls) == before
            else:
                decode = [call for call in router_http.calls[before:] if call[0] == 'D']
                assert len(decode) == 1
                assert decode[0][3][key] == stops
    asyncio.run(run())


@pytest.mark.parametrize("path", PATHS)
@pytest.mark.parametrize("stream", (False, True))
def test_kimi_three_protocols_official_parameters_and_usage(router_http, tmp_path, monkeypatch, path, stream):
    configure(tmp_path, monkeypatch, router_http)

    async def run():
        async with TestClient(TestServer(server.create_app(), handler_cancellation=True)) as client:
            body = payload(path, stream)
            if path != "messages":
                body.update(frequency_penalty=0, presence_penalty=0)
            if path == "chat/completions":
                body["n"] = 1
                if stream:
                    body["stream_options"] = {"include_usage": True}
            start = len(router_http.calls)
            reply = await client.post("/v1/" + path, json=body, headers={
                "Authorization": "Bearer client-secret", "X-Tenant-ID": "spoof",
                "X-Dynamo-Session-ID": "spoof"})
            raw = await reply.text()
            assert reply.status == 200 and "OK" in raw, raw
            calls = router_http.calls[start:]
            assert [c[0] for c in calls] == ["P", "D"]
            for call in calls:
                wire, headers = call[3:]
                assert wire["model"] == KIMI
                assert wire["temperature"] == 1 and wire["top_p"] == .95
                assert "client-secret" not in str(headers) and "spoof" not in str(headers)
                assert not any(k.lower().startswith("x-dynamo-") for k in headers)
                assert wire["cache_salt"].startswith("v1.")
                if path != "messages":
                    assert wire["frequency_penalty"] == wire["presence_penalty"] == 0
                if path == "chat/completions":
                    assert wire["n"] == 1
            if not stream:
                usage = json.loads(raw)["usage"]
            elif path == "chat/completions":
                usage = next(e["usage"] for e in reversed(events(raw)) if e.get("usage"))
            elif path == "responses":
                usage = events(raw)[-1]["response"]["usage"]
            else:
                usage = next(e["message"]["usage"] for e in events(raw) if e.get("message", {}).get("usage"))
            if path == "messages":
                assert usage["cache_read_input_tokens"] == 17
            else:
                key = "prompt_tokens_details" if path == "chat/completions" else "input_tokens_details"
                assert usage[key]["cached_tokens"] == 17
    asyncio.run(run())


@pytest.mark.parametrize("choice", ("auto", "none", "required", "named"))
@pytest.mark.parametrize("path", ("chat/completions", "responses"))
def test_tools_and_history_preserve_ids_schema_and_arguments(router_http, tmp_path, monkeypatch, path, choice):
    configure(tmp_path, monkeypatch, router_http)

    async def run():
        async with TestClient(TestServer(server.create_app())) as client:
            body = payload(path)
            for key in ("temperature", "top_p"):
                body.pop(key)
            schema = {"type": "object", "properties": {"temperature": {"const": .123},
                      "reasoning_effort": {"const": "high"}}, "required": ["temperature"]}
            body["tools"] = [{"type": "function", "function": {"name": "lookup", "parameters": schema}}]
            body["tool_choice"] = {"type": "function", "function": {"name": "lookup"}} if choice == "named" else choice
            if path == "responses":
                body["input"] = [{"role": "user", "content": "lookup"},
                    {"type": "function_call", "call_id": "call_中文", "name": "lookup", "arguments": '{"temperature":0.123}'},
                    {"type": "function_call_output", "call_id": "call_中文", "output": "RESULT-672"},
                    {"role": "system", "content": "Keep the unique result."}]
            else:
                body["messages"] = [{"role": "user", "content": "lookup"},
                    {"role": "assistant", "content": None, "tool_calls": [{"id": "call_中文", "type": "function",
                        "function": {"name": "lookup", "arguments": '{"temperature":0.123}'}}]},
                    {"role": "tool", "tool_call_id": "call_中文", "content": "RESULT-672"},
                    {"role": "system", "content": "Keep the unique result."}]
            before = len(router_http.calls)
            reply = await client.post("/v1/" + path, json=body)
            if choice == "named" or path == "responses" and choice != "auto":
                assert reply.status == 400, await reply.text()
                assert (await reply.json())["error"]["param"] == "tool_choice"
                assert len(router_http.calls) == before
                return
            assert reply.status == 200, await reply.text()
            await reply.read()
            wire = router_http.calls[-1][3]
            assert wire["tool_choice"] == choice
            tool = wire["tools"][0]
            assert (tool if path == "responses" else tool["function"])["parameters"] == schema
            history = wire["input" if path == "responses" else "messages"]
            assert json.dumps(history, ensure_ascii=False).count("call_中文") == 2
            assert "RESULT-672" in str(history) and "Keep the unique result." in str(history)
            assert "temperature" not in wire and "top_p" not in wire
    asyncio.run(run())


@pytest.mark.parametrize("path", PATHS)
@pytest.mark.parametrize("failure,status", (("media", 413), ("context", 400), ("tool", 400)))
def test_saved_production_errors_keep_semantics_and_recover(router_http, tmp_path, monkeypatch, path, failure, status):
    configure(tmp_path, monkeypatch, router_http)

    async def run():
        async with TestClient(TestServer(server.create_app())) as client:
            body = payload(path)
            # The fixture reproduces saved raw errors; it does not emulate model validation.
            body["metadata"] = {"fixture_error": failure}
            reply = await client.post("/v1/" + path, json=body)
            raw = await reply.text()
            assert reply.status == status, raw
            assert "vLLM" not in raw and "127.0.0.1" not in raw and "Kimi" not in raw
            if failure == "media":
                assert "aggregate decoded media" in raw
                assert "715827880" in raw and "716467400" in raw
                assert "multimodal model" not in raw
            recovered = await client.post("/v1/" + path, json=payload(path))
            assert recovered.status == 200, await recovered.text()
            await recovered.read()
    asyncio.run(run())


@pytest.mark.parametrize("path", PATHS)
@pytest.mark.parametrize("stream", (False, True))
@pytest.mark.parametrize("failure", (
    {"choices": [{"finish_reason": "abort"}]},
    {"status": "failed"},
    {"error": {"message": "prefill aborted"}},
))
def test_aborted_prefill_never_reaches_decode_and_recovers(router_http, tmp_path, monkeypatch, path, stream, failure):
    configure(tmp_path, monkeypatch, router_http)

    async def run():
        async with TestClient(TestServer(server.create_app())) as client:
            body = payload(path, stream)
            body["metadata"] = {"fixture_prefill_failure": failure}
            start = len(router_http.calls)
            reply = await client.post("/v1/" + path, json=body)
            raw = await reply.text()
            assert reply.status == 503, raw
            # Shim keeps the public 503 contract and sanitizes backend details.
            error = json.loads(raw)["error"]
            if path == "messages":
                assert error["type"] == "api_error"
            else:
                assert error["code"] == "service_unavailable"
            assert [c[0] for c in router_http.calls[start:]] == ["P"]
            start = len(router_http.calls)
            recovered = await client.post("/v1/" + path, json=payload(path, stream))
            raw = await recovered.text()
            assert recovered.status == 200 and "OK" in raw, raw
            assert [c[0] for c in router_http.calls[start:]] == ["P", "D"]
    asyncio.run(run())


def test_alias_catalog_unknown_model_and_count_endpoint(router_http, tmp_path, monkeypatch):
    configure(tmp_path, monkeypatch, router_http)

    async def run():
        async with TestClient(TestServer(server.create_app())) as client:
            catalog = await client.get("/v1/models")
            names = {m["id"] for m in (await catalog.json())["data"]}
            assert names == {KIMI, "kimi-k3.1-pro-highspeed"}
            start = len(router_http.calls)
            reply = await client.post("/v1/chat/completions", json={**payload("chat/completions"), "model": "typo-model"})
            assert reply.status == 404 and len(router_http.calls) == start
            await reply.read()
            reply = await client.post("/v1/messages/count_tokens", json=payload("messages"))
            assert reply.status == 200 and (await reply.json())["input_tokens"] == 25
            assert [c[0] for c in router_http.calls[start:]] == ["P"]
    asyncio.run(run())


@pytest.mark.parametrize("option", (None, False, True))
def test_kimi_chat_stream_usage_visibility(router_http, tmp_path, monkeypatch, option):
    configure(tmp_path, monkeypatch, router_http)

    async def run():
        async with TestClient(TestServer(server.create_app())) as client:
            body = payload("chat/completions", True)
            if option is not None:
                body["stream_options"] = {"include_usage": option}
            reply = await client.post("/v1/chat/completions", json=body)
            raw = await reply.text()
            assert reply.status == 200, raw
            assert raw.rstrip().endswith("data: [DONE]")
            frames = events(raw)
            usages = [v for v in frames if isinstance(v.get("usage"), dict)]
            assert len(usages) == (1 if option is True else 0)
            if usages:
                assert usages[0]["choices"] == []
            assert router_http.calls[-1][3]["stream_options"]["include_usage"] is (option is True)
    asyncio.run(run())


@pytest.mark.parametrize('path', PATHS)
@pytest.mark.parametrize('failure', ('eof', 'invalid_terminal'))
def test_router_missing_or_invalid_stream_terminal_fails_and_recovers(router_http, tmp_path, monkeypatch, path, failure):
    configure(tmp_path, monkeypatch, router_http)

    async def run():
        async with TestClient(TestServer(server.create_app())) as client:
            body = payload(path, True)
            body['metadata'] = {'fixture_stream': failure}
            reply = await client.post('/v1/' + path, json=body)
            raw = await reply.text()
            assert reply.status == 200  # Headers were already sent before upstream EOF.
            values = events(raw)
            assert any(v.get('error') or v.get('type') == 'error' for v in values), raw
            assert 'response.completed' not in raw and 'message_stop' not in raw
            assert '[DONE]' not in raw
            if path != 'messages' and failure == 'eof':
                assert '中文' in raw  # Valid incremental content must still be delivered.
            recovered = await client.post('/v1/' + path, json=payload(path, True))
            good = await recovered.text()
            assert recovered.status == 200 and 'OK' in good, good
            assert not any(v.get('error') for v in events(good))
            assert {'chat/completions': '[DONE]', 'responses': 'response.completed',
                    'messages': 'message_stop'}[path] in good
    asyncio.run(run())
