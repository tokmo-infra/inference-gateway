import asyncio, base64, io, json, os, tempfile
from pathlib import Path

import pytest
from aiohttp import web
from aiohttp.test_utils import TestServer
from PIL import Image
from shim import shim
from test_backend_handoff import worker
from test_rust_http import RustClient


@pytest.mark.skipif(not os.getenv('RUST_SHIM_BINARY'), reason='requires Rust gateway')
def test_glm_images_and_live_limits(tmp_path, monkeypatch):
    model = 'glm-5.3-flash'
    seen = []

    async def upstream(request):
        parts = (await request.json())['messages'][0]['content']
        seen.append([p['image_url']['url'] for p in parts])
        return web.json_response({'error': {'type': 'invalid_request_error', 'message': 'test'}}, status=400)

    async def run():
        app = web.Application()
        app.router.add_post('/v1/chat/completions', upstream)
        with tempfile.TemporaryDirectory(dir='/tmp') as tmp:
            async with TestServer(app) as origin, worker(Path(tmp)) as sock:
                sample = json.loads((Path(__file__).resolve().parents[1] / 'configs/backend-bindings.loopback.json').read_text())
                rules = dict(media_limits=sample['media_limits'], model_routes={model: str(origin.make_url('')).rstrip('/')},
                    backend_bindings={model: dict(target='legacy', namespace='glm-test', profile='official-first-v1',
                        version='test', media_owner='remote-images-worker', responses_history='stateless',
                        endpoints=['chat/completions'], media_inputs={'chat/completions': {'image_inline': True}})})
                monkeypatch.setattr(shim, 'rules', lambda: rules)
                for key, value in dict(SHIM_MEDIA_ENABLE='1', SHIM_MEDIA_ENABLE_VIDEO='1', SHIM_MEDIA_SOCKET=sock,
                                       SHIM_BINDING_TENANT='test', SHIM_MEDIA_SINGLE_TENANT='test').items():
                    monkeypatch.setenv(key, value)
                keyfile = tmp_path / 'key'
                keyfile.write_bytes(b'a' * 32)
                for key in ('SHIM_MEDIA_SCOPE_KEY_FILE', 'SHIM_BINDING_KEY_FILE'):
                    monkeypatch.setenv(key, str(keyfile))
                async with RustClient({}) as client:
                    path = Path(client.temp.name) / 'rules.json'
                    parts = []
                    for fmt in ('PNG', 'JPEG', 'BMP', 'WEBP', 'GIF'):
                        raw = io.BytesIO()
                        Image.new('RGB', (128, 128), 'blue').save(raw, fmt)
                        url = f'data:image/{fmt.lower()};base64,' + base64.b64encode(raw.getvalue()).decode()
                        parts.append(dict(type='image_url', image_url=dict(url=url)))

                    async def send(count):
                        message = dict(role='user', content=[parts[i % len(parts)] for i in range(count)])
                        res = await client.post('/v1/chat/completions', json=dict(model=model, messages=[message]))
                        return res.status, (await res.text())[:250]

                    result = await send(600)
                    assert len(seen) == 1 and len(seen[0]) == 600, result
                    assert all(u.startswith(('data:image/png;', 'data:image/jpeg;')) for u in seen[0])
                    assert seen[0][0] == parts[0]['image_url']['url']
                    assert (await send(601))[0] == 413
                    for limit, expected in [(1, 413), (601, 413), (2, 400)]:
                        rules['media_limits']['max_images'] = limit
                        pending = path.with_suffix('.tmp')
                        pending.write_text(json.dumps(rules))
                        pending.replace(path)
                        await asyncio.sleep(2.3)
                        result = await send(2)
                        assert result[0] == expected, result
                    assert len(seen) == 2 and client.proc.poll() is None
    asyncio.run(run())
