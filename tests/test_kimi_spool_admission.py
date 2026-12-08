"""Offline: PYTHONPATH=src python -m pytest -q tests/test_kimi_spool_admission.py

Use the real Worker handlers, Unix HTTP, filesystem and codec subprocess. The
only scheduling hook pauses convert *after* admission, before invoking the real
codec. No public listener, model, production inputs, or large files needed.
"""
import asyncio
from contextlib import asynccontextmanager, suppress
from io import BytesIO
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace

from aiohttp import ClientSession, ClientTimeout, UnixConnector, web
from PIL import Image

from shim_media import media_service as worker
from shim_media.media_formats import KIMI_INPUT, KIMI_PROFILE


JOBS = 'http://media/image/v1/jobs'
HEALTH = 'http://media/image/health'
SCOPE = 'a' * 64


def png(index):
    buf = BytesIO()
    with Image.new('RGB', (16, 12), (index, 27, 99)) as im:
        im.save(buf, 'PNG')
    return buf.getvalue()


def headers(profile=KIMI_PROFILE):
    return {'X-Media-Profile': profile, 'X-Media-Scope': SCOPE, 'Content-Type': 'image/png'}


async def chunked(raw):
    yield raw


@asynccontextmanager
async def lab(tmp_path, monkeypatch, *, workers=2, cap=None):
    # The codec is launched with sys.executable -m shim_media.codec. Pin it to the
    # very same source tree used by this test (also supports a pre-fix checkout).
    monkeypatch.setenv('PYTHONPATH', str(Path(worker.__file__).resolve().parents[1]))
    spool = tmp_path / 'spool'
    spool.mkdir()
    svc = worker.Service(SimpleNamespace(kind='image', workers=workers, queue=8), spool)
    if cap is not None:
        svc.max_spool = cap
    gate = asyncio.Event()
    convert = svc.convert

    async def gated(job):
        await gate.wait()
        await convert(job)

    monkeypatch.setattr(svc, 'convert', gated)
    app = web.Application(handler_args={'auto_decompress': False})
    app.add_routes([web.post('/image/v1/jobs', svc.submit), web.get('/image/v1/jobs/{key}', svc.result),
                    web.get('/image/health', svc.health)])
    app.on_startup.append(svc.start)
    app.on_cleanup.append(svc.stop)
    runner = web.AppRunner(app, access_log=None, handler_cancellation=True)
    await runner.setup()
    try:
        # pytest temp paths can exceed sockaddr_un.sun_path on both macOS and Linux.
        with TemporaryDirectory(dir='/tmp', prefix='spool-') as short:
            path = str(Path(short) / 'w.sock')
            await web.UnixSite(runner, path).start()
            async with ClientSession(connector=UnixConnector(path=path), timeout=ClientTimeout(total=20)) as http:
                yield SimpleNamespace(http=http, sock=path, spool=spool, gate=gate, svc=svc)
    finally:
        gate.set()
        await runner.cleanup()


async def post(lab, data, *, profile=KIMI_PROFILE, extra=None):
    async with lab.http.post(JOBS, data=data, headers={**headers(profile), **(extra or {})}) as res:
        return res.status, await res.json()


async def health(lab):
    async with lab.http.get(HEALTH) as res:
        assert res.status == 200
        return await res.json()


async def until(lab, **fields):
    # Wait for observed state, not an estimated codec/upload duration.
    async def poll():
        while True:
            h = await health(lab)
            if all(h[k] == v for k, v in fields.items()):
                return h
            await asyncio.sleep(.01)
    try:
        return await asyncio.wait_for(poll(), 8)
    except asyncio.TimeoutError:
        raise AssertionError(f'expected {fields}; actual {await health(lab)}') from None


async def result(lab, key, expected):
    async with lab.http.get(f'{JOBS}/{key}?wait=1', headers={'X-Media-Scope': SCOPE}) as res:
        raw = await res.read()
        assert (res.status, res.content_type, raw) == (200, 'image/png', expected)


async def check_settled(lab, outputs, monkeypatch):
    retained = sum(map(len, outputs))
    await until(lab, uploading=0, running=0, queued=0, reserved_bytes=retained, decode_reserved_bytes=0)
    assert sorted(p.read_bytes() for p in lab.spool.glob('job-*/out')) == sorted(outputs)
    assert not list(lab.spool.glob('job-*/src')) and not list(lab.spool.glob('job-*/scratch'))
    # Keep the real sweeper and real eviction logic; don't wait a production TTL.
    monkeypatch.setattr(worker, 'TTL', 0)
    await until(lab, reserved_bytes=0)
    assert not list(lab.spool.iterdir())


def test_six_distinct_native_images_in_flight_then_real_slot_limit(tmp_path, monkeypatch):
    async def run():
        async with lab(tmp_path, monkeypatch) as w:
            assert w.svc.max_spool == 4 * 1024**3  # increasing the pool is not the fix
            images = [png(i) for i in range(6)]
            assert len(set(images)) == 6
            replies = await asyncio.gather(*(post(w, raw) for raw in images))
            statuses = [s for s, _ in replies]
            assert statuses == [202] * 6, f'concurrent distinct small PNGs: {statuses}'
            ids = [value['id'] for _, value in replies]
            assert len(set(ids)) == 6
            h = await until(w, running=2, queued=4, uploading=0, accepted=6, reused=0, ok=0)
            # Native PNG result links the source inode; six live inputs own
            # exactly their source bytes (no output copy or per-job allowance).
            assert h['reserved_bytes'] == sum(map(len, images)) < w.svc.max_spool
            assert sorted(p.read_bytes() for p in w.spool.glob('job-*/src')) == sorted(images)
            for key in ids:
                async with w.http.get(f'{JOBS}/{key}', headers={'X-Media-Scope': SCOPE}) as res:
                    assert (res.status, await res.json()) == (202, {'state': 'working'})
            refused = png(7)
            assert await post(w, refused) == (429, {'error': 'media_queue_full'})
            await until(w, busy=1, busy_admission=1, busy_spool=0, busy_jobs=0, accepted=6,
                        reserved_bytes=h['reserved_bytes'])
            w.gate.set()
            await asyncio.gather(*(result(w, k, raw) for k, raw in zip(ids, images)))
            status, reply = await post(w, refused)
            assert status == 202
            await result(w, reply['id'], refused)
            await check_settled(w, [*images, refused], monkeypatch)
    asyncio.run(run())


def test_shared_budget_exact_fill_cancel_and_retry(tmp_path, monkeypatch):
    # Unknown-length Kimi image holds its source ceiling during upload. A non-Kimi
    # job holds the generic image reservation in that very same worker/spool.
    normal_charge = worker.DEFAULT['image'][5]
    cap = normal_charge + KIMI_INPUT

    async def run():
        async with lab(tmp_path, monkeypatch, workers=3, cap=cap) as w:
            normal, retry = png(10), png(11)
            status, job = await post(w, normal, profile='default')
            assert status == 202
            await until(w, running=1, reserved_bytes=normal_charge)
            normal_dirs = set(w.spool.iterdir())
            assert len(normal_dirs) == 1
            _, writer = await asyncio.open_unix_connection(w.sock)
            try:
                # A real, incomplete chunked upload. Keep the socket open until the
                # handler acknowledges consumption in /health, then disconnect.
                prefix = png(12)[:20]
                head = {'Host': 'media', 'Transfer-Encoding': 'chunked', **headers()}
                writer.write(('POST /image/v1/jobs HTTP/1.1\r\n' + ''.join(f'{k}: {v}\r\n' for k, v in head.items())
                              + '\r\n').encode() + f'{len(prefix):x}\r\n'.encode() + prefix + b'\r\n')
                await writer.drain()
                await until(w, uploading=1, running=1, queued=0, reserved_bytes=cap, upload_bytes=len(normal)+len(prefix))
                assert len(set(w.spool.iterdir()) - normal_dirs) == 1
                assert await post(w, retry) == (429, {'error': 'media_queue_full'})
                await until(w, busy_spool=1, busy_admission=0, busy_jobs=0, busy=1, reserved_bytes=cap, accepted=1)
            finally:
                writer.close()
                with suppress(ConnectionError):
                    await writer.wait_closed()
            await until(w, uploading=0, running=1, busy=1, reserved_bytes=normal_charge, accepted=1)
            assert set(w.spool.iterdir()) == normal_dirs
            status, new = await post(w, retry)
            assert status == 202
            w.gate.set()
            await asyncio.gather(result(w, job['id'], normal), result(w, new['id'], retry))
            await check_settled(w, [normal, retry], monkeypatch)
    asyncio.run(run())


def test_unknown_upload_one_byte_over_budget_and_failed_digest_cleanup(tmp_path, monkeypatch):
    async def run():
        async with lab(tmp_path, monkeypatch, cap=KIMI_INPUT-1) as w:
            raw = png(15)
            assert await post(w, chunked(raw)) == (429, {'error': 'media_queue_full'})
            await until(w, busy_spool=1, busy_admission=0, reserved_bytes=0, accepted=0)
            assert not list(w.spool.iterdir())
            assert await post(w, raw, extra={'X-Media-Key': '0'*64}) == (400, {'error': 'invalid_media_digest'})
            await until(w, uploading=0, reserved_bytes=0, accepted=0)
            assert not list(w.spool.iterdir())
            status, job = await post(w, raw)
            assert status == 202
            w.gate.set()
            await result(w, job['id'], raw)
            await check_settled(w, [raw], monkeypatch)
    asyncio.run(run())


def test_chunked_upload_shrinks_before_codec_and_cancelled_reader_unpins(tmp_path, monkeypatch):
    async def run():
        async with lab(tmp_path, monkeypatch, cap=KIMI_INPUT) as w:
            first, second = png(20), png(21)
            status, one = await post(w, chunked(first))
            assert status == 202
            h = await until(w, running=1, uploading=0)
            assert h['reserved_bytes'] == len(first) < KIMI_INPUT
            status, two = await post(w, second)
            assert status == 202 and one['id'] != two['id']
            await until(w, running=2, accepted=2, ok=0)

            # Abandon a real wait=1 download before a codec can finish. Observe
            # the reader pin so closing the socket before HTTP dispatch cannot pass.
            async def readers(count):
                while w.svc.jobs[one['id']].readers != count:
                    await asyncio.sleep(.01)

            _, writer = await asyncio.open_unix_connection(w.sock)
            try:
                writer.write((f"GET /image/v1/jobs/{one['id']}?wait=1 HTTP/1.1\r\n"
                              f"Host: media\r\nX-Media-Scope: {SCOPE}\r\n\r\n").encode())
                await writer.drain()
                await asyncio.wait_for(readers(1), 5)
            finally:
                writer.close()
                with suppress(ConnectionError):
                    await writer.wait_closed()
            await asyncio.wait_for(readers(0), 5)
            w.gate.set()
            await asyncio.gather(result(w, one['id'], first), result(w, two['id'], second))
            await check_settled(w, [first, second], monkeypatch)
    asyncio.run(run())


def test_non_native_image_needs_space_for_output_too(tmp_path, monkeypatch):
    buf = BytesIO()
    with Image.new('RGB', (16, 12), (22, 27, 99)) as image:
        image.save(buf, 'BMP')
    raw = buf.getvalue()

    async def send(w):
        w.gate.set()
        status, reply = await post(w, raw, extra={'Content-Type': 'image/bmp'})
        if status != 202:
            return status, reply
        async with w.http.get(JOBS + '/' + reply['id'] + '?wait=1', headers={'X-Media-Scope': SCOPE}) as res:
            return res.status, await res.read() if res.status == 200 else await res.json()

    async def run():
        # The source fits exactly; an independently encoded output cannot be
        # charged as a hard link. The slot count is nowhere near saturation.
        for enough in (False, True):
            root = tmp_path / str(enough)
            root.mkdir()
            async with lab(root, monkeypatch, cap=None if enough else len(raw)) as w:
                status, value = await send(w)
                if enough:
                    assert status == 200
                    with Image.open(BytesIO(value)) as decoded:
                        assert decoded.format == 'PNG' and decoded.size == (16, 12)
                        assert decoded.getpixel((0, 0)) == (22, 27, 99)
                    await check_settled(w, [value], monkeypatch)
                else:
                    assert (status, value) == (429, {'error': 'media_queue_full'})
                    await until(w, busy_spool=1, busy_admission=0, reserved_bytes=0, uploading=0, running=0)
                    assert not any(p.is_file() for p in w.spool.rglob('*'))
    asyncio.run(run())


def test_glm_pair_waits_for_shared_decode_memory_then_completes(tmp_path, monkeypatch):
    async def run():
        async with lab(tmp_path, monkeypatch) as w:
            # Fit exactly one 16x12 image despite two available codec slots.
            charge = 64 * worker.MIB + 16 * 12 * 16
            w.svc.decode_budget = charge
            jobs = [await post(w, png(i), profile='glm-image-v1') for i in (7, 8)]
            assert [s for s, _ in jobs] == [202, 202]
            await until(w, running=1, waiting_for_decode_budget=1, decode_reserved_bytes=charge)
            w.gate.set()
            for _, job in jobs:
                async with w.http.get(f"{JOBS}/{job['id']}?wait=1", headers={'X-Media-Scope': SCOPE}) as res:
                    assert res.status == 200 and await res.read()
            h = await until(w, running=0, queued=0, decode_reserved_bytes=0)
            assert h['max_decode_reserved_bytes'] == charge
    asyncio.run(run())
