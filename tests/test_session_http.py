"""Check the real HTTP handoff, including tenant isolation and ambiguous headers."""
import asyncio
import json

from aiohttp import web
from aiohttp.test_utils import TestServer
import pytest

from test_dynamo_http import configure, DS, PATHS, payload

from gateway_testkit import RustClient


@pytest.mark.parametrize('path', PATHS)
@pytest.mark.parametrize('header', ['X-Session-ID', 'Thread-ID', 'X-Claude-Code-Session-ID'])
def test_session_handoff_across_gateways(tmp_path, monkeypatch, path, header):
    seen = []

    async def upstream(request):
        seen.append(dict(request.headers))
        usage = {'input_tokens': 10, 'output_tokens': 1, 'total_tokens': 11,
                 'input_tokens_details': {'cached_tokens': 0}}
        value = {'id': 'resp_test', 'status': 'completed', 'output': [], 'usage': usage}
        if path == 'chat/completions':
            value = {'id': 'chatcmpl_test', 'choices': [], 'usage': {
                'prompt_tokens': 10, 'completion_tokens': 1, 'total_tokens': 11,
                'prompt_tokens_details': {'cached_tokens': 0}}}
        elif path == 'messages':
            value = {'id': 'msg_test', 'content': [], 'stop_reason': 'end_turn',
                     'usage': {'input_tokens': 10, 'output_tokens': 1, 'cache_read_input_tokens': 0}}
        return web.json_response(value)

    async def run():
        app = web.Application()
        app.router.add_post('/v1/' + path, upstream)
        async with TestServer(app) as backend:
            configure(tmp_path, monkeypatch, {'url': str(backend.make_url('/')).rstrip('/')},
                      session_affinity_header=header)
            rules = json.loads((tmp_path / 'rules.json').read_text())
            async with RustClient() as a, RustClient() as b:
                async def send(client, headers):
                    reply = await client.post('/v1/' + path, json=payload(path), headers=headers)
                    assert reply.status == 200, await reply.text()
                    await reply.read()
                    return {k.lower(): v for k, v in seen[-1].items()}
                raw = {header: 'conversation-A', 'X-Dynamo-Session-ID': 'spoofed', 'X-Tenant-ID': 'spoofed'}
                first = await send(a, raw)
                second = await send(b, raw)
                session = first['x-dynamo-session-id']
                assert session.startswith('v1.') and session != 'spoofed'
                assert session == second['x-dynamo-session-id']
                assert header.lower() not in first
                changed = await send(a, {header: 'conversation-B'})
                assert changed['x-dynamo-session-id'] != session
                assert changed['x-tenant-id'] == first['x-tenant-id']
                absent = await send(a, {'X-Dynamo-Session-ID': 'spoofed'})
                assert 'x-dynamo-session-id' not in absent
                nominated = await send(a, {header: 'conversation-A', 'Connection': header})
                assert 'x-dynamo-session-id' not in nominated
                async with RustClient(rules, tenant='other-authenticated-tenant') as other:
                    isolated = await send(other, raw)
                    assert isolated['x-dynamo-session-id'] != session
                    assert isolated['x-tenant-id'] != first['x-tenant-id']
                rules['backend_bindings'][DS]['namespace'] = 'another-model'
                async with RustClient(rules) as changed:
                    assert (await send(changed, raw))['x-dynamo-session-id'] != session
                rules['backend_bindings'][DS].pop('session_affinity_header')
                async with RustClient(rules) as disabled:
                    assert 'x-dynamo-session-id' not in await send(disabled, raw)
    asyncio.run(run())


@pytest.mark.parametrize('headers', [
    [('X-Session-ID', 'a'), ('X-Session-ID', 'b')],
    [('X-Session-ID', 'a'), ('X_Session_ID', 'a')],
    [('X_Session_ID', 'a')], [('X-Session-ID', '')],
    [('X-Session-ID', 'x' * 1025)], [('X-Session-ID', 'a\tb')],
])
def test_invalid_session_rejected_before_backend(tmp_path, monkeypatch, headers):
    async def run():
        configure(tmp_path, monkeypatch, {'url': 'http://127.0.0.1:1'}, session_affinity_header='X-Session-ID')
        async with RustClient() as client:
            reply = await client.post('/v1/chat/completions', json=payload('chat/completions'), headers=headers)
            assert reply.status == 400, await reply.text()
            assert (await reply.json())['error']['type'] == 'invalid_request_error'
    asyncio.run(run())
