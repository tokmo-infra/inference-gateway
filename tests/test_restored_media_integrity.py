"""HTTP integrity checks for spool jobs restored from the persistent cache."""
import asyncio
import base64
from contextlib import asynccontextmanager
from pathlib import Path
import time
from types import SimpleNamespace

from aiohttp import ClientPayloadError, ClientTimeout, web
from aiohttp.test_utils import TestClient, TestServer
import pytest

from shim_media.image_cache import MediaCache
from shim_media.media_formats import upload_digest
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
