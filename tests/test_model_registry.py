"""Hot reload uses the actual Rust listener. No model server or production origins."""
import asyncio, json
from pathlib import Path
from aiohttp import web
from aiohttp.test_utils import TestServer
from gateway_testkit import RustClient, worker


async def publish(client, doc):
    p = Path(client.temp.name) / 'rules.json'
    p.with_suffix('.pending').write_text(json.dumps(doc))
    p.with_suffix('.pending').replace(p)
    await asyncio.sleep(2.5)


def test_inherited_models_and_atomic_reload(tmp_path):
    async def run():
        doc = json.loads(Path('configs/model-registry.example.json').read_text())
        sent = []
        async def backend(request):
            sent.append(await request.json())
            return web.json_response({'id':'chatcmpl_1','object':'chat.completion','choices':[{'index':0,'message':{'role':'assistant','content':'OK'},'finish_reason':'stop'}],'usage':{'prompt_tokens':5,'completion_tokens':1,'total_tokens':6}})
        app = web.Application()
        app.router.add_post('/v1/chat/completions', backend)
        async with TestServer(app) as server, worker(tmp_path) as sock:
            for entry in doc['models'].values():
                entry['route'] = str(server.make_url('/')).rstrip('/')
            async with RustClient(doc, media_socket=sock) as client:
                async def check(model, expected, **options):
                    reply = await client.post('/v1/chat/completions',json=dict(model=model,messages=[{'role':'user','content':'hi'}],top_k=10,**options))
                    assert reply.status == 200, await reply.text()
                    await reply.read()
                    assert sent[-1]['model'] == model and sent[-1]['top_k']==40
                    assert sent[-1]['temperature'] == expected
                await check('demo-a',0.6)
                await check('demo-a',0.2,temperature=0.2)
                await check('demo-b',0.3,temperature=0.2)
                doc['templates']['base']['extends']='interactive'
                doc['templates']['interactive']['binding']['parameter_policy']['sampling']['temperature']={'force':0.7}
                await publish(client, doc)
                await check('demo-b',0.3,temperature=0.2)
                del doc['templates']['base']['extends']
                await publish(client, doc)
                await check('demo-b',0.7,temperature=0.2)
                await check('demo-a',0.2,temperature=0.2)
    asyncio.run(run())


def test_image_output_reload_and_cache(tmp_path):
    import base64, io
    from PIL import Image, PngImagePlugin
    from aiohttp import ClientSession, UnixConnector
    async def run():
        doc = json.loads(Path('configs/model-registry.example.json').read_text())
        doc['common'] = {'media_limits': json.loads(Path('configs/backend-bindings.loopback.json').read_text())['media_limits']}
        img = io.BytesIO()
        meta = PngImagePlugin.PngInfo()
        meta.add_text('Comment', 'acTL' + 'x' * 1024)  # text, not an animation chunk
        Image.effect_noise((640, 320), 90).convert('RGB').save(img, 'PNG', pnginfo=meta)
        source = 'data:image/png;base64,' + base64.b64encode(img.getvalue()).decode()
        seen = []
        entered, release = asyncio.Event(), asyncio.Event()
        async def backend(request):
            parts = (await request.json())['messages'][0]['content']
            seen.append(parts[0]['image_url']['url'])
            if len(seen) == 1:
                entered.set()
                await release.wait()
            return web.json_response({'id':'chatcmpl_img','object':'chat.completion','choices':[{'index':0,'message':{'role':'assistant','content':'OK'},'finish_reason':'stop'}],'usage':{'prompt_tokens':5,'completion_tokens':1,'total_tokens':6}})
        app = web.Application()
        app.router.add_post('/v1/chat/completions', backend)
        async with TestServer(app) as server, worker(tmp_path) as sock:
            for entry in doc['models'].values():
                entry['route'] = str(server.make_url('/')).rstrip('/')
            async with RustClient(doc, media_socket=sock) as client:
                async def send(model='demo-a'):
                    reply = await client.post('/v1/chat/completions',json={'model':model,'messages':[{'role':'user','content':[{'type':'image_url','image_url':{'url':source}}]}]})
                    assert reply.status == 200, await reply.text()
                    await reply.read()
                pending = asyncio.create_task(send())
                await asyncio.wait_for(entered.wait(), 8)
                try:
                    assert seen[-1] == source
                    rule = doc['templates']['base']['binding']['image_output'] = dict(native_formats=['image/jpeg'], max_width=320, max_height=160, max_output_bytes=16384)
                    doc['models']['demo-b']['binding']['image_output'] = {'max_width': 100}
                    await publish(client, doc)
                    for model, width in [('demo-a',320), ('demo-b',100)]:
                        await send(model)
                        assert seen[-1].startswith('data:image/jpeg;base64,')
                        data = base64.b64decode(seen[-1].split(',',1)[1])
                        assert len(data) <= 16384
                        with Image.open(io.BytesIO(data)) as pic:
                            assert pic.width <= width and pic.height <= 160
                finally:
                    release.set()
                    await pending
                rule['max_width'] = 0
                await publish(client, doc)
                await send()
                assert seen[-1] == seen[1]
                del doc['templates']['base']['binding']['image_output']
                del doc['models']['demo-b']['binding']['image_output']
                await publish(client, doc)
                await send()
                assert seen[-1] == source
                async with ClientSession(connector=UnixConnector(path=sock)) as c:
                    h = await (await c.get('http://local/image/health')).json()
                    assert h['accepted'] == 3, h
    asyncio.run(run())
