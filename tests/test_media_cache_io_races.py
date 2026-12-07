"""Exercise cache races with blocked I/O and no running Worker."""
import asyncio
import os
import sqlite3
import threading
import time
from types import SimpleNamespace

import pytest

from shim_media import image_cache
from shim_media.image_cache import DEFAULT_TTL, MediaCache, READ_CHUNK
from shim_media.media_formats import KIMI_PROFILE


SCOPE = 'a' * 64
IMAGE = ('0' * 64, SCOPE, 'deepseek', 'image/png')
VIDEO = ('1' * 64, SCOPE, KIMI_PROFILE, 'video/mp4')
NS = 10**9


@pytest.mark.parametrize('processing_expired', [False, True])
def test_flush_during_first_save_preserves_touch_for_that_generation(tmp_path, monkeypatch, processing_expired):
    clock = SimpleNamespace(time_ns=lambda: clock.now, now=100 * NS)
    monkeypatch.setattr(image_cache, 'time', clock)
    source, root = tmp_path / 'result', tmp_path / 'cache'
    source.write_bytes(b'image')

    async def run():
        cache = MediaCache(root, 1 << 20, 10, free_floor=0)
        await cache.start()
        sync = cache._sync_source
        entered, release = threading.Event(), threading.Event()

        def blocked_sync(path):
            entered.set()
            assert release.wait(5)
            sync(path)

        created = clock.now
        try:
            with monkeypatch.context() as patch:
                patch.setattr(cache, '_sync_source', blocked_sync)
                save = asyncio.create_task(cache.save(source, *IMAGE, 'image/jpeg', created))
                try:
                    assert await asyncio.to_thread(entered.wait, 3)
                    clock.now = 105 * NS
                    # A reuse of the job's in-memory result arrives before disk publication.
                    assert cache.touch(IMAGE[0], created, 110 * NS) == 115 * NS
                    await cache.maintain()
                    assert cache.entries == 0
                    clock.now = (110 if processing_expired else 106) * NS
                finally:
                    release.set()
                    await save
            if processing_expired:
                # The touch must neither publish the expired save nor renew its replacement.
                assert cache.entries == 0 and not cache.path(IMAGE[0]).exists()
                await cache.save(source, *IMAGE, 'image/jpeg', clock.now)
            else:
                clock.now = 111 * NS  # Shutdown can flush after the original deadline.
        finally:
            await cache.close()

        with sqlite3.connect(root / 'index-v1.sqlite3') as db:
            row = db.execute('SELECT created, expires FROM entries').fetchone()
        if processing_expired:
            assert row == (110 * NS, 120 * NS)
            return
        assert row == (created, 115 * NS)
        cache = MediaCache(root, 1 << 20, 10, free_floor=0)
        await cache.start()
        try:
            clock.now = 111 * NS
            hit = await cache.get(*IMAGE)
            assert hit is not None
            try:
                assert hit.first == b'image' and hit.expires == 121 * NS
            finally:
                hit.close()
        finally:
            await cache.close()

    asyncio.run(run())


@pytest.mark.parametrize('cancel', [False, True])
def test_slow_video_first_read_allows_image_lookup_and_keeps_pin(tmp_path, monkeypatch, cancel):
    monkeypatch.setattr(image_cache, 'LOOKUP_TIMEOUT', 3 if cancel else .25)
    image, video = tmp_path / 'image', tmp_path / 'video'
    image.write_bytes(b'image')
    video.write_bytes(b'v' * (READ_CHUNK + 1))
    video_inode = video.stat().st_ino
    entered, release = threading.Event(), threading.Event()
    pread = os.pread

    def blocked_pread(fd, size, offset):
        if os.fstat(fd).st_ino == video_inode:
            entered.set()
            assert release.wait(5)
        return pread(fd, size, offset)

    async def run():
        cache = MediaCache(tmp_path / 'cache', 2 << 20, DEFAULT_TTL, free_floor=0)
        await cache.start()
        created = time.time_ns()
        await cache.save(image, *IMAGE, 'image/jpeg', created)
        await cache.save(video, *VIDEO, 'video/mp4', created, kind='video')
        monkeypatch.setattr(image_cache.os, 'pread', blocked_pread)
        lookup = asyncio.create_task(cache.get(*VIDEO, kind='video'))
        try:
            assert await asyncio.to_thread(entered.wait, 3)
            monkeypatch.setattr(image_cache, 'LOOKUP_TIMEOUT', .25)
            image_hit = await cache.get(*IMAGE)
            assert image_hit is not None
            try:
                assert image_hit.first == b'image'
            finally:
                image_hit.close()

            if cancel:
                lookup.cancel()
                with pytest.raises(asyncio.CancelledError):
                    await lookup
            else:
                assert await lookup is None
                assert cache.health()['disk_cache_lookup_timeouts'] == 1

            # An abandoned lookup still owns the fd and pins its generation.
            cache.invalidate(VIDEO[0], created)
            await cache.maintain()
            assert cache.path(VIDEO[0]).is_file()
            assert cache.lease_count == 1

            release.set()
            async with asyncio.timeout(3):
                while cache.pending or cache.lease_count:
                    await asyncio.sleep(.005)
            await cache.maintain()
            assert not cache.path(VIDEO[0]).exists()
            assert cache.health()['disk_cache_entries'] == 1
        finally:
            release.set()
            await asyncio.gather(lookup, return_exceptions=True)
            await cache.close()

    asyncio.run(run())


def test_late_first_read_cleanup_cannot_remove_replacement(tmp_path, monkeypatch):
    monkeypatch.setattr(image_cache, 'LOOKUP_TIMEOUT', 3)
    source, replacement = tmp_path / 'old', tmp_path / 'new'
    source.write_bytes(b'old')
    replacement.write_bytes(b'new')
    old_inode = source.stat().st_ino
    pread = os.pread

    def short_read(fd, size, offset):
        if os.fstat(fd).st_ino == old_inode:
            return pread(fd, size - 1, offset)
        return pread(fd, size, offset)

    async def run():
        cache = MediaCache(tmp_path / 'cache', 1 << 20, DEFAULT_TTL, free_floor=0)
        await cache.start()
        created = time.time_ns()
        await cache.save(source, *VIDEO, 'video/mp4', created, kind='video')
        cleanup, resume = asyncio.Event(), asyncio.Event()
        index = cache.run

        async def delay_cleanup(fn, *args):
            if fn == cache._remove_generation:
                cleanup.set()
                await resume.wait()
            return await index(fn, *args)

        monkeypatch.setattr(image_cache.os, 'pread', short_read)
        monkeypatch.setattr(cache, 'run', delay_cleanup)
        lookup = asyncio.create_task(cache.get(*VIDEO, kind='video'))
        try:
            await asyncio.wait_for(cleanup.wait(), 2)
            await cache.save(replacement, *VIDEO, 'video/mp4', created + 1, kind='video')
            resume.set()
            assert await lookup is None
            hit = await cache.get(*VIDEO, kind='video')
            assert hit is not None
            try:
                assert hit.created == created + 1 and hit.first == b'new'
                assert cache.health()['disk_cache_invalidated'] == 1
            finally:
                hit.close()
        finally:
            resume.set()
            await asyncio.gather(lookup, return_exceptions=True)
            await cache.close()

    asyncio.run(run())
