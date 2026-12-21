"""Exercise repeated media delivery through the compiled gateway and real Worker."""
import asyncio
import base64
import io
from pathlib import Path
import subprocess
import tempfile

from aiohttp import ClientSession, UnixConnector
from PIL import Image
from imageio_ffmpeg import get_ffmpeg_exe

GLM_FRAMES = 'glm5next-video-rgb24-v1'

from gateway_testkit import capture_wire, worker


async def kimi(sock, body):
    request = await capture_wire(sock, 'kimi-k3.1-pro', 'chat/completions', body,
                                 kimi_stream_include_usage=True)
    return request['body']


def test_worker_compatibility_rewrites_once_preserves_native_bytes_and_enforces_job_scope():
    async def main():
        with tempfile.TemporaryDirectory(dir='/tmp') as temp:
            async with worker(Path(temp)) as sock, ClientSession(connector=UnixConnector(path=sock)) as http:
                image = io.BytesIO()
                Image.new('RGB', (80, 80), 'blue').save(image, 'BMP')
                inline = 'data:image/bmp;base64,' + base64.b64encode(image.getvalue()).decode()
                body = {'stream': True, 'temperature': .3, 'messages': [{'role': 'user', 'content': [
                    {'type': 'image_url', 'image_url': {'url': inline, 'uuid': 'original'}}]}]}
                first = await kimi(sock, body)
                assert first['temperature'] == 1.0
                assert first['stream_options'] == {'include_usage': True}
                part = first['messages'][0]['content'][0]['image_url']
                assert part['url'].startswith('data:image/png;base64,') and 'uuid' not in part
                part['uuid'] = 'normalized'
                second = await kimi(sock, dict(body, messages=first['messages']))
                assert second == first
                async with http.get('http://media/image/health') as res:
                    assert (await res.json())['converted'] == 1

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
            async with worker(directory) as sock:
                first = await kimi(sock, body)
                result = first['messages'][0]['content'][0]
                encoded = result['video_url']['url']
                assert encoded.startswith('data:video/mp4;base64,') and 'uuid' not in result
                assert base64.b64decode(encoded.split(',', 1)[1])[4:8] == b'ftyp'
                result['uuid'] = 'converted'
                assert first == await kimi(sock, {'messages': first['messages']})
                async with ClientSession(connector=UnixConnector(path=sock)) as http:
                    async with http.get('http://media/video/health') as res:
                        assert (await res.json())['converted'] == 1
    asyncio.run(main())
