"""Actual Rust lifecycle, shared pool isolation and overloaded/cancelled streams."""
import asyncio
import json
import os
import socket
import subprocess
from pathlib import Path
import pytest
from aiohttp import web
from aiohttp.test_utils import TestServer
from shim import shim
from test_rust_http import RustClient

@pytest.fixture
def rust_environment(tmp_path, monkeypatch):
    if not os.getenv('RUST_SHIM_BINARY'):
        pytest.skip('set RUST_SHIM_BINARY to the compiled Rust gateway')
    key = tmp_path / 'binding.key'
    key.write_bytes(b'k' * 32)
    monkeypatch.setenv('SHIM_BINDING_KEY_FILE', str(key))
    monkeypatch.setenv('SHIM_BINDING_TENANT', 'test-tenant')

def binding(target='router-contract', namespace='one', **values):
    return dict(target=target, namespace=namespace, profile='compat-v1', version='1',
        endpoints=['chat/completions','responses','messages'], router_media_disabled=True,
        responses_history='shim' if target=='dynamo-contract' else 'stateless',
        measured_usage=target=='dynamo-contract', **values)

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
            monkeypatch.setattr(shim,'rules',lambda:rules)
            async with RustClient({}) as client:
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
            monkeypatch.setattr(shim,'rules',lambda:rules)
            async with RustClient({}) as client:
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
            monkeypatch.setattr(shim,'rules',lambda:rules)
            async with RustClient({}) as client:
                async def send():
                    return await client.post('/v1/chat/completions',json={'model':'model','messages':[],'stream':True})
                active=await asyncio.gather(*(send() for _ in range(8)))
                for response in active:assert b'OK' in await response.content.readany()
                health=await client.get('/shim_health');assert (await health.json())['inflight']==8
                rejection=await send();assert rejection.status==429;await rejection.read()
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
            monkeypatch.setattr(shim,'rules',lambda:rules)
            async with RustClient({}) as client:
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
        monkeypatch.setattr(shim,'rules',lambda:rules)
        async with RustClient({}) as client:
            url=str(client.session._base_url).rstrip('/')
            result=tmp_path/'capacity.json'
            await asyncio.to_thread(subprocess.run,[str(probe),'--mode','client','--threads','2','--url',url,
                '--concurrency','128','--ramp-seconds','0.5','--output',str(result)],check=True,stdout=log,stderr=subprocess.STDOUT,timeout=15)
            value=json.loads(result.read_text());assert value['passed'] and value['success']==128 and value['peak_inflight']==128
            assert value['ttft_seconds']['p99']<1
    try:asyncio.run(run())
    finally:proc.terminate();proc.wait(timeout=5);log.close()
