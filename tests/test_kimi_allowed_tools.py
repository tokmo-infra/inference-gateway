import asyncio
import json
from copy import deepcopy

import pytest
from aiohttp import web
from aiohttp.test_utils import TestClient, TestServer
from shim import kimi_policy, shim
from test_rust_http import RustClient
from test_rust_runtime import binding, rust_environment

TOOLS = [{'type': 'function', 'function': {'name': name, 'description': 'Original schema',
          'parameters': {'type': 'object', 'properties': {'city': {'type': 'string'}}}}}
         for name in ['ping', 'weather']]

@pytest.mark.parametrize('mode', ['auto', 'required'])
def test_python_allowed_tools_subset(mode):
    body = {'tools': deepcopy(TOOLS), 'tool_choice': {'type': 'allowed_tools', 'allowed_tools': {
        'mode': mode, 'tools': [{'type': 'function', 'function': {'name': 'weather'}}]}}}
    kimi_policy.apply(body, 'chat/completions', None)
    assert body['tools'] == [TOOLS[1]] and body['tool_choice'] == mode

@pytest.mark.parametrize('mode', ['auto', 'required'])
@pytest.mark.parametrize('stream', [False, True])
def test_allowed_tools_real_http(rust_environment, monkeypatch, mode, stream):
    async def run():
        calls = []
        async def backend(request):
            body = await request.json(); calls.append(body)
            assert body['tools'] == [TOOLS[1]] and body['tool_choice'] == mode
            call = {'id': 'call_weather', 'type': 'function', 'function': {'name': 'weather', 'arguments': '{"city":"深圳"}'}}
            if not stream:
                return web.json_response({'choices': [{'index': 0, 'message': {'role': 'assistant', 'tool_calls': [call]}, 'finish_reason': 'tool_calls'}]})
            frames = [{'choices': [{'index': 0, 'delta': {'tool_calls': [{'index': 0, **call}]}, 'finish_reason': None}]},
                      {'choices': [{'index': 0, 'delta': {}, 'finish_reason': 'tool_calls'}]}]
            return web.Response(content_type='text/event-stream', text=''.join('data: '+json.dumps(f)+'\n\n' for f in frames)+'data: [DONE]\n\n')
        app = web.Application(); app.router.add_post('/v1/chat/completions', backend)
        async with TestServer(app) as upstream:
            rules = {'model_routes': {'kimi-k3.1-pro': str(upstream.make_url('/')).rstrip('/')},
                     'backend_bindings': {'kimi-k3.1-pro': {**binding(), 'profile': 'official-first-v1'}}}
            monkeypatch.setattr(shim, 'rules', lambda: rules)
            async with RustClient({}) as client:
                response = await client.post('/v1/chat/completions', json={'model':'kimi-k3.1-pro',
                    'messages':[{'role':'user','content':'Call weather.'}], 'tools':TOOLS, 'stream':stream,
                    'tool_choice':{'type':'allowed_tools','allowed_tools':{'mode':mode,'tools':[{'type':'function','function':{'name':'weather'}}]}}})
                raw = await response.text()
                assert response.status == 200, raw
                assert 'call_weather' in raw and 'weather' in raw
                if stream: assert raw.endswith('data: [DONE]\n\n')
            assert len(calls) == 1
    asyncio.run(run())
