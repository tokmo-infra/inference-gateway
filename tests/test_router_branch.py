"""Pass actual Shim output through the pinned Router's loopback P/D harness."""

import asyncio
import base64
import importlib.util
import io
import os
from pathlib import Path
import subprocess
import tempfile

import pytest
from PIL import Image
from imageio_ffmpeg import get_ffmpeg_exe

from inference_gateway.shim_backend import prepare_backend_request
from inference_gateway.shim_media_adapter import MediaAdapter
from test_backend_handoff import config, IDENTITY, worker


@pytest.mark.skipif(not (os.getenv('VLLM_ROUTER_BINARY') and os.getenv('VLLM_ROUTER_SOURCE')),
                    reason='requires pinned Router build and source')
def test_shim_to_router_loopback(monkeypatch):
    monkeypatch.setenv('VLLM_ROUTER_K31_MEDIA_WORKERS', '0')
    monkeypatch.setenv('VLLM_ROUTER_DS41_IMAGE_WORKERS', '0')
    ffmpeg = get_ffmpeg_exe()
    monkeypatch.setenv('SHIM_MEDIA_FFMPEG', ffmpeg)
    path = Path(os.environ['VLLM_ROUTER_SOURCE']) / 'tests/mooncake_dialogue_test.py'
    spec = importlib.util.spec_from_file_location('pinned_mooncake', path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    cls = module.MooncakeDialogueTest
    harness = cls()

    async def prepared():
        kimi = {'stream': False, 'temperature': 0, 'max_tokens': 32, 'messages': [
            {'role': 'user', 'content': [{'type': 'image_url', 'image_url': {'url': inline}}]}]}
        ds = {'stream': False, 'input': [{'role': 'assistant', 'content': [
            {'type': 'output_text', 'text': 'OK', 'annotations': []}]}, {'role': 'user', 'content': 'next'}],
            'tools': [{'type': 'function', 'function': {'name': 'lookup', 'parameters': {'type': 'object'}}}],
            'tool_choice': {'type': 'function', 'function': {'name': 'lookup'}}, 'temperature': .7}
        with tempfile.TemporaryDirectory(dir='/tmp') as temp:
            root = Path(temp)
            clip = root / 'glm.mov'
            subprocess.run([ffmpeg, '-nostdin', '-loglevel', 'error', '-f', 'lavfi', '-i',
                'color=c=blue:s=96x96:r=4', '-t', '2', '-c:v', 'libx264', '-threads', '1',
                '-f', 'mov', str(clip)], timeout=10, check=True)
            video = 'data:video/quicktime;base64,' + base64.b64encode(clip.read_bytes()).decode()
            glm = {'stream': False, 'max_tokens': 32, 'messages': [{'role': 'user', 'content': [
                {'type': 'video_url', 'video_url': {'url': video}}]}]}
            async with worker(root) as sock:
                media = MediaAdapter(enabled=True, video=True, socket_path=sock)
                await media.start(None)
                try:
                    return (
                        await prepare_backend_request(kimi, 'chat/completions', config('router-contract',
                            model='kimi-k3.1-pro', media_owner='worker', router_media_disabled=True),
                            IDENTITY, [], media),
                        await prepare_backend_request(ds, 'responses', config('router-contract'), IDENTITY, [], media),
                        await prepare_backend_request(glm, 'chat/completions', config('router-contract',
                            model='glm-5.3-flash', media_owner='worker', router_media_disabled=True),
                            IDENTITY, [], media),
                    )
                finally:
                    await media.stop(None)

    image = io.BytesIO()
    Image.new('RGB', (32, 32), 'blue').save(image, 'BMP')
    inline = 'data:image/bmp;base64,' + base64.b64encode(image.getvalue()).decode()
    chat, resp, video = asyncio.run(prepared())
    try:
        cls.setUpClass()
        for req in (chat, resp, video):
            start = len(cls.calls)
            status, data = harness.post('/v1/' + req.endpoint, req.body)
            assert status == 200, data
            calls = cls.calls[start:]
            assert [c[0] for c in calls] == ['P', 'D']
            wire = calls[-1][3]
            assert wire['model'] == req.body['model']
            if req is chat:
                assert wire['temperature'] == 1.0
                part = wire['messages'][0]['content'][0]
                assert part['image_url']['url'] == req.body['messages'][0]['content'][0]['image_url']['url']
                assert part['image_url']['url'].startswith('data:image/png;base64,')
            elif req is resp:
                assert wire['temperature'] == 1.0
                assert wire['input'][0]['type'] == 'message'
                assert wire['tool_choice'] == {'type': 'function', 'name': 'lookup'}
            else:
                part = wire['messages'][0]['content'][0]
                assert part['video_url']['url'] == req.body['messages'][0]['content'][0]['video_url']['url']
                assert part['video_url']['url'].startswith('data:video/mp4;base64,')
    finally:
        cls.doClassCleanups()
