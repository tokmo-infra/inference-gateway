"""Real HTTP/Worker boundaries with a padded MP4 and a synthetic upstream.

RUST_SHIM_BINARY enables the same tests against the compiled Rust gateway.
No inference engine or production traffic is used.
"""
import asyncio
import base64
from contextlib import asynccontextmanager
import json
import os
from pathlib import Path
import struct
import subprocess
import tempfile
from types import SimpleNamespace

from aiohttp import web
from aiohttp.test_utils import TestClient, TestServer
from imageio_ffmpeg import get_ffmpeg_exe
import pytest

from shim import kimi_policy, shim as server
from shim.shim_media_adapter import inline_key
from shim_media.media_formats import KIMI_INPUT, KIMI_PROFILE, KIMI_VIDEO_INPUT, job_digest
from test_backend_handoff import worker
from test_router_http import configure, payload


@asynccontextmanager
async def boundary_gateway(tmp_path, monkeypatch, implementation, received):
    async def upstream(request):
        body = await request.json()
        content = body['messages'][0]['content']
        if isinstance(content, list):
            encoded = content[1]['video_url']['url'].split(',', 1)[1]
            received.append(len(base64.b64decode(encoded)))
        else:
            received.append('text')
        return web.json_response({'error': {'type': 'invalid_request_error',
            'code': 'boundary_upstream_reached', 'message': 'Synthetic upstream reached'}}, status=400)

    backend = web.Application(client_max_size=256 * 2**20)
    backend.router.add_post('/v1/chat/completions', upstream)
    async with TestServer(backend) as endpoint:
        configure(tmp_path, monkeypatch, SimpleNamespace(url=str(endpoint.make_url('')).rstrip('/')),
                  media_owner='worker')
        if implementation in ('rust', 'unified'):
            from test_rust_http import RustClient
            if implementation == 'unified':
                path = tmp_path / 'rules.json'
                rules = json.loads(path.read_text())
                sample = json.loads((Path(__file__).resolve().parents[1] / 'configs/backend-bindings.loopback.json').read_text())
                rules['media_limits'] = sample['media_limits']
                model = 'kimi-k3.1-pro'
                rules['backend_bindings'][model]['media_inputs'] = sample['backend_bindings'][model]['media_inputs']
                path.write_text(json.dumps(rules))
            client = RustClient({'request_memory_mib': 4096})
        else:
            client = TestClient(TestServer(server.create_app(), handler_cancellation=True))
        async with client:
            yield client


@pytest.fixture(params=['python', 'rust'])
def implementation(request):
    if request.param == 'rust' and not os.getenv('RUST_SHIM_BINARY'):
        pytest.skip('set RUST_SHIM_BINARY to test the compiled gateway')
    return request.param


def test_json_body_exact_limit_and_one_byte_over(tmp_path, monkeypatch, implementation):
    async def run():
        received = []
        async with boundary_gateway(tmp_path, monkeypatch, implementation, received) as client:
            small = json.dumps(payload('chat/completions')).encode()
            for extra in (0, 1):
                body = small + b' ' * (150_000_000 + extra - len(small))
                reply = await client.post('/v1/chat/completions', data=body,
                                          headers={'Content-Type': 'application/json'})
                text = await reply.text()
                assert reply.status == (400 if extra == 0 else 413), text
                assert received == ['text']
                if extra:
                    assert 'request_too_large' in text and '150 MB' in text
    assert kimi_policy.MAX_BODY_BYTES == 150_000_000
    asyncio.run(run())


@pytest.mark.parametrize('implementation', ['python', 'rust', 'unified'])
def test_base64_video_exact_limit_and_one_byte_over(tmp_path, monkeypatch, implementation):
    if implementation != 'python' and not os.getenv('RUST_SHIM_BINARY'):
        pytest.skip('requires Rust gateway')
    # An ISO BMFF free box grows the file without adding frames or inference work.
    source = tmp_path / 'tiny.mp4'
    subprocess.run([get_ffmpeg_exe(), '-v', 'error', '-f', 'lavfi', '-i',
        'color=c=blue:s=64x64:r=8', '-t', '1', '-c:v', 'libx264', '-threads', '1',
        '-pix_fmt', 'yuv420p', str(source)], check=True, timeout=15)
    small = source.read_bytes()
    monkeypatch.setenv('PYTHONPATH', str(Path(server.__file__).resolve().parents[1]))
    for key in ('SHIM_MEDIA_ENABLE', 'SHIM_MEDIA_ENABLE_VIDEO'):
        monkeypatch.setenv(key, '1')
    monkeypatch.setenv('SHIM_MEDIA_SINGLE_TENANT', 'isolated-test-tenant')
    monkeypatch.setenv('SHIM_MEDIA_SCOPE_KEY_FILE', str(tmp_path / 'scope.key'))

    async def run():
        received = []
        with tempfile.TemporaryDirectory(dir='/tmp') as temp:
            async with worker(Path(temp)) as sock:
                monkeypatch.setenv('SHIM_MEDIA_SOCKET', sock)
                async with boundary_gateway(tmp_path, monkeypatch, implementation, received) as client:
                    for extra in (0, 1):
                        size = (150 if implementation == 'unified' else 100) * 2**20 + extra
                        free = size - len(small)
                        raw = small + struct.pack('>I4s', free, b'free') + bytes(free - 8)
                        url = 'data:video/mp4;base64,' + base64.b64encode(raw).decode()
                        del raw
                        body = payload('chat/completions')
                        body['messages'] = [{'role': 'user', 'content': [
                            {'type': 'text', 'text': 'What color?'},
                            {'type': 'video_url', 'video_url': {'url': url}}]}]
                        reply = await client.post('/v1/chat/completions', json=body)
                        text = await reply.text()
                        assert reply.status == (400 if extra == 0 else 413), text
                        if implementation == 'unified':
                            assert len(received) == 1 and 0 < received[0] < 100 * 2**20
                        else:
                            assert received == [100 * 2**20]
                        if extra:
                            assert 'media_too_large' in text
    assert KIMI_VIDEO_INPUT == 104_857_600
    assert KIMI_INPUT == 256 * 2**20
    asyncio.run(run())


def test_cache_policy_is_versioned_only_for_kimi_video():
    import hashlib
    scope = 'a' * 64
    assert job_digest('video', KIMI_PROFILE, scope, 'video/mp4').hexdigest() == hashlib.sha256(
        f'shim-media-kimi-video-v6:video:{KIMI_PROFILE}:{scope}:video/mp4\0'.encode()).hexdigest()
    assert job_digest('image', KIMI_PROFILE, scope, 'image/png').hexdigest() == hashlib.sha256(
        f'shim-media-v5:image:{KIMI_PROFILE}:{scope}:image/png\0'.encode()).hexdigest()
    # Padding means one byte over the decoded limit can have the SAME wire size.
    assert inline_key('video', KIMI_PROFILE, scope, 'video/mp4', 'YQ==', 0, 1)
    with pytest.raises(Exception) as exc:
        inline_key('video', KIMI_PROFILE, scope, 'video/mp4', 'YWE=', 0, 1)
    assert exc.value.code == 'media_too_large'


def test_worker_rejects_oversized_known_and_chunked_uploads(tmp_path, monkeypatch):
    from aiohttp import ClientSession, UnixConnector
    monkeypatch.setenv('PYTHONPATH', str(Path(server.__file__).resolve().parents[1]))
    async def chunks():
        for _ in range(2400):
            yield bytes(65536)
        yield b'\0'

    async def run():
        with tempfile.TemporaryDirectory(dir='/tmp') as temp:
            async with worker(Path(temp)) as sock:
                async with ClientSession(connector=UnixConnector(path=sock)) as client:
                    for known_length in (True, False):
                        headers = {'Content-Type': 'video/mp4', 'X-Media-Scope': 'a' * 64,
                                   'X-Media-Profile': KIMI_PROFILE}
                        if known_length:
                            headers['Content-Length'] = str(150 * 2**20 + 1)
                        async with client.post('http://media/video/v1/jobs', headers=headers,
                                               data=chunks()) as reply:
                            assert reply.status == 413
                            assert await reply.json() == {'error': 'media_too_large'}
                        async with client.get('http://media/video/health') as reply:
                            h = await reply.json()
                            assert h['accepted'] == h['reserved_bytes'] == h['uploading'] == 0
    asyncio.run(run())
