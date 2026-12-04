"""Media worker -> actual Shim/backend HTTP, with synthetic inference engines."""
import asyncio
import base64
import io
import json
from pathlib import Path
import tempfile
import subprocess

import pytest
from aiohttp.test_utils import TestClient, TestServer
from PIL import Image
from imageio_ffmpeg import get_ffmpeg_exe

from shim import shim as server
from test_backend_handoff import worker
from test_dynamo_http import PATHS, configure as ds_configure, payload as ds_payload
from test_router_http import configure as kimi_configure, payload as kimi_payload


@pytest.mark.parametrize('backend', ('dynamo', 'router'))
@pytest.mark.parametrize('owner,status', ((None, 503), ('backend', 502)))
def test_new_binding_cannot_bypass_shim_media_worker(request, tmp_path, monkeypatch, backend, owner, status):
    dynamo = backend == 'dynamo'
    service = request.getfixturevalue('dynamo_http' if dynamo else 'router_http')
    configure = ds_configure if dynamo else kimi_configure
    configure(tmp_path, monkeypatch, service, **({} if owner is None else {'media_owner': owner}))
    # No worker running: omission must select worker ownership, and an explicit
    # backend owner must be rejected as a configuration error, never dispatched.
    monkeypatch.setenv('SHIM_MEDIA_ENABLE', '0')
    if dynamo:
        (service['root'] / 'case.json').write_text('{}')
        captured = service['root'] / 'requests.jsonl'
        before = captured.read_bytes() if captured.exists() else b''
    else:
        before = len(service.calls)

    async def run():
        async with TestClient(TestServer(server.create_app())) as client:
            body = (ds_payload if dynamo else kimi_payload)('chat/completions')
            body['messages'] = [{'role': 'user', 'content': [
                {'type': 'image_url', 'image_url': {'url': 'data:image/png;base64,eA=='}}]}]
            reply = await client.post('/v1/chat/completions', json=body)
            assert reply.status == status, await reply.text()
            await reply.read()
            if dynamo:
                assert (captured.read_bytes() if captured.exists() else b'') == before
            else:
                assert len(service.calls) == before
    asyncio.run(run())


@pytest.mark.parametrize("backend", ("dynamo", "router"))
@pytest.mark.parametrize("path,url_shape", [(p, "native") for p in PATHS] + [("responses", "object")])
@pytest.mark.parametrize("fmt", ("PNG", "BMP"))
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
    Image.new("RGB", (32, 32), "blue").save(image, fmt)
    mime = "image/" + fmt.lower()
    encoded = base64.b64encode(image.getvalue()).decode()
    url = f"data:{mime};base64,{encoded}"

    async def run():
        with tempfile.TemporaryDirectory(dir="/tmp") as temp:
            async with worker(Path(temp)) as sock:
                monkeypatch.setenv("SHIM_MEDIA_SOCKET", sock)
                async with TestClient(TestServer(server.create_app())) as client:
                    body = (ds_payload if dynamo else kimi_payload)(path)
                    if path == "messages":
                        part = {"type": "image", "source": {"type": "base64", "media_type": mime, "data": encoded}}
                    elif path == "responses":
                        part = {"type": "input_image", "image_url": {"url": url} if url_shape == "object" else url}
                    else:
                        part = {"type": "image_url", "image_url": {"url": url}}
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
                    assert "image/bmp" not in text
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
        '-i', 'color=c=blue:s=96x96:r=4', '-t', '1', '-c:v', 'libx264', '-threads', '1',
        '-f', container, str(source)], check=True, timeout=10)
    raw = source.read_bytes()
    url = 'data:video/' + ('mp4' if container == 'mp4' else 'quicktime') + ';base64,' + base64.b64encode(raw).decode()

    async def run():
        with tempfile.TemporaryDirectory(dir='/tmp') as temp:
            async with worker(Path(temp)) as sock:
                monkeypatch.setenv('SHIM_MEDIA_SOCKET', sock)
                async with TestClient(TestServer(server.create_app())) as client:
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
