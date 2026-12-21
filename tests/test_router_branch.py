"""Pass actual Shim output through the pinned Router's loopback P/D harness."""

import asyncio
import base64
import io
from pathlib import Path
import subprocess
import tempfile

from PIL import Image
from imageio_ffmpeg import get_ffmpeg_exe

from gateway_testkit import capture_wire, worker


def test_shim_to_router_loopback(monkeypatch, router_http):
    ffmpeg = get_ffmpeg_exe()
    monkeypatch.setenv('SHIM_MEDIA_FFMPEG', ffmpeg)
    harness = router_http()

    async def prepared():
        kimi = {'stream': False, 'temperature': 1.0, 'max_tokens': 32, 'messages': [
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
                return (
                    await capture_wire(sock, 'kimi-k3.1-pro', 'chat/completions', kimi),
                    await capture_wire(sock, 'deepseek-v4.1-flash-1017', 'responses', ds),
                    await capture_wire(sock, 'glm-5.3-flash', 'chat/completions', glm),
                )

    image = io.BytesIO()
    Image.new('RGB', (32, 32), 'blue').save(image, 'BMP')
    inline = 'data:image/bmp;base64,' + base64.b64encode(image.getvalue()).decode()
    chat, resp, video = asyncio.run(prepared())
    for req in (chat, resp, video):
        start = len(router_http.calls)
        status, data = harness.post(req['path'], req['body'])
        assert status == 200, data
        calls = router_http.calls[start:]
        assert [c[0] for c in calls] == ['P', 'D']
        wire = calls[-1][3]
        assert wire['model'] == req['body']['model']
        if req is chat:
            assert wire['temperature'] == 1.0
            part = wire['messages'][0]['content'][0]
            assert part['image_url']['url'] == req['body']['messages'][0]['content'][0]['image_url']['url']
            assert part['image_url']['url'].startswith('data:image/png;base64,')
        elif req is resp:
            assert wire['temperature'] == 1.0
            assert wire['input'][0]['type'] == 'message'
            assert wire['tool_choice'] == {'type': 'function', 'name': 'lookup'}
        else:
            part = wire['messages'][0]['content'][0]
            assert part['video_url']['url'] == req['body']['messages'][0]['content'][0]['video_url']['url']
            assert part['video_url']['url'].startswith('data:video/mp4;base64,')
