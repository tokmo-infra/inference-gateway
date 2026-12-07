import asyncio
import json
import pytest
from aiohttp import web
from aiohttp.test_utils import TestServer
from shim import shim
from test_rust_http import RustClient
from test_rust_runtime import binding, rust_environment
from test_dynamo_http import events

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
