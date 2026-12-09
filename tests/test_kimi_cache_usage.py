"""Exercise actual HTTP JSON and SSE paths in Python and the deployed Rust binary."""
import asyncio
import json
import os
from types import SimpleNamespace
import pytest
from aiohttp import web
from aiohttp.test_utils import TestClient, TestServer
from shim import shim as server
from shim.shim_cache_usage import cache_writes_from_headers, project_chat_cache_writes
from shim.shim_projection import encode_event
from test_router_http import configure, payload
from test_dynamo_http import events


@pytest.mark.parametrize('implementation', ['python', 'rust'])
@pytest.mark.parametrize('stream', [False, True])
@pytest.mark.parametrize('tiers', [(2048, 0), (0, 4096), (0, 0)])
def test_measured_tiers_survive_chat_bridge(tmp_path, monkeypatch, implementation, stream, tiers):
    if implementation == 'rust' and not os.getenv('RUST_SHIM_BINARY'):
        pytest.skip('requires compiled Rust gateway')
    original = dict(prompt_tokens=8192, completion_tokens=5, total_tokens=8197,
                    prompt_tokens_details=dict(cached_tokens=1024, cache_write_tokens=sum(tiers)))
    headers = dict(zip(['msh-usage-cache-write-tokens-5m', 'msh-usage-cache-write-tokens-1h'], map(str, tiers)))
    async def upstream(request):
        body = await request.json()
        assert body['prompt_cache_options']['ttl'] == ('1h' if tiers[1] else '5m')
        if not stream:
            return web.json_response(dict(choices=[], usage=original), headers=headers)
        frames = [dict(choices=[dict(index=0, delta=dict(content='中文'), finish_reason=None)]),
                  dict(choices=[dict(index=0, delta={}, finish_reason='stop')]),
                  dict(choices=[], usage=original), '[DONE]']
        response = web.StreamResponse(headers={**headers, 'Content-Type': 'text/event-stream'})
        await response.prepare(request)
        wire = b''.join(encode_event('', f) for f in frames).replace(b'\n', b'\r\n')
        for i in range(0, len(wire), 7):
            await response.write(wire[i:i+7])
        return response
    async def run():
        backend = web.Application(); backend.router.add_post('/v1/chat/completions', upstream)
        async with TestServer(backend) as endpoint:
            configure(tmp_path, monkeypatch, SimpleNamespace(url=str(endpoint.make_url('')).rstrip('/')))
            if implementation == 'rust':
                from test_rust_http import RustClient
                client = RustClient({})
            else:
                client = TestClient(TestServer(server.create_app(), handler_cancellation=True))
            async with client:
                body = payload('chat/completions', stream)
                body['prompt_cache_options'] = dict(mode='implicit', ttl='1h' if tiers[1] else '5m')
                body['stream_options'] = dict(include_usage=True)
                # Caller headers are never used as accounting evidence.
                reply = await client.post('/v1/chat/completions', json=body,
                                          headers={'msh-usage-cache-write-tokens-5m': '999999'})
                raw = await reply.text(); assert reply.status == 200, raw
                for k,v in headers.items(): assert reply.headers[k] == v
                if stream:
                    values = events(raw)
                    assert 'usage' not in values[0] or values[0]['usage'] is None
                    usages = [v['usage'] for v in values if isinstance(v.get('usage'), dict)]
                    assert len(usages) == 1
                    usage = usages[0]
                else: usage = json.loads(raw)['usage']
                assert usage['cache_creation'] == dict(ephemeral_5m_input_tokens=tiers[0], ephemeral_1h_input_tokens=tiers[1])
                assert usage['claude_cache_creation_5_m_tokens'] == tiers[0]
                assert usage['claude_cache_creation_1_h_tokens'] == tiers[1]
                for k,v in original.items(): assert usage[k] == v
    asyncio.run(run())


@pytest.mark.parametrize('a,b', [('-1','0'), ('+1','0'), ('','0'), ('1,2','0'), ('0','bad'),
    ('18446744073709551615','1'), ('18446744073709551616','0')])
def test_invalid_headers_do_not_invent_usage(a,b):
    assert cache_writes_from_headers(dict(zip(
        ['msh-usage-cache-write-tokens-5m', 'msh-usage-cache-write-tokens-1h'], [a,b]))) is None


def test_missing_duplicate_and_inconsistent_measurements():
    from multidict import CIMultiDict
    assert cache_writes_from_headers({}) is None
    h = CIMultiDict([('msh-usage-cache-write-tokens-5m','1'), ('msh-usage-cache-write-tokens-5m','1'),
                     ('msh-usage-cache-write-tokens-1h','0')])
    assert cache_writes_from_headers(h) is None
    for value in [dict(usage=None), dict(usage=dict(prompt_tokens_details=dict(cache_write_tokens=True))),
                  dict(usage=dict(prompt_tokens_details=dict(cache_write_tokens=0))),
                  dict(error={}, usage=dict(prompt_tokens_details=dict(cache_write_tokens=2048)))]:
        before = json.dumps(value)
        project_chat_cache_writes(value, (2048,0))
        assert json.dumps(value) == before


@pytest.mark.parametrize('implementation', ['python', 'rust'])
@pytest.mark.parametrize('stream', [False, True])
@pytest.mark.parametrize('api', ['chat/completions', 'responses'])
def test_cache_option_errors_name_the_field(tmp_path, monkeypatch, implementation, stream, api):
    async def upstream(request):
        body = await request.json()
        assert body['prompt_cache_options'] == {'mode': 'manual', 'ttl': '2h'}
        return web.json_response({'error': {
            'type': 'Bad Request', 'code': 400, 'param': 'prompt_cache_options',
            'message': "1 validation error: Invalid value for 'prompt_cache_options'. "
                       "Expected supported mode and ttl. {'input': 'private-bad-value'}",
        }}, status=400)

    async def run():
        backend = web.Application(); backend.router.add_post('/v1/' + api, upstream)
        async with TestServer(backend) as endpoint:
            configure(tmp_path, monkeypatch, SimpleNamespace(url=str(endpoint.make_url('')).rstrip('/')))
            if implementation == 'rust':
                from test_rust_http import RustClient
                client = RustClient({})
            else:
                client = TestClient(TestServer(server.create_app(), handler_cancellation=True))
            async with client:
                body = payload(api, stream)
                body['prompt_cache_options'] = {'mode': 'manual', 'ttl': '2h'}
                reply = await client.post('/v1/' + api, json=body)
                raw = await reply.text()
                assert reply.status == 400, raw
                error = json.loads(raw)['error']
                assert error['code'] == 'invalid_parameter'
                assert error['param'] == 'prompt_cache_options'
                assert error['message'] == "Invalid value for parameter 'prompt_cache_options'."
                assert error['request_id']
                assert 'private-bad-value' not in raw
    asyncio.run(run())
