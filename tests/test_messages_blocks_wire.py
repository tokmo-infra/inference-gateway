import asyncio
import json
from pathlib import Path
import pytest
from aiohttp import web
from aiohttp.test_utils import TestServer
from shim import shim
from test_rust_http import RustClient
from test_rust_runtime import binding, rust_environment
from test_dynamo_http import events
from types import SimpleNamespace
from aiohttp.test_utils import TestClient
from shim.shim_projection import encode_event
from test_router_http import configure, payload


@pytest.mark.parametrize('case', json.loads(
    (Path(__file__).parent / 'fixtures/anthropic_builtin_tools.json').read_text()),
    ids=lambda case: case['label'])
@pytest.mark.parametrize('implementation', ['python', 'rust'])
@pytest.mark.parametrize('stream', [False, True])
def test_builtin_declarations_and_toolset_calls_are_preserved(tmp_path, monkeypatch, case, implementation, stream):
    """The gateway must neither reject nor strip native tool declarations/results."""
    calls = []
    toolset = case['tools'][0]['type'].split('_toolset_')[0] if '_toolset_' in case['tools'][0].get('type', '') else None
    block = {'type': 'tool_use', 'id': 'call_builtin',
             'name': 'screenshot' if toolset else 'bash', 'input': {}}
    if toolset:
        block['toolset_name'] = toolset
    message = {'id': 'msg_builtin', 'type': 'message', 'role': 'assistant',
               'model': 'kimi-k3.1-pro', 'content': [block], 'stop_reason': 'tool_use',
               'stop_sequence': None, 'usage': {'input_tokens': 10, 'output_tokens': 5}}

    async def backend(request):
        body = await request.json()
        calls.append(body)
        assert body['tools'] == case['tools']
        if not stream:
            return web.json_response(message)
        frames = [
            {'type': 'message_start', 'message': {**message, 'content': [], 'stop_reason': None}},
            {'type': 'content_block_start', 'index': 0, 'content_block': block},
            {'type': 'content_block_delta', 'index': 0, 'delta': {'type': 'input_json_delta', 'partial_json': '{}'}},
            {'type': 'content_block_stop', 'index': 0},
            {'type': 'message_delta', 'delta': {'stop_reason': 'tool_use', 'stop_sequence': None},
             'usage': {'output_tokens': 5}},
            {'type': 'message_stop'},
        ]
        response = web.StreamResponse(headers={'content-type': 'text/event-stream'})
        await response.prepare(request)
        wire = b''.join(encode_event(frame['type'], frame) for frame in frames)
        for offset in range(0, len(wire), 7):
            await response.write(wire[offset:offset + 7])
        return response

    async def run():
        app = web.Application()
        app.router.add_post('/v1/messages', backend)
        async with TestServer(app) as upstream:
            configure(tmp_path, monkeypatch, SimpleNamespace(url=str(upstream.make_url('')).rstrip('/')))
            client = (RustClient({}) if implementation == 'rust' else
                      TestClient(TestServer(shim.create_app(), handler_cancellation=True)))
            async with client:
                response = await client.post('/v1/messages', json={
                    'model': 'kimi-k3.1-pro', 'messages': [{'role': 'user', 'content': 'Use a tool.'}],
                    'max_tokens': 64, 'stream': stream, 'tools': case['tools'],
                })
                raw = await response.text()
                assert response.status == 200, raw
                if stream:
                    parsed = events(raw)
                    assert parsed[-1]['type'] == 'message_stop'
                    actual = next(e['content_block'] for e in parsed if e['type'] == 'content_block_start')
                else:
                    actual = json.loads(raw)['content'][0]
                assert actual == block
                assert len(calls) == 1
    asyncio.run(run())

@pytest.mark.parametrize('count', [2,3])
@pytest.mark.parametrize('stop_reverse', [False,True])
def test_parallel_messages_blocks(rust_environment, monkeypatch, count, stop_reverse):
    async def run():
        usage={'input_tokens':10,'output_tokens':5,'cache_read_input_tokens':0}
        frames=[{'type':'message_start','message':{'id':'msg_fixture','role':'assistant','content':[],'usage':usage}}]
        for index in range(count):
            frames.extend([{'type':'content_block_start','index':index,'content_block':{
                'type':'tool_use','id':f'call_{index}','name':'weather','input':{}}},
                {'type':'content_block_delta','index':index,'delta':{
                    'type':'input_json_delta','partial_json':json.dumps({'city':f'city-{index}'})}}])
        order=list(range(count))[::-1] if stop_reverse else range(count)
        frames.extend({'type':'content_block_stop','index':i} for i in order)
        frames.extend([{'type':'message_delta','delta':{'stop_reason':'tool_use'},'usage':usage},{'type':'message_stop'}])
        async def backend(request):
            await request.read()
            response=web.StreamResponse(headers={'content-type':'text/event-stream'})
            await response.prepare(request)
            wire=''.join('event: '+f['type']+'\r\ndata: '+json.dumps(f)+'\r\n\r\n' for f in frames).encode()
            for offset in range(0,len(wire),7):await response.write(wire[offset:offset+7])
            return response
        app=web.Application();app.router.add_post('/v1/messages',backend)
        async with TestServer(app) as upstream:
            rules={'model_routes':{'kimi-k3.1-pro':str(upstream.make_url('/')).rstrip('/')},
                   'backend_bindings':{'kimi-k3.1-pro':{**binding(),'profile':'official-first-v1'}}}
            monkeypatch.setattr(shim,'rules',lambda:rules)
            async with RustClient({}) as client:
                r=await client.post('/v1/messages',json={'model':'kimi-k3.1-pro','messages':[{'role':'user','content':'Get weather'}],
                    'max_tokens':64,'stream':True,'tools':[{'name':'weather','input_schema':{'type':'object'}}]})
                raw=await r.text();assert r.status==200,raw
                actual=events(raw);active=None;completed=[];arguments={}
                for event in actual:
                    kind=event['type']
                    if kind=='content_block_start':
                        assert active is None
                        active=event['index'];arguments[active]=''
                        assert event['content_block']['id']==f'call_{active}'
                    elif kind=='content_block_delta':
                        assert active==event['index'];arguments[active]+=event['delta']['partial_json']
                    elif kind=='content_block_stop':
                        assert active==event['index'];completed.append(active);active=None
                assert active is None and completed==list(range(count))
                assert arguments=={i:json.dumps({'city':f'city-{i}'}) for i in range(count)}
                assert actual[-2:]==frames[-2:]
    asyncio.run(run())


@pytest.mark.parametrize('implementation', ['python', 'rust'])
@pytest.mark.parametrize('stream', [False, True])
@pytest.mark.parametrize('disable_thinking', [False, True])
@pytest.mark.parametrize('reason,matched,stops', [
    ('stop_sequence', 'STOP', ['STOP']),
    ('stop_sequence', '终止', ['UNMATCHED', '终止']),
    ('end_turn', None, ['STOP']),
    ('max_tokens', None, ['STOP']),
    ('tool_use', None, ['STOP']),
])
def test_messages_preserves_engine_stop_pair(tmp_path, monkeypatch, implementation, stream, disable_thinking, reason, matched, stops):
    """The gateway must preserve the backend's actual reason and matched string."""
    terminal = {'stop_reason': reason, 'stop_sequence': matched}
    usage = {'input_tokens': 10, 'output_tokens': 3}
    block = ({'type': 'tool_use', 'id': 'call_stop', 'name': 'weather', 'input': {}}
             if reason == 'tool_use' else {'type': 'text', 'text': 'alpha '})
    message = {'id': 'msg_stop', 'type': 'message', 'role': 'assistant',
               'model': 'kimi-k3.1-pro', 'content': [block], 'usage': usage, **terminal}

    async def backend(request):
        body = await request.json()
        assert body['stop_sequences'] == stops
        assert body.get('thinking') == ({'type': 'disabled'} if disable_thinking else None)
        if not stream:
            return web.json_response(message)
        frames = [
            {'type': 'message_start', 'message': {**message, 'content': [],
                'stop_reason': None, 'stop_sequence': None,
                'usage': {'input_tokens': 10, 'output_tokens': 0}}},
            {'type': 'content_block_start', 'index': 0, 'content_block': block},
            {'type': 'content_block_stop', 'index': 0},
            {'type': 'message_delta', 'delta': terminal, 'usage': {'output_tokens': 3}},
            {'type': 'message_stop'},
        ]
        response = web.StreamResponse(headers={'content-type': 'text/event-stream'})
        await response.prepare(request)
        wire = b''.join(encode_event(frame['type'], frame) for frame in frames).replace(b'\n', b'\r\n')
        # Split Unicode and event boundaries across transport chunks.
        for offset in range(0, len(wire), 7):
            await response.write(wire[offset:offset + 7])
        return response

    async def run():
        app = web.Application()
        app.router.add_post('/v1/messages', backend)
        async with TestServer(app) as upstream:
            configure(tmp_path, monkeypatch, SimpleNamespace(url=str(upstream.make_url('')).rstrip('/')))
            client = (RustClient({}) if implementation == 'rust' else
                      TestClient(TestServer(shim.create_app(), handler_cancellation=True)))
            async with client:
                body = payload('messages', stream)
                body['stop_sequences'] = stops
                if disable_thinking:
                    body['thinking'] = {'type': 'disabled'}
                response = await client.post('/v1/messages', json=body)
                raw = await response.text()
                assert response.status == 200, raw
                if stream:
                    actual = events(raw)
                    assert actual[0]['message']['stop_sequence'] is None
                    assert actual[-1]['type'] == 'message_stop'
                    finals = [event for event in actual if event['type'] == 'message_delta']
                    assert len(finals) == 1
                    final = finals[0]['delta']
                else:
                    final = json.loads(raw)
                assert {key: final[key] for key in terminal} == terminal
    asyncio.run(run())
