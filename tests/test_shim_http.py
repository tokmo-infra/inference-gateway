import asyncio
from aiohttp import web
from aiohttp.test_utils import TestServer

from gateway_testkit import RustClient, binding


def test_gateway_http_alias_stream_and_field_level_error(rust_environment):
    seen = []

    async def upstream(request):
        body = await request.json()
        seen.append(body)
        assert 'X-Dynamo-Session-ID' not in request.headers
        if body.get('max_tokens') == 1:
            return web.Response(body=b'data: {"choices":[]}\n\ndata: [DONE]\n\n', content_type='text/event-stream')
        if body.get('top_p') == 'invalid':
            return web.json_response({'error': {'message': 'private implementation', 'param': 'top_p'}}, status=400)
        return web.Response(body=b'data: {"choices":[{"index":0,"delta":{"content":"OK"},"finish_reason":"stop"}]}\n\ndata: [DONE]\n\n', content_type='text/event-stream')

    async def run():
        app = web.Application()
        app.router.add_post('/v1/chat/completions', upstream)
        async with TestServer(app) as mock:
            rules = {'model_alias': {'short': 'test-model'},
                     'model_routes': {'test-model': str(mock.make_url('/')).rstrip('/')},
                     'backend_bindings': {'test-model': binding()}}
            async with RustClient(rules) as gateway:
                healthy = await gateway.get('/shim_health')
                assert (await healthy.json())['ok'] is True
                reply = await gateway.post('/v1/chat/completions', json={'model': 'short', 'messages': [], 'stream': True},
                                           headers={'X-Dynamo-Session-ID': 'untrusted'})
                assert reply.status == 200 and await reply.read() == b'data: {"choices":[{"index":0,"delta":{"content":"OK"},"finish_reason":"stop"}]}\n\ndata: [DONE]\n\n'
                truncated = await gateway.post('/v1/chat/completions', json={
                    'model': 'short', 'messages': [], 'stream': True, 'max_tokens': 1})
                data = await truncated.read()
                assert b'"error"' in data and b'[DONE]' not in data
                failed = await gateway.post('/v1/chat/completions', json={'model': 'short', 'messages': [], 'top_p': 'invalid'})
                assert failed.status == 400
                error = (await failed.json())['error']
                assert error['param'] == 'top_p' and error['request_id']
                assert 'private implementation' not in error['message']
        assert [body['model'] for body in seen] == ['test-model'] * 3

    asyncio.run(run())
