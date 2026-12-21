import asyncio
import pytest
from aiohttp import web
from aiohttp.test_utils import TestServer
from types import SimpleNamespace
from test_router_http import configure
from test_dynamo_http import events

from gateway_testkit import RustClient, binding, encode_event


ADAPTIVE_CASES = [
    ('default-json', False, {}, 128, {}),
    ('default-sse', True, {}, 128, {}),
    ('limited-json', False, {}, 1, {}),
    ('limited-sse', True, {}, 1, {}),
    ('low', False, {}, 128, {'effort': 'low'}),
    ('high', False, {}, 128, {'effort': 'high'}),
    ('omitted-json', False, {'display': 'omitted'}, 128, {}),
    ('omitted-sse', True, {'display': 'omitted'}, 128, {}),
    ('summarized-json', False, {'display': 'summarized'}, 128, {}),
    ('summarized-sse', True, {'display': 'summarized'}, 128, {}),
]


@pytest.mark.parametrize('api,thinking', [
    ('messages', None), ('messages', False), ('messages', {'type': 'unknown'}),
    ('messages', {'type': 'enabled', 'budget_tokens': 1023}),
    ('chat/completions', {'type': 'adaptive'}), ('responses', {'type': 'adaptive'}),
])
def test_adaptive_does_not_relax_other_thinking_validation(rust_environment, api, thinking):
    async def run():
        model = 'kimi-k3.1-pro'
        rules = {'model_routes': {model: 'http://127.0.0.1:9'},
                 'backend_bindings': {model: {**binding(), 'profile': 'official-first-v1'}}}
        async with RustClient(rules) as client:
            body = {'model': model, 'thinking': thinking}
            body.update({'input': 'OK'} if api == 'responses' else {'messages': [{'role': 'user', 'content': 'OK'}]})
            response = await client.post('/v1/' + api, json=body)
            assert response.status == 400, await response.text()
            assert (await response.json())['error']['param'] == 'thinking'
    asyncio.run(run())

@pytest.mark.parametrize('api,control', [('chat/completions',{'reasoning_effort':'none'}),
    ('responses',{'reasoning':{'effort':'none'}}),
    ('messages',{'thinking':{'type':'disabled'}}),
    ('messages',{'thinking':{'type':'disabled'},'output_config':{'effort':'medium'}})])
def test_disabled_thinking_reaches_backend(rust_environment, monkeypatch, api, control):
    async def run():
        calls=[]
        async def backend(request):
            body=await request.json();calls.append(body)
            if api=='messages':assert body['thinking']=={'type':'disabled'}
            elif api=='responses':assert body['reasoning']['effort']=='none'
            else:assert body['reasoning_effort']=='none'
            return web.json_response({'choices':[],'content':[],'output':[]})
        app=web.Application();app.router.add_post('/v1/'+api,backend)
        async with TestServer(app) as upstream:
            rules={'model_routes':{'kimi-k3.1-pro':str(upstream.make_url('/')).rstrip('/')},
                'backend_bindings':{'kimi-k3.1-pro':{**binding(),'profile':'official-first-v1'}}}
            async with RustClient(rules) as client:
                body={'model':'kimi-k3.1-pro','input' if api=='responses' else 'messages':[{'role':'user','content':'Reply OK.'}],**control}
                response=await client.post('/v1/'+api,json=body)
                assert response.status==200,await response.text();await response.read()
            assert len(calls)==1
    asyncio.run(run())


@pytest.mark.parametrize('label,stream,options,max_tokens,output_config', ADAPTIVE_CASES,
                         ids=[case[0] for case in ADAPTIVE_CASES])
def test_adaptive_thinking_reaches_backend(tmp_path, monkeypatch, label, stream, options, max_tokens, output_config):
    """Adaptive is native Messages configuration; retain it and the output cap."""
    thinking = {'type': 'adaptive', **options}
    reason = 'max_tokens' if max_tokens == 1 else 'end_turn'
    calls = []

    async def backend(request):
        body = await request.json()
        calls.append(body)
        assert body['thinking'] == thinking
        assert 'budget_tokens' not in body['thinking']
        assert body['max_tokens'] == max_tokens
        assert body['output_config']['effort'] == output_config.get('effort', 'max')
        message = {'id': 'msg_adaptive', 'type': 'message', 'role': 'assistant',
                   'model': 'kimi-k3.1-pro', 'content': [{'type': 'text', 'text': 'OK'}],
                   'stop_reason': reason, 'stop_sequence': None,
                   'usage': {'input_tokens': 5, 'output_tokens': 1}}
        if not stream:
            return web.json_response(message)
        frames = [
            {'type': 'message_start', 'message': {**message, 'content': [], 'stop_reason': None,
                'usage': {'input_tokens': 5, 'output_tokens': 0}}},
            {'type': 'content_block_start', 'index': 0, 'content_block': {'type': 'text', 'text': ''}},
            {'type': 'content_block_delta', 'index': 0, 'delta': {'type': 'text_delta', 'text': 'OK'}},
            {'type': 'content_block_stop', 'index': 0},
            {'type': 'message_delta', 'delta': {'stop_reason': reason, 'stop_sequence': None},
                'usage': {'output_tokens': 1}},
            {'type': 'message_stop'},
        ]
        return web.Response(content_type='text/event-stream',
                            body=b''.join(encode_event(f['type'], f) for f in frames))

    async def run():
        app = web.Application()
        app.router.add_post('/v1/messages', backend)
        async with TestServer(app) as upstream:
            configure(tmp_path, monkeypatch, SimpleNamespace(url=str(upstream.make_url('')).rstrip('/')))
            async with RustClient() as client:
                body = {'model': 'kimi-k3.1-pro', 'messages': [{'role': 'user', 'content': 'Reply OK.'}],
                        'stream': stream, 'thinking': thinking, 'max_tokens': max_tokens,
                        'output_config': output_config}
                response = await client.post('/v1/messages', json=body)
                raw = await response.text()
                assert response.status == 200, raw
                if stream:
                    values = events(raw)
                    assert values[-1]['type'] == 'message_stop'
                    terminal = next(v['delta'] for v in values if v['type'] == 'message_delta')
                else:
                    import json
                    terminal = json.loads(raw)
                assert terminal['stop_reason'] == reason
                assert len(calls) == 1
    asyncio.run(run())
