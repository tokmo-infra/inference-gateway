"""Exercise diagnostic capture through the real gateway without changing wire errors."""
import asyncio
import json
from pathlib import Path

import pytest
from aiohttp import web
from aiohttp.test_utils import TestServer
from shim import shim
from test_rust_http import RustClient
from test_rust_runtime import binding, rust_environment  # noqa: F401


async def records(client, count):
    for _ in range(150):
        stderr = Path(client.log.name).read_text()
        directory = getattr(client, 'reason_directory', None)
        if directory:
            text = ''.join(p.read_text() for p in sorted(directory.glob('failure-*.jsonl')))
            found = [json.loads(line) for line in text.splitlines(keepends=True) if line.endswith('\n')]
            assert '[shim failure] ' not in stderr  # no copy with unrelated journal retention
            assert directory.stat().st_mode & 0o777 == 0o700
        else:
            text = stderr
            found = [json.loads(line.split('[shim failure] ', 1)[1])
                     for line in text.splitlines(keepends=True) if line.endswith('\n') and '[shim failure] ' in line]
        if len(found) >= count:
            return found, text
        await asyncio.sleep(.02)
    raise AssertionError(f'expected {count} failure-reason records')


@pytest.mark.parametrize('api', ['chat/completions', 'responses', 'messages'])
@pytest.mark.parametrize('persistent', [False, True])
def test_local_and_upstream_reasons_are_preserved_privately(api, persistent, tmp_path, monkeypatch, rust_environment):
    reached = []
    directory = tmp_path / 'reasons' if persistent else None
    if directory:
        monkeypatch.setenv('SHIM_FAILURE_REASON_DIR', str(directory))
    else:
        monkeypatch.delenv('SHIM_FAILURE_REASON_DIR', raising=False)
    parameter = 'max_output_tokens' if api == 'responses' else 'max_tokens'

    async def backend(request):
        body = await request.json()
        reached.append(body)
        error = {'error': {'type': 'invalid_request_error', 'code': 'invalid_value',
                           'param': parameter, 'message': parameter + " must be positive; input_value='private-prompt'",
                           'api_key': 'private-upstream-key'},
                 'input': 'private-backend-input'}
        if body.get('stream'):
            return web.Response(text='event: error\ndata: ' + json.dumps(error) + '\n\n',
                                content_type='text/event-stream', headers={'X-Request-Id': 'engine-stream-123'})
        return web.json_response(error, status=400, headers={'X-Request-Id': 'engine-123'})

    async def run():
        app = web.Application()
        app.router.add_post('/v1/' + api, backend)
        async with TestServer(app) as upstream:
            rules = {'model_routes': {'kimi-k3.1-pro': str(upstream.make_url('/')).rstrip('/')},
                     'backend_bindings': {'kimi-k3.1-pro': {**binding(), 'profile': 'official-first-v1'}}}
            monkeypatch.setattr(shim, 'rules', lambda: rules)
            async with RustClient({}) as client:
                client.reason_directory = directory
                body = {'model': 'kimi-k3.1-pro', 'stream': False}
                if api == 'responses':
                    body.update(input='private-prompt', store=False, reasoning={'effort': 'low'})
                    bad = {**body, 'reasoning': {'effort': 'medium'}}
                else:
                    body['messages'] = [{'role': 'user', 'content': 'private-prompt'}]
                    if api == 'messages':
                        body.update(max_tokens=128, output_config={'effort': 'low'})
                        bad = {**body, 'output_config': {'effort': 'medium'}}
                    else:
                        body['reasoning_effort'] = 'low'
                        bad = {**body, 'reasoning_effort': 'medium'}
                headers = {'Authorization': 'Bearer private-client-key', 'X-New-Api-Request-Id': 'outer-123'}
                denied = await client.post('/v1/' + api, json=bad, headers=headers)
                assert denied.status == 400
                await denied.read()
                assert not reached
                first, text = await records(client, 1)
                assert first[0]['stage'] == 'request_prepare'
                assert first[0]['error']['param']
                assert first[0]['request_id'] == denied.headers['x-request-id']
                assert first[0]['correlation_ids']['x-new-api-request-id'] == 'outer-123'

                rejected = await client.post('/v1/' + api, json=body, headers=headers)
                public = await rejected.text()
                assert rejected.status == 400 and 'must be positive' not in public
                actual, text = await records(client, 2)
                row = actual[-1]
                assert row['stage'] == 'upstream_http_error'
                assert row['upstream_status'] == row['status'] == 400
                assert row['http_status'] == 400
                assert row['upstream_request_id'] == 'engine-123'
                assert row['error']['param'] == parameter
                assert 'must be positive' in row['error']['message']
                assert row['request_body_recorded'] is False
                assert not any(secret in text + public for secret in
                               ('private-prompt', 'private-upstream-key', 'private-client-key', 'private-backend-input'))

                streamed = await client.post('/v1/' + api, json={**body, 'stream': True}, headers=headers)
                public = await streamed.text()
                assert streamed.status == 200 and 'must be positive' not in public
                actual, text = await records(client, 3)
                row = actual[-1]
                assert row['stage'] == 'stream' and row['status'] == 502 and row['upstream_status'] == 200
                assert row['http_status'] == 200
                assert row['error']['param'] == parameter
                assert 'must be positive' in row['error']['message']
                # Unknown upstream SSE envelope fields retain their existing wire
                # behavior. The new diagnostic record must not archive them.
                assert 'private-' not in text
                assert 'private-prompt' not in public and 'private-upstream-key' not in public
                metrics = await client.get('/metrics')
                text = await metrics.text()
                assert 'shim_failure_reason_written_total 3' in text
                assert 'shim_failure_reason_dropped_total 0' in text
                assert 'shim_failure_reason_write_errors_total 0' in text
                assert f'shim_failure_reason_persistent {int(persistent)}' in text
                assert 'shim_failure_reason_writer_available 1' in text
                assert 'shim_failure_reason_retention_seconds 86400' in text
                assert 'shim_failure_reason_max_bytes 1073741824' in text
    asyncio.run(run())
