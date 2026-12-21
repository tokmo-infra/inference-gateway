"""Actual Rust lifecycle, shared pool isolation and overloaded/cancelled streams."""
import asyncio
import json
import os
import socket
import subprocess
from pathlib import Path
from aiohttp import web
from aiohttp.test_utils import TestServer

from gateway_testkit import RustClient, binding


def test_stream_transport_failure_logs_categories_without_payload(rust_environment, monkeypatch):
    async def backend(request):
        await request.read()
        response=web.StreamResponse(headers={'content-type':'text/event-stream'})
        await response.prepare(request)
        await response.write(b'data: {"choices":[{"index":0,"delta":{"content":"first"},"finish_reason":null}]}\n\n')
        await asyncio.sleep(.05)
        request.transport.abort()
        return response
    async def run():
        app=web.Application();app.router.add_post('/v1/chat/completions',backend)
        async with TestServer(app) as upstream:
            rules={'model_routes':{'model':str(upstream.make_url('/')).rstrip('/')},'backend_bindings':{'model':binding()}}
            async with RustClient(rules) as client:
                response=await client.post('/v1/chat/completions?secret=private-query',json={
                    'model':'model','messages':[{'role':'user','content':'private-prompt'}],'stream':True},
                    headers={'Authorization':'Bearer private-client-key'})
                data=await response.text()
                assert response.status==200 and 'first' in data and '"error"' in data
                assert '[DONE]' not in data
                await asyncio.sleep(.05)
                client.log.flush();client.log.seek(0);log=client.log.read()
                assert '[shim transport]' in log and 'stage=upstream_read' in log
                assert 'request_id='+response.headers['x-request-id'] in log
                assert all(secret not in log+data for secret in ('private-query','private-prompt','private-client-key'))
    asyncio.run(run())

def test_shared_pool_scopes_and_hot_reload(rust_environment, monkeypatch):
    seen=[]
    async def backend(request):
        body=await request.json()
        seen.append((body,dict(request.headers)))
        return web.json_response({'id':'r','choices':[{'message':{'content':'OK'},'finish_reason':'stop'}],
            'usage':{'prompt_tokens':10,'completion_tokens':1,'total_tokens':11,'prompt_tokens_details':{'cached_tokens':3}}})
    async def run():
        app=web.Application();app.router.add_post('/v1/chat/completions',backend)
        async with TestServer(app) as upstream:
            url=str(upstream.make_url('/')).rstrip('/')
            rules={'model_alias':{'alias-a':'model-a'},'model_routes':{'model-a':url,'model-b':url},
                'backend_bindings':{'model-a':binding('dynamo-contract','one',session_affinity_header='X-Session-ID'),
                                    'model-b':binding('router-contract','two')}}
            async with RustClient(rules) as client:
                async def send(i):
                    model='alias-a' if i%2==0 else 'model-b'
                    response=await client.post('/v1/chat/completions',json={'model':model,'messages':[], 'cache_salt':'client-salt'},
                        headers={'X-Session-ID':f'session-{i%4}','X-Tenant-ID':'spoofed','X-Dynamo-Session-ID':'spoofed','Authorization':'Bearer client-secret'})
                    assert response.status==200,await response.text()
                    await response.read()
                await asyncio.gather(*(send(i) for i in range(128)))
                assert len(seen)==128
                scopes=set();sessions=set()
                for body,headers in seen:
                    lower={k.lower():v for k,v in headers.items()}
                    assert 'authorization' not in lower and 'x-session-id' not in lower
                    assert 'spoofed' not in str(lower)
                    if body['model']=='model-a':
                        assert 'cache_salt' not in body
                        assert body['nvext']=={'require_measured_usage':True}
                        scopes.add(lower['x-tenant-id']);sessions.add(lower['x-dynamo-session-id'])
                    else:
                        assert body['cache_salt'].startswith('v1.')
                        assert 'x-dynamo-session-id' not in lower and 'x-tenant-id' not in lower
                assert len(scopes)==1 and len(sessions)==2
                path=Path(client.temp.name)/'rules.json'
                path.write_text('{invalid')
                await asyncio.sleep(2.2)
                await send(1)  # Invalid reload must retain the last valid snapshot.
                rules['backend_bindings']['model-a']['namespace']='changed'
                path.write_text(json.dumps(rules));await asyncio.sleep(2.2)
                await send(0)
                assert seen[-1][1].get('x-tenant-id',seen[-1][1].get('X-Tenant-ID')) not in scopes
    asyncio.run(run())

def test_stream_admission_and_cancellation_release_resources(rust_environment, monkeypatch):
    monkeypatch.setenv('SHIM_MAX_INFLIGHT','8')
    cancelled=[]
    async def backend(request):
        await request.json()
        response=web.StreamResponse(headers={'Content-Type':'text/event-stream'});await response.prepare(request)
        await response.write(b'data: {"choices":[{"index":0,"delta":{"content":"OK"},"finish_reason":null}]}\n\n')
        try:
            while True:
                await asyncio.sleep(.05);await response.write(b': ping\n\n')
        except (asyncio.CancelledError,ConnectionResetError):
            cancelled.append(1);raise
    async def run():
        app=web.Application();app.router.add_post('/v1/chat/completions',backend)
        async with TestServer(app,handler_cancellation=True) as upstream:
            rules={'model_routes':{'model':str(upstream.make_url('/')).rstrip('/')},'backend_bindings':{'model':binding()}}
            async with RustClient(rules) as client:
                async def send():
                    return await client.post('/v1/chat/completions',json={'model':'model','messages':[],'stream':True})
                active=await asyncio.gather(*(send() for _ in range(8)))
                for response in active:assert b'OK' in await response.content.readany()
                health=await client.get('/shim_health');assert (await health.json())['inflight']==8
                rejection = await send()
                assert rejection.status == 503
                assert (await rejection.json())['error']['code'] == 'gateway_capacity_exceeded'
                assert rejection.headers['Retry-After'] == '1'
                for response in active:response.close()
                for _ in range(100):
                    health=await client.get('/shim_health');state=await health.json()
                    if state['inflight']==0 and len(cancelled)==8:break
                    await asyncio.sleep(.02)
                assert state['inflight']==0 and len(cancelled)==8
                assert state['request_memory_bytes']==0 and state['stream_memory_bytes']==0
    asyncio.run(run())

def test_history_model_allowlist_is_enforced(rust_environment, monkeypatch):
    monkeypatch.setenv('SHIM_HISTORY_MODELS', 'other-model')
    seen=[]
    async def backend(request):
        seen.append(await request.json())
        return web.json_response({'id':'r','status':'completed','output':[],
            'usage':{'input_tokens':1,'output_tokens':0,'total_tokens':1,'input_tokens_details':{'cached_tokens':0}}})
    async def run():
        app=web.Application();app.router.add_post('/v1/responses',backend)
        async with TestServer(app) as upstream:
            rules={'model_routes':{'model':str(upstream.make_url('/')).rstrip('/')},
                'backend_bindings':{'model':binding('dynamo-contract')}}
            async with RustClient(rules) as client:
                response=await client.post('/v1/responses',json={'model':'model','input':'hello'})
                assert response.status==503;await response.read();assert not seen
                response=await client.post('/v1/responses',json={'model':'model','input':'hello','store':False})
                assert response.status==200;await response.read();assert len(seen)==1
    asyncio.run(run())

def test_capacity_probe_measures_content_and_full_overlap(rust_environment, monkeypatch, tmp_path):
    probe=Path(os.environ['RUST_SHIM_BINARY']).with_name('capacity-probe')
    assert probe.is_file(), 'build both Rust binaries before capacity validation'
    with socket.socket() as sock:
        sock.bind(('127.0.0.1',0));port=sock.getsockname()[1]
    log=(tmp_path/'probe.log').open('w')
    proc=subprocess.Popen([str(probe),'--mode','backend','--listen',f'127.0.0.1:{port}',
        '--threads','2','--hold-seconds','2','--interval-ms','50'],stdout=log,stderr=subprocess.STDOUT)
    async def run():
        rules={'model_routes':{'capacity-fixture':f'http://127.0.0.1:{port}'},'backend_bindings':{'capacity-fixture':binding()}}
        async with RustClient(rules) as client:
            url=str(client.session._base_url).rstrip('/')
            result=tmp_path/'capacity.json'
            await asyncio.to_thread(subprocess.run,[str(probe),'--mode','client','--threads','2','--url',url,
                '--concurrency','128','--ramp-seconds','0.5','--output',str(result)],check=True,stdout=log,stderr=subprocess.STDOUT,timeout=15)
            value=json.loads(result.read_text());assert value['passed'] and value['success']==128 and value['peak_inflight']==128
            assert value['ttft_seconds']['p99']<1
    try:asyncio.run(run())
    finally:proc.terminate();proc.wait(timeout=5);log.close()


def test_binding_parameter_reload_is_atomic_and_model_local(rust_environment, monkeypatch):
    """Two future models on one backend, including an alias and a bad live edit."""
    seen = []

    async def backend(request):
        seen.append(await request.json())
        return web.json_response({'choices': [{'message': {'content': 'OK'}, 'finish_reason': 'stop'}]})

    async def run():
        app = web.Application()
        app.router.add_post('/v1/chat/completions', backend)
        async with TestServer(app) as upstream:
            url = str(upstream.make_url('/')).rstrip('/')
            rules = {'model_alias': {'preview': 'future-a'},
                     'model_routes': {'future-a': url, 'future-b': url},
                     'backend_bindings': {'future-a': binding(), 'future-b': binding()}}
            async with RustClient(rules) as client:
                async def send(name, grade='xhigh', **controls):
                    response = await client.post('/v1/chat/completions', json={
                        'model': name, 'messages': [], 'reasoning_effort': grade, **controls})
                    assert response.status == 200, await response.text()
                    await response.read()
                    return seen[-1]

                async def change(policy):
                    target = rules['backend_bindings']['future-a']
                    if policy is None:
                        target.pop('parameter_policy')
                    else:
                        target['parameter_policy'] = policy
                    path = Path(client.temp.name) / 'rules.json'
                    tmp = path.with_suffix('.tmp')
                    tmp.write_text(json.dumps(rules))
                    tmp.replace(path)
                    await asyncio.sleep(2.3)

                fields = {'temperature': .6, 'top_k': 7}
                old = await send('preview', **fields)
                await change({'sampling': {'temperature': {'replace': .2}, 'top_p': {'default': .88}},
                              'supported_efforts': ['low', 'high'], 'none_effort': 'low',
                              'unsupported_effort': 'high'})
                changed = await send('preview', **fields)
                assert changed == dict(old, temperature=.2, top_p=.88, reasoning_effort='high')
                assert (await send('future-a', 'none'))['reasoning_effort'] == 'low'
                other = await send('future-b', **fields)
                assert other['temperature'] == .6 and other['reasoning_effort'] == 'xhigh'
                assert 'top_p' not in other
                response = await client.get('/shim_health')
                view = (await response.json())['model_policies']['future-a']
                assert view['parameter_policy']['none_effort'] == 'low'
                await change({'sampling': {'top_p': {'force': 1.2}}})
                assert await send('preview', **fields) == changed
                for temp_mode, k_mode in [('default', 'force'), ('force', 'default')]:
                    policy = {'sampling': {'temperature': {temp_mode: .3}, 'top_k': {k_mode: 40}}}
                    await change(policy)
                    current = await send('preview', **fields)
                    assert current == dict(old, temperature=.6 if temp_mode == 'default' else .3,
                                          top_k=7 if k_mode == 'default' else 40)
                    assert type(current['top_k']) is int
                    missing = await send('future-a')
                    assert missing == dict(old, temperature=.3, top_k=40)
                    assert type(missing['top_k']) is int
                    assert await send('future-b', **fields) == other
                    response = await client.get('/shim_health')
                    view = (await response.json())['model_policies']['future-a']
                    assert view['parameter_policy']['sampling'] == policy['sampling']
                await change({'sampling': {'top_k': {'force': 1.5}}})
                assert await send('preview', **fields) == current
                await change(None)
                assert await send('preview', **fields) == old
    asyncio.run(run())


def test_terminal_then_late_data_and_json_error(rust_environment, monkeypatch):
    async def backend(request):
        if not (await request.json()).get('stream'):
            return web.json_response({'error': {'message': 'private-debug-text'},
                                      'usage': {'prompt_tokens': 42}})
        response = web.StreamResponse(headers={'content-type': 'text/event-stream'})
        await response.prepare(request)
        await response.write(b'data: {"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}\n\ndata: [DONE]\n\n')
        await asyncio.sleep(.1)
        try:
            await response.write(b'data: {"error":"late"}\n\n')
        except ConnectionError:
            pass
        return response

    async def run():
        app = web.Application()
        app.router.add_post('/v1/chat/completions', backend)
        async with TestServer(app) as upstream:
            rules = {'model_routes': {'model': str(upstream.make_url('/')).rstrip('/')},
                     'backend_bindings': {'model': binding()}}
            async with RustClient(rules) as client:
                path = '/v1/chat/completions'
                r = await client.post(path, json={'model': 'model', 'stream': True, 'messages': []})
                data = await r.text()
                assert data.count('[DONE]') == 1 and data.rstrip().endswith('[DONE]')
                assert 'error' not in data
                r = await client.post(path, json={'model': 'model', 'messages': []})
                assert r.status == 502 and 'private-debug-text' not in await r.text()
    asyncio.run(run())
