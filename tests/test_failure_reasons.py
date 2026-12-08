"""Exercise diagnostic capture through the real gateway without changing wire errors."""
import asyncio
import json
from pathlib import Path
import time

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
                    body.update(input='private-prompt', store=False, reasoning={'effort': 'medium'})
                else:
                    body['messages'] = [{'role': 'user', 'content': 'private-prompt'}]
                    if api == 'messages':
                        body.update(max_tokens=128, output_config={'effort': 'medium'})
                    else:
                        body['reasoning_effort'] = 'medium'
                # Unknown effort is normalized; disabling Kimi thinking still fails locally.
                bad = {**body, 'thinking': {'type': 'disabled'}}
                headers = {'Authorization': 'Bearer private-client-key', 'X-New-Api-Request-Id': 'outer-123'}
                denied = await client.post('/v1/' + api, json=bad, headers=headers)
                assert denied.status == 400
                await denied.read()
                assert not reached
                first, text = await records(client, 1)
                assert first[0]['stage'] == 'request_prepare'
                assert first[0]['error']['param'] == 'thinking'
                assert first[0]['request_id'] == denied.headers['x-request-id']
                assert first[0]['correlation_ids']['x-new-api-request-id'] == 'outer-123'
                assert first[0]['request_shape']['api'] == api
                assert first[0]['upstream_request_shape'] is None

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
                assert row['request_shape']['body_type'] == 'object'
                assert row['upstream_request_shape']['body_type'] == 'object'
                assert not any(secret in text + public for secret in
                               ('private-prompt', 'private-upstream-key', 'private-client-key', 'private-backend-input'))

                streamed = await client.post('/v1/' + api, json={**body, 'stream': True}, headers=headers)
                public = await streamed.text()
                assert streamed.status == 200 and 'must be positive' not in public
                assert [wire['stream'] for wire in reached] == [False, True]
                for wire in reached:
                    if api == 'chat/completions':
                        assert wire['reasoning_effort'] == 'max'
                    elif api == 'responses':
                        assert wire['reasoning']['effort'] == 'max'
                    else:
                        assert wire['output_config']['effort'] == 'max'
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
                assert 'shim_failure_reason_retention_seconds 604800' in text
                assert 'shim_failure_reason_max_bytes 1073741824' in text
    asyncio.run(run())


def test_content_shape_distinguishes_router_failures_without_changing_requests(tmp_path, monkeypatch, rust_environment):
    directory = tmp_path / 'reasons'
    monkeypatch.setenv('SHIM_FAILURE_REASON_DIR', str(directory))
    reached = []

    async def backend(request):
        body = await request.json()
        reached.append(body)
        if body['messages'][-1]['content'] == 'valid-private-text':
            return web.json_response({'id': 'ok', 'choices': [{'message': {'content': 'OK'}, 'finish_reason': 'stop'}]})
        return web.json_response({'error': {'type': 'invalid_request_error', 'message':
            'Failed to deserialize the JSON body into the target type: messages[1]: invalid user message content: '
            'data did not match any variant of untagged enum UserMessageContent'}}, status=400)

    async def run():
        app = web.Application()
        app.router.add_post('/v1/chat/completions', backend)
        async with TestServer(app) as upstream:
            monkeypatch.setattr(shim, 'rules', lambda: {
                'model_routes': {'kimi-k3.1-pro': str(upstream.make_url('/')).rstrip('/')},
                'backend_bindings': {'kimi-k3.1-pro': {**binding(), 'profile': 'official-first-v1'}}})
            async with RustClient({}) as client:
                client.reason_directory = directory
                for i, (content, field, actual) in enumerate([
                    (None, 'messages[1].content', 'null'),
                    ({'text': 'private-prompt'}, 'messages[1].content', 'object'),
                    ([{'type': 'input_audio', 'input_audio': {'data': 'private-audio', 'format': 'wav'}}], 'messages[1].content[0].type', 'string'),
                    ([{'type': 'text', 'text': 42}], 'messages[1].content[0].text', 'number'),
                ], 1):
                    body = {'model': 'kimi-k3.1-pro', 'reasoning_effort': 'low', 'messages': [
                        {'role': 'developer', 'content': 'private-system'}, {'role': 'user', 'content': content}]}
                    response = await client.post('/v1/chat/completions', json=body)
                    assert response.status == 400
                    public = await response.text()
                    assert reached[-1]['messages'][1]['content'] == content
                    assert reached[-1]['messages'][0]['role'] == 'system'
                    found, text = await records(client, i)
                    row = found[-1]
                    for name in ('request_shape', 'upstream_request_shape'):
                        assert row[name]['findings'][0]['path'] == field
                        assert row[name]['findings'][0]['actual_type'] == actual
                        assert len(json.dumps(row[name], separators=(',', ':')).encode()) <= 8192
                    before = next(x for x in row['request_shape']['entries'] if x['path'] == 'messages[0]')
                    after = next(x for x in row['upstream_request_shape']['entries'] if x['path'] == 'messages[0]')
                    assert before['role'] == 'developer' and after['role'] == 'system'
                    assert 'private-' not in text + public
                response = await client.post('/v1/chat/completions', json={
                    'model': 'kimi-k3.1-pro', 'reasoning_effort': 'low',
                    'messages': [{'role': 'user', 'content': 'valid-private-text'}]})
                assert response.status == 200
                await response.read()
                await asyncio.sleep(.08)
                found, _ = await records(client, 4)
                assert len(found) == 4  # successful requests do not acquire a log record
    asyncio.run(run())


async def budget_metrics(client, **expected):
    for _ in range(150):
        async with await client.get('/metrics') as response:
            assert response.status == 200
            metrics = dict(line.split() for line in (await response.text()).splitlines()
                           if line.startswith('shim_failure_reason_'))
        if all(metrics.get('shim_failure_reason_' + k) == str(v) for k, v in expected.items()):
            return
        await asyncio.sleep(.02)
    raise AssertionError(f'expected {expected}, got {metrics}')


@pytest.fixture
def reason_budget(tmp_path, monkeypatch, rust_environment):
    directory = tmp_path / 'reasons'
    directory.mkdir(mode=0o700)
    monkeypatch.setenv('SHIM_FAILURE_REASON_DIR', str(directory))
    monkeypatch.setenv('SHIM_FAILURE_LOG_ENABLE', '0')
    monkeypatch.setattr(shim, 'rules', lambda: {
        'model_routes': {'model': 'http://127.0.0.1:9'},
        'backend_bindings': {'model': binding()},
    })
    return directory


async def emit_failure(client):
    async with await client.post('/v1/chat/completions', data=b'{',
                                 headers={'Content-Type': 'application/json'}) as response:
        assert response.status == 400
        await response.read()


@pytest.mark.parametrize('mib', [None, '1', '32', '1024', '', '0', '+32', '32 ', '32MiB',
                                 '1025', '18446744073709551616', '\udcff'])
def test_reason_budget_parsing_and_metrics(mib, reason_budget, monkeypatch):
    if mib is None:
        monkeypatch.delenv('SHIM_FAILURE_REASON_MAX_MIB', raising=False)
    else:
        monkeypatch.setenv('SHIM_FAILURE_REASON_MAX_MIB', mib)
    configured = {None: 1024, '1': 1, '32': 32, '1024': 1024}.get(mib, 0)

    async def run():
        async with RustClient({}) as client:
            await emit_failure(client)
            await budget_metrics(client, max_bytes=configured << 20, persistent=1,
                                 writer_available=int(configured != 0), written_total=int(configured != 0),
                                 dropped_total=int(configured == 0), write_errors_total=int(configured == 0))
            assert bool(list(reason_budget.glob('failure-*.jsonl'))) == bool(configured)
            if not configured:
                assert not list(reason_budget.iterdir())
                stderr = Path(client.log.name).read_text()
                assert 'SHIM_FAILURE_REASON_MAX_MIB must be a decimal integer' in stderr
                assert '[shim failure]' not in stderr
    asyncio.run(run())


@pytest.mark.parametrize('preexisting_bytes', [(32 << 20) + 1, 32 << 20])
def test_reason_budget_preserves_overlimit_store_but_rotates_at_limit(
        preexisting_bytes, reason_budget, monkeypatch):
    monkeypatch.setenv('SHIM_FAILURE_REASON_MAX_MIB', '32')
    # Recognizable, nonexpired sparse segment. Startup must not silently evict it.
    segment = reason_budget / f'failure-{int(time.time())}-{"0" * 32}.jsonl'
    with segment.open('wb') as file:
        file.write(b'preserve me\n')
        file.truncate(preexisting_bytes)
    segment.chmod(0o600)
    over = preexisting_bytes > 32 << 20

    async def run():
        async with RustClient({}) as client:
            assert segment.stat().st_size == preexisting_bytes
            await emit_failure(client)
            await budget_metrics(client, max_bytes=32 << 20, writer_available=int(not over),
                                 written_total=int(not over), dropped_total=int(over),
                                 write_errors_total=int(over), pruned_files_total=int(not over),
                                 pruned_bytes_total=0 if over else preexisting_bytes)
            if over:
                assert list(reason_budget.glob('failure-*.jsonl')) == [segment]
                assert segment.stat().st_size == preexisting_bytes
                with segment.open('rb') as file:
                    assert file.readline() == b'preserve me\n'
                stderr = Path(client.log.name).read_text()
                assert 'existing failure reason files exceed the configured budget' in stderr
                assert '[shim failure]' not in stderr
            else:
                assert not segment.exists()
                segments = list(reason_budget.glob('failure-*.jsonl'))
                assert len(segments) == 1 and 0 < segments[0].stat().st_size <= 32 << 20
    asyncio.run(run())
