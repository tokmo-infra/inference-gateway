import base64
import copy
import io
import os
import sys
from contextlib import asynccontextmanager
from pathlib import Path
import tempfile
import asyncio
import subprocess

import pytest
from aiohttp import ClientSession, UnixConnector
from PIL import Image
from imageio_ffmpeg import get_ffmpeg_exe

from shim.shim_backend import BackendPolicy, prepare_backend_request, add_upstream_400_metadata
from shim.shim_binding import BackendBinding, BindingConfig, TrustedRequestContext
from shim.shim_media_adapter import MediaAdapter, ShimMediaError
from shim.shim_protocol import ProtocolError
from shim_media.video_preprocess import PROFILE as GLM_FRAMES


ROOT = Path(__file__).resolve().parents[1]
IDENTITY = TrustedRequestContext('verified-tenant', 'request-1', 'verified-turn-series')
ENDPOINTS = frozenset(('chat/completions', 'responses', 'messages'))


def config(target, model='deepseek-v4.1-flash-1017', **kwargs):
    dynamo = target == 'dynamo-contract'
    binding = BackendBinding(target, 'dynamo' if dynamo else 'legacy', model,
        'official-first-v1' if model == 'kimi-k3.1-pro' else 'compat-v1', '1', model)
    return BackendPolicy(BindingConfig(binding, dynamo, dynamo, b'h' * 32), target, ENDPOINTS, **kwargs)


def test_pinned_targets_have_different_wire_contracts():
    async def main():
        body = {'model': 'deepseek-4.1-flash', 'input': 'hello', 'temperature': 0,
                'store': True, 'nvext': {'require_measured_usage': False}, 'cache_salt': 'client'}
        media = MediaAdapter()
        legacy = await prepare_backend_request(body, 'responses', config('legacy'), IDENTITY, [], media)
        router = await prepare_backend_request(body, 'responses', config('router-contract'), IDENTITY, [], media)
        assert legacy.body['temperature'] == 0 and router.body['temperature'] == 1.0
        assert router.body['store'] is True and not router.bound.headers

        profile = config('dynamo-contract', measured_usage=True, responses_history='shim')
        with pytest.raises(ProtocolError, match='expand authorized history'):
            await prepare_backend_request(body, 'responses', profile, IDENTITY, [], media)
        resolved = await prepare_backend_request(body, 'responses', profile, IDENTITY,
            [('X-Tenant-ID', 'untrusted'), ('x_dynamo_session_id', 'untrusted'), ('thread-id', 'untrusted')],
            media, authorized_history_expanded=True)
        assert resolved.body['temperature'] == 1.0 and resolved.body['store'] is False
        assert 'cache_salt' not in resolved.body
        assert resolved.body['nvext'] == {'require_measured_usage': True}
        assert set(dict(resolved.bound.headers)) == {'X-Tenant-ID', 'X-Dynamo-Session-ID'}
        assert all('untrusted' not in val for _, val in resolved.bound.headers)
        anonymous_turn = TrustedRequestContext('verified-tenant', 'other-request')
        no_session = await prepare_backend_request(body, 'responses', profile, anonymous_turn,
            [('x-session-id', 'client-session')], media, authorized_history_expanded=True)
        assert dict(no_session.bound.headers) == {'X-Tenant-ID': resolved.bound.cache_namespace}
        upstream = {'error': {'param': 'temperature', 'message': 'internal'}}
        assert add_upstream_400_metadata({'message': 'Bad request'}, 400, upstream, resolved) == {
            'message': 'Bad request', 'param': 'temperature', 'request_id': 'request-1'}
        assert add_upstream_400_metadata({}, 400, {}, resolved)['param'] is None
    asyncio.run(main())


def test_media_gates_do_not_route_into_an_unsupported_backend_path():
    async def main():
        for target in ('legacy', 'router-contract'):
            with pytest.raises(ValueError, match='Router conversion disabled'):
                config(target, media_owner='worker')
        media = MediaAdapter()
        args = config('dynamo-contract', model='glm-5.3-flash', responses_history='shim')
        with pytest.raises(ShimMediaError, match='video_not_supported') as exc:
            await prepare_backend_request({'input': [{'role': 'user', 'content': [
                {'type': 'input_video', 'video_url': 'data:video/mp4;base64,YWJj'}]}]},
                'responses', args, IDENTITY, [], media, authorized_history_expanded=True)
        assert exc.value.location == 'input[0].content[0]'
        data = {'input': [{'type': 'function_call_output', 'call_id': 'c1', 'output': [
            {'type': 'input_image', 'image_url': {'url': 'data:image/png;base64,YWJj'}}]}]}
        wire = await prepare_backend_request(data, 'responses', args, IDENTITY, [], media,
                                             authorized_history_expanded=True)
        assert wire.body['input'][0]['output'][0] == {'type': 'input_image', 'detail': 'auto',
                                                     'image_url': 'data:image/png;base64,YWJj'}
    asyncio.run(main())


@asynccontextmanager
async def worker(tmp):
    sock = str(tmp / 'm.sock')
    child = await asyncio.create_subprocess_exec(os.environ.get('SHIM_TEST_MEDIA_PYTHON', sys.executable), '-B', '-m', 'shim_media.media_service',
        '--socket', sock, '--spool', str(tmp / 'spool'), '--image-workers', '1', '--video-workers', '1',
        stderr=asyncio.subprocess.PIPE, env={**os.environ, 'PYTHONDONTWRITEBYTECODE': '1'})
    try:
        for _ in range(100):
            if os.path.exists(sock):
                break
            if child.returncode is not None:
                raise AssertionError((await child.stderr.read()).decode())
            await asyncio.sleep(.02)
        assert os.path.exists(sock)
        yield sock
    finally:
        if child.returncode is None:
            child.terminate()
        await asyncio.wait_for(child.communicate(), 5)


def test_worker_compatibility_rewrites_once_preserves_native_bytes_and_enforces_job_scope():
    async def main():
        with tempfile.TemporaryDirectory(dir='/tmp') as temp:
            async with worker(Path(temp)) as sock, ClientSession(connector=UnixConnector(path=sock)) as http:
                media = MediaAdapter(enabled=True, socket_path=sock)
                await media.start(None)
                try:
                    params = config('router-contract', model='kimi-k3.1-pro', media_owner='worker',
                                    router_media_disabled=True, kimi_default_stream_usage=True)
                    image = io.BytesIO()
                    Image.new('RGB', (80, 80), 'blue').save(image, 'BMP')
                    inline = 'data:image/bmp;base64,' + base64.b64encode(image.getvalue()).decode()
                    body = {'stream': True, 'temperature': 1.0, 'messages': [{'role': 'user', 'content': [
                        {'type': 'image_url', 'image_url': {'url': inline, 'uuid': 'original'}}]}]}
                    original = copy.deepcopy(body)
                    request = await prepare_backend_request(body, 'chat/completions', params, IDENTITY, [], media)
                    assert body == original and request.body['temperature'] == 1.0
                    assert request.body['stream_options'] == {'include_usage': True}
                    part = request.body['messages'][0]['content'][0]['image_url']
                    assert part['url'].startswith('data:image/png;base64,') and 'uuid' not in part
                    part['uuid'] = 'normalized'
                    twice = await prepare_backend_request(request.body, 'chat/completions', params, IDENTITY, [], media)
                    assert twice.body == request.body
                    async with http.get('http://media/image/health') as res:
                        initial_metrics = await res.json()
                    assert initial_metrics['converted'] == 1
                    legacy = config('legacy', model='kimi-k3.1-pro')
                    old = await prepare_backend_request(body, 'chat/completions', legacy, IDENTITY, [], media)
                    assert old.body['messages'] == body['messages']
                    async with http.get('http://media/image/health') as res:
                        assert (await res.json())['accepted'] == initial_metrics['accepted']

                    headers = {'Content-Type': 'image/bmp', 'X-Media-Scope': 'a' * 64}
                    async with http.post('http://media/image/v1/jobs', headers=headers, data=image.getvalue()) as res:
                        assert res.status == 202
                        job_id = (await res.json())['id']
                    async with http.get('http://media/image/v1/jobs/' + job_id, headers={'X-Media-Scope': 'b' * 64}) as res:
                        assert res.status == 404
                    async with http.get('http://media/image/v1/jobs/' + job_id + '?wait=1', headers=headers) as res:
                        assert res.status == 200 and (await res.read()).startswith(b'\x89PNG')
                    headers = {'Content-Type': 'video/mp4', 'X-Media-Scope': 'a' * 64, 'X-Media-Profile': GLM_FRAMES}
                    async with http.post('http://media/video/v1/jobs', headers=headers, data=b'x') as res:
                        assert res.status == 400 and await res.json() == {'error': 'invalid_media_profile'}
                finally:
                    await media.stop(None)
    asyncio.run(main())


def test_worker_video_for_router_uses_mp4_and_second_pass_keeps_bytes(monkeypatch):
    ffmpeg = get_ffmpeg_exe()
    monkeypatch.setenv('SHIM_MEDIA_FFMPEG', ffmpeg)

    async def main():
        with tempfile.TemporaryDirectory(dir='/tmp') as temp:
            directory = Path(temp)
            source = directory / 'fixture.mov'
            subprocess.run([ffmpeg, '-nostdin', '-hide_banner', '-loglevel', 'error', '-f', 'lavfi',
                '-i', 'color=c=blue:s=96x96:r=4', '-t', '2', '-c:v', 'libx264', '-threads', '1',
                '-f', 'mov', str(source)], check=True, timeout=10)
            original = 'data:video/quicktime;base64,' + base64.b64encode(source.read_bytes()).decode()
            input_part = {'type': 'video_url', 'video_url': {'url': original}, 'uuid': 'source'}
            body = {'messages': [{'role': 'user', 'content': [input_part]}]}
            policy = config('router-contract', model='kimi-k3.1-pro', router_media_disabled=True, media_owner='worker')
            async with worker(directory) as sock:
                media = MediaAdapter(enabled=True, video=True, socket_path=sock)
                await media.start(None)
                try:
                    first = await prepare_backend_request(body, 'chat/completions', policy, IDENTITY, [], media)
                    result = first.body['messages'][0]['content'][0]
                    encoded = result['video_url']['url']
                    assert encoded.startswith('data:video/mp4;base64,') and 'uuid' not in result
                    assert base64.b64decode(encoded.split(',', 1)[1])[4:8] == b'ftyp'
                    result['uuid'] = 'converted'
                    second = await prepare_backend_request(first.body, 'chat/completions', policy, IDENTITY, [], media)
                    assert first.body == second.body
                    async with ClientSession(connector=UnixConnector(path=sock)) as http:
                        async with http.get('http://media/video/health') as res:
                            assert (await res.json())['converted'] == 1
                finally:
                    await media.stop(None)
    asyncio.run(main())
