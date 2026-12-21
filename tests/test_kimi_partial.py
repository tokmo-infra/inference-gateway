import asyncio
import json
from copy import deepcopy
import pytest
from aiohttp import web
from aiohttp.test_utils import TestServer

from gateway_testkit import RustClient, binding


@pytest.mark.parametrize('prefix', ['{', '```python\n', '尊敬的用户您好，'])
@pytest.mark.parametrize('parts', [False, True])
@pytest.mark.parametrize('stream', [False, True])
def test_partial_wire(rust_environment, monkeypatch, prefix, parts, stream):
    async def run():
        content = [{'type':'text','text':prefix}] if parts else prefix
        body={'model':'kimi-k3.1-pro','messages':[{'role':'user','content':'Continue'},
            {'role':'assistant','content':content,'partial':True}], 'stream':stream,
            'tools':[{'type':'function','function':{'name':'history_tool','parameters':{'type':'object'}}}]}
        expected = deepcopy(body)
        expected['messages'][-1]['content'] = prefix
        expected.update(tool_choice='none', continue_final_message=True, add_generation_prompt=False, echo=False)
        async def backend(request):
            actual=await request.json()
            for key in ['messages','tools','tool_choice','continue_final_message','add_generation_prompt','echo']:
                assert actual[key]==expected[key]
            if stream:
                frames=[{'choices':[{'index':0,'delta':{'content':'续写'},'finish_reason':None}]},
                        {'choices':[{'index':0,'delta':{},'finish_reason':'stop'}]}]
                return web.Response(content_type='text/event-stream',text=''.join('data: '+json.dumps(f)+'\n\n' for f in frames)+'data: [DONE]\n\n')
            return web.json_response({'choices':[{'index':0,'message':{'content':'续写'},'finish_reason':'stop'}]})
        app=web.Application();app.router.add_post('/v1/chat/completions',backend)
        async with TestServer(app) as upstream:
            rules={'model_routes':{'kimi-k3.1-pro':str(upstream.make_url('/')).rstrip('/')},
                'backend_bindings':{'kimi-k3.1-pro':{**binding(),'profile':'official-first-v1'}}}
            async with RustClient(rules) as client:
                response=await client.post('/v1/chat/completions',json=body)
                raw=await response.text();assert response.status==200,raw
                values=[json.loads(l[6:]) for l in raw.splitlines() if l.startswith('data: {')] if stream else [json.loads(raw)]
                answer=''.join(c.get('delta',c.get('message',{})).get('content','') for v in values for c in v['choices'])
                assert answer=='续写'
    asyncio.run(run())
