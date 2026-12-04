import asyncio
import json

from aiohttp import web
from aiohttp.test_utils import TestClient, TestServer

from inference_gateway import server
from inference_gateway.routing import pick_pool, route_for


def test_rendezvous_add_remove_and_alias_case():
    two = ['http://loopback:1', 'http://loopback:2']
    extra = 'http://loopback:3'
    for i in range(100):
        key = str(i)
        selected = pick_pool(two, key)
        assert pick_pool(two[::-1], key) == selected
        assert pick_pool([*two, extra], key) in (selected, extra)
        assert route_for('MODEL', {'model_routes': {'model': two}}, key, default_upstream='unused') == selected


def test_gateway_http_alias_stream_and_field_level_error(tmp_path, monkeypatch):
    rules = tmp_path / 'rules.json'
    monkeypatch.setattr(server, 'RULES_PATH', str(rules))
    monkeypatch.setattr(server, '_rc', {'mtime': 0.0, 'rules': {}})
    monkeypatch.delenv('SHIM_MEDIA_ENABLE', raising=False)
    seen = []

    async def upstream(request):
        body = await request.json()
        seen.append(body)
        assert 'X-Dynamo-Session-ID' not in request.headers
        if body.get('top_p') == 'invalid':
            return web.json_response({'error': {'message': 'private implementation', 'param': 'top_p'}}, status=400)
        return web.Response(body=b'data: {"choices":[]}\n\ndata: [DONE]\n\n', content_type='text/event-stream')

    async def run():
        app = web.Application()
        app.router.add_post('/v1/chat/completions', upstream)
        async with TestServer(app) as mock:
            rules.write_text(json.dumps({'model_alias': {'short': 'test-model'},
                'model_routes': {'test-model': str(mock.make_url('/')).rstrip('/')}}))
            async with TestClient(TestServer(server.create_app(), handler_cancellation=True)) as gateway:
                healthy = await gateway.get('/shim_health')
                assert (await healthy.json())['ok'] is True
                reply = await gateway.post('/v1/chat/completions', json={'model': 'short', 'messages': [], 'stream': True},
                                           headers={'X-Dynamo-Session-ID': 'untrusted'})
                assert reply.status == 200 and await reply.read() == b'data: {"choices":[]}\n\ndata: [DONE]\n\n'
                failed = await gateway.post('/v1/chat/completions', json={'model': 'short', 'messages': [], 'top_p': 'invalid'})
                assert failed.status == 400
                error = (await failed.json())['error']
                assert error['param'] == 'top_p' and error['request_id']
                assert 'private implementation' not in error['message']
        assert [body['model'] for body in seen] == ['test-model', 'test-model']

    asyncio.run(run())
