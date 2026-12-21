import asyncio
import base64
import json
import os

from aiohttp import web
from aiohttp.test_utils import TestServer

from gateway_testkit import RustClient


async def records(directory, count):
    for _ in range(200):
        found = []
        for path in sorted(directory.glob('failures.jsonl*'), reverse=True):
            for line in path.read_text().splitlines(keepends=True):
                if line.endswith('\n'):
                    found.append(json.loads(line))
        if len(found) >= count:
            return found
        await asyncio.sleep(.02)
    raise AssertionError(f'expected {count} records, found {len(found)}')


def test_rust_failure_records_body_correlation_stages_and_no_success(tmp_path, monkeypatch, rust_environment):
    directory = tmp_path / 'rust'
    directory.mkdir(mode=0o700)
    monkeypatch.setenv('SHIM_FAILURE_LOG_DIR', str(directory))
    monkeypatch.setenv('SHIM_FAILURE_LOG_NODE', '61-local-test')
    monkeypatch.setenv('SHIM_FAILURE_LOG_BODY_MIB', '1')
    monkeypatch.setenv('SHIM_FAILURE_LOG_MEMORY_MIB', '8')

    async def backend(request):
        body = await request.json()
        if body.get('stream'):
            reply = web.StreamResponse(headers={'Content-Type': 'text/event-stream'})
            await reply.prepare(request)
            await reply.write(b'data: {"choices":[{"index":0,"delta":{"content":"partial"},"finish_reason":null}]}\n\n')
            request.transport.abort()
            return reply
        if body['messages'][0]['content'] == 'ok':
            return web.json_response({'id': 'ok', 'choices': []})
        return web.json_response({'error': {'message': 'native validation error', 'param': 'temperature',
                                            'api_key': 'private-upstream-key'}}, status=400,
                                 headers={'X-Request-Id': 'engine-123'})

    async def go():
        app = web.Application(client_max_size=4 << 20)
        app.router.add_post('/v1/chat/completions', backend)
        async with TestServer(app) as upstream:
            rules = {'model_routes': {'model': str(upstream.make_url('/')).rstrip('/')},
                     'backend_bindings': {'model': {'target': 'legacy', 'namespace': 'model',
                         'profile': 'compat-v1', 'version': '1', 'media_owner': 'backend',
                         'endpoints': ['chat/completions']}}}
            async with RustClient(rules) as client:
                headers = {'X-New-Api-Request-Id': 'outer-123', 'X-Channel-Id': '3', 'X-Token-Name': 'qiniu',
                           'Authorization': 'Bearer private-header', 'Cookie': 'private-cookie'}
                uri = '/v1/chat/completions'
                base = {'model': 'model', 'messages': [{'role': 'user', 'content': 'ok'}]}
                ok = await client.post(uri, json=base, headers=headers)
                assert ok.status == 200
                await ok.read()
                assert not (directory / 'failures.jsonl').read_text()
                bad = {**base, 'temperature': .2, 'messages': [{'role': 'user', 'content': 'repro payload'}],
                       'debug': {'api_key': 'private-body-key', 'url': 'https://example.invalid/media?sig=private-url'}}
                denied = await client.post(uri + '?private-query=1', json=bad, headers=headers)
                assert denied.status == 400
                rid = denied.headers['X-Request-Id']
                client_error = await denied.read()
                malformed = b'{"api_key":"private-malformed"'
                invalid = await client.post(uri, data=malformed)
                malformed_id = invalid.headers['X-Request-Id']
                assert invalid.status == 400
                await invalid.read()
                over = await client.post(uri, json={**bad, 'padding': 'x' * 1048576})
                assert over.status == 400
                await over.read()
                broken = await client.post(uri, json={**bad, 'stream': True})
                assert broken.status == 200
                stream_body = await broken.read()
                actual = await records(directory, 4)
                assert len(actual) == 4
                first = next(row for row in actual if row['request_id'] == rid)
                assert first['status'] == first['http_status'] == first['upstream_status'] == 400
                assert first['path'] == uri and first['node'] == '61-local-test'
                assert first['upstream_request_id'] == 'engine-123'
                assert first['request_headers']['x-new-api-request-id'] == ['outer-123']
                assert first['request_headers']['x-token-name'] == ['qiniu']
                assert json.loads(base64.b64decode(first['request_body_b64'])) == bad
                assert base64.b64decode(first['response_body_b64']) == client_error
                assert json.loads(base64.b64decode(first['upstream_body_b64']))['error']['api_key'] == 'private-upstream-key'
                assert base64.b64decode(first['request_headers_b64']['authorization'][0]) == b'Bearer private-header'
                assert base64.b64decode(first['request_headers_b64']['cookie'][0]) == b'private-cookie'
                assert first['request_uri'] == uri + '?private-query=1'
                assert {row['request_body_capture'] for row in actual} == {'captured', 'over_limit'}
                invalid_record = next(row for row in actual if row['request_id'] == malformed_id)
                assert base64.b64decode(invalid_record['request_body_b64']) == malformed
                stream = next(row for row in actual if row['http_status'] == 200)
                assert stream['status'] == 502 and stream['stage'] == 'stream'
                assert base64.b64decode(stream['response_body_b64']) == stream_body
                assert os.stat(directory / 'failures.jsonl').st_mode & 0o777 == 0o600

    asyncio.run(go())
