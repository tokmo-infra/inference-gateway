"""Archived public controls reaching real backends, not model-output assertions.

DeepSeek retains its frozen policy; K31 follows the new official-first policy.
See docs/backend-parity-audit-20261204.md for provenance and remaining gates.
"""
import asyncio
import json
from contextlib import asynccontextmanager
from pathlib import Path

import pytest
from aiohttp.test_utils import TestClient, TestServer

from shim import shim as server
from shim import shim_contract
from test_dynamo_http import PATHS, configure as ds_configure, payload as ds_payload
from test_router_http import configure as kimi_configure, payload as kimi_payload


SCHEMA = {"type": "object", "properties": {"parcel": {"type": "object", "properties": {
    "zone": {"type": "string", "enum": ["NORTH", "SOUTH"]},
    "count": {"type": "integer"}}, "required": ["zone", "count"],
    "additionalProperties": False}}, "required": ["parcel"], "additionalProperties": False}

ARCHIVED = json.loads((Path(__file__).parent / 'fixtures' / 'deepseek-public-controls-20261204.json').read_text())


@pytest.mark.parametrize('case', ARCHIVED['cases'], ids=lambda case: case['id'])
def test_deepseek_archived_public_controls(dynamo_http, tmp_path, monkeypatch, case):
    ds_configure(tmp_path, monkeypatch, dynamo_http)
    (dynamo_http['root'] / 'case.json').write_text('{}')
    path = {'chat': 'chat/completions', 'responses': 'responses', 'messages': 'messages'}[case['api']]
    body = {'model': 'deepseek-4.1-flash', **case['controls']}
    body.update(input='ping') if path == 'responses' else body.update(messages=[{'role': 'user', 'content': 'ping'}])

    async def run():
        async with TestClient(TestServer(server.create_app())) as client:
            reply = await client.post('/v1/' + path, json=body)
            raw = await reply.text()
            assert reply.status == case['http'], raw
            if reply.status == 200 and path == 'messages':
                wire = json.loads((dynamo_http['root'] / 'requests.jsonl').read_text().splitlines()[-1])
                assert wire['chat_template_args']['enable_thinking'] is (body['thinking']['type'] == 'enabled')
    asyncio.run(run())


@pytest.mark.parametrize("path", PATHS)
@pytest.mark.parametrize("stream", (False, True))
def test_json_schema_reaches_decoding_constraints(dynamo_http, tmp_path, monkeypatch, path, stream):
    ds_configure(tmp_path, monkeypatch, dynamo_http)
    (dynamo_http["root"] / "case.json").write_text("{}")
    body = ds_payload(path, stream)
    if path == "messages":
        body["output_config"] = {"format": {"type": "json_schema", "schema": SCHEMA}}
    elif path == "responses":
        body["text"] = {"format": {"type": "json_schema", "name": "parcel", "schema": SCHEMA, "strict": True}}
    else:
        body["response_format"] = {"type": "json_schema", "json_schema": {
            "name": "parcel", "schema": SCHEMA, "strict": True}}

    async def run():
        async with TestClient(TestServer(server.create_app())) as client:
            reply = await client.post("/v1/" + path, json=body)
            assert reply.status == 200, await reply.text()
            await reply.read()
            effective = json.loads((dynamo_http["root"] / "effective.jsonl").read_text().splitlines()[-1])
            assert effective["guided_json"] == SCHEMA
    asyncio.run(run())


@pytest.mark.parametrize("thinking", ({"type": "disabled"},
    {"type": "enabled", "budget_tokens": 1024}, {"type": "adaptive"}))
def test_messages_thinking_and_effort_reach_engine(dynamo_http, tmp_path, monkeypatch, thinking):
    ds_configure(tmp_path, monkeypatch, dynamo_http)
    (dynamo_http["root"] / "case.json").write_text("{}")
    body = ds_payload("messages")
    body.update(thinking=thinking, max_tokens=2048, output_config={"effort": "low"})

    async def run():
        async with TestClient(TestServer(server.create_app())) as client:
            reply = await client.post("/v1/messages", json=body)
            assert reply.status == 200, await reply.text()
            await reply.read()
            wire = json.loads((dynamo_http["root"] / "requests.jsonl").read_text().splitlines()[-1])
            assert wire["reasoning_effort"] == "low"
            args = wire["chat_template_args"]
            if thinking["type"] == "adaptive":
                assert args["thinking_mode"] == "adaptive"
            else:
                assert args["enable_thinking"] is (thinking["type"] == "enabled")
                assert args["thinking"] is (thinking["type"] == "enabled")
            effective = json.loads((dynamo_http["root"] / "effective.jsonl").read_text().splitlines()[-1])
            assert effective["stop"].get("max_thinking_tokens") == thinking.get("budget_tokens")
    asyncio.run(run())


@pytest.mark.parametrize("path", ("chat/completions", "responses"))
@pytest.mark.parametrize("effort,chat_expected,response_expected", (
    (None, "low", "high"), ("none", "low", "low"), ("minimal", "low", "low"),
    ("low", "low", "low"), ("medium", "high", "high"), ("high", "high", "high"),
    ("xhigh", "max", "high"), ("max", "max", "high"), ("invalid", "max", "high")))
def test_kimi_official_effort_values(router_http, tmp_path, monkeypatch, path, effort,
                                    chat_expected, response_expected):
    kimi_configure(tmp_path, monkeypatch, router_http)
    body = kimi_payload(path)
    if path == "responses":
        body["reasoning"] = {"effort": effort}
    else:
        body["reasoning_effort"] = effort

    async def run():
        async with TestClient(TestServer(server.create_app())) as client:
            before = len(router_http.calls)
            reply = await client.post("/v1/" + path, json=body)
            if effort not in ("low", "high", "max"):
                assert reply.status == 400, await reply.text()
                await reply.read()
                assert len(router_http.calls) == before
                return
            assert reply.status == 200, await reply.text()
            await reply.read()
            wire = router_http.calls[-1][3]
            assert (wire["reasoning"]["effort"] if path == "responses" else wire["reasoning_effort"]) == effort
    asyncio.run(run())


def test_kimi_responses_official_defaults_and_history_rejection(router_http, tmp_path, monkeypatch):
    kimi_configure(tmp_path, monkeypatch, router_http)
    body = kimi_payload("responses")
    body.pop("store")
    body.pop("stream")

    async def run():
        async with TestClient(TestServer(server.create_app())) as client:
            for stream in ("omitted", None):
                if stream is None:
                    body["stream"] = None
                reply = await client.post("/v1/responses", json=body)
                if stream is None:
                    assert reply.status == 400, await reply.text()
                    assert (await reply.json())["error"]["param"] == "stream"
                    body.pop("stream")
                    continue
                assert reply.status == 200, await reply.text()
                await reply.read()
                wire = router_http.calls[-1][3]
                assert wire["store"] is False
                assert wire["stream"] is False
                assert wire["reasoning"]["effort"] == "max"
            before = len(router_http.calls)
            reply = await client.post("/v1/responses", json={**body, "previous_response_id": "resp_old"})
            assert reply.status == 400, await reply.text()
            error = (await reply.json())["error"]
            assert error["param"] == "previous_response_id"
            assert error["code"] == "unsupported_parameter"
            assert len(router_http.calls) == before
    asyncio.run(run())


def test_default_deadline_preserves_existing_long_generation(router_http, tmp_path, monkeypatch):
    kimi_configure(tmp_path, monkeypatch, router_http)
    seen = []
    original = shim_contract.timeout

    @asynccontextmanager
    async def capture_timeout(budget):
        seen.append(budget)
        async with original(budget) as deadline:
            yield deadline
    monkeypatch.setattr(shim_contract, "timeout", capture_timeout)

    async def run():
        async with TestClient(TestServer(server.create_app())) as client:
            reply = await client.post("/v1/chat/completions", json=kimi_payload("chat/completions"))
            assert reply.status == 200, await reply.text()
            await reply.read()
    asyncio.run(run())
    assert seen == [None, 900.0]  # No total deadline; official first-response inactivity budget.


@pytest.mark.parametrize('extra', (
    {'thinking': {'type': 'invalid'}}, {'thinking': {'type': 'enabled'}},
    {'thinking': {'type': 'enabled', 'budget_tokens': 1023}},
    {'thinking': {'type': 'enabled', 'budget_tokens': 2048}},
    {'output_config': []}, {'output_config': {'effort': 'invalid'}},
    {'output_config': {'format': {'type': 'json_schema'}}},
    {'output_config': {'format': {'type': 'json_schema', 'schema': 'invalid'}}},
    {'output_config': {'format': {'type': 'invalid', 'schema': {}}}},
    {'top_k': 4294967295}, {'max_tokens': 0},
))
def test_messages_invalid_generation_controls_reject_before_dispatch(dynamo_http, tmp_path, monkeypatch, extra):
    ds_configure(tmp_path, monkeypatch, dynamo_http)
    (dynamo_http['root'] / 'case.json').write_text('{}')
    path = dynamo_http['root'] / 'requests.jsonl'
    before = path.read_text() if path.exists() else ''
    body = {**ds_payload('messages'), 'max_tokens': 2048, **extra}

    async def run():
        async with TestClient(TestServer(server.create_app())) as client:
            reply = await client.post('/v1/messages', json=body)
            raw = await reply.text()
            assert reply.status == 400, raw
            assert (path.read_text() if path.exists() else '') == before
            reply = await client.post('/v1/messages', json=ds_payload('messages'))
            assert reply.status == 200, await reply.text()
            await reply.read()
    asyncio.run(run())


def test_kimi_chat_omitted_effort_and_disabled_rejection(router_http, tmp_path, monkeypatch):
    kimi_configure(tmp_path, monkeypatch, router_http)

    async def run():
        async with TestClient(TestServer(server.create_app())) as client:
            for extra in ({}, {'thinking': {'type': 'disabled'}, 'reasoning_effort': 'high'}):
                reply = await client.post('/v1/chat/completions', json={**kimi_payload('chat/completions'), **extra})
                if extra:
                    assert reply.status == 400, await reply.text()
                    await reply.read()
                    continue
                assert reply.status == 200, await reply.text()
                await reply.read()
                wire = router_http.calls[-1][3]
                assert wire['reasoning_effort'] == 'max'
                assert 'thinking' not in wire
    asyncio.run(run())
