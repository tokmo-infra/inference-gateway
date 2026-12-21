"""Zero top_p must reach the actual sampler, not only appear in response metadata."""
import asyncio
import json
import pytest
from aiohttp import web
from aiohttp.test_utils import TestServer

from gateway_testkit import RustClient, binding


@pytest.mark.parametrize('api', ['chat/completions', 'responses'])
@pytest.mark.parametrize('top_p,policy', [
    (0, {}), (0.0, {}), (False, {}),
    (0, {'top_p': {'default': .8}, 'temperature': {'force': .3}}),
    (None, {'top_p': {'default': .8}, 'temperature': {'force': .3}}),
])
@pytest.mark.parametrize('stream', [False, True])
def test_zero_nucleus_reaches_backend(rust_environment, monkeypatch, api, top_p, policy, stream):
    async def run():
        expected = 0 if api == 'responses' and type(top_p) in (int, float) else .95
        body = {'model': 'kimi-k3.1-pro', 'top_p': top_p, 'stream': stream}
        if policy:
            expected = top_p
            body['temperature'] = .6
        body.update({'input': 'OK'} if api == 'responses' else {'messages': [{'role': 'user', 'content': 'OK'}]})
        async def backend(request):
            wire = await request.json()
            assert wire['top_p'] == expected
            if policy:
                assert wire['temperature'] == .3
            if api == 'responses':
                value = {'id':'resp_test', 'object':'response', 'status':'completed', 'top_p':wire['top_p'], 'output':[]}
                frames = [{'type':'response.created', 'response':{**value,'status':'in_progress'}},
                          {'type':'response.completed', 'response':value}]
            else:
                value = {'id':'chat_test', 'choices':[{'index':0, 'message':{'role':'assistant','content':'OK'}, 'finish_reason':'stop'}]}
                frames = [{'id':'chat_test', 'choices':[{'index':0, 'delta':{'content':'OK'}, 'finish_reason':'stop'}]}]
            if not stream:
                return web.json_response(value)
            text = ''.join(('event: '+f['type']+'\n' if 'type' in f else '')+'data: '+json.dumps(f)+'\n\n' for f in frames)
            if api == 'chat/completions':
                text += 'data: [DONE]\n\n'
            return web.Response(content_type='text/event-stream', text=text)
        app = web.Application();app.router.add_post('/v1/'+api, backend)
        async with TestServer(app) as upstream:
            rules = {'model_routes':{'kimi-k3.1-pro':str(upstream.make_url('/')).rstrip('/')},
                'backend_bindings':{'kimi-k3.1-pro':{**binding(),'profile':'official-first-v1',
                    'parameter_policy': {'sampling': policy}}}}
            async with RustClient(rules) as client:
                response = await client.post('/v1/'+api,json=body)
                raw = await response.text();assert response.status == 200,raw
                if api == 'responses':
                    values=[json.loads(l[6:])['response'] for l in raw.splitlines() if l.startswith('data: ')] if stream else [json.loads(raw)]
                    assert all(v['top_p'] == expected for v in values)
    asyncio.run(run())
