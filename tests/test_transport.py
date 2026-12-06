"""Exercise real HTTP pool reuse and first-content delivery under concurrency."""
import asyncio
import json

import pytest

from aiohttp import DummyCookieJar, web
from aiohttp.test_utils import TestClient, TestServer

from shim import shim
from shim.transport import UPSTREAM

DS = "deepseek-v4.1-flash-1017"
KIMI = "kimi-k3.1-pro"
MODELS = (DS, KIMI, "legacy-model")


def configure(tmp_path, monkeypatch, url):
    key = tmp_path / "key"
    key.write_bytes(b"test-only-shared-key-for-binding!!")
    rules = tmp_path / "rules.json"
    rules.write_text(json.dumps({"model_routes": {m: url for m in MODELS}, "backend_bindings": {
        DS: {"target": "dynamo-contract", "namespace": "ds", "profile": "compat-v1",
             "version": "1", "endpoints": ["chat/completions", "responses", "messages"],
             "measured_usage": True, "responses_history": "shim", "session_affinity_header": "X-Session-ID"},
        KIMI: {"target": "router-contract", "namespace": "kimi", "profile": "official-first-v1",
               "version": "1", "endpoints": ["chat/completions", "responses", "messages"],
               "router_media_disabled": True, "responses_history": "shim"}}}))
    monkeypatch.setenv("SHIM_BINDING_TENANT", "test-tenant")
    monkeypatch.setenv("SHIM_BINDING_KEY_FILE", str(key))
    monkeypatch.setattr(shim, "RULES_PATH", str(rules))
    monkeypatch.setattr(shim, "_rc", {"mtime": 0.0, "rules": {}})
    return rules, key


def usage():
    return {"prompt_tokens": 10, "completion_tokens": 1, "total_tokens": 11,
            "prompt_tokens_details": {"cached_tokens": 3}}


def test_one_pool_reuses_connections_without_cookie_or_auth_leak(tmp_path, monkeypatch):
    async def run():
        seen = []

        async def upstream(request):
            body = await request.json()
            seen.append((request.transport, dict(request.headers), body["model"]))
            reply = web.json_response({"id": "chat-1", "object": "chat.completion", "created": 1,
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "OK"}, "finish_reason": "stop"}],
                "usage": usage()})
            reply.set_cookie("tenant_secret", "must-not-be-reused")
            return reply

        app = web.Application()
        app.router.add_post('/v1/chat/completions', upstream)
        async with TestServer(app) as backend:
            # localhost allows a normal CookieJar to accept the test cookie.
            configure(tmp_path, monkeypatch, f'http://localhost:{backend.port}')
            async with TestClient(TestServer(shim.create_app()), cookie_jar=DummyCookieJar()) as client:
                pool = client.server.app[UPSTREAM]
                for i, model in enumerate(MODELS * 2):
                    reply = await client.post('/v1/chat/completions', json={
                        'model': model, 'messages': [{'role': 'user', 'content': 'hello'}]},
                        headers={'Authorization': 'Bearer caller-' + str(i)})
                    assert reply.status == 200, await reply.text()
                    await reply.read()
                assert len({id(t) for t, _, _ in seen}) == 1
                assert all('Cookie' not in headers for _, headers, _ in seen)
                assert [h.get('Authorization') for _, h, m in seen if m == 'legacy-model'] == [
                    'Bearer caller-2', 'Bearer caller-5']
                assert all('Authorization' not in h for _, h, m in seen if m != 'legacy-model')
            assert pool.closed
    asyncio.run(run())


@pytest.mark.parametrize("path", ["chat/completions", "responses", "messages"])
def test_more_than_100_streams_receive_first_content_before_any_terminal(tmp_path, monkeypatch, path):
    async def run():
        release = asyncio.Event()

        async def upstream(request):
            body = await request.json()
            response = web.StreamResponse(headers={'Content-Type': 'text/event-stream'})
            await response.prepare(request)
            frame = {'id': 'chat-1', 'object': 'chat.completion.chunk', 'created': 1, 'model': body['model']}
            def encode(value):
                return ('data: ' + json.dumps(value) + '\n\n').encode()
            if path == 'chat/completions':
                begin = [{**frame, 'choices': [{'index': 0, 'delta': {'content': 'FIRST'}, 'finish_reason': None}]}]
                end = [{**frame, 'choices': [{'index': 0, 'delta': {}, 'finish_reason': 'stop'}]},
                       {**frame, 'choices': [], 'usage': usage()}]
            elif path == 'responses':
                begin = [{'type': 'response.created', 'response': {'id': 'resp_1', 'status': 'in_progress'}},
                         {'type': 'response.output_text.delta', 'delta': 'FIRST'}]
                end = [{'type': 'response.completed', 'response': {'id': 'resp_1', 'status': 'completed',
                    'output': [], 'usage': {'input_tokens': 10, 'output_tokens': 1, 'total_tokens': 11,
                                           'input_tokens_details': {'cached_tokens': 3}}}}]
            else:
                measured = {'input_tokens': 7, 'cache_read_input_tokens': 3,
                            'cache_creation_input_tokens': 0, 'output_tokens': 1}
                begin = [{'type': 'message_start', 'message': {'id': 'msg_1', 'usage': measured}},
                         {'type': 'content_block_start', 'index': 0, 'content_block': {'type': 'text', 'text': ''}},
                         {'type': 'content_block_delta', 'index': 0, 'delta': {'type': 'text_delta', 'text': 'FIRST'}}]
                end = [{'type': 'content_block_stop', 'index': 0},
                       {'type': 'message_delta', 'delta': {'stop_reason': 'end_turn'}, 'usage': measured},
                       {'type': 'message_stop'}]
            for value in begin:
                await response.write(encode(value))
            await release.wait()
            for value in end:
                await response.write(encode(value))
            if path == 'chat/completions':
                await response.write(b'data: [DONE]\n\n')
            return response

        app = web.Application()
        app.router.add_post('/v1/' + path, upstream)
        async with TestServer(app) as backend:
            configure(tmp_path, monkeypatch, str(backend.make_url('/')).rstrip('/'))
            from aiohttp import TCPConnector
            async with TestClient(TestServer(shim.create_app()), connector=TCPConnector(limit=0)) as client:
                async def first(i):
                    body = {'model': MODELS[i % 3], 'stream': True, 'max_tokens': 16}
                    if path == 'responses':
                        body.update(input='x' * 65536, store=False)
                    else:
                        body['messages'] = [{'role': 'user', 'content': 'x' * 65536}]
                    if path == 'chat/completions':
                        body['stream_options'] = {'include_usage': True}
                    response = await client.post('/v1/' + path, json=body)
                    assert response.status == 200, await response.text()
                    data = b''
                    while b'FIRST' not in data:
                        chunk = await response.content.readuntil(b'\n\n')
                        assert chunk
                        data += chunk
                    return response
                try:
                    async def open_streams():
                        # Keep every stream active, while avoiding a single burst larger
                        # than the test server's OS-dependent listen backlog.
                        responses = []
                        for offset in range(0, 144, 36):
                            responses.extend(await asyncio.gather(*(first(i) for i in range(offset, offset + 36))))
                        return responses
                    responses = await asyncio.wait_for(open_streams(), 15)
                    healthy = await client.get('/shim_health')
                    assert healthy.status == 200
                    await healthy.read()
                finally:
                    release.set()
                for response in responses:
                    tail = await response.read()
                    assert {'chat/completions': b'[DONE]', 'responses': b'response.completed',
                            'messages': b'message_stop'}[path] in tail
    asyncio.run(run())
