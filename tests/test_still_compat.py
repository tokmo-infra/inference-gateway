"""Synthetic still-image regressions; never use production photos in fixtures."""
import asyncio
from io import BytesIO
from types import SimpleNamespace

import pytest
from aiohttp import web
from aiohttp.test_utils import TestClient, TestServer
from PIL import Image

from shim_media.codec import MediaError, still
from shim_media.media_service import Service


def mpo(gain_map):
    rgb = Image.new('RGB', (64, 48), 'red')
    aux = Image.new('L', (32, 24), 0)
    buf = BytesIO()
    rgb.save(buf, 'MPO', save_all=True, append_images=[aux])
    data = buf.getvalue()
    if not gain_map:
        return data
    # Insert the XMP into the auxiliary JPEG, updating the MP entry length.
    start = data.index(b'\xff\xd8', 2)
    xmp = (b'http://ns.adobe.com/xap/1.0/\0<rdf:Description '
           b'xmlns:hdrgm="http://ns.adobe.com/hdr-gain-map/1.0/" hdrgm:Version="1.0"/>')
    marker = b'\xff\xe1' + (len(xmp) + 2).to_bytes(2, 'big') + xmp
    size = len(data) - start
    header = data[:start].replace(size.to_bytes(4, 'little'), (size+len(marker)).to_bytes(4, 'little'), 1)
    return header + data[start:start+2] + marker + data[start+2:]


@pytest.mark.parametrize('profile', ['deepseek', 'kimi-live-v1', 'glm-image-v1',
                                     'remote-ds-v2', 'remote-kimi-v2', 'remote-glm-v2'])
def test_gain_map_only_extracts_primary(tmp_path, profile):
    src, dst = tmp_path/'src', tmp_path/'dst'
    src.write_bytes(mpo(False))
    with pytest.raises(MediaError, match='invalid_media'):
        still('image/jpeg', src, dst, profile)
    src.write_bytes(mpo(True))
    mime, changed = still('image/jpeg', src, dst, profile)
    assert changed and mime in ('image/jpeg', 'image/png')
    with Image.open(dst) as result:
        assert result.size == (64, 48) and 'mp' not in result.info
        assert result.convert('RGB').getpixel((30, 24))[0] > 240


@pytest.mark.parametrize('fmt', ['PNG', 'WEBP', 'AVIF', 'GIF'])
@pytest.mark.parametrize('profile', ['deepseek', 'remote-ds-v2'])
def test_ds_animation_first_frame_only(tmp_path, fmt, profile):
    src, dst = tmp_path/'src', tmp_path/'dst'
    frames = [Image.new('RGB', (32, 24), c) for c in ('red', 'blue')]
    frames[0].save(src, fmt, save_all=True, append_images=frames[1:], duration=100)
    out = tmp_path/'first'
    mime, changed = still('image/'+fmt.lower(), src, out, profile)
    assert changed and mime in ('image/jpeg', 'image/png')
    with Image.open(out) as result:
        assert getattr(result, 'n_frames', 1) == 1
        assert result.convert('RGB').getpixel((12, 12))[0] > 220
    with pytest.raises(MediaError, match='media_is_animated|unsupported_animation'):
        still('image/'+fmt.lower(), src, dst, 'remote-glm-v2')
    assert not dst.exists()


@pytest.mark.parametrize('kind,workers,queue', [('image',64,96), ('video',4,6)])
def test_burst_boundary(tmp_path, kind, workers, queue):
    async def run():
        svc = Service(SimpleNamespace(kind=kind, workers=workers, queue=queue,
                                     image_capacity=64), tmp_path)
        app = web.Application()
        app.add_routes([web.post('/jobs', svc.submit)])
        headers = {'Content-Type': 'image/jpeg' if kind=='image' else 'video/mp4',
                   'X-Media-Profile': 'deepseek' if kind=='image' else 'default',
                   'X-Media-Scope': 'a'*64}
        # Freeze dispatch so queue admission is deterministic without 64 decoders.
        buf = BytesIO()
        Image.new('RGB', (16,16)).save(buf, 'JPEG')
        async with TestClient(TestServer(app)) as client:
            for i in range(workers+queue+1):
                async with client.post('/jobs', headers=headers, data=buf.getvalue()+bytes([i])) as r:
                    if i < workers+queue:
                        assert r.status == 202, (i, await r.text())
                    else:
                        assert (r.status, await r.json()) == (503, {'error':'media_queue_full'})
        assert svc.max_queued == queue and svc.counters['busy_admission'] == 1
        await svc.stop(None)
    asyncio.run(run())
