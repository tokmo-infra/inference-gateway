"""Check the Unix worker's remote image profile admission and advertisement."""
import asyncio
from types import SimpleNamespace

from aiohttp import web
from aiohttp.test_utils import TestClient, TestServer
import pytest

from shim_media.media_formats import REMOTE_IMAGE_PROFILE
from shim_media.media_service import Service


@pytest.mark.parametrize('capacity,opt_in,enabled', [(16, False, False), (16, True, True), (64, False, False), (64, True, True)])
def test_worker_remote_image_policy(tmp_path, capacity, opt_in, enabled):
    async def run():
        svc = Service(SimpleNamespace(kind='image', workers=1, queue=1,
                                      image_capacity=capacity, remote_images=opt_in), tmp_path)
        app = web.Application()
        app.add_routes([web.get('/image/health', svc.health), web.post('/image/v1/jobs', svc.submit),
                        web.get('/image/v1/lookup/{key}', svc.lookup)])
        async with TestClient(TestServer(app)) as client:
            async with client.get('/image/health') as response:
                assert response.headers['X-Media-Remote-Images'] == ('1' if enabled else '0')
                assert (await response.json())['remote_images'] is enabled
            headers = {'Content-Type': 'image/png', 'X-Media-Type': 'image/png',
                       'X-Media-Profile': REMOTE_IMAGE_PROFILE, 'X-Media-Scope': 'a' * 64}
            if enabled:
                async with client.post('/image/v1/jobs', headers=headers, data=b'x') as response:
                    assert response.status == 202
            else:
                for method, path in [('POST', '/image/v1/jobs'), ('GET', '/image/v1/lookup/' + 'b' * 64)]:
                    async with client.request(method, path, headers=headers) as response:
                        assert response.status == 503
                        assert (await response.json())['error'] == 'media_url_requires_isolated_worker'
                assert svc.counters['upload_bytes'] == 0
                headers['X-Media-Profile'] = 'kimi-live-v1'
                async with client.post('/image/v1/jobs', headers=headers, data=b'x') as response:
                    assert response.status == 202
        await svc.stop(None)

    asyncio.run(run())


def test_remote_image_job_returns_sanitized_pixels(tmp_path):
    from io import BytesIO
    from PIL import Image
    from shim_media.media_formats import REMOTE_DS

    async def run():
        svc = Service(SimpleNamespace(kind='image', workers=1, queue=1,
                                      image_capacity=64, remote_images=True), tmp_path)
        app = web.Application()
        app.add_routes([web.post('/jobs', svc.submit), web.get('/jobs/{key}', svc.result)])
        app.on_startup.append(svc.start)
        app.on_cleanup.append(svc.stop)
        headers = {'Content-Type': 'image/png', 'X-Media-Profile': REMOTE_DS, 'X-Media-Scope': 'a' * 64}
        pixels = BytesIO()
        Image.new('RGB', (24, 32), 'red').save(pixels, 'PNG')
        marker = b'trailing-marker'
        async with TestClient(TestServer(app)) as client:
            async with client.post('/jobs', headers=headers, data=pixels.getvalue() + marker) as r:
                assert r.status == 202
                key = (await r.json())['id']
            async with client.get(f'/jobs/{key}?wait=1', headers=headers) as r:
                assert r.status == 200 and r.headers['X-Media-Changed'] == '1'
                body = await r.read()
                assert marker not in body
                with Image.open(BytesIO(body)) as result:
                    assert result.size == (24, 32) and result.convert('RGB').getpixel((2, 2))[0] > 240
        assert svc.max_decode_bytes == 64 * 1024**2 + 24 * 32 * 16

    asyncio.run(run())
