"""GLM official controls and native media ownership through the Rust process."""
import asyncio
import copy
import pytest
from aiohttp import web
from aiohttp.test_utils import TestServer
from shim import glm_policy, shim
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
                    else:  # Only the Rust ingress normalizes unsupported grades.
                        python_wire = copy.deepcopy(body)
                        labels = glm_policy.apply(python_wire, api)
                        assert ('glm:effort:none->low' in labels) == (effort == 'none')
                        assert python_wire['chat_template_kwargs'] == wire['chat_template_kwargs']
                    if api=='chat/completions':
                        assert wire[effort_key] == expected
                    elif api!='responses' or model!='glm-5.3':
                        assert wire[effort_key]['effort'] == expected
                    if api=='responses':
                        assert wire['input'][0]['role']=='system'
                        if model=='glm-5.3':assert 'effort' not in wire['reasoning']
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
