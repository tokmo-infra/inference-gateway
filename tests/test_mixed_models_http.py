"""One Shim listener, both real backends, and synthetic inference engines.

Exercise the checked-in mixed-model binding, not two isolated Shim instances.
These checks establish dispatch and wire isolation, never model capabilities.
"""
import asyncio
import base64
import io
import json
from pathlib import Path
import tempfile

import pytest
from aiohttp.test_utils import TestClient, TestServer
from PIL import Image

from shim import shim as server
from test_backend_handoff import worker
from test_dynamo_http import DS, PATHS, payload as ds_payload
from test_router_http import KIMI, payload as kimi_payload


@pytest.fixture
def mixed_models(dynamo_http, router_http, tmp_path, monkeypatch):
    sample = Path(__file__).resolve().parents[1] / 'configs/backend-bindings.loopback.json'
    rules = json.loads(sample.read_text())
    rules['model_alias']["kimi-k3.1-pro-highspeed"] = KIMI  # explicit test-only alias
    rules['model_routes'] = {DS: dynamo_http['url'], KIMI: router_http.url}
    config = tmp_path / 'rules.json'
    config.write_text(json.dumps(rules))
    key = tmp_path / 'scope.key'
    key.write_bytes(b'synthetic-mixed-model-key-32bytes!')
    monkeypatch.setenv('SHIM_BINDING_TENANT', 'isolated-test-tenant')
    monkeypatch.setenv('SHIM_BINDING_KEY_FILE', str(key))
    monkeypatch.setenv('SHIM_HISTORY_ENABLE', '1')
    monkeypatch.setenv('SHIM_HISTORY_NODE', 'local')
    monkeypatch.setenv('SHIM_HISTORY_IDENTITY', 'tenant-bearer')
    monkeypatch.setenv('SHIM_HISTORY_DIR', str(tmp_path / 'history'))
    monkeypatch.setenv('SHIM_HISTORY_CLUSTER_KEY_FILE', str(key))
    monkeypatch.delenv('SHIM_HISTORY_PEER_URL', raising=False)
    monkeypatch.delenv('SHIM_HISTORY_PEER_NODE', raising=False)
    monkeypatch.setenv('SHIM_MEDIA_SINGLE_TENANT', 'isolated-test-tenant')
    monkeypatch.setenv('SHIM_MEDIA_SCOPE_KEY_FILE', str(key))
    monkeypatch.setenv('SHIM_MEDIA_ENABLE', '0')
    monkeypatch.setattr(server, 'RULES_PATH', str(config))
    monkeypatch.setattr(server, '_rc', {'mtime': 0.0, 'rules': {}})
    (dynamo_http['root'] / 'case.json').write_text('{}')
    return dynamo_http, router_http


def calls(services):
    dynamo, router = services
    path = dynamo['root'] / 'requests.jsonl'
    return (len(path.read_text().splitlines()) if path.exists() else 0, len(router.calls))


def last_wire(services, model):
    dynamo, router = services
    return (json.loads((dynamo['root'] / 'requests.jsonl').read_text().splitlines()[-1])
            if model == DS else router.calls[-1][3])


def media_body(model, path, kind, url):
    body = (ds_payload if model == DS else kimi_payload)(path)
    if path == 'messages':
        mime, encoded = url.removeprefix('data:').split(';base64,') if url.startswith('data:') else ('', '')
        source = ({'type': 'base64', 'media_type': mime, 'data': encoded}
                  if mime else {'type': 'url', 'url': url})
        part = {'type': kind, 'source': source}
    elif path == 'responses':
        part = {'type': 'input_' + kind, kind + '_url': url}
    else:
        part = {'type': kind + '_url', kind + '_url': {'url': url}}
    body['input' if path == 'responses' else 'messages'] = [{'role': 'user', 'content': [part]}]
    return body


@pytest.mark.parametrize('path', PATHS)
@pytest.mark.parametrize('stream', (False, True))
def test_mixed_aliases_dispatch_controls_and_cache_scope(mixed_models, path, stream):
    async def run():
        async with TestClient(TestServer(server.create_app())) as client:
            scopes = []
            for model in (DS, KIMI, DS):
                body = (ds_payload if model == DS else kimi_payload)(path, stream)
                body['model'] = body['model'].upper()  # Both aliases are case-insensitive.
                body.update(temperature=.2 if model == DS else 1., top_p=.1 if model == DS else .95, cache_salt='untrusted')
                if path == 'messages':
                    if model == DS:
                        body['thinking'] = {'type': 'disabled'}
                    else:
                        body['output_config'] = {'effort': 'low'}
                elif path == 'responses':
                    body['reasoning'] = {'effort': 'none' if model == DS else 'low'}
                else:
                    body['reasoning_effort'] = 'none' if model == DS else 'low'
                before = calls(mixed_models)
                reply = await client.post('/v1/' + path, json=body, headers={
                    'X-Tenant-ID': 'untrusted', 'X-Dynamo-Session-ID': 'untrusted'})
                raw = await reply.text()
                assert reply.status == 200 and 'OK' in raw, raw
                after = calls(mixed_models)
                assert tuple(a - b for a, b in zip(after, before)) == ((1, 0) if model == DS else (0, 2))
                wire = last_wire(mixed_models, model)
                assert wire['model'] == model
                assert wire['temperature'] == pytest.approx(.2 if model == DS else 1)
                assert wire['top_p'] == pytest.approx(1 if model == DS else .95)
                if model == DS:
                    assert wire['chat_template_args']['enable_thinking'] is False
                    scope = wire['nvext']['cache_salt']
                    assert wire['nvext']['require_measured_usage'] is True
                else:
                    scope = wire['cache_salt']
                    assert 'nvext' not in wire
                    if path == 'chat/completions':
                        assert wire['reasoning_effort'] == 'low'
                    elif path == 'responses':
                        assert wire['reasoning']['effort'] == 'low'
                assert scope.startswith('v1.') and scope != 'untrusted'
                scopes.append(scope)
            assert scopes[0] == scopes[2] != scopes[1]
    asyncio.run(run())


def test_same_image_uses_distinct_model_profiles(mixed_models, monkeypatch):
    monkeypatch.setenv('SHIM_MEDIA_ENABLE', '1')
    original = io.BytesIO()
    Image.new('RGB', (1800, 1800), 'blue').save(original, 'PNG')
    raw = original.getvalue()
    url = 'data:image/png;base64,' + base64.b64encode(raw).decode()

    async def run():
        with tempfile.TemporaryDirectory(dir='/tmp') as temp:
            async with worker(Path(temp)) as sock:
                monkeypatch.setenv('SHIM_MEDIA_SOCKET', sock)
                async with TestClient(TestServer(server.create_app())) as client:
                    outputs = []
                    for model in (DS, KIMI, DS):
                        reply = await client.post('/v1/chat/completions',
                            json=media_body(model, 'chat/completions', 'image', url))
                        assert reply.status == 200, await reply.text()
                        await reply.read()
                        part = last_wire(mixed_models, model)['messages'][0]['content'][0]
                        output = base64.b64decode(part['image_url']['url'].split(',', 1)[1])
                        outputs.append(output)
                        if model == KIMI:
                            assert output == raw  # Native PNG must not acquire DS resizing.
                        else:
                            assert output != raw
                            with Image.open(io.BytesIO(output)) as converted:
                                assert max(converted.size) < 1800
                                red, green, blue = converted.convert('RGB').getpixel((converted.width // 2, converted.height // 2))
                                assert blue > 240 and red < 10 and green < 10
                    assert outputs[0] == outputs[2] != outputs[1]
    asyncio.run(run())


@pytest.mark.parametrize('model,path,kind,url,code', [
    *[(model, path, 'image', 'https://example.invalid/image.png', 'media_url_not_supported')
      for model in (DS, KIMI) for path in PATHS],
    *[(model, path, 'video', 'data:video/mp4;base64,eA==', 'video_not_supported')
      for model in (DS, KIMI) for path in PATHS if model == DS or path != 'chat/completions'],
])
def test_unsupported_media_rejected_before_either_backend(mixed_models, monkeypatch, model, path, kind, url, code):
    monkeypatch.setenv('SHIM_MEDIA_ENABLE', '1')

    async def run():
        with tempfile.TemporaryDirectory(dir='/tmp') as temp:
            async with worker(Path(temp)) as sock:
                monkeypatch.setenv('SHIM_MEDIA_SOCKET', sock)
                async with TestClient(TestServer(server.create_app())) as client:
                    before = calls(mixed_models)
                    reply = await client.post('/v1/' + path, json=media_body(model, path, kind, url))
                    raw = await reply.text()
                    assert reply.status == 400, raw
                    error = json.loads(raw)['error']
                    assert error['type'] == 'invalid_request_error'
                    assert error['message'] == code.replace('_', ' ')
                    if path != 'messages':
                        assert error['code'] == code
                    assert calls(mixed_models) == before
                    recovered = await client.post('/v1/' + path,
                        json=(ds_payload if model == DS else kimi_payload)(path))
                    assert recovered.status == 200, await recovered.text()
                    await recovered.read()
    asyncio.run(run())


def test_history_and_count_capabilities_stay_model_specific(mixed_models):
    async def run():
        async with TestClient(TestServer(server.create_app())) as client:
            first = await client.post('/v1/responses', json={**ds_payload('responses'),
                'input': 'remember DS-ONLY-1927', 'store': True})
            value = await first.json()
            assert first.status == 200 and value['store'] is True, value
            parent = value['id']
            first_kimi = await client.post('/v1/responses', json={**kimi_payload('responses'),
                'input': 'KIMI-ONLY-6641', 'store': True})
            assert first_kimi.status == 200, await first_kimi.text()
            await first_kimi.read()
            wire = last_wire(mixed_models, KIMI)
            assert wire['store'] is False and 'DS-ONLY-1927' not in json.dumps(wire)
            before = calls(mixed_models)
            invalid = await client.post('/v1/responses', json={**kimi_payload('responses'),
                'previous_response_id': parent})
            # An opaque Shim ID from another model is hidden as not found.
            assert invalid.status == 404, await invalid.text()
            assert calls(mixed_models) == before
            unsupported = await client.post('/v1/responses', json={**kimi_payload('responses'),
                'previous_response_id': 'resp_external_fixture'})
            assert unsupported.status == 400 and 'unsupported_parameter' in await unsupported.text()
            assert calls(mixed_models) == before
            continued = await client.post('/v1/responses', json={**ds_payload('responses'),
                'input': 'repeat it', 'previous_response_id': parent})
            assert continued.status == 200, await continued.text()
            await continued.read()
            wire = json.dumps(last_wire(mixed_models, DS))
            assert 'DS-ONLY-1927' in wire and 'KIMI-ONLY-6641' not in wire
            before = calls(mixed_models)
            for body, path in ((ds_payload('messages'), 'messages/count_tokens'),
                               ({**kimi_payload('chat/completions'), 'model': KIMI + '-unknown'}, 'chat/completions')):
                reply = await client.post('/v1/' + path, json=body)
                assert reply.status == 404, await reply.text()
                await reply.read()
            assert calls(mixed_models) == before
            count = await client.post('/v1/messages/count_tokens', json=kimi_payload('messages'))
            assert count.status == 200, await count.text()
            await count.read()
            assert calls(mixed_models) == (before[0], before[1] + 1)
            assert mixed_models[1].calls[-1][0] == 'P'
    asyncio.run(run())
