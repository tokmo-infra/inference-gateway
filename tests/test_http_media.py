"""Media worker -> actual Shim/backend HTTP, with synthetic inference engines."""
import asyncio
import os
import base64
import copy
import hashlib
import io
import json
from pathlib import Path
import tempfile
import subprocess

import pytest
from aiohttp.test_utils import TestServer
from aiohttp import web
from PIL import Image
from imageio_ffmpeg import get_ffmpeg_exe

from test_dynamo_http import PATHS, configure as ds_configure, payload as ds_payload
from test_router_http import configure as kimi_configure, payload as kimi_payload

from gateway_testkit import RustClient, worker


@pytest.mark.parametrize('fmt,mime', [('GIF', 'image/gif'), ('WEBP', 'image/webp')])
@pytest.mark.parametrize('shorthand', (False, True))
def test_kimi_animation_uses_bundled_ffmpeg(router_http, tmp_path, monkeypatch, fmt, mime, shorthand):
    kimi_configure(tmp_path, monkeypatch, router_http, media_owner='worker')
    monkeypatch.setenv('SHIM_MEDIA_ENABLE', '1')
    monkeypatch.setenv('SHIM_MEDIA_ENABLE_VIDEO', '1')
    monkeypatch.setenv('SHIM_MEDIA_SINGLE_TENANT', 'isolated-test-tenant')
    monkeypatch.setenv('SHIM_MEDIA_SCOPE_KEY_FILE', str(tmp_path / 'scope.key'))
    monkeypatch.setenv('SHIM_MEDIA_FFMPEG', get_ffmpeg_exe())
    import shutil
    for tool in ['identify', 'convert', 'ffprobe']:
        key = 'SHIM_MEDIA_' + tool.upper()
        monkeypatch.setenv(key, os.environ.get(key) or shutil.which(tool))
    empty_path = tmp_path / 'empty-path'
    empty_path.mkdir()
    monkeypatch.setenv('PATH', str(empty_path))
    buffer = io.BytesIO()
    Image.new('RGB', (64, 64), 'red').save(buffer, fmt, save_all=True,
        append_images=[Image.new('RGB', (64, 64), 'blue')], duration=[1000, 1000], loop=0)
    url = 'data:' + mime + ';base64,' + base64.b64encode(buffer.getvalue()).decode()

    async def run():
        with tempfile.TemporaryDirectory(dir='/tmp') as temp:
            async with worker(Path(temp)) as sock:
                monkeypatch.setenv('SHIM_MEDIA_SOCKET', sock)
                async with RustClient() as client:
                    body = kimi_payload('chat/completions')
                    body['messages'] = [{'role': 'user', 'content': [
                        {'type': 'image_url', 'image_url': url if shorthand else {'url': url}}]}]
                    response = await client.post('/v1/chat/completions', json=body)
                    assert response.status == 200, await response.text()
                    wire = router_http.calls[-1][3]['messages'][0]['content'][0]
                    assert wire['type'] == 'video_url'
                    encoded = wire['video_url']['url']
                    assert encoded.startswith('data:video/mp4;base64,')
                    import av
                    with av.open(io.BytesIO(base64.b64decode(encoded.split(',', 1)[1]))) as video:
                        frames = list(video.decode(video=0))
                    assert len(frames) > 1
                    first, last = [f.to_image().getpixel((32, 32)) for f in (frames[0], frames[-1])]
                    assert first[0] > first[2] + 100 and last[2] > last[0] + 100
    asyncio.run(run())


@pytest.mark.parametrize('backend', ('dynamo', 'router'))
@pytest.mark.parametrize('owner', [None, 'backend'])
def test_new_binding_cannot_bypass_shim_media_worker(tmp_path, monkeypatch, backend, owner):
    from types import SimpleNamespace
    dynamo = backend == 'dynamo'
    monkeypatch.setenv('SHIM_MEDIA_ENABLE', '0')

    async def run():
        received = []
        async def unexpected(request):
            received.append(request.path)
            return web.json_response({})
        app = web.Application()
        app.router.add_post('/v1/chat/completions', unexpected)
        async with TestServer(app) as upstream:
            url = str(upstream.make_url('/')).rstrip('/')
            configure = ds_configure if dynamo else kimi_configure
            service = {'url': url} if dynamo else SimpleNamespace(url=url)
            configure(tmp_path, monkeypatch, service, **({} if owner is None else {'media_owner': owner}))
            if owner == 'backend':
                with pytest.raises(AssertionError, match='contract bindings require Shim-owned media'):
                    async with RustClient():
                        pytest.fail('invalid media ownership reached readiness')
            else:
                async with RustClient() as client:
                    body = (ds_payload if dynamo else kimi_payload)('chat/completions')
                    body['messages'] = [{'role': 'user', 'content': [
                        {'type': 'image_url', 'image_url': {'url': 'data:image/bmp;base64,eA=='}}]}]
                    reply = await client.post('/v1/chat/completions', json=body)
                    assert reply.status == 503, await reply.text()
                    await reply.read()
            assert not received
    asyncio.run(run())


@pytest.mark.parametrize("backend", ("dynamo", "router"))
@pytest.mark.parametrize("path,url_shape", [(p, "native") for p in PATHS] + [("responses", "object")])
@pytest.mark.parametrize("fmt", ("PNG", "BMP", "opaque-png"))
def test_inline_images_worker_and_native_wire(request, tmp_path, monkeypatch, backend, path, fmt, url_shape):
    dynamo = backend == "dynamo"
    service = request.getfixturevalue("dynamo_http" if dynamo else "router_http")
    configure = ds_configure if dynamo else kimi_configure
    configure(tmp_path, monkeypatch, service, media_owner="worker")
    if dynamo:
        (service["root"] / "case.json").write_text("{}")
    monkeypatch.setenv("SHIM_MEDIA_ENABLE", "1")
    monkeypatch.setenv("SHIM_MEDIA_SINGLE_TENANT", "isolated-test-tenant")
    monkeypatch.setenv("SHIM_MEDIA_SCOPE_KEY_FILE", str(tmp_path / "scope.key"))
    image = io.BytesIO()
    Image.new("RGB", (4000, 3001) if not dynamo and fmt == 'PNG' else (32, 32), "blue").save(image, "PNG" if fmt == "opaque-png" else fmt)
    mime = "application/octet-stream" if fmt == "opaque-png" else "image/" + fmt.lower()
    encoded = base64.b64encode(image.getvalue()).decode()
    url = f"data:{mime};base64,{encoded}"

    async def run():
        with tempfile.TemporaryDirectory(dir="/tmp") as temp:
            async with worker(Path(temp)) as sock:
                monkeypatch.setenv("SHIM_MEDIA_SOCKET", sock)
                async with RustClient() as client:
                    body = (ds_payload if dynamo else kimi_payload)(path)
                    if path == "messages":
                        part = {"type": "image", "source": {"type": "base64", "media_type": mime, "data": encoded}}
                    elif path == "responses":
                        part = {"type": "input_image", "image_url": {"url": url} if url_shape == "object" else url}
                    else:
                        # Shim owns Kimi's string shorthand; the shared Router
                        # must receive the canonical object without adapting it.
                        part = {"type": "image_url", "image_url": {"url": url} if dynamo else url}
                    key = "input" if path == "responses" else "messages"
                    body[key] = [{"role": "user", "content": [part]}]
                    reply = await client.post("/v1/" + path, json=body)
                    raw = await reply.text()
                    assert reply.status == 200, raw
                    wire = (json.loads((service["root"] / "requests.jsonl").read_text().splitlines()[-1])
                            if dynamo else service.calls[-1][3])
                    text = json.dumps(wire)
                    if not dynamo and path == "responses":
                        part = wire['input'][0]['content'][0]
                        assert isinstance(part['image_url'], str)
                        assert part['detail'] == 'auto'
                    assert "image/bmp" not in text and "application/octet-stream" not in text
                    if fmt == "BMP":
                        assert encoded not in text
                    elif not dynamo:
                        assert encoded in text  # Kimi native PNG is preserved byte-for-byte.
                    assert "image/png" in text or "image/jpeg" in text
    asyncio.run(run())


@pytest.mark.parametrize('container', ('mp4', 'mov'))
def test_kimi_video_worker_http_and_native_bytes(router_http, tmp_path, monkeypatch, container):
    kimi_configure(tmp_path, monkeypatch, router_http, media_owner='worker')
    for key in ('SHIM_MEDIA_ENABLE', 'SHIM_MEDIA_ENABLE_VIDEO'):
        monkeypatch.setenv(key, '1')
    monkeypatch.setenv('SHIM_MEDIA_SINGLE_TENANT', 'isolated-test-tenant')
    monkeypatch.setenv('SHIM_MEDIA_SCOPE_KEY_FILE', str(tmp_path / 'scope.key'))
    ffmpeg = get_ffmpeg_exe()
    monkeypatch.setenv('SHIM_MEDIA_FFMPEG', ffmpeg)
    source = tmp_path / ('fixture.' + container)
    subprocess.run([ffmpeg, '-nostdin', '-hide_banner', '-loglevel', 'error', '-f', 'lavfi',
        '-i', 'color=c=blue:s=64x64:r=8', '-t', '16' if container == 'mp4' else '1', '-c:v', 'libx264', '-threads', '1',
        '-f', container, str(source)], check=True, timeout=10)
    raw = source.read_bytes()
    url = 'data:video/' + ('mp4' if container == 'mp4' else 'quicktime') + ';base64,' + base64.b64encode(raw).decode()

    async def run():
        with tempfile.TemporaryDirectory(dir='/tmp') as temp:
            async with worker(Path(temp)) as sock:
                monkeypatch.setenv('SHIM_MEDIA_SOCKET', sock)
                async with RustClient() as client:
                    body = kimi_payload('chat/completions')
                    body['messages'] = [{'role': 'user', 'content': [
                        {'type': 'text', 'text': 'What color?'},
                        {'type': 'video_url', 'video_url': {'url': url}}]}]
                    reply = await client.post('/v1/chat/completions', json=body)
                    assert reply.status == 200, await reply.text()
                    await reply.read()
                    part = router_http.calls[-1][3]['messages'][0]['content'][1]
                    assert part['type'] == 'video_url'
                    value = part['video_url']['url']
                    assert value.startswith('data:video/mp4;base64,')
                    decoded = base64.b64decode(value.split(',', 1)[1])
                    assert decoded[4:8] == b'ftyp'
                    if container == 'mp4':
                        assert decoded == raw
    asyncio.run(run())


@pytest.mark.parametrize('path', PATHS)
def test_append_screenshots_keeps_history_identical_after_worker_restart(router_http, tmp_path, monkeypatch, path):
    kimi_configure(tmp_path, monkeypatch, router_http, media_owner='worker')
    monkeypatch.setenv('SHIM_MEDIA_ENABLE', '1')
    monkeypatch.setenv('SHIM_MEDIA_SINGLE_TENANT', 'isolated-test-tenant')
    monkeypatch.setenv('SHIM_MEDIA_SCOPE_KEY_FILE', str(tmp_path / 'scope.key'))
    parts, originals = [], []
    for i in range(8):
        fmt = 'BMP' if i % 3 == 2 else 'PNG'
        size = (4000, 3001) if i == 0 else (1800, 1800)
        picture = io.BytesIO()
        with Image.new('RGB', size, (20 * i, 40, 180)) as im:
            im.save(picture, fmt)
        raw = picture.getvalue()
        mime, encoded = 'image/' + fmt.lower(), base64.b64encode(raw).decode()
        if path == 'messages':
            part = {'type': 'image', 'source': {'type': 'base64', 'media_type': mime, 'data': encoded}}
        elif path == 'responses':
            part = {'type': 'input_image', 'image_url': f'data:{mime};base64,{encoded}', 'detail': 'high'}
        else:
            part = {'type': 'image_url', 'image_url': {'url': f'data:{mime};base64,{encoded}', 'detail': 'high'}}
        part['uuid'] = f'screenshot-{i}'
        parts.append(part)
        originals.append((fmt, size, hashlib.sha256(raw).hexdigest()))

    def media_nodes(body):
        return body['input' if path == 'responses' else 'messages'][0]['content']

    async def run():
        expected = None
        salt = None
        # Two entirely fresh worker services/spools emulate a cache miss on
        # another gateway replica. Correctness must not depend on TTL/cache hits.
        for _ in range(2):
            with tempfile.TemporaryDirectory(dir='/tmp') as temp:
                async with worker(Path(temp)) as sock:
                    monkeypatch.setenv('SHIM_MEDIA_SOCKET', sock)
                    async with RustClient() as client:
                        for count in (6, 7, 8):
                            body = kimi_payload(path)
                            key = 'input' if path == 'responses' else 'messages'
                            body[key] = [{'role': 'user', 'content': copy.deepcopy(parts[:count])}]
                            before = copy.deepcopy(body)
                            reply = await client.post('/v1/' + path, json=body)
                            assert reply.status == 200, await reply.text()
                            await reply.read()
                            wire = router_http.calls[-1][3]
                            current = media_nodes(wire)
                            assert body == before
                            if expected is not None:
                                assert current[:min(len(expected), count)] == expected[:count]
                            if salt is not None:
                                assert wire['cache_salt'] == salt
                            expected, salt = copy.deepcopy(current), wire['cache_salt']
                            for i, part in enumerate(current):
                                encoded = (part['source']['data'] if path == 'messages' else
                                    (part['image_url']['url'] if path == 'chat/completions' else part['image_url']).split(',', 1)[1])
                                decoded = base64.b64decode(encoded)
                                fmt, size, digest = originals[i]
                                with Image.open(io.BytesIO(decoded)) as im:
                                    assert im.size == size
                                if fmt == 'PNG':
                                    assert hashlib.sha256(decoded).hexdigest() == digest
                                    assert part['uuid'] == f'screenshot-{i}'
                                else:
                                    assert 'uuid' not in part  # the engine hashes the converted bytes
                        body[key].append({'role': 'user', 'content': 'Only append text; keep all earlier screenshots.'})
                        reply = await client.post('/v1/' + path, json=body)
                        assert reply.status == 200, await reply.text()
                        await reply.read()
                        assert media_nodes(router_http.calls[-1][3]) == expected
                        assert router_http.calls[-1][3]['cache_salt'] == salt
                        # Aggregate admission failure must not trigger a second,
                        # smaller encoding of the already accepted history.
                        body['metadata'] = {'fixture_error': 'media'}
                        reply = await client.post('/v1/' + path, json=body)
                        assert reply.status == 413, await reply.text()
                        await reply.read()
                        assert media_nodes(router_http.calls[-1][3]) == expected
    asyncio.run(run())


def test_kimi_animation_over_96_input_frames_keeps_complete_timeline(router_http, tmp_path, monkeypatch):
    kimi_configure(tmp_path, monkeypatch, router_http, media_owner='worker')
    monkeypatch.setenv('SHIM_MEDIA_ENABLE', '1')
    monkeypatch.setenv('SHIM_MEDIA_ENABLE_VIDEO', '1')
    monkeypatch.setenv('SHIM_MEDIA_SINGLE_TENANT', 'isolated-test-tenant')
    monkeypatch.setenv('SHIM_MEDIA_SCOPE_KEY_FILE', str(tmp_path / 'scope.key'))
    monkeypatch.setenv('SHIM_MEDIA_FFMPEG', get_ffmpeg_exe())
    frames = [Image.new('RGB', (64, 64), (i, 40, 180)) for i in range(128)]
    source = io.BytesIO()
    frames[0].save(source, 'GIF', save_all=True, append_images=frames[1:], duration=120, loop=0)
    for frame in frames:
        frame.close()
    url = 'data:image/gif;base64,' + base64.b64encode(source.getvalue()).decode()

    async def run():
        with tempfile.TemporaryDirectory(dir='/tmp') as temp:
            async with worker(Path(temp)) as sock:
                monkeypatch.setenv('SHIM_MEDIA_SOCKET', sock)
                async with RustClient() as client:
                    body = kimi_payload('chat/completions')
                    body['messages'] = [{'role': 'user', 'content': [
                        {'type': 'image_url', 'image_url': {'url': url}}]}]
                    reply = await client.post('/v1/chat/completions', json=body)
                    assert reply.status == 200, await reply.text()
                    await reply.read()
                    part = router_http.calls[-1][3]['messages'][0]['content'][0]
                    assert part['type'] == 'video_url'
                    raw = base64.b64decode(part['video_url']['url'].split(',', 1)[1])
                    normalized = tmp_path / 'animation.mp4'
                    normalized.write_bytes(raw)
                    seconds = subprocess.check_output([os.environ.get('SHIM_MEDIA_FFPROBE','ffprobe'), '-v','error','-show_entries','format=duration','-of','csv=p=0',normalized])
                    assert abs(float(seconds) - 128 * .12) < .1
    asyncio.run(run())


def test_kimi_generic_png_stream(router_http, tmp_path, monkeypatch):
    kimi_configure(tmp_path, monkeypatch, router_http, media_owner='worker')
    monkeypatch.setenv('SHIM_MEDIA_ENABLE', '1')
    monkeypatch.setenv('SHIM_MEDIA_SINGLE_TENANT', 'isolated-test-tenant')
    monkeypatch.setenv('SHIM_MEDIA_SCOPE_KEY_FILE', str(tmp_path / 'scope.key'))
    pictures = []
    for i in range(5):
        buf = io.BytesIO()
        Image.new('RGB', (128, 128), (20 * i, 50, 80)).save(buf, 'PNG')
        pictures.append(base64.b64encode(buf.getvalue()).decode())

    async def run():
        async with worker(tmp_path) as sock, RustClient(media_socket=sock) as client:
            for n in (5, 2):
                body = kimi_payload('chat/completions', stream=True)
                parts = [{'type': 'image_url', 'image_url': {'url': 'data:application/octet-stream;base64,' + p}}
                         for p in pictures[:n]]
                body['messages'][0]['content'] = parts + [{'type': 'text', 'text': 'Describe.'}]
                response = await client.post('/v1/chat/completions', json=body)
                raw = await response.text()
                assert response.status == 200 and '[DONE]' in raw, raw
                sent = router_http.calls[-1][3]['messages'][0]['content']
                assert [p['image_url']['url'] for p in sent[:-1]] == [
                    'data:image/png;base64,' + p for p in pictures[:n]]
    asyncio.run(run())
