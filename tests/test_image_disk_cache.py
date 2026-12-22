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

DEFAULT_MAX_BYTES, DEFAULT_TTL = 128 << 30, 86400
KIMI_PROFILE = 'kimi-live-v1'

def upload_digest(kind, profile, scope, mime):
    policy = 'shim-media-kimi-video-v6' if kind == 'video' else ('shim-media-ds-v6' if profile == 'deepseek' else 'shim-media-v5')
    return hashlib.sha256(f'{policy}:{kind}:{profile}:{scope}:{mime}\0inline-base64-v1\0'.encode())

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
async def worker(root, cache_dir=None):
    socket = root / 'media.sock'
    env = {**os.environ,
           'SHIM_MEDIA_IMAGE_CACHE_MAX_BYTES': str(DEFAULT_MAX_BYTES),
           'SHIM_MEDIA_IMAGE_CACHE_TTL_SECONDS': str(DEFAULT_TTL)}
    env.pop('SHIM_MEDIA_IMAGE_CACHE_DIR', None)
    extra = () if cache_dir is None else ('--image-cache-dir', str(cache_dir))
    child = await asyncio.create_subprocess_exec(os.environ.get('SHIM_MEDIA_BIN') or Path(os.environ['RUST_SHIM_BINARY']).with_name('shim-media'),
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


async def after_invalidation(session):
    # Serving the fallback is independent of the disk writer's unlink and commit.
    async with asyncio.timeout(3):
        while not (h := await health(session))['disk_cache_invalidated']:
            await asyncio.sleep(.01)
        return h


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
        assert len(raw) > (256 << 10)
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
            damaged[(256 << 10) + 10] ^= 1
            async with session.post(PREFIX+'/v1/jobs', data=bytes(damaged),
                                    headers={**KIMI_PNG_HEADERS, 'X-Media-Key': key}) as reply:
                assert reply.status == 400 and (await reply.json())['error'] == 'invalid_media_digest'
            jid = await post_job(session, raw, extra=KIMI_PNG_HEADERS)  # legacy POST without a key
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
            assert (await after_invalidation(session))['disk_cache_invalidated'] == 1
            assert not receipt.exists()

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
            jid = await post_job(session, raw, extra=KIMI_PNG_HEADERS)
            await assert_original(session, PREFIX+'/v1/jobs/'+jid+'?wait=1', raw)
            h = await after_invalidation(session)
            assert h['disk_cache_invalidated'] == h['accepted'] == 1 and h['converted'] == 0
        async with worker(root) as session:
            await assert_receipt_hit(session, lookup)
            assert (await health(session))['upload_bytes'] == 0

    with tempfile.TemporaryDirectory(dir='/tmp', prefix='media-disk-') as tmp:
        asyncio.run(run(Path(tmp)))


def test_native_screenshot_requires_codec_validation_before_publication():
    async def run(root):
        raw = bytearray(png((480, 260), compress_level=0))
        raw[(256 << 10) + 10] ^= 1  # Valid PNG header, invalid IDAT CRC.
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
