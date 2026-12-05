"""Public control decisions verified at the real Dynamo HTTP engine boundary."""
import asyncio
import json

import pytest
from aiohttp.test_utils import TestClient, TestServer
from shim import deepseek_controls, shim as server
from test_dynamo_http import PATHS, configure, payload


def controls(path, variant):
    effort_key = 'reasoning' if path == 'responses' else 'output_config'
    off = {'reasoning': {'effort': 'none'}} if path == 'responses' else {'thinking': {'type': 'disabled'}}
    cases = {
        'omitted': ({}, .1, 1),
        'low_temperature': ({'temperature': .1}, 1, 1),
        'zero': ({'temperature': 0}, 1, 1),
        'null': ({'temperature': None}, 1, 1),
        'top_p_only': ({'top_p': .3}, 1, .95),
        'top_p_high': ({'top_p': .99}, 1, .99),
        'off_zero': ({**off, 'temperature': 0, 'top_p': .3}, 0, 1),
        'off_high': ({**off, 'temperature': 1.8}, 1.8, 1),
        'ignored_penalties': ({'temperature': .2, 'presence_penalty': 1, 'frequency_penalty': 1}, 1, 1),
        'effort_alias': ({'reasoning_effort': 'ultra'} if path == 'chat/completions' else {effort_key: {'effort': 'ultra'}}, 1, 1),
        'effort_null': ({'reasoning_effort': None} if path == 'chat/completions' else {effort_key: {'effort': None}}, 1, 1),
        'top_p_zero': ({'top_p': 0}, 1, .95),
    }
    return cases[variant]


@pytest.mark.parametrize('path', PATHS)
@pytest.mark.parametrize('variant', ('omitted', 'low_temperature', 'zero', 'null', 'top_p_only', 'top_p_high', 'off_zero', 'off_high', 'ignored_penalties', 'effort_alias', 'effort_null', 'top_p_zero'))
def test_effective_default_or_explicit(dynamo_http, tmp_path, monkeypatch, path, variant):
    configure(tmp_path, monkeypatch, dynamo_http, profile=deepseek_controls.PROFILE)
    (dynamo_http['root'] / 'case.json').write_text('{}')
    async def run():
        async with TestClient(TestServer(server.create_app())) as client:
            body = payload(path)
            body.pop('temperature')
            extra, temperature, top_p = controls(path, variant)
            body.update(extra)
            reply = await client.post('/v1/' + path, json=body)
            if variant == 'top_p_zero' and path == 'chat/completions':
                assert reply.status == 400, await reply.text()
                return
            assert reply.status == 200, await reply.text()
            await reply.read()
            seen = json.loads((dynamo_http['root'] / 'requests.jsonl').read_text().splitlines()[-1])
            assert seen['temperature'] == pytest.approx(temperature)
            assert seen['top_p'] == pytest.approx(top_p)
            if variant.startswith('off_'):
                assert seen['chat_template_args']['enable_thinking'] is False
            if variant == 'effort_null' and path == 'chat/completions':
                assert seen['chat_template_args']['enable_thinking'] is False
            if variant == 'effort_alias':
                assert seen['chat_template_args']['reasoning_effort'] == 'max'
            if variant == 'ignored_penalties':
                assert seen.get('presence_penalty') in (None, 0)
                assert seen.get('frequency_penalty') in (None, 0)
    asyncio.run(run())


@pytest.mark.parametrize('path', PATHS)
@pytest.mark.parametrize('extra', ({'top_p': -.1}, {'top_p': True}, {'temperature': 2.1}, {'temperature': '0'}, {'thinking': {'type': 'bad'}}, {'chat_template_kwargs': []}))
def test_invalid_controls_never_reach_engine(dynamo_http, tmp_path, monkeypatch, path, extra):
    configure(tmp_path, monkeypatch, dynamo_http, profile=deepseek_controls.PROFILE)
    async def run():
        capture = dynamo_http['root'] / 'requests.jsonl'
        before = capture.stat().st_size if capture.exists() else 0
        async with TestClient(TestServer(server.create_app())) as client:
            reply = await client.post('/v1/' + path, json={**payload(path), **extra})
            assert reply.status == 400, await reply.text()
        assert (capture.stat().st_size if capture.exists() else 0) == before
    asyncio.run(run())


def test_messages_ignores_budget_and_top_k(dynamo_http, tmp_path, monkeypatch):
    configure(tmp_path, monkeypatch, dynamo_http, profile=deepseek_controls.PROFILE)
    (dynamo_http['root'] / 'case.json').write_text('{}')
    async def run():
        async with TestClient(TestServer(server.create_app())) as client:
            body = payload('messages')
            body.update(thinking={'type': 'enabled', 'budget_tokens': 50000}, top_k=5)
            reply = await client.post('/v1/messages', json=body)
            assert reply.status == 200, await reply.text()
            await reply.read()
            seen = json.loads((dynamo_http['root'] / 'requests.jsonl').read_text().splitlines()[-1])
            assert seen.get('thinking_token_budget') is None
            assert seen.get('top_k') is None
            assert seen['temperature'] == 1
    asyncio.run(run())


@pytest.mark.parametrize('path', PATHS)
def test_format_and_tools_do_not_opt_out_of_defaults(path):
    body = payload(path); body.pop('temperature')
    body.update(tools=[{'type':'function', 'function':{'name':'ping', 'parameters':{'type':'object'}}}])
    if path == 'responses':
        body['reasoning'] = {'summary':'auto'}
    if path == 'messages':
        body['output_config'] = {'format': {'type':'json_schema', 'schema':{'type':'object'}}}
    body['model'] = 'deepseek-v4.1-flash-1017'
    seen, labels = deepseek_controls.apply(body, path)
    assert seen['temperature'] == .1 and seen['top_p'] == 1
    assert seen['tools'] == body['tools']
    assert labels == ['deepseek-performance-default']


@pytest.mark.parametrize('path', ('chat/completions', 'responses'))
@pytest.mark.parametrize('conflict', (False, True))
def test_template_alias_cannot_bypass_controls(dynamo_http, tmp_path, monkeypatch, path, conflict):
    configure(tmp_path, monkeypatch, dynamo_http, profile=deepseek_controls.PROFILE)
    (dynamo_http['root'] / 'case.json').write_text('{}')
    async def run():
        async with TestClient(TestServer(server.create_app())) as client:
            body = payload(path); body.pop('temperature')
            body['chat_template_args'] = {'thinking': False}
            if conflict:
                body['chat_template_kwargs'] = {'thinking': 0}
            reply = await client.post('/v1/' + path, json=body)
            if conflict:
                assert reply.status == 400, await reply.text()
            else:
                assert reply.status == 200, await reply.text()
                await reply.read()
                seen = json.loads((dynamo_http['root'] / 'requests.jsonl').read_text().splitlines()[-1])
                assert seen['temperature'] == 1 and seen['top_p'] == 1
                assert seen['chat_template_args']['enable_thinking'] is False
    asyncio.run(run())
