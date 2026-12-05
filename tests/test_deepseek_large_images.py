"""Actual codec/Worker/Rust HTTP coverage for preprocessing large DeepSeek images."""
import argparse
import asyncio
import base64
import copy
import hashlib
import io
import json
import os
from pathlib import Path
import struct
import tempfile
import time

import pytest
from aiohttp import web, ClientSession, UnixConnector
from aiohttp.test_utils import TestServer
from PIL import Image, ImageDraw

from shim import shim
from shim_media.codec import still, ds_span
from shim_media.media_formats import (DEEPSEEK_INPUT, DEEPSEEK_DECODE_MEMORY,
    DEEPSEEK_QUEUE_SECONDS, IMAGE_LIMIT, upload_digest)
from shim_media.media_service import Service, Job, deepseek_decode_bytes
from test_backend_handoff import worker
from test_rust_http import RustClient
from test_rust_runtime import rust_environment, binding  # noqa: F401

MODEL = 'deepseek-v4.1-flash-1017'


@pytest.fixture(scope='module')
def originals(tmp_path_factory):
    root = tmp_path_factory.mktemp('large-images')
    result = []
    for name, size, fmt in [('8192.png', (8192, 8192), 'PNG'), ('48mib.bmp', (4096, 4096), 'BMP')]:
        path = root / name
        with Image.new('RGB', size, 'red') as im:
            ImageDraw.Draw(im).rectangle((0, size[1]//2, size[0], size[1]), fill='blue')
            im.save(path, fmt)
        result.append(path)
    assert result[1].stat().st_size > 40 * 2**20
    return result


def assert_model_image(data):
    assert len(data) <= IMAGE_LIMIT
    with Image.open(io.BytesIO(data)) as im:
        assert max(im.size) <= 8192 and ds_span(*im.size) <= 1024
        rgb = im.convert('RGB')
        upper = rgb.getpixel((im.width//2, im.height//4))
        lower = rgb.getpixel((im.width//2, 3*im.height//4))
        assert upper[0] > 200 and upper[2] < 50
        assert lower[2] > 200 and lower[0] < 50


def test_large_sources_compress_to_model_budget_and_repeat_exactly(originals, tmp_path):
    for src in originals:
        mime = 'image/png' if src.suffix == '.png' else 'image/bmp'
        outputs = []
        for attempt in range(2):
            out = tmp_path / (src.name + str(attempt))
            kind, changed = still(mime, src, out, 'deepseek')
            assert changed and kind == 'image/jpeg'
            data = out.read_bytes()
            assert_model_image(data)
            outputs.append(hashlib.sha256(data).hexdigest())
        assert outputs[0] == outputs[1]


@pytest.mark.parametrize('size', [(100_000, 1), (1, 100_000), (8192, 2), (2, 8192)])
def test_extreme_aspect_ratio_is_checked_after_padding(size, tmp_path):
    src, out = tmp_path/'in.png', tmp_path/'out'
    with Image.new('RGB', size, 'red') as im:
        im.save(src)
    still('image/png', src, out, 'deepseek')
    with Image.open(out) as im:
        assert ds_span(*im.size) <= 1024 and max(im.size) <= 8192
    assert out.stat().st_size <= IMAGE_LIMIT


def test_source_pixel_resource_guard_precedes_full_decode(tmp_path):
    # Valid BMP header with no pixel payload: the resource check must not decode it.
    path = tmp_path/'huge.bmp'
    path.write_bytes(b'BM' + struct.pack('<IHHI', 54, 0, 0, 54) +
        struct.pack('<IiiHHIIiiII', 40, 10001, 10000, 1, 24, 0, 0, 0, 0, 0, 0))
    with pytest.raises(ValueError, match='media_source_pixels_exceeded'):
        deepseek_decode_bytes(path, 'image/bmp')


def test_weighted_decode_admission_releases_memory_without_starving_small_jobs(tmp_path):
    async def run():
        svc = Service(argparse.Namespace(kind='image', workers=3, queue=8), tmp_path)
        active = []
        async def convert(job):
            active.append((job.key, svc.decode_bytes))
            assert svc.decode_bytes <= DEEPSEEK_DECODE_MEMORY
            await asyncio.sleep(.02)
            svc.finish(job, 200, 'image/jpeg')
        svc.convert = convert
        jobs = []
        for i, amount in enumerate((3*DEEPSEEK_DECODE_MEMORY//4, 3*DEEPSEEK_DECODE_MEMORY//4, 1)):
            job = Job(str(i), 'image/png', tmp_path, time.monotonic()+DEEPSEEK_QUEUE_SECONDS,
                0, time.monotonic(), 'deepseek', 'a'*64, decode_bytes=amount)
            jobs.append(job);svc.queue.append(job)
        tasks = [asyncio.create_task(svc.worker()) for _ in range(3)]
        try:
            await asyncio.wait_for(asyncio.gather(*(j.done.wait() for j in jobs)), 2)
            await asyncio.sleep(0)
            assert [key for key, _ in active] == ['0', '2', '1']
            assert svc.decode_bytes == 0 and svc.running == 0
        finally:
            for task in tasks:task.cancel()
            await asyncio.gather(*tasks, return_exceptions=True)
    asyncio.run(run())


def parts(api, sources):
    result = []
    for i, (mime, encoded) in enumerate(sources):
        url = 'data:'+mime+';base64,'+encoded
        if api == 'responses':part={'type':'input_image','image_url':url}
        elif api == 'messages':part={'type':'image','source':{'type':'base64','media_type':mime,'data':encoded}}
        else:part={'type':'image_url','image_url':{'url':url}}
        part['uuid']='source-'+str(i)
        result.append({'role':'user','content':[part]})
    return result


def test_actual_rust_three_protocols_large_input_and_fresh_worker_history(rust_environment, monkeypatch, originals):
    """No GPU mock can pass until the real Rust adapter and codec normalize bytes."""
    captured=[]
    async def backend(request):
        body=await request.json();captured.append(body)
        if request.path.endswith('/responses'):
            return web.json_response({'id':'resp-test','object':'response','status':'completed','created_at':1,
                'output':[{'type':'message','role':'assistant','content':[{'type':'output_text','text':'RED BLUE'}]}],
                'usage':{'input_tokens':100,'input_tokens_details':{'cached_tokens':0},'output_tokens':2,'total_tokens':102}})
        if request.path.endswith('/messages'):
            return web.json_response({'id':'msg-test','type':'message','role':'assistant',
                'content':[{'type':'text','text':'RED BLUE'}],'stop_reason':'end_turn',
                'usage':{'input_tokens':100,'cache_read_input_tokens':0,'output_tokens':2}})
        return web.json_response({'id':'chat-test','object':'chat.completion','choices':[
            {'index':0,'message':{'role':'assistant','content':'RED BLUE'},'finish_reason':'stop'}],
            'usage':{'prompt_tokens':100,'prompt_tokens_details':{'cached_tokens':0},'completion_tokens':2,'total_tokens':102}})

    async def run():
        app=web.Application(client_max_size=256*2**20)
        app.router.add_post('/v1/{tail:.*}',backend)
        async with TestServer(app) as upstream:
            rules={'model_routes':{MODEL:str(upstream.make_url('/')).rstrip('/')},
                'backend_bindings':{MODEL:binding('dynamo-contract')}}
            monkeypatch.setattr(shim,'rules',lambda:rules)
            monkeypatch.setenv('SHIM_MEDIA_ENABLE','1')
            sources=[('image/png',base64.b64encode(originals[0].read_bytes()).decode()),
                     ('image/bmp',base64.b64encode(originals[1].read_bytes()).decode())]
            small=io.BytesIO()
            with Image.new('RGB',(64,64),'red') as im:im.save(small,'PNG')
            sources += [('image/png',base64.b64encode(small.getvalue()).decode())]*6
            expected={}
            for replay in range(2):
                with tempfile.TemporaryDirectory(dir='/tmp') as temp:
                    async with worker(Path(temp)) as sock:
                        monkeypatch.setenv('SHIM_MEDIA_SOCKET',sock)
                        async with RustClient({}) as client:
                            for api in ('chat/completions','responses','messages'):
                                key='input' if api=='responses' else 'messages'
                                for count in (6,7,8):
                                    body={'model':MODEL,'store':False,'stream':False,
                                        key:parts(api,sources[:count])}
                                    response=await client.post('/v1/'+api,json=body)
                                    assert response.status==200,await response.text()
                                    await response.read()
                                    wire=captured[-1][key]
                                    if api in expected:
                                        assert wire[:6]==expected[api][:6]
                                    expected[api]=copy.deepcopy(wire)
                                    for i, msg in enumerate(wire):
                                        part=msg['content'][0]
                                        url=(part['source']['data'] if api=='messages' else
                                             part['image_url']['url'] if api=='chat/completions' else part['image_url'])
                                        data=base64.b64decode(url if api=='messages' else url.split(',',1)[1])
                                        if i<2:
                                            assert_model_image(data)
                                            assert 'uuid' not in part
                                body[key].append({'role':'user','content':'Text appended after eight images.'})
                                response=await client.post('/v1/'+api,json=body)
                                assert response.status==200,await response.text()
                                await response.read()
                                assert captured[-1][key][:-1]==expected[api]
                        async with ClientSession(connector=UnixConnector(path=sock)) as http:
                            async with http.get('http://media/image/health') as response:
                                health=await response.json()
                                assert health['decode_reserved_bytes']==0
                                assert health['max_decode_reserved_bytes']<=DEEPSEEK_DECODE_MEMORY
    asyncio.run(run())
