"""Offline acceptance of persistent cache through the existing Unix HTTP API."""
import asyncio
import base64
from contextlib import asynccontextmanager
import hashlib
import io
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
from types import SimpleNamespace

from aiohttp import ClientSession, ClientTimeout, UnixConnector
from imageio_ffmpeg import get_ffmpeg_exe
from PIL import Image
import pytest

from shim_media import image_cache
from shim_media.image_cache import MediaCache, DEFAULT_MAX_BYTES, DEFAULT_TTL
from shim_media.media_formats import KIMI_PROFILE, upload_digest

SCOPE = 'a' * 64
PROFILE = 'deepseek'
PREFIX = 'http://media/image'


def headers(mime='image/png', **overrides):
    return {'Content-Type': mime, 'X-Media-Type': mime, 'X-Media-Profile': PROFILE,
            'X-Media-Scope': SCOPE, **overrides}


def png(size, **options):
    out = io.BytesIO()
    Image.new('RGB', size, 'blue').save(out, 'PNG', **options)
    return out.getvalue()


@asynccontextmanager
async def worker(root, cache_dir=None, *, source=None):
    socket = root / 'media.sock'
    env = {**os.environ, 'PYTHONPATH': str(source or Path(image_cache.__file__).resolve().parents[1]),
           'SHIM_MEDIA_IMAGE_CACHE_MAX_BYTES': str(DEFAULT_MAX_BYTES),
           'SHIM_MEDIA_IMAGE_CACHE_TTL_SECONDS': str(DEFAULT_TTL)}
    env.pop('SHIM_MEDIA_IMAGE_CACHE_DIR', None)
    extra = () if cache_dir is None else ('--image-cache-dir', str(cache_dir))
    child = await asyncio.create_subprocess_exec(sys.executable, '-B', '-m', 'shim_media.media_service',
        '--socket', str(socket), '--spool', str(root/'spool'), *extra, env=env,
        stdout=asyncio.subprocess.DEVNULL, stderr=asyncio.subprocess.PIPE)
    try:
        async with ClientSession(connector=UnixConnector(path=str(socket)),
                                 timeout=ClientTimeout(total=10)) as session:
            async with asyncio.timeout(6):
                while not socket.exists():
                    if child.returncode is not None:
                        raise AssertionError((await child.stderr.read()).decode())
                    await asyncio.sleep(.01)
            yield session
    finally:
        if child.returncode is None:
            child.terminate()
        try:
            _, stderr = await asyncio.wait_for(child.communicate(), 8)
        except asyncio.TimeoutError:
            child.kill()
            await child.communicate()
            raise
        assert child.returncode == 0, stderr.decode()


async def health(session):
    async with session.get(PREFIX+'/health') as reply:
        return await reply.json()


def wire_key(raw, mime='image/png'):
    digest = upload_digest('image', PROFILE, SCOPE, mime)
    digest.update(base64.b64encode(raw))
    return digest.hexdigest()


async def post_job(session, raw, mime='image/png', extra=None):
    async with session.post(PREFIX+'/v1/jobs', data=raw, headers=headers(mime, **(extra or {}))) as reply:
        assert reply.status == 202, await reply.text()
        return (await reply.json())['id']


async def submit(session, raw, mime='image/png', extra=None):
    jid = await post_job(session, raw, mime, extra)
    async with session.get(PREFIX+'/v1/jobs/'+jid+'?wait=1&skip_unchanged=1', headers=headers(mime)) as reply:
        return reply.status, reply.headers.get('X-Media-Type', reply.content_type), await reply.read()


def test_restart_get_and_legacy_post_reuse_and_no_second_encoding():
    async def run(root):
        large = png((4096, 4096))  # Pixel budget triggers resize even below the old lookup threshold.
        assert len(large) < 190_000
        uri = PREFIX+'/v1/lookup/'+wire_key(large)+'?wait=1&skip_unchanged=1'
        async with worker(root) as session:
            status, mime, converted = await submit(session, large)
            assert status == 200 and mime == 'image/jpeg' and converted != large
            assert (await health(session))['converted'] == 1
        async with worker(root) as session:
            h = await health(session)
            assert h['disk_cache_max_bytes'] == 128 * 2**30
            assert h['disk_cache_ttl_seconds'] == 24 * 3600
            assert h['disk_cache_entries'] == 1
            async with session.get(uri, headers=headers(**{'X-Media-Scope': 'b'*64})) as r:
                assert r.status == 404
            async with session.get(uri, headers=headers()) as r:
                assert r.status == 200 and r.headers['X-Media-Changed'] == '1'
                assert await r.read() == converted
            assert (await health(session))['upload_bytes'] == 0
            assert await submit(session, large) == (200, mime, converted)
            h = await health(session)
            assert h['disk_cache_hits'] == 2 and h['converted'] == h['accepted'] == 0
            assert await submit(session, converted, mime) == (204, mime, b'')
            assert await submit(session, png((32,32))) == (204, 'image/png', b'')
            async with session.post(PREFIX+'/v1/jobs', data=large,
                                    headers=headers(**{'X-Media-Key': '0'*64})) as r:
                assert r.status == 400 and (await r.json())['error'] == 'invalid_media_digest'
            h = await health(session)
            assert h['converted'] == 0
        with sqlite3.connect(root/'spool'/'image-cache'/'index-v1.sqlite3') as db:
            assert db.execute('SELECT kind, count(*) FROM entries GROUP BY kind').fetchall() == [
                ('image', 1), ('image-receipt', 2)]
    with tempfile.TemporaryDirectory(dir='/tmp', prefix='media-disk-') as tmp:
        asyncio.run(run(Path(tmp)))


def test_bad_cache_directory_keeps_image_worker_available():
    async def run(root):
        bad = root/'cache'
        bad.mkdir()
        bad.chmod(0o755)  # Explicitly override the runner's umask.
        async with worker(root, bad) as session:
            assert 'disk_cache_entries' not in await health(session)
            assert await submit(session, png((32,32))) == (204,'image/png',b'')
    with tempfile.TemporaryDirectory(dir='/tmp', prefix='media-disk-') as tmp:
        asyncio.run(run(Path(tmp)))


KIMI_PNG_HEADERS = headers(**{'X-Media-Profile': KIMI_PROFILE})


def screenshot_key(raw):
    # The Gateway hashes the canonical Base64 wire bytes, not the raw job ID.
    prefix = f'shim-media-v5:image:kimi-live-v1:{SCOPE}:image/png\0inline-base64-v1\0'
    digest = hashlib.sha256(prefix.encode())
    digest.update(base64.b64encode(raw))
    return digest.hexdigest()


async def assert_original(session, url, raw):
    async with session.get(url, headers=KIMI_PNG_HEADERS) as reply:
        assert reply.status == 200 and reply.headers['X-Media-Changed'] == '0'
        assert reply.content_type == 'image/png' and await reply.read() == raw
    separator = '&' if '?' in url else '?'
    async with session.get(url + separator + 'skip_unchanged=1', headers=KIMI_PNG_HEADERS) as reply:
        assert reply.status == 204 and reply.headers['X-Media-Type'] == 'image/png'
        assert await reply.read() == b''


def receipt_path(cache, key):
    return cache/'r'/('r'+key)


async def assert_receipt_hit(session, lookup):
    async with session.get(lookup + '?skip_unchanged=1', headers=KIMI_PNG_HEADERS) as reply:
        assert reply.status == 204 and reply.headers['X-Media-Type'] == 'image/png'
        assert await reply.read() == b''


def test_native_screenshot_reuses_validation_across_restart():
    async def run(root):
        # A PNG screenshot candidate spanning several wire and cache read chunks.
        raw = png((480, 260), compress_level=0)
        assert len(raw) > image_cache.READ_CHUNK
        key = screenshot_key(raw)
        lookup = PREFIX+'/v1/lookup/'+key
        cache = root/'spool'/'image-cache'
        receipt = receipt_path(cache, key)
        index_key = receipt.name
        dbpath = cache/'index-v1.sqlite3'

        async def stream():
            for start in range(0, len(raw), 16385):
                yield raw[start:start+16385]

        async with worker(root) as session:
            async with session.get(lookup, headers=KIMI_PNG_HEADERS) as reply:
                assert reply.status == 404
            jid = await post_job(session, stream(), extra={**KIMI_PNG_HEADERS, 'X-Media-Key': key})
            await assert_original(session, PREFIX+'/v1/jobs/'+jid+'?wait=1', raw)
            async with asyncio.timeout(5):
                while not receipt.exists() or (await health(session))['disk_cache_writes'] == 0:
                    await asyncio.sleep(.01)
            await assert_receipt_hit(session, lookup)
            h = await health(session)
            assert h['accepted'] == 1 and h['converted'] == 0 and h['upload_bytes'] == len(raw)

        with sqlite3.connect(dbpath) as db:
            policy, changed, created, used, expires = db.execute(
                'SELECT policy, changed, created, used, expires FROM entries WHERE key=?', (index_key,)).fetchone()
            assert (policy, changed, expires-used) == ('shim-media-v5', 0, 24*3600*10**9)
            # Near the original deadline, so renewal must persist independently of created.
            previous_expiry = time.time_ns() + 60*10**9
            db.execute('UPDATE entries SET expires=? WHERE key=?', (previous_expiry, index_key))
        data = receipt.read_bytes()
        assert len(data) <= 1024 and not (cache/key[0]/key).exists()
        assert hashlib.sha256(data[32:]).digest() == data[:32]
        fields = json.loads(data[32:])
        assert fields == dict(version=1, kind='image', key=key, scope=SCOPE, profile=KIMI_PROFILE,
                              mime='image/png', policy='shim-media-v5', created=created,
                              digest=hashlib.sha256(raw).hexdigest(), size=len(raw))

        async with worker(root) as session:
            for mismatch in ({'X-Media-Scope': 'b'*64}, {'X-Media-Profile': 'default'},
                             {'X-Media-Type': 'image/jpeg'}):
                async with session.get(lookup+'?skip_unchanged=1', headers={**KIMI_PNG_HEADERS, **mismatch}) as reply:
                    assert reply.status == 404
            async with session.get(lookup, headers=KIMI_PNG_HEADERS) as reply:
                assert reply.status == 404
            await assert_receipt_hit(session, lookup)
            h = await health(session)
            assert h['disk_cache_hits'] == 1 and h['accepted'] == h['upload_bytes'] == 0

            # A warm key cannot authenticate a different uploaded body.
            damaged = bytearray(raw)
            damaged[image_cache.READ_CHUNK + 10] ^= 1
            async with session.post(PREFIX+'/v1/jobs', data=bytes(damaged),
                                    headers={**KIMI_PNG_HEADERS, 'X-Media-Key': key}) as reply:
                assert reply.status == 400 and (await reply.json())['error'] == 'invalid_media_digest'
            assert await post_job(session, raw, extra=KIMI_PNG_HEADERS) == jid  # legacy POST without a key
            await assert_original(session, PREFIX+'/v1/jobs/'+jid, raw)
            out, = (root/'spool'/'image').glob('job-*/out')
            assert not out.samefile(receipt) and out.stat().st_nlink == 1
            assert not (out.parent/'src').exists()
            h = await health(session)
            assert h['disk_cache_hits'] == 2 and h['accepted'] == h['converted'] == 0

        with sqlite3.connect(dbpath) as db:
            renewed_created, renewed_used, renewed_expiry = db.execute(
                'SELECT created, used, expires FROM entries WHERE key=?', (index_key,)).fetchone()
            assert renewed_created == created and renewed_used > used
            assert renewed_expiry > previous_expiry and renewed_expiry - renewed_used == 24*3600*10**9

        # Retire a cache generation without changing the incoming policy key.
        with sqlite3.connect(dbpath) as db:
            db.execute("UPDATE entries SET policy='retired-policy' WHERE key=?", (index_key,))
        async with worker(root) as session:
            async with session.get(lookup+'?skip_unchanged=1', headers=KIMI_PNG_HEADERS) as reply:
                assert reply.status == 404
            assert (await health(session))['disk_cache_invalidated'] == 1

    with tempfile.TemporaryDirectory(dir='/tmp', prefix='media-disk-') as tmp:
        asyncio.run(run(Path(tmp)))


@pytest.mark.parametrize('damage', ['same_size', 'empty', 'truncated', 'missing', 'legacy_blob', 'wrong_digest'])
def test_damaged_native_screenshot_revalidates_and_repopulates(damage):
    async def run(root):
        raw = png((4000, 3001))  # Match the large PNG in the append-screenshot regression.
        key = screenshot_key(raw)
        lookup = PREFIX+'/v1/lookup/'+key
        receipt = receipt_path(root/'spool'/'image-cache', key)
        async with worker(root) as session:
            jid = await post_job(session, raw, extra=KIMI_PNG_HEADERS)
            await assert_original(session, PREFIX+'/v1/jobs/'+jid+'?wait=1', raw)

        if damage == 'missing':
            receipt.unlink()
        elif damage == 'truncated':
            with receipt.open('r+b') as file:
                file.truncate(receipt.stat().st_size - 1)
        elif damage == 'empty':
            receipt.write_bytes(b'')
        elif damage == 'legacy_blob':
            receipt.write_bytes(raw)
        elif damage == 'wrong_digest':
            # Even a correctly checksummed credential must match the upload.
            data = receipt.read_bytes()
            payload = data[32:].replace(hashlib.sha256(raw).hexdigest().encode(), b'0'*64)
            receipt.write_bytes(hashlib.sha256(payload).digest() + payload)
        elif damage == 'same_size':
            data = receipt.read_bytes()
            receipt.write_bytes(data[:-1] + b'X')
        async with worker(root) as session:
            if damage != 'wrong_digest':
                async with session.get(lookup+'?skip_unchanged=1', headers=KIMI_PNG_HEADERS) as reply:
                    assert reply.status == 404
            assert await post_job(session, raw, extra=KIMI_PNG_HEADERS) == jid
            await assert_original(session, PREFIX+'/v1/jobs/'+jid+'?wait=1', raw)
            h = await health(session)
            assert h['disk_cache_invalidated'] == h['accepted'] == 1 and h['converted'] == 0
        async with worker(root) as session:
            await assert_receipt_hit(session, lookup)
            assert (await health(session))['upload_bytes'] == 0

    with tempfile.TemporaryDirectory(dir='/tmp', prefix='media-disk-') as tmp:
        asyncio.run(run(Path(tmp)))


def test_native_screenshot_requires_codec_validation_before_publication():
    async def run(root):
        raw = bytearray(png((480, 260), compress_level=0))
        raw[image_cache.READ_CHUNK + 10] ^= 1  # Valid PNG header, invalid IDAT CRC.
        key = screenshot_key(raw)
        async with worker(root) as session:
            jid = await post_job(session, bytes(raw), extra={**KIMI_PNG_HEADERS, 'X-Media-Key': key})
            async with session.get(PREFIX+'/v1/jobs/'+jid+'?wait=1&skip_unchanged=1',
                                   headers=KIMI_PNG_HEADERS) as reply:
                assert reply.status == 400 and (await reply.json())['error'] == 'invalid_media'
        async with worker(root) as session:
            async with session.get(PREFIX+'/v1/lookup/'+key, headers=KIMI_PNG_HEADERS) as reply:
                assert reply.status == 404
            assert (await health(session))['disk_cache_entries'] == 0

    with tempfile.TemporaryDirectory(dir='/tmp', prefix='media-disk-') as tmp:
        asyncio.run(run(Path(tmp)))


def test_only_small_receipt_reads_after_post(tmp_path, monkeypatch):
    raw = png((480, 260), compress_level=0)
    key = screenshot_key(raw)
    fields = key, SCOPE, KIMI_PROFILE, 'image/png'
    calls = []
    pread = os.pread

    def count_reads(fd, size, offset):
        calls.append((size, offset))
        return pread(fd, size, offset)

    monkeypatch.setattr(image_cache.os, 'pread', count_reads)

    async def run():
        cache = MediaCache(tmp_path/'cache', 2 << 20, DEFAULT_TTL, free_floor=0)
        await cache.start()
        try:
            await cache.save_receipt(*fields, time.time_ns(), hashlib.sha256(raw).hexdigest(), len(raw))
            assert await cache.get(*fields) is None and not calls
            for _ in range(4):
                lease = await cache.get(*fields, allow_receipt=True)
                assert lease is not None and lease.source_size == len(raw)
                lease.close()
            assert len(calls) == 4 and all(0 < size <= 1024 and offset == 0 for size, offset in calls)
        finally:
            await cache.close()

    asyncio.run(run())


def test_receipts_are_invisible_to_rollback_and_share_the_original_index():
    repo = Path(image_cache.__file__).resolve().parents[2]
    old_files = ['__init__.py', 'image_cache.py', 'media_service.py', 'media_formats.py', 'codec.py',
                 'video_preprocess.py', 'kimi_video.py']

    async def run(root, old_source):
        raw = png((480, 260), compress_level=0)
        key = screenshot_key(raw)
        lookup = PREFIX+'/v1/lookup/'+key
        async with worker(root) as session:
            jid = await post_job(session, raw, extra=KIMI_PNG_HEADERS)
            await assert_original(session, PREFIX+'/v1/jobs/'+jid+'?wait=1', raw)

        # Open the same on-disk SQLite schema with the actual rollback version.
        converted_raw = png((4096, 4096))
        async with worker(root, source=old_source) as session:
            for path in (lookup, PREFIX+'/v1/lookup/r'+key):
                for query in ('', '?skip_unchanged=1'):
                    async with session.get(path+query, headers=KIMI_PNG_HEADERS) as reply:
                        assert reply.status == 404
            assert (await health(session))['disk_cache_entries'] == 1
            jid = await post_job(session, raw, extra={**KIMI_PNG_HEADERS, 'X-Media-Key': key})
            await assert_original(session, PREFIX+'/v1/jobs/'+jid+'?wait=1', raw)
            assert (await health(session))['accepted'] == 1
            status, mime, converted = await submit(session, converted_raw)
            assert status == 200 and mime == 'image/jpeg' and converted != converted_raw

        async with worker(root) as session:
            await assert_receipt_hit(session, lookup)
            async with session.get(PREFIX+'/v1/lookup/'+wire_key(converted_raw), headers=headers()) as reply:
                assert reply.status == 200 and await reply.read() == converted
            h = await health(session)
            assert h['disk_cache_entries'] == h['disk_cache_hits'] == 2
            assert h['upload_bytes'] == h['accepted'] == 0

    with tempfile.TemporaryDirectory(dir='/tmp', prefix='media-disk-') as tmp:
        root = Path(tmp)
        old_source = root/'old-src'
        (old_source/'shim_media').mkdir(parents=True)
        for name in old_files:
            result = subprocess.run(['git', 'show', f'd6f76ad:src/shim_media/{name}'], cwd=repo,
                                    capture_output=True)
            if result.returncode and b'invalid object name' in result.stderr:
                pytest.skip('rollback commit d6f76ad is not available in this checkout')
            result.check_returncode()
            (old_source/'shim_media'/name).write_bytes(result.stdout)
        asyncio.run(run(root, old_source))


def test_receipt_and_blob_share_lru(tmp_path, monkeypatch):
    ns = 10**9
    clock = SimpleNamespace(time_ns=lambda: clock.now, now=100*ns)
    monkeypatch.setattr(image_cache, 'time', clock)
    image = tmp_path/'out'
    image.write_bytes(b'converted')
    first, second, third = ('1'*64, '2'*64, '3'*64)

    async def run():
        unit = 2*image_cache.BLOCK
        cache = MediaCache(tmp_path/'cache', 2*unit, DEFAULT_TTL, free_floor=0)
        await cache.start()
        try:
            await cache.save_receipt(first, SCOPE, PROFILE, 'image/png', clock.now, 'a'*64, 32)
            clock.now += ns
            await cache.save(image, second, SCOPE, PROFILE, 'image/png', 'image/jpeg', clock.now)
            assert cache.entries == 2 and cache.used == 2*unit
            clock.now += ns
            await cache.save(image, third, SCOPE, PROFILE, 'image/png', 'image/jpeg', clock.now)
            assert not cache.path(image_cache.receipt_key(first)).exists()
            assert cache.counters['disk_cache_evicted'] == 2 and cache.used == unit
        finally:
            await cache.close()

    asyncio.run(run())


def test_video_cache_restart_native_and_converted_results():
    async def run(root):
        video = 'http://media/video'
        output = root/'native.mp4'
        subprocess.run([get_ffmpeg_exe(), '-v', 'error', '-f', 'lavfi', '-i', 'color=blue:s=64x64:r=8',
                        '-t', '1', '-c:v', 'libx264', '-threads', '1', str(output)], check=True, timeout=15)
        gif = io.BytesIO()
        Image.new('RGB', (32, 32), 'blue').save(gif, 'GIF', save_all=True, duration=250,
                                               append_images=[Image.new('RGB', (32, 32), 'red')])
        fixtures = [(output.read_bytes(), 'video/mp4', False), (gif.getvalue(), 'image/gif', True)]
        got = []
        async with worker(root) as session:
            for data, mime, changed in fixtures:
                hdrs = headers(mime, **{'X-Media-Profile': KIMI_PROFILE})
                async with session.post(video+'/v1/jobs', data=data, headers=hdrs) as reply:
                    assert reply.status == 202, await reply.text()
                    jid = (await reply.json())['id']
                async with session.get(video+'/v1/jobs/'+jid+'?wait=1', headers=hdrs) as reply:
                    body = await reply.read()
                    assert reply.status == 200 and reply.headers['X-Media-Changed'] == str(int(changed)), body[:200]
                    assert reply.content_type == 'video/mp4'
                    assert changed == (body != data)
                    got.append(body)
            assert (await health(session))['disk_cache_max_bytes'] == DEFAULT_MAX_BYTES
        async with worker(root) as session:
            for (data, mime, changed), body in zip(fixtures, got):
                digest = upload_digest('video', KIMI_PROFILE, SCOPE, mime)
                digest.update(base64.b64encode(data))
                lookup = '/v1/lookup/'+digest.hexdigest()
                hdrs = headers(mime, **{'X-Media-Profile': KIMI_PROFILE})
                async with session.get(PREFIX+lookup, headers=hdrs) as reply:
                    assert reply.status == 404  # A shared quota does not share image/video identities.
                async with session.get(video+lookup+'?skip_unchanged=1', headers=hdrs) as reply:
                    assert reply.status == (200 if changed else 204)
                    assert await reply.read() == (body if changed else b'')
                    assert reply.headers.get('X-Media-Type', reply.content_type) == 'video/mp4'
                async with session.get(video+lookup, headers=hdrs) as reply:
                    assert reply.status == 200 and await reply.read() == body
            async with session.get(video+'/health') as reply:
                info = await reply.json()
                assert info['accepted'] == info['upload_bytes'] == info['converted'] == 0
                assert info['disk_cache_entries'] == 2 and info['disk_cache_hits'] == 4
        with sqlite3.connect(root/'spool'/'image-cache'/'index-v1.sqlite3') as db:
            assert db.execute('SELECT DISTINCT kind, expires-used FROM entries').fetchall() == [('video', DEFAULT_TTL*10**9)]
    with tempfile.TemporaryDirectory(dir='/tmp', prefix='media-video-') as tmp:
        asyncio.run(run(Path(tmp)))


def test_video_cache_sync_does_not_block_image_lookup(tmp_path, monkeypatch):
    async def run():
        cache = MediaCache(tmp_path/'cache', 1<<20, DEFAULT_TTL, free_floor=0)
        await cache.start()
        source = tmp_path/'media'
        source.write_bytes(b'output')
        entered, release = threading.Event(), threading.Event()
        sync = cache._sync_source
        pending = None
        try:
            await cache.save(source, '0'*64, SCOPE, PROFILE, 'image/png', 'image/jpeg', time.time_ns())
            def slow_sync(path):
                entered.set()
                assert release.wait(3)
                sync(path)
            monkeypatch.setattr(cache, '_sync_source', slow_sync)
            pending = asyncio.create_task(cache.save(source, '1'*64, SCOPE, KIMI_PROFILE, 'video/mp4', 'video/mp4',
                                                     time.time_ns(), kind='video', changed=False))
            assert await asyncio.to_thread(entered.wait, 2)
            hit = await cache.get('0'*64, SCOPE, PROFILE, 'image/png')
            assert hit is not None
            hit.close()
        finally:
            release.set()
            if pending:
                await pending
            await cache.close()
    asyncio.run(run())


def test_restored_job_renews_disk_expiry():
    async def run(root):
        large = png((4096, 4096))
        key = wire_key(large)
        uri = PREFIX+'/v1/lookup/'+key
        async with worker(root) as session:
            assert (await submit(session, large))[0] == 200
        dbpath = root/'spool'/'image-cache'/'index-v1.sqlite3'
        original_expiry = time.time_ns() + 3_000_000_000
        with sqlite3.connect(dbpath) as db:
            assert db.execute('UPDATE entries SET expires=? WHERE key=?', (original_expiry, key)).rowcount == 1
        async with worker(root) as session:
            jid = await post_job(session, large)
            assert (await health(session))['disk_cache_hits'] == 1
            await asyncio.sleep(max(0, (original_expiry-time.time_ns()) / 1e9) + .02)
            after_old_deadline = time.time_ns()
            for renewed in (uri, PREFIX+'/v1/jobs/'+jid):
                async with session.get(renewed, headers=headers()) as reply:
                    assert reply.status == 200
                    await reply.read()
            assert (await health(session))['converted'] == 0
        with sqlite3.connect(dbpath) as db:
            used, expires = db.execute('SELECT used, expires FROM entries WHERE key=?', (key,)).fetchone()
            assert used >= after_old_deadline
            assert expires - used == DEFAULT_TTL * 10**9
        async with worker(root) as session:
            async with session.get(uri, headers=headers()) as reply:
                assert reply.status == 200
                await reply.read()
            assert (await health(session))['converted'] == 0
    with tempfile.TemporaryDirectory(dir='/tmp', prefix='media-disk-') as tmp:
        asyncio.run(run(Path(tmp)))


def test_renewal_is_batched_and_no_hit_resurrects_expired_entry(tmp_path, monkeypatch):
    ns = 10**9
    clock = SimpleNamespace(time_ns=lambda: clock.now, now=100*ns)
    monkeypatch.setattr(image_cache, 'time', clock)

    async def run():
        root = tmp_path/'cache'
        source = tmp_path/'result'
        source.write_bytes(b'data')
        key = '1'*64

        async def get(cache, scope=SCOPE):
            return await cache.get(key, scope, PROFILE, 'image/png')

        cache = MediaCache(root, 1<<20, 10, free_floor=0)
        await cache.start()
        try:
            await cache.save(source, key, SCOPE, PROFILE, 'image/png', 'image/jpeg', clock.now)
            clock.now = 109*ns   # Still live at original expiry 110 s.
            flush = cache._flush_touches
            def hit_while_sweeping():
                flush()
                assert cache.touch(key, 100*ns, 110*ns) == 119*ns
                clock.now = 110*ns
            with monkeypatch.context() as patch:
                patch.setattr(cache, '_flush_touches', hit_while_sweeping)
                await cache.maintain()
            assert cache.entries == 1
            clock.now = 112*ns   # Original deadline has passed; first renewal remains in memory.
            hit = await get(cache)
            assert hit.expires == 122*ns
            hit.close()
            clock.now = 115*ns
            assert await get(cache, 'b'*64) is None
        finally:
            await cache.close()
        with sqlite3.connect(root/'index-v1.sqlite3') as db:
            assert db.execute('SELECT used, expires FROM entries').fetchone() == (112*ns, 122*ns)
        cache = MediaCache(root, 1<<20, 10, free_floor=0)
        await cache.start()
        try:
            clock.now = 121*ns
            hit = await get(cache)
            assert hit.expires == 131*ns
            hit.close()
            clock.now = 131*ns
            assert await get(cache) is None
            await cache.maintain()
            assert cache.entries == 0
        finally:
            await cache.close()
    asyncio.run(run())


def test_valid_duplicate_skips_eviction_and_expired_entries_are_drained_first(tmp_path):
    async def run():
        unit = 8192
        source = tmp_path/'out'
        source.write_bytes(b'x'*4096)
        cache = MediaCache(tmp_path/'cache', 100*unit, DEFAULT_TTL, free_floor=0)
        await cache.start()
        try:
            # Victims must span more than a batch of 64. Use a larger source
            # for the new write while keeping live entries older in LRU order.
            def key(n):
                return f'{n:064x}'
            async def save(n, data=source):
                await cache.save(data, key(n), SCOPE, PROFILE, 'image/png', 'image/jpeg', time.time_ns())
            for n in range(100):
                await save(n)
            assert cache.used == cache.capacity
            await save(99)
            assert cache.used == cache.capacity
            assert cache.counters['disk_cache_evicted'] == 0
            assert cache.counters['disk_cache_writes'] == 100
            with sqlite3.connect(cache.root/'index-v1.sqlite3') as db:
                db.execute('UPDATE entries SET expires=0 WHERE key>=?', (key(20),))
            big = tmp_path/'big'
            big.write_bytes(b'B' * (65*unit-4096))
            await save(100, big)
            assert cache.counters['disk_cache_expired'] == 75
            assert cache.counters['disk_cache_evicted'] == 0
            assert cache.used == 90*unit
            assert cache.path(key(0)).exists()
        finally:
            await cache.close()
    asyncio.run(run())


def test_retired_policy_and_read_error_are_misses(tmp_path, monkeypatch):
    async def run():
        source = tmp_path/'out'
        source.write_bytes(b'image')
        root = tmp_path/'cache'
        key = '0'*64
        cache = MediaCache(root, 1<<20, DEFAULT_TTL, free_floor=0)
        async def save():
            await cache.save(source, key, SCOPE, PROFILE, 'image/png', 'image/jpeg', time.time_ns())
        async def get():
            return await cache.get(key, SCOPE, PROFILE, 'image/png')
        await cache.start()
        try:
            await save()
            lease = await get()
            assert lease is not None
            lease.close()
            monkeypatch.setattr(image_cache, 'policy_version', lambda *_: 'revised-policy')
            assert await get() is None
            assert cache.used == 0 and not cache.path(key).exists()
            await save()
            with monkeypatch.context() as patch:
                def unreadable(*_):
                    raise OSError('injected read failure')
                patch.setattr(image_cache.os, 'pread', unreadable)
                assert await get() is None
            assert cache.used == 0 and cache.counters['disk_cache_invalidated'] == 2
            await save()
            cache.path(key).unlink()  # Simulate interruption between row commit and link.
            assert await get() is None and cache.used == 0
        finally:
            await cache.close()
    asyncio.run(run())


def test_lru_frees_ten_percent_by_bytes_and_expired_pins_are_protected(tmp_path):
    def key(n):
        return f'{n:064x}'

    async def run():
        a, b = tmp_path/'a', tmp_path/'b'
        a.write_bytes(b'a'*8192)
        b.write_bytes(b'b'*4096)
        root = tmp_path/'cache'
        cache = MediaCache(root, 120*1024, DEFAULT_TTL, free_floor=0)
        await cache.start()
        async def save(n, source):
            await cache.save(source,key(n),SCOPE,PROFILE,'image/png','image/jpeg',time.time_ns())
        async def get(n):
            return await cache.get(key(n),SCOPE,PROFILE,'image/png')
        try:
            for n in range(10):
                await save(n,a)
            assert cache.used == cache.capacity
            active = await get(0)
            hot = await get(1)
            hot.close()
            await save(10,b)
            assert cache.capacity-cache.used >= cache.capacity//10
            assert await get(2) is None and await get(3) is None
            retained = await get(1)
            assert retained is not None
            retained.close()
            assert active.file.read() == b'a'*8192
            with sqlite3.connect(root/'index-v1.sqlite3') as db:
                expires, used = db.execute('SELECT expires, used FROM entries WHERE key=?',(key(0),)).fetchone()
                assert used < expires and expires-used <= DEFAULT_TTL*10**9
                db.execute('UPDATE entries SET expires=0 WHERE key=?',(key(0),))
                plan = db.execute('EXPLAIN QUERY PLAN SELECT key, charge FROM entries ORDER BY used,key LIMIT 64').fetchall()
                assert 'USING INDEX lru' in str(plan) and 'TEMP B-TREE' not in str(plan)
            assert await get(0) is None
            await cache.maintain()
            assert cache.path(key(0)).is_file()
            active.close()
            await cache.maintain()
            assert not cache.path(key(0)).exists()
        finally:
            await cache.close()
    asyncio.run(run())


def test_timed_out_lookup_releases_disk_reader(tmp_path, monkeypatch):
    async def run():
        cache = MediaCache(tmp_path/'cache', 1<<20, DEFAULT_TTL, free_floor=0)
        await cache.start()
        gate = threading.Event()
        try:
            source = tmp_path/'result'
            source.write_bytes(b'result')
            key = '1'*64
            await cache.save(source,key,SCOPE,PROFILE,'image/png','image/jpeg',time.time_ns())
            actual = cache._get
            def slow(*args):
                lease = actual(*args)
                assert gate.wait(3)
                return lease
            monkeypatch.setattr(cache,'_get',slow)
            assert await cache.get(key,SCOPE,PROFILE,'image/png') is None
            assert cache.health()['disk_cache_lookup_timeouts'] == 1
            gate.set()
            async with asyncio.timeout(2):
                while cache.pending or cache.leases:
                    await asyncio.sleep(.005)
        finally:
            gate.set()
            await cache.close()
    asyncio.run(run())
