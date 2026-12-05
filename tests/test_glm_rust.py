"""GLM official controls and native media ownership through the Rust process."""
import asyncio
import copy
import pytest
from aiohttp import web
from aiohttp.test_utils import TestServer
from shim import shim
from test_rust_http import RustClient
from test_rust_runtime import rust_environment  # noqa: F401


@pytest.mark.parametrize('model', ['glm-5.3', 'glm-5.3-flash'])
@pytest.mark.parametrize('api', ['chat/completions', 'responses', 'messages'])
def test_glm_controls_reject_before_dispatch_and_preserve_valid_fields(rust_environment, monkeypatch, model, api):
    seen=[]
    async def backend(request):
        seen.append(await request.json())
        if api=='chat/completions':
            return web.json_response({'id':'r','choices':[{'index':0,'message':{'role':'assistant','content':'OK'},'finish_reason':'stop'}]})
        if api=='responses':
            return web.json_response({'id':'r','object':'response','status':'completed','output':[]})
        return web.json_response({'id':'r','type':'message','role':'assistant','content':[{'type':'text','text':'OK'}],'stop_reason':'end_turn'})
    async def run():
        app=web.Application();app.router.add_post('/v1/'+api,backend)
        async with TestServer(app) as upstream:
            rules={'model_routes':{model:str(upstream.make_url('/')).rstrip('/')},'backend_bindings':{model:{
                'target':'legacy','namespace':'glm-test','profile':'official-first-v1','version':'1',
                'endpoints':[api],'media_owner':'backend','responses_history':'stateless',
                'responses_effort_in_template':model=='glm-5.3'}}}
            monkeypatch.setattr(shim,'rules',lambda:rules)
            base={'model':model,'stream':False,'temperature':.7,'top_p':.8}
            if api=='responses':base.update(input=[{'role':'developer','content':'system instruction'},{'role':'user','content':'OK'}],max_output_tokens=64)
            else:base.update(messages=[{'role':'user','content':'OK'}],max_tokens=64)
            async with RustClient({}) as client:
                controls=[{'thinking':{'type':'disabled'}},{'chat_template_kwargs':{'enable_thinking':False}}]
                effort_key='reasoning_effort' if api=='chat/completions' else 'reasoning' if api=='responses' else 'output_config'
                controls.append({effort_key:'none' if api=='chat/completions' else {'effort':'none'}})
                for control in controls:
                    response=await client.post('/v1/'+api,json=base|control)
                    assert response.status==400,await response.text()
                    await response.read();assert not seen
                for effort in [None,'low','high','max']:
                    body=copy.deepcopy(base)
                    if effort is not None:body[effort_key]=effort if api=='chat/completions' else {'effort':effort}
                    body['thinking']={'type':'enabled','clear_thinking':False}
                    response=await client.post('/v1/'+api,json=body)
                    assert response.status==200,await response.text()
                    await response.read()
                    assert seen[-1]['chat_template_kwargs']=={'enable_thinking':True,'reasoning_effort':effort or 'max','clear_thinking':False}
                    assert seen[-1]['temperature']==.7 and seen[-1]['top_p']==.8
                    if api=='responses':
                        assert seen[-1]['input'][0]['role']=='system'
                        if model=='glm-5.3':assert 'effort' not in seen[-1]['reasoning']
    asyncio.run(run())


def test_glm_native_backend_owns_media_urls(rust_environment, monkeypatch):
    seen=[]
    async def backend(request):
        seen.append(await request.json())
        return web.json_response({'id':'r','choices':[{'message':{'content':'OK'},'finish_reason':'stop'}]})
    async def run():
        app=web.Application();app.router.add_post('/v1/chat/completions',backend)
        async with TestServer(app) as upstream:
            rules={'model_routes':{},'backend_bindings':{}}
            for model in ('glm-5.3-flash','glm-5.3'):
                rules['model_routes'][model]=str(upstream.make_url('/')).rstrip('/')
                rules['backend_bindings'][model]={'target':'legacy','profile':'official-first-v1','version':'1','namespace':model,'media_owner':'backend','endpoints':['chat/completions']}
            monkeypatch.setattr(shim,'rules',lambda:rules)
            async with RustClient({}) as client:
                body={'model':'glm-5.3-flash','messages':[{'role':'user','content':[{'type':'image_url','image_url':{'url':'https://example.invalid/fixture.png'}}]}]}
                response=await client.post('/v1/chat/completions',json=body)
                assert response.status==200,await response.text();await response.read()
                assert seen[0]['messages']==body['messages']  # Shim must not fetch this URL.
                body['model']='glm-5.3'
                response=await client.post('/v1/chat/completions',json=body)
                assert response.status==400,await response.text();await response.read()
                assert len(seen)==1
    asyncio.run(run())
