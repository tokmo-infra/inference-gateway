import asyncio
import pytest
from aiohttp import web
from aiohttp.test_utils import TestServer
from shim import shim
from test_rust_http import RustClient
from test_rust_runtime import binding, rust_environment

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
            monkeypatch.setattr(shim,'rules',lambda:rules)
            async with RustClient({}) as client:
                body={'model':'kimi-k3.1-pro','input' if api=='responses' else 'messages':[{'role':'user','content':'Reply OK.'}],**control}
                response=await client.post('/v1/'+api,json=body)
                assert response.status==200,await response.text();await response.read()
            assert len(calls)==1
    asyncio.run(run())
