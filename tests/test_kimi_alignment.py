"""Official-first policy at the public HTTP boundary, without inference traffic."""
import asyncio
from contextlib import asynccontextmanager
import json
import os
from types import SimpleNamespace

from aiohttp import web
from aiohttp.test_utils import TestClient, TestServer
import pytest

from shim import kimi_policy, shim as server
from test_router_http import configure, payload


@asynccontextmanager
async def gateway(tmp_path, monkeypatch, handler=None):
    calls = []

    async def upstream(request):
        body = await request.json()
        calls.append((request.raw_path, body, dict(request.headers)))
        if handler:
            return await handler(request, body)
        return web.json_response({'id': 'synthetic', 'choices': []})

    app = web.Application()
    app.router.add_route('*', '/{tail:.*}', upstream)
    async with TestServer(app) as backend:
        configure(tmp_path, monkeypatch, SimpleNamespace(url=str(backend.make_url('')).rstrip('/')))
        async with TestClient(TestServer(server.create_app(), handler_cancellation=True)) as client:
            yield client, calls


@pytest.mark.parametrize('endpoint', ('chat/completions', 'responses', 'messages'))
@pytest.mark.parametrize('field,value', (
    ('thinking', {'type': 'disabled'}),
    ('chat_template_kwargs', {'thinking_effort': 'medium'}),
    ('chat_template_kwargs', {'enable_thinking': 0}),
    ('chat_template_kwargs', {'thinking': 'false'}),
    ('chat_template_kwargs', {'thinking_effort': 'high', 'reasoning_effort': 'low'})))
def test_official_invalid_controls_never_dispatch(tmp_path, monkeypatch, endpoint, field, value):
    async def run():
        async with gateway(tmp_path, monkeypatch) as (client, calls):
            reply = await client.post('/v1/' + endpoint, json={**payload(endpoint), field: value})
            assert reply.status == 400, await reply.text()
            await reply.read()
            assert calls == []
            reply = await client.post('/v1/' + endpoint, json=payload(endpoint))
            assert reply.status == 200, await reply.text()
            await reply.read()
            assert len(calls) == 1
    asyncio.run(run())


@pytest.mark.parametrize('endpoint', ('chat/completions', 'responses', 'messages'))
@pytest.mark.parametrize('value', (.2, None, True, 'legacy', {'legacy': True}))
def test_fixed_sampling_compatibility_reaches_backend(tmp_path, monkeypatch, endpoint, value):
    async def run():
        fixed = {'temperature': 1.0, 'top_p': .95}
        if endpoint != 'messages':
            fixed.update(frequency_penalty=0, presence_penalty=0)
        if endpoint == 'chat/completions':
            fixed['n'] = 1
        async with gateway(tmp_path, monkeypatch) as (client, calls):
            body = {**payload(endpoint), **dict.fromkeys(fixed, value)}
            reply = await client.post('/v1/' + endpoint, json=body)
            assert reply.status == 200, await reply.text()
            await reply.read()
            assert {key: calls[-1][1][key] for key in fixed} == fixed
            omitted = payload(endpoint)
            for key in fixed:
                omitted.pop(key, None)
            reply = await client.post('/v1/' + endpoint, json=omitted)
            assert reply.status == 200, await reply.text()
            await reply.read()
            assert not fixed.keys() & calls[-1][1].keys()
    asyncio.run(run())


@pytest.mark.parametrize('endpoint', ('chat/completions', 'responses', 'messages'))
def test_template_effort_resolves_once_before_dispatch(tmp_path, monkeypatch, endpoint):
    async def run():
        async with gateway(tmp_path, monkeypatch) as (client, calls):
            for spelling in ('reasoning_effort', 'thinking_effort'):
                body = payload(endpoint)
                body.pop('reasoning_effort', None)
                body.pop('reasoning', None)
                body.pop('output_config', None)
                body['chat_template_kwargs'] = {spelling: 'low', 'enable_thinking': True}
                reply = await client.post('/v1/' + endpoint, json=body)
                assert reply.status == 200, await reply.text()
                await reply.read()
                wire = calls[-1][1]
                effort = (wire['reasoning_effort'] if endpoint == 'chat/completions' else
                          wire['reasoning' if endpoint == 'responses' else 'output_config']['effort'])
                assert effort == 'low'
                assert 'chat_template_kwargs' not in wire
                # A conflicting public value cannot silently execute the
                # template value (or erase the caller's intended value).
                if endpoint == 'chat/completions':
                    body['reasoning_effort'] = 'high'
                else:
                    body['reasoning' if endpoint == 'responses' else 'output_config'] = {'effort': 'high'}
                before = len(calls)
                reply = await client.post('/v1/' + endpoint, json=body)
                assert reply.status == 400, await reply.text()
                await reply.read()
                assert len(calls) == before
    asyncio.run(run())


@pytest.mark.parametrize('detail,expected', ((None, 400), ('invalid', 400), ('original', 200), ('high', 200)))
def test_responses_detail_enum_preserves_original(tmp_path, monkeypatch, detail, expected):
    # Fake only the independent media transport here; actual codec/HTTP tests
    # exercise PNG/BMP separately. The public policy must run before it.
    async def transform(self, body, **kwargs):
        return []
    monkeypatch.setattr(server.MediaAdapter, 'transform', transform)

    async def run():
        async with gateway(tmp_path, monkeypatch) as (client, calls):
            body = payload('responses')
            body['input'] = [{'role': 'user', 'content': [{'type': 'input_image',
                'image_url': {'url': 'data:image/png;base64,eA==', 'detail': 'high'}, 'detail': detail}]}]
            reply = await client.post('/v1/responses', json=body)
            assert reply.status == expected, await reply.text()
            await reply.read()
            if expected == 200:
                assert calls[-1][1]['input'][0]['content'][0]['detail'] == detail
            else:
                assert calls == []
    asyncio.run(run())


def test_developer_query_logs_and_salt_partitions(tmp_path, monkeypatch, capsys):
    async def run():
        async with gateway(tmp_path, monkeypatch) as (client, calls):
            body = payload('chat/completions')
            declaration = {'role': 'developer', 'content': 'system rule',
                           'tools': [{'type': 'function', 'function': {'name': 'lookup', 'parameters': {}}}]}
            body['messages'].insert(0, declaration)
            salts = []
            for salt in ('a', 'b', 'a'):
                reply = await client.post('/v1/chat/completions?flag=a%2Fb&flag=c',
                    json={**body, 'cache_salt': salt}, headers={'Authorization': 'Bearer secret'})
                assert reply.status == 200, await reply.text()
                await reply.read()
                assert reply.headers['X-Request-ID']
                path, wire, headers = calls[-1]
                assert path.endswith('?flag=a/b&flag=c') or path.endswith('?flag=a%2Fb&flag=c')
                assert wire['messages'][0] == {**declaration, 'role': 'system'}
                assert 'secret' not in str(headers)
                salts.append(wire['cache_salt'])
            assert salts[0] == salts[2] and salts[0] != salts[1]
            # Operational binding changes remain hot-loaded, with no second
            # model policy in Router. Source JSON changes only the next request.
            path = tmp_path / 'rules.json'
            config = json.loads(path.read_text())
            config['backend_bindings']['kimi-k3.1-pro']['namespace'] = 'new-pool'
            before = path.stat().st_mtime
            path.write_text(json.dumps(config))
            os.utime(path, (before + 2, before + 2))
            reply = await client.post('/v1/chat/completions', json={**body, 'cache_salt': 'a'})
            assert reply.status == 200, await reply.text()
            await reply.read()
            assert calls[-1][1]['cache_salt'] != salts[0]
    asyncio.run(run())
    logs = [line for line in capsys.readouterr().out.splitlines() if 'POST /v1/chat/completions' in line]
    assert len(logs) == 4
    assert all('status=200' in line and 'developer->system' in line and 'inbytes=' in line for line in logs)
    assert all('secret' not in line and 'system rule' not in line for line in logs)


def test_body_limit_before_worker_and_backend(tmp_path, monkeypatch):
    monkeypatch.setattr(kimi_policy, 'MAX_BODY_BYTES', 512)

    async def run():
        async with gateway(tmp_path, monkeypatch) as (client, calls):
            body = payload('chat/completions')
            body['messages'][0]['content'] = 'x' * 512
            reply = await client.post('/v1/chat/completions', json=body)
            assert reply.status == 413, await reply.text()
            assert (await reply.json())['error']['code'] == 'request_too_large'
            assert calls == []
    asyncio.run(run())


def test_idle_timeout_does_not_cut_continuous_stream(tmp_path, monkeypatch):
    monkeypatch.setattr(kimi_policy, 'IDLE_TIMEOUT', .1)

    async def handler(request, body):
        if not body.get('stream'):
            await asyncio.sleep(.2)
            return web.json_response({'choices': []})
        response = web.StreamResponse(headers={'Content-Type': 'text/event-stream'})
        await response.prepare(request)
        for i in range(5):
            event = {'choices': [{'index': 0, 'delta': {'content': 'x'}, 'finish_reason': None}]}
            await response.write(('data: ' + json.dumps(event) + '\n\n').encode())
            await asyncio.sleep(.03)
        await response.write(b'data: {"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}\n\ndata: [DONE]\n\n')
        await response.write_eof()
        return response

    async def run():
        async with gateway(tmp_path, monkeypatch, handler) as (client, calls):
            reply = await client.post('/v1/chat/completions', json=payload('chat/completions'))
            assert reply.status == 504, await reply.text()
            await reply.read()
            reply = await client.post('/v1/chat/completions', json=payload('chat/completions', True))
            data = await reply.text()
            assert reply.status == 200 and '[DONE]' in data and '"error"' not in data
            assert len(calls) == 2
    asyncio.run(run())


def test_media_phase_deadline_covers_all_assets(tmp_path, monkeypatch):
    from shim import shim_backend
    monkeypatch.setattr(shim_backend, 'KIMI_PROCESS_SECONDS', .03)

    async def transform(self, body, **kwargs):
        # Two individually short operations must share the request phase budget.
        await asyncio.sleep(.02)
        await asyncio.sleep(.02)
        return []
    monkeypatch.setattr(server.MediaAdapter, 'transform', transform)

    async def run():
        async with gateway(tmp_path, monkeypatch) as (client, calls):
            reply = await client.post('/v1/chat/completions', json=payload('chat/completions'))
            assert reply.status == 504, await reply.text()
            assert (await reply.json())['error']['code'] == 'media_conversion_timeout'
            assert not calls
    asyncio.run(run())


def test_kimi_worker_queue_has_no_short_expiry_and_reports_429(tmp_path):
    from shim_media.media_service import Service
    from shim_media.media_formats import KIMI_PROFILE

    async def run():
        service = Service(SimpleNamespace(kind='image', workers=1, queue=8), tmp_path)
        app = web.Application()
        app.router.add_post('/jobs', service.submit)
        # Do not start consumers: model a busy CPU pool, without sleeping for a
        # production timeout or spawning a fake model process.
        async with TestClient(TestServer(app)) as client:
            headers = {'Content-Type': 'image/png', 'X-Media-Scope': 'a' * 64,
                       'X-Media-Profile': KIMI_PROFILE}
            for i in range(3):
                reply = await client.post('/jobs', data=bytes([i + 1]), headers=headers)
                assert reply.status == 202
                await reply.read()
            await asyncio.sleep(.25)
            assert all(job.status == 202 for job in service.jobs.values())
            reply = await client.post('/jobs', data=b'fourth', headers=headers)
            assert reply.status == 429
            assert (await reply.json())['error'] == 'media_queue_full'
    asyncio.run(run())
