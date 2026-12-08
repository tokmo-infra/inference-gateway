import asyncio
import json
import pytest
from aiohttp import web
from aiohttp.test_utils import TestServer
from shim import shim
from test_rust_http import RustClient
from test_rust_runtime import binding, rust_environment

@pytest.mark.parametrize('thinking', [None, {'type':'disabled'}, {'type':'enabled','budget_tokens':1024}])
@pytest.mark.parametrize('stream', [False,True])
def test_messages_schema_reaches_backend(rust_environment, monkeypatch, thinking, stream):
    async def run():
        schema={'type':'object','properties':{'answer':{'type':'integer','enum':[42]}},'required':['answer'],'additionalProperties':False}
        output_format={'type':'json_schema','schema':schema}
        async def backend(request):
            body=await request.json()
            assert body['output_config']['format']==output_format
            assert body.get('thinking')==thinking
            if not stream:return web.json_response({'type':'message','content':[{'type':'text','text':'{"answer":42}'}]})
            frames=[{'type':'message_start','message':{'content':[]}},
                {'type':'content_block_start','index':0,'content_block':{'type':'text','text':''}},
                {'type':'content_block_delta','index':0,'delta':{'type':'text_delta','text':'{"answer":42}'}},
                {'type':'content_block_stop','index':0},
                {'type':'message_delta','delta':{'stop_reason':'end_turn'}},{'type':'message_stop'}]
            return web.Response(content_type='text/event-stream',text=''.join('event: '+f['type']+'\ndata: '+json.dumps(f)+'\n\n' for f in frames))
        app=web.Application();app.router.add_post('/v1/messages',backend)
        async with TestServer(app) as upstream:
            rules={'model_routes':{'kimi-k3.1-pro':str(upstream.make_url('/')).rstrip('/')},
                'backend_bindings':{'kimi-k3.1-pro':{**binding(),'profile':'official-first-v1'}}}
            monkeypatch.setattr(shim,'rules',lambda:rules)
            async with RustClient({}) as client:
                body={'model':'kimi-k3.1-pro','messages':[{'role':'user','content':'Answer 42.'}],'max_tokens':2048,
                    'stream':stream,'output_config':{'format':output_format}}
                if thinking is not None:body['thinking']=thinking
                r=await client.post('/v1/messages',json=body);raw=await r.text();assert r.status==200,raw
                values=[json.loads(l[6:]) for l in raw.splitlines() if l.startswith('data: ')] if stream else [json.loads(raw)]
                text=''.join(v.get('delta',{}).get('text','') for v in values) if stream else values[0]['content'][0]['text']
                assert json.loads(text)=={'answer':42}
    asyncio.run(run())
