"""HTTP integrity checks for spool jobs restored from the persistent cache."""
import asyncio
import base64
from contextlib import asynccontextmanager
import hashlib
import io
import os
from pathlib import Path
import threading
import time
from types import SimpleNamespace

from aiohttp import ClientPayloadError, ClientTimeout, web
from aiohttp.test_utils import TestClient, TestServer
from PIL import Image
import pytest

from shim_media import image_cache
from shim_media.image_cache import DEFAULT_TTL, MediaCache, receipt_key
from shim_media.media_formats import KIMI_PROFILE, upload_digest
from shim_media.media_service import Service


SOURCE = b'uploaded video'
OUTPUT = b'cached video' * 8192
MIME = 'video/mp4'
SCOPE = 'a' * 64
PROFILE = 'default'
HEADERS = {'Content-Type': MIME, 'X-Media-Type': MIME, 'X-Media-Scope': SCOPE,
           'X-Media-Profile': PROFILE}

digest = upload_digest('video', PROFILE, SCOPE, MIME)
digest.update(base64.b64encode(SOURCE))
KEY = digest.hexdigest()
LOOKUP = '/lookup/' + KEY


async def publish(cache, path, body, *, changed=True):
    path.write_bytes(body)
    await cache.save(path, KEY, SCOPE, PROFILE, MIME, MIME, time.time_ns(), kind='video', changed=changed)
    path.unlink()


@asynccontextmanager
async def worker(tmp_path, *, changed=True):
    spool = tmp_path/'spool'
    spool.mkdir()
    cache = MediaCache(tmp_path/'cache', 1 << 20, 60, free_floor=0)
    await cache.start(spool)
    try:
        await publish(cache, tmp_path/'seed', OUTPUT if changed else SOURCE, changed=changed)
        svc = Service(SimpleNamespace(kind='video', workers=1, queue=1), spool, cache)
        app = web.Application()
        app.on_startup.append(svc.start)
        app.on_cleanup.append(svc.stop)
        app.add_routes([web.post('/jobs', svc.submit), web.get('/jobs/{key}', svc.result),
                        web.get('/lookup/{key}', svc.lookup)])
        async with TestClient(TestServer(app), timeout=ClientTimeout(total=5)) as client:
            yield client, svc, cache
    finally:
        await cache.close()


async def post(client):
    async with client.post('/jobs', data=SOURCE, headers=HEADERS) as response:
        assert response.status == 202, await response.text()
        return (await response.json())['id']


@pytest.mark.parametrize('first', ['result', 'lookup'])
@pytest.mark.parametrize('changed', [True, False])
def test_truncated_restored_result_is_a_miss_and_post_retries(tmp_path, monkeypatch, first, changed):
    async def run():
        async with worker(tmp_path, changed=changed) as (client, svc, cache):
            job_id = await post(client)
            result = '/jobs/' + job_id
            assert svc.counters['accepted'] == 0  # POST used the persisted result.
            for url in (result, LOOKUP):
                async with client.get(url + '?skip_unchanged=1', headers=HEADERS) as response:
                    if changed:
                        assert response.status == 200 and response.content_length == len(OUTPUT)
                        assert await response.read() == OUTPUT
                    else:
                        assert response.status == 204 and response.headers['X-Media-Type'] == MIME
                        assert await response.read() == b''

            with cache.path(KEY).open('r+b') as f:
                f.truncate(1)
            first_url, second_url = (result, LOOKUP) if first == 'result' else (LOOKUP, result)
            query = '' if changed else '?skip_unchanged=1'
            async with client.get(first_url + query, headers=HEADERS) as response:
                assert response.status == 404
                assert await response.json() == {'error': 'media_job_not_found'}
            await cache.maintain()
            assert cache.counters['disk_cache_invalidated'] == 1
            async with client.get(second_url + query, headers=HEADERS) as response:
                assert response.status == 404
            assert svc.reserved == 0

            async def reconvert(job):
                (job.path/'out').write_bytes(OUTPUT)
                job.changed = True
                svc.complete(job, 200, MIME)

            monkeypatch.setattr(svc, 'convert', reconvert)
            assert await post(client) == job_id
            async with client.get(result + '?wait=1', headers=HEADERS) as response:
                assert response.status == 200 and await response.read() == OUTPUT
            assert svc.counters['accepted'] == 1

    asyncio.run(run())


@pytest.mark.parametrize('failure', ['slow', 'short_read', 'removed_after_post', 'changed_after_post'])
def test_native_receipt_fallback_and_post_owns_source(tmp_path, monkeypatch, failure):
    monkeypatch.setattr(image_cache, 'LOOKUP_TIMEOUT', .1)
    spool = tmp_path/'spool'
    spool.mkdir()
    receipt_headers = {**HEADERS, 'Content-Type': 'image/png', 'X-Media-Type': 'image/png',
                       'X-Media-Profile': KIMI_PROFILE}
    src = io.BytesIO()
    Image.new('RGB', (400, 300), 'blue').save(src, 'PNG', compress_level=0)
    original = src.getvalue()
    digest = upload_digest('image', KIMI_PROFILE, SCOPE, 'image/png')
    digest.update(base64.b64encode(original))
    wire_key = digest.hexdigest()
    lookup = '/lookup/' + wire_key
    release, entered = threading.Event(), threading.Event()
    pread = image_cache.os.pread

    async def run():
        cache = MediaCache(tmp_path/'cache', 2 << 20, DEFAULT_TTL, free_floor=0)
        await cache.start(spool)
        try:
            await cache.save_receipt(wire_key, SCOPE, KIMI_PROFILE, 'image/png', time.time_ns(),
                                     hashlib.sha256(original).hexdigest(), len(original))
            receipt = cache.path(receipt_key(wire_key))
            inode = receipt.stat().st_ino
            await publish(cache, tmp_path/'video', OUTPUT)
            converted_key = 'b'*64
            converted = tmp_path/'image'
            converted.write_bytes(b'converted')
            await cache.save(converted, converted_key, SCOPE, 'default', 'image/png', 'image/jpeg', time.time_ns())

            def receipt_read(fd, size, offset):
                if image_cache.os.fstat(fd).st_ino == inode:
                    assert size < image_cache.MAX_RECEIPT_BYTES
                    if failure == 'slow':
                        entered.set()
                        assert release.wait(5)
                    elif failure == 'short_read':
                        return pread(fd, size - 1, offset)
                return pread(fd, size, offset)

            monkeypatch.setattr(image_cache.os, 'pread', receipt_read)
            svc = Service(SimpleNamespace(kind='image', workers=1, queue=1), spool, cache)
            app = web.Application()
            app.on_startup.append(svc.start)
            app.on_cleanup.append(svc.stop)
            app.add_routes([web.post('/jobs', svc.submit), web.get('/jobs/{key}', svc.result),
                            web.get('/lookup/{key}', svc.lookup)])
            async with TestClient(TestServer(app), timeout=ClientTimeout(total=5)) as client:
                if failure == 'slow':
                    probe = asyncio.create_task(client.get(lookup+'?skip_unchanged=1', headers=receipt_headers))
                    try:
                        assert await asyncio.to_thread(entered.wait, 3)
                        for hit in await asyncio.gather(
                            cache.get(KEY, SCOPE, PROFILE, MIME, kind='video'),
                            cache.get(converted_key, SCOPE, 'default', 'image/png'),
                        ):
                            assert hit is not None
                            hit.close()
                        async with await probe as response:
                            assert response.status == 404
                    finally:
                        await asyncio.gather(probe, return_exceptions=True)
                async with client.post('/jobs', data=original, headers=receipt_headers) as response:
                    assert response.status == 202
                    jid = (await response.json())['id']
                if failure == 'changed_after_post':
                    out = svc.jobs[jid].path/'out'
                    assert svc.counters['accepted'] == 0
                    receipt.unlink()
                    before = out.stat()
                    # A same-size rewrite with restored mtime must not be reused.
                    with out.open('r+b') as file:
                        file.seek(-8, os.SEEK_END)
                        file.write(b'XXXX')
                    os.utime(out, ns=(before.st_atime_ns, before.st_mtime_ns))
                    started, finish = asyncio.Event(), asyncio.Event()

                    async def fail_revalidation(job):
                        started.set()
                        await finish.wait()
                        svc.complete(job, 502, 'media_worker_failed')

                    async def post_image():
                        async with client.post('/jobs', data=original, headers=receipt_headers) as response:
                            assert response.status == 202
                            return (await response.json())['id']

                    with monkeypatch.context() as patch:
                        patch.setattr(svc, 'convert', fail_revalidation)
                        try:
                            b, c = await asyncio.gather(post_image(), post_image())
                            assert b == c and b != jid
                            assert svc.counters['accepted'] == 1
                            await asyncio.wait_for(started.wait(), 3)
                            async with client.get('/jobs/'+jid, headers=receipt_headers) as response:
                                assert response.status == 404
                        finally:
                            finish.set()
                        async with client.get('/jobs/'+b+'?wait=1', headers=receipt_headers) as response:
                            assert response.status == 502
                    recovered = await post_image()
                    assert recovered not in (b, jid)
                    async with client.get('/jobs/'+recovered+'?wait=1', headers=receipt_headers) as response:
                        assert response.status == 200 and await response.read() == original
                    async with client.get('/jobs/'+b, headers=receipt_headers) as response:
                        assert response.status == 502
                    async with client.get('/jobs/'+jid, headers=receipt_headers) as response:
                        assert response.status == 404
                    return
                if failure == 'removed_after_post':
                    assert svc.counters['accepted'] == 0
                    receipt.unlink()
                    svc.jobs[jid].cache_expires = time.time_ns() - 1

                    async def unavailable_codec(job):
                        svc.complete(job, 502, 'media_worker_failed')

                    monkeypatch.setattr(svc, 'convert', unavailable_codec)
                    # B must join A's readable job. A has not fetched its result yet.
                    async def unexpected_disk_lookup(*args, **kwargs):
                        pytest.fail('a readable transient job must win before checking the receipt')

                    with monkeypatch.context() as patch:
                        patch.setattr(cache, 'get', unexpected_disk_lookup)
                        async with client.post('/jobs', data=original, headers=receipt_headers) as response:
                            assert response.status == 202 and (await response.json())['id'] == jid
                else:
                    assert svc.counters['accepted'] == 1
                    if failure == 'slow':
                        assert cache.counters['disk_cache_lookup_timeouts'] == 2
                        release.set()
                result = '/jobs/' + jid + '?wait=1'
                async with client.get(result, headers=receipt_headers) as response:
                    assert response.status == 200 and await response.read() == original
                async with client.get(result+'&skip_unchanged=1', headers=receipt_headers) as response:
                    assert response.status == 204
                if failure == 'removed_after_post':
                    assert svc.counters['accepted'] == 0
                    async with client.get(lookup+'?skip_unchanged=1', headers=receipt_headers) as response:
                        assert response.status == 404
                    # Local transient truncation must not be reported as 204 either.
                    (svc.jobs[jid].path/'out').write_bytes(b'')
                    async with client.get(result+'&skip_unchanged=1', headers=receipt_headers) as response:
                        assert response.status == 404
        finally:
            release.set()
            await cache.close()

    asyncio.run(run())


def test_invalidating_old_restored_job_preserves_new_cache_generation(tmp_path):
    async def run():
        async with worker(tmp_path) as (client, svc, cache):
            job_id = await post(client)
            old_out = svc.jobs[job_id].path/'out'
            cache.path(KEY).unlink()
            await publish(cache, tmp_path/'replacement', b'new generation')
            with old_out.open('r+b') as f:
                f.truncate(1)

            async with client.get('/jobs/' + job_id, headers=HEADERS) as response:
                assert response.status == 404
            await cache.maintain()
            async with client.get(LOOKUP, headers=HEADERS) as response:
                assert response.status == 200 and await response.read() == b'new generation'

    asyncio.run(run())


def test_truncate_during_restored_result_stream_retires_job(tmp_path, monkeypatch):
    async def run():
        async with worker(tmp_path) as (client, svc, cache):
            job_id = await post(client)
            out = svc.jobs[job_id].path/'out'
            write = web.StreamResponse.write
            open_path = Path.open

            def open_with_read_ahead(path, mode='r', buffering=-1, *args, **kwargs):
                # Model runtimes/filesystems where the default file buffer can
                # consume the whole result before the first HTTP write.
                if path == out and mode == 'rb' and buffering == -1:
                    buffering = 2 * len(OUTPUT)
                return open_path(path, mode, buffering, *args, **kwargs)

            async def truncate_after_first_write(response, data):
                await write(response, data)
                with cache.path(KEY).open('r+b') as f:
                    f.truncate(1)

            with monkeypatch.context() as patch:
                patch.setattr(Path, 'open', open_with_read_ahead)
                patch.setattr(web.StreamResponse, 'write', truncate_after_first_write)
                async with client.get('/jobs/' + job_id, headers=HEADERS) as response:
                    assert response.status == 200 and response.content_length == len(OUTPUT)
                    with pytest.raises(ClientPayloadError):
                        await response.read()
            assert job_id not in svc.jobs
            async with client.get(LOOKUP, headers=HEADERS) as response:
                assert response.status == 404

    asyncio.run(run())
