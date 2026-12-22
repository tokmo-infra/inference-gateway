"""GLM official controls and native media ownership through the Rust process."""
import asyncio
import copy
import pytest
from aiohttp import web
from aiohttp.test_utils import TestServer

from gateway_testkit import RustClient


MODEL = 'glm-5.3-flash'


@pytest.mark.parametrize('api', ['chat/completions', 'responses', 'messages'])
def test_glm_controls_reject_before_dispatch_and_preserve_valid_fields(rust_environment, monkeypatch, api):
    model = MODEL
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
                'endpoints':[api],'media_owner':'backend','responses_history':'stateless'}}}
            base={'model':model,'stream':False,'temperature':.7,'top_p':.8}
            if api=='responses':base.update(input=[{'role':'developer','content':'system instruction'},{'role':'user','content':'OK'}],max_output_tokens=64)
            else:base.update(messages=[{'role':'user','content':'OK'}],max_tokens=64)
            async with RustClient(rules) as client:
                controls=[{'thinking':{'type':'disabled'}},{'chat_template_kwargs':{'enable_thinking':False}}]
                effort_key='reasoning_effort' if api=='chat/completions' else 'reasoning' if api=='responses' else 'output_config'
                # Falling back to max must not override a conflicting template grade.
                controls.append({effort_key:'off' if api=='chat/completions' else {'effort':'off'},
                                 'chat_template_kwargs':{'reasoning_effort':'high'}})
                if api != 'chat/completions':
                    controls.append({effort_key:'off'})  # malformed parent, not an effort grade
                for control in controls:
                    response=await client.post('/v1/'+api,json=base|control)
                    assert response.status==400,await response.text()
                    await response.read();assert not seen
                for effort, expected in [(None,'max'),('none','low'),('low','low'),('high','high'),('max','max'),('off','max')]:
                    body=copy.deepcopy(base)
                    if effort is not None:body[effort_key]=effort if api=='chat/completions' else {'effort':effort}
                    body['thinking']={'type':'enabled','clear_thinking':False}
                    before = len(seen)
                    response=await client.post('/v1/'+api,json=body)
                    assert response.status==200,await response.text()
                    await response.read()
                    assert len(seen) == before + 1
                    wire = seen[-1]
                    assert wire['chat_template_kwargs']=={'enable_thinking':True,'reasoning_effort':expected,'clear_thinking':False}
                    assert wire['temperature']==.7 and wire['top_p']==.8
                    if effort == 'off':
                        assert 'effort:unsupported->max' in response.headers['x-shim-applied'].split(',')
                    assert ('glm:effort:none->low' in response.headers['x-shim-applied'].split(',')) == (effort == 'none')
                    if api=='chat/completions':
                        assert wire[effort_key] == expected
                    else:
                        assert wire[effort_key]['effort'] == expected
                    if api=='responses':
                        assert wire['input'][0]['role']=='system'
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
            model = MODEL
            rules['model_routes'][model]=str(upstream.make_url('/')).rstrip('/')
            rules['backend_bindings'][model]={'target':'legacy','profile':'official-first-v1','version':'1','namespace':model,'media_owner':'backend','endpoints':['chat/completions']}
            async with RustClient(rules) as client:
                body={'model':'glm-5.3-flash','messages':[{'role':'user','content':[{'type':'image_url','image_url':{'url':'https://example.invalid/fixture.png'}}]}]}
                response=await client.post('/v1/chat/completions',json=body)
                assert response.status==200,await response.text();await response.read()
                assert seen[0]['messages']==body['messages']  # Shim must not fetch this URL.
    asyncio.run(run())
