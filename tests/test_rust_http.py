"""Additional checks against the pinned Router through the compiled gateway."""
import asyncio
import json

import pytest

import test_router_http as kimi
import test_dynamo_http as ds

from gateway_testkit import RustClient


@pytest.mark.parametrize('api,key', [('chat/completions','stop'),('messages','stop_sequences')])
def test_kimi_explicit_backend_stop_capacity(router_http, tmp_path, monkeypatch, api, key):
    kimi.configure(tmp_path, monkeypatch, router_http)
    rules=json.loads((tmp_path / 'rules.json').read_text())
    rules['backend_bindings']['kimi-k3.1-pro']['max_stop_sequences']=4
    async def run():
        async with RustClient(rules) as client:
            body=kimi.payload(api,False);body[key]=['s1','s2','s3','s4','s5']
            response=await client.post('/v1/'+api,json=body)
            assert response.status==400,await response.text()
            await response.read()
            body[key].pop()
            response=await client.post('/v1/'+api,json=body)
            assert response.status==200,await response.text()
            await response.read()
    asyncio.run(run())


@pytest.mark.parametrize('stream', (False, True))
def test_kimi_stateless_response_metadata(router_http, tmp_path, monkeypatch, stream):
    """Actual Router omits store and defaults tool_choice to none without tools."""
    kimi.configure(tmp_path, monkeypatch, router_http)

    async def run():
        async with RustClient() as client:
            reply = await client.post('/v1/responses', json=kimi.payload('responses', stream))
            raw = await reply.text()
            assert reply.status == 200, raw
            values = ([e['response'] for e in ds.events(raw) if 'response' in e]
                      if stream else [json.loads(raw)])
            assert values
            for response in values:
                assert response['tool_choice'] == 'auto'
                assert response['store'] is False
                assert response['background'] is False
                assert response['previous_response_id'] is None
                assert response['conversation'] is None
            terminal = values[-1]
            assert terminal['status'] == 'completed'
            assert terminal['usage']['input_tokens'] > 0
        assert terminal['usage']['input_tokens_details']['cached_tokens'] == 17
    asyncio.run(run())
