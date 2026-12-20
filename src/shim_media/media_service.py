"""Bounded image/video conversion jobs over a local Unix socket."""
import argparse
import asyncio
import base64
from collections import deque
from contextlib import ExitStack, suppress
from dataclasses import dataclass, field
import hashlib
import hmac
import json
import logging
import os
from pathlib import Path
import re
import secrets
import shutil
import signal
import sqlite3
import stat
import sys
import tempfile
import time
import warnings

from aiohttp import web
try:
    from asyncio import timeout
except ImportError:  # Python 3.10 uses the aiohttp runtime dependency.
    from async_timeout import timeout
from .media_formats import (ANIM_TYPES, IMAGE_PROFILES, IMAGE_TYPES, VIDEO_INPUT, VIDEO_PROFILES,
                           VIDEO_TYPES, NATIVE_IMAGES, job_digest, upload_digest, KIMI_PROFILE,
                           KIMI_INPUT, KIMI_VIDEO_SOURCE, KIMI_PROCESS_SECONDS, DEEPSEEK_INPUT, DEEPSEEK_PIXELS,
                           DEEPSEEK_PROCESS_SECONDS, DEEPSEEK_QUEUE_SECONDS, DEEPSEEK_DECODE_MEMORY,
                           REMOTE_IMAGE_PROFILE, DEEPSEEK_IMAGE_PROFILES, HTTP_IMAGE_TYPES,
                           HTTP_IMAGE_INPUT, REMOTE_STILLS, REMOTE_PIXELS, REMOTE_ANIM,
                           REMOTE_VIDEOS, REMOTE_VIDEO_INPUT, KIMI_JOBS, VIDEO_FRAME_PROFILES)
from .video_preprocess import PROFILE as GLM_FRAMES, MAX_INPUT_BYTES as GLM_FRAME_INPUT
from .image_cache import MediaCache, DEFAULT_MAX_BYTES, DEFAULT_TTL, READ_CHUNK, receipt_key

MIB = 1 << 20
# Resident per-instance limits. Spool reservations include outputs/animation scratch.
DEFAULT = {
    'image': (16, 8, 1., 6., 40*MIB, 88*MIB, 4*1024*MIB),
    'video': (4, 2, 1., 30., VIDEO_INPUT, 448*MIB, 8*1024*MIB),
}
MIMES = {'image': frozenset(IMAGE_TYPES), 'video': VIDEO_TYPES.keys() | ANIM_TYPES.keys()}
BAD_REQUEST = {'invalid_media','media_is_animated','unsupported_animation','media_too_large',
               'unsupported_media_type','invalid_or_oversized_video','video_reference_unsupported'}
RETRYABLE = (429, 502, 503, 504)
TTL = 60.0
READ_TIMEOUT = 8.0
CACHE_SAVES = 8
log = logging.getLogger(__name__)


def error(code, status):
    return web.json_response({'error': code}, status=status)


def deepseek_decode_bytes(path, mime):
    """Read dimensions only; reserve full-decode memory before starting a codec."""
    from PIL import Image
    import pillow_heif
    pillow_heif.register_heif_opener(thumbnails=False, decode_threads=1)
    with warnings.catch_warnings():
        warnings.simplefilter('ignore', Image.DecompressionBombWarning)
        try:
            with Image.open(path, formats=[IMAGE_TYPES[mime]]) as im:
                pixels = im.width * im.height
                if pixels > DEEPSEEK_PIXELS:
                    raise ValueError('media_source_pixels_exceeded')
                # Source, RGB/RGBA conversion, resize scratch, and encoder overhead.
                return pixels * 16 + 64 * MIB
        except Image.DecompressionBombError as exc:
            raise ValueError('media_source_pixels_exceeded') from exc


@dataclass
class Job:
    key: str
    mime: str
    path: Path
    deadline: float
    charged: int
    queued_at: float
    profile: str
    scope: str
    started_at: float = 0.0
    changed: bool = False
    queued: bool = True
    finished: float = 0.0
    status: int = 202
    value: str = ''
    readers: int = 0
    done: asyncio.Event = field(default_factory=asyncio.Event)
    lookup_key: str = ''
    decode_bytes: int = 0
    expiry: asyncio.TimerHandle | None = None
    cache_created: int | None = None
    cache_expires: int = 0
    cache_served: bool = False
    restored_size: int | None = None
    source_digest: str = ''
    native_image: bool = False
    content_key: str = ''
    native_stat: tuple | None = None
    retired: bool = False


class Service:
    def __init__(self, cfg, spool, media_cache=None):
        self.args = cfg
        self.spool = spool
        _, _, self.wait, self.timeout, self.max_input, self.reservation, self.max_spool = DEFAULT[cfg.kind]
        image_capacity = getattr(cfg, 'image_capacity', 16)
        scale = image_capacity // 16 if cfg.kind == 'image' else 1
        self.remote_animation = cfg.kind == 'video' and getattr(cfg, 'remote_images', False)
        self.remote_images = cfg.kind == 'image' and getattr(cfg, 'remote_images', False)
        # Only the aggregate image pool may grow. Keep the per-image and
        # video budgets independent from the number of admitted codecs.
        self.decode_budget = (getattr(cfg, 'image_decode_gib', 16) * 1024 * MIB
                              if scale == 4 else DEEPSEEK_DECODE_MEMORY)
        self.max_spool *= scale
        self.queue = deque()
        self.available = asyncio.Event()
        self.jobs = {}
        self.content_jobs = {}  # Upload deduplication for images, independent of issued IDs.
        self.lookup_jobs = {}
        self.pending_cleanup = {}  # failed unlinks still own their spool reservation
        self.uploading = self.running = self.reserved = 0
        self.max_running = self.max_queued = 0
        self.decode_bytes = self.max_decode_bytes = 0
        self.counters = {'accepted':0,'reused':0,'lookup_hit':0,'lookup_miss':0,'upload_bytes':0,
                         'ok':0,'converted':0,'bad':0,'timeout':0,'busy':0,
                         'busy_admission':0,'busy_spool':0,'busy_jobs':0,'busy_queue_timeout':0}
        self.workers = []
        self.media_cache = media_cache
        self.cache_saves = set()

    def busy(self, reason, status):
        self.counters['busy'] += 1
        self.counters['busy_' + reason] += 1
        return error('media_queue_full', status)

    def release(self, path, amount):
        # Failed jobs may have no directory. Keep charging any files left on
        # disk after a cleanup error so the next admission sees their size.
        try:
            shutil.rmtree(path)
        except FileNotFoundError:
            pass
        except OSError:
            self.pending_cleanup[path] = amount
            return
        self.pending_cleanup.pop(path, None)
        self.reserved -= amount

    def forget(self, job):
        assert job.finished and not job.retired
        job.retired = True
        if self.jobs.get(job.key) is job:
            del self.jobs[job.key]
        if job.content_key and self.content_jobs.get(job.content_key) is job:
            del self.content_jobs[job.content_key]
        if job.lookup_key and self.lookup_jobs.get(job.lookup_key) is job:
            del self.lookup_jobs[job.lookup_key]
        if not job.readers:
            self.release(job.path, job.charged)

    def end_read(self, job):
        job.readers -= 1
        if job.retired and not job.readers:
            self.release(job.path, job.charged)

    @staticmethod
    def expired(job, now):
        return bool(job.finished and (now - job.finished >= TTL or
                    not job.native_image and job.cache_expires and job.cache_expires <= time.time_ns()))

    def find_job(self, key):
        return self.live_job(self.jobs.get(key))

    def find_upload(self, key):
        return self.live_job(self.content_jobs.get(key)) if self.args.kind == 'image' else self.find_job(key)

    def live_job(self, job):
        if job and self.expired(job, time.monotonic()):
            self.forget(job)
            return None
        return job

    def register_job(self, job, lookup_key):
        self.jobs[job.key] = job
        if job.content_key:
            self.content_jobs[job.content_key] = job
        self.index(job, lookup_key)

    def new_job_id(self, key):
        if self.args.kind != 'image':
            return key
        # An image's passthrough status is only known after the codec. Give
        # every image generation its own ID and keep deduplication in aliases.
        while (job_id := secrets.token_hex(32)) in self.jobs:
            pass
        return job_id

    def index(self, job, lookup_key):
        if lookup_key:
            job.lookup_key = lookup_key
            self.lookup_jobs[lookup_key] = job

    def reap(self):
        now = time.monotonic()
        for job in list(self.jobs.values()):
            if self.expired(job, now) or (job.finished and not job.readers and job.value == 'media_spool_unavailable'):
                self.forget(job)

    def make_room(self, reservation):
        if self.reserved + reservation <= self.max_spool and len(self.jobs) < 2048:
            return
        finished = sorted((j for j in self.jobs.values() if j.finished and not j.readers),
                          key=lambda j: j.finished)
        for job in finished:
            self.forget(job)
            if self.reserved + reservation <= self.max_spool and len(self.jobs) < 2048:
                break

    async def start(self, app):
        self.workers = [asyncio.create_task(self.worker()) for _ in range(self.args.workers)]
        self.workers.append(asyncio.create_task(self.sweeper()))

    async def stop(self, app):
        for work in self.workers:
            work.cancel()
        await asyncio.gather(*self.workers, return_exceptions=True)
        if self.cache_saves:
            await asyncio.gather(*self.cache_saves, return_exceptions=True)
        for job in list(self.queue):
            self.queue.popleft()
            job.queued = False
            if job.expiry:
                job.expiry.cancel()
            self.complete(job, 503, 'media_worker_unavailable')
        for job in list(self.jobs.values()):
            if job.finished and not job.readers:
                self.forget(job)

        self.retry_cleanup()

    def retry_cleanup(self):
        for path, amount in list(self.pending_cleanup.items()):
            self.release(path, amount)

    async def sweeper(self):
        while True:
            await asyncio.sleep(1)
            self.retry_cleanup()
            self.reap()

    def persist_media(self, job):
        if not self.media_cache or not job.lookup_key:
            return
        if job.native_image and (not job.source_digest or job.value != job.mime):
            return
        created = time.time_ns()
        job.cache_expires = created + self.media_cache.ttl_ns
        if len(self.cache_saves) >= CACHE_SAVES:
            self.media_cache.counters['disk_cache_skipped'] += 1
            return
        job.cache_created = created
        if not job.native_image:
            job.readers += 1  # Only a blob publication needs the spool inode.

        async def save():
            try:
                if job.native_image:
                    await self.media_cache.save_receipt(job.lookup_key, job.scope, job.profile, job.mime,
                                                        created, job.source_digest, job.charged)
                else:
                    await self.media_cache.save(job.path/'out', job.lookup_key, job.scope,
                                                job.profile, job.mime, job.value, created,
                                                kind=self.args.kind, changed=job.changed)
            finally:
                if not job.native_image:
                    self.end_read(job)

        task = asyncio.create_task(save())
        self.cache_saves.add(task)
        task.add_done_callback(self.cache_saves.discard)

    def restore_cached_job(self, lease, key, lookup_key, scope, profile, mime, path, reservation):
        native_image = lease.source_size is not None
        # An upload may have published this key while the lookup was off the event loop.
        old = self.find_upload(key)
        if (lease.expires <= time.time_ns()
                or old is not None and (self.args.kind != 'image' or old.status not in RETRYABLE)):
            return None
        size = lease.source_size if native_image else lease.size
        delta = max(0, size - reservation)
        self.make_room(delta)
        if self.pending_cleanup or self.reserved + delta > self.max_spool or len(self.jobs) >= 2048:
            return None
        try:
            if native_image:
                # The receipt describes exactly this upload. After 202 the job
                # owns its own bytes and survives eviction or a broken cache.
                (path/'src').rename(path/'out')
            else:
                os.link(lease.path, path/'out')
                (path/'src').unlink()
        except OSError:
            with suppress(FileNotFoundError):
                (path/'out').unlink()
            return None
        native_stat = None
        if native_image:
            try:
                with self.open_native(path/'out') as file:
                    native_stat = self.native_file_state(file, size)
            except OSError:
                (path/'out').rename(path/'src')
                return None
        self.reserved += size - reservation
        job = Job(self.new_job_id(key), mime, path, 0, size, time.monotonic(), profile, scope,
                  changed=lease.changed, queued=False, cache_created=lease.created, cache_expires=lease.expires,
                  restored_size=size, native_image=native_image, native_stat=native_stat,
                  content_key=key if self.args.kind == 'image' else '')
        self.register_job(job, lookup_key)
        self.finish(job, 200, lease.mime)
        return job

    def finish(self, job, status, value):
        job.status = status
        job.value = value
        job.finished = time.monotonic()
        job.done.set()
        self.counters['ok' if status == 200 else 'timeout' if status in (429, 503, 504) else 'bad'] += 1

    def settle_spool(self, job, status):
        if status == 200:
            out = job.path/'out'
            keep = out.stat().st_size
            assert keep <= job.charged
            for child in job.path.iterdir():
                if child != out:
                    if child.is_dir() and not child.is_symlink():
                        shutil.rmtree(child)
                    else:
                        child.unlink()
        else:
            # A killed codec may leave other temporary directories next to src
            # (video normalization, for example). Error responses need no files.
            shutil.rmtree(job.path)
            keep = 0
        self.reserved -= job.charged - keep
        job.charged = keep

    def complete(self, job, status, value):
        # A published terminal job may immediately be retried/evicted. Reap the
        # codec first, then settle the files and publish without an intervening await.
        try:
            self.settle_spool(job, status)
            if status == 200 and self.args.kind == 'image' and not job.changed:
                with self.open_native(job.path/'out') as file:
                    job.native_stat = self.native_file_state(file, job.charged)
                job.native_image = True
                job.restored_size = job.charged
        except OSError:
            # Keep the entire charge until a retry/eviction really removes it.
            status, value = 503, 'media_spool_unavailable'
        self.finish(job, status, value)
        if status == 200:
            self.persist_media(job)

    def queue_timeout(self, job):
        kimi = job.profile in KIMI_JOBS
        if kimi:
            self.counters['busy'] += 1
            self.counters['busy_queue_timeout'] += 1
        self.complete(job, 429 if kimi else 503, 'media_queue_timeout')

    def expire(self, job):
        if job.queued:
            self.queue.remove(job)
            job.queued = False
            if job.expiry:
                job.expiry.cancel()
            self.queue_timeout(job)
            self.available.set()

    async def worker(self):
        while True:
            while True:
                job = next((job for job in self.queue
                            if self.decode_bytes + job.decode_bytes <= self.decode_budget), None)
                if job is not None:
                    self.queue.remove(job)
                    break
                self.available.clear()
                await self.available.wait()
            job.queued = False
            if job.expiry:
                job.expiry.cancel()
            if time.monotonic() >= job.deadline:
                self.queue_timeout(job)
                continue
            self.running += 1
            self.decode_bytes += job.decode_bytes
            self.max_decode_bytes = max(self.max_decode_bytes, self.decode_bytes)
            self.max_running = max(self.max_running, self.running)
            job.started_at = time.monotonic()
            try:
                await self.convert(job)
            finally:
                self.running -= 1
                self.decode_bytes -= job.decode_bytes
                self.available.set()

    async def convert(self, job):
        path = job.path
        proc = None
        status, value = 503, 'media_worker_unavailable'  # cancellation/shutdown
        try:
            cmd = (sys.executable, '-m', 'shim_media.codec', self.args.kind,
                   job.mime, str(path/'src'), str(path/'out'), str(path/'scratch'), '--profile', job.profile)
            if job.profile in REMOTE_STILLS:
                cmd += ('--reserved-pixels', str((job.decode_bytes - 64*MIB) // 16))
            proc = await asyncio.create_subprocess_exec(*cmd, stdout=asyncio.subprocess.PIPE,
                                                        stderr=asyncio.subprocess.DEVNULL,
                                                        start_new_session=True)
            seconds = (KIMI_PROCESS_SECONDS if job.profile in KIMI_JOBS else
                       DEEPSEEK_PROCESS_SECONDS if job.profile in DEEPSEEK_IMAGE_PROFILES else self.timeout)
            out, _ = await asyncio.wait_for(proc.communicate(), seconds)
            result = json.loads(out) if proc.returncode == 0 else {}
            if result.get('mime') and (path/'out').is_file():
                job.changed = bool(result.get('changed'))
                self.counters['converted'] += job.changed
                status, value = 200, result['mime']
            elif result.get('error') in BAD_REQUEST:
                status, value = 400, result['error']
            elif result.get('error') == 'media_conversion_timeout':
                status, value = 504, result['error']
            else:
                status, value = 502, 'media_worker_failed'
        except asyncio.TimeoutError:
            status, value = 504, 'media_conversion_timeout'
        except (OSError, ValueError):
            status, value = 502, 'media_worker_failed'
        finally:
            if proc and proc.returncode is None:
                with suppress(ProcessLookupError):
                    os.killpg(proc.pid, signal.SIGKILL)
                # Even if shutdown cancels timeout cleanup, reap the child before
                # releasing its files and memory or publishing the result.
                reaped = asyncio.create_task(proc.wait())
                try:
                    await asyncio.shield(reaped)
                finally:
                    await reaped
                    self.complete(job, status, value)
            else:
                self.complete(job, status, value)

    @staticmethod
    def open_native(path):
        return open(path, 'rb', buffering=0,
                    opener=lambda name, flags: os.open(name, flags | os.O_NOFOLLOW | os.O_NONBLOCK))

    @staticmethod
    def native_file_state(file, size):
        info = os.fstat(file.fileno())
        if not size or info.st_size != size or not stat.S_ISREG(info.st_mode):
            raise OSError('invalid transient native image')
        # Linux can coalesce ctime updates within one tick. Include the image
        # header and trailer without moving the stream cursor or rereading a
        # potentially huge file on every chunk. The upload digest remains the key.
        sample = os.pread(file.fileno(), min(size, 4096), 0)
        if size > 4096:
            sample += os.pread(file.fileno(), min(size - 4096, 4096), max(4096, size - 4096))
        if len(sample) != min(size, 8192):
            raise OSError('short native image read')
        return (info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns,
                hashlib.sha256(sample).digest())

    def reuse_upload(self, key, lookup_key):
        job = self.find_upload(key)
        if job is None or job.status in RETRYABLE:
            return None
        if job.native_image:
            try:
                with self.open_native(job.path/'out') as file:
                    self.check_native_file(job, file)
            except OSError:
                self.forget(job)
                return None
        self.index(job, lookup_key)
        self.counters['reused'] += 1
        return web.json_response({'id': job.key}, status=202)

    def check_native_file(self, job, file):
        if self.native_file_state(file, job.restored_size) != job.native_stat:
            raise OSError('transient native image changed')

    async def submit(self, request):
        mime = request.headers.get('Content-Type', '').lower()
        scope = request.headers.get('X-Media-Scope', '')
        profile = request.headers.get('X-Media-Profile', 'default')
        remote_image = profile in REMOTE_STILLS
        if (remote_image and not self.remote_images) or (profile in REMOTE_VIDEOS | {REMOTE_ANIM} and not self.remote_animation):
            return error('media_url_requires_isolated_worker', 503)
        reference = (self.args.kind == 'video' and profile == GLM_FRAMES
                     and getattr(self.args, 'reference_video', False))
        if not reference and profile not in (IMAGE_PROFILES if self.args.kind == 'image' else VIDEO_PROFILES):
            return error('invalid_media_profile',400)
        if reference and mime != 'video/mp4':
            return error('unsupported_media_type', 400)
        if mime not in MIMES[self.args.kind] or remote_image and mime not in HTTP_IMAGE_TYPES or profile == REMOTE_ANIM and mime not in ANIM_TYPES:
            return error('unsupported_media_type', 400)
        # Accept only an opaque 64-character hex digest as the cache scope.
        if not re.fullmatch(r'[a-f0-9]{64}', scope):
            return error('invalid_media_scope', 400)
        if request.headers.get('Content-Encoding', 'identity') != 'identity':
            return error('unsupported_media_encoding', 400)
        if profile in REMOTE_VIDEOS | VIDEO_FRAME_PROFILES and mime not in VIDEO_TYPES:
            return error('unsupported_media_type', 400)
        kimi = profile in KIMI_JOBS
        kimi_image = kimi and self.args.kind == 'image'
        deepseek = profile in DEEPSEEK_IMAGE_PROFILES
        input_limit = (REMOTE_VIDEO_INPUT if profile in REMOTE_VIDEOS else
                       KIMI_INPUT if kimi_image else KIMI_VIDEO_SOURCE if kimi else
                       HTTP_IMAGE_INPUT if remote_image or profile == REMOTE_ANIM else
                       DEEPSEEK_INPUT if deepseek else
                       GLM_FRAME_INPUT if reference else self.max_input)
        # Keep the existing codec workspace reservation independent of upload size.
        kimi_workspace = max(self.reservation, 4*KIMI_INPUT)
        # Upload owns only src. Unknown length must reserve its ceiling before
        # the first write; the HTTP length is also enforced on every chunk.
        upload_limit = input_limit if request.content_length is None else request.content_length
        reservation = (upload_limit if kimi_image else kimi_workspace if kimi else
                       upload_limit + 8*MIB if deepseek else self.reservation)
        busy_status = 429 if kimi else 503
        # Production K31 admitted three requests per worker and waited for an
        # active slot without the generic Worker's short queue expiry.
        admission_limit = self.args.workers * 3 if kimi else self.args.workers + self.args.queue
        if request.content_length is not None and not 0 < request.content_length <= input_limit:
            return error('media_too_large', 413)
        expected = request.headers.get('X-Media-Key')
        if expected is not None and not re.fullmatch(r'[a-f0-9]{64}',expected):
            return error('invalid_media_digest',400)
        if self.pending_cleanup:
            return error('media_spool_unavailable', 503)
        self.reap()
        self.make_room(reservation)
        if self.uploading + self.running + len(self.queue) >= admission_limit:
            return self.busy('admission', busy_status)
        if self.reserved + reservation > self.max_spool:
            return self.busy('spool', busy_status)
        if len(self.jobs) >= 2048:
            return self.busy('jobs', busy_status)
        if self.pending_cleanup:
            return error('media_spool_unavailable', 503)
        self.uploading += 1
        self.reserved += reservation
        path = None
        owned = False
        digest = job_digest(self.args.kind, profile, scope, mime)
        # Old adapters skip the lookup for small inline media. Compute the
        # same wire key after upload so these can reuse persistent conversions.
        cache_candidate = self.media_cache is not None
        wire_digest = upload_digest(self.args.kind, profile, scope, mime) if expected or cache_candidate else None
        content_digest = hashlib.sha256() if cache_candidate and self.args.kind == 'image' else None
        carry = b''
        # JPEG MPF can require a real conversion even for Kimi's native
        # format. Look for a split marker too, without parsing EXIF here.
        check_mpf = kimi_image and mime == 'image/jpeg'
        has_mpf = False
        tail = b''
        try:
            path = Path(tempfile.mkdtemp(prefix='job-', dir=self.spool))
            size = 0
            with (path/'src').open('wb') as f:
                # One deadline for the upload, without a new asyncio task and
                # timer for each 64 KiB chunk. Codec inputs and keys are unchanged.
                async with timeout(KIMI_PROCESS_SECONDS if kimi else DEEPSEEK_PROCESS_SECONDS if deepseek else READ_TIMEOUT):
                    async for chunk in request.content.iter_chunked(65536):
                        size += len(chunk)
                        self.counters['upload_bytes'] += len(chunk)
                        if size > upload_limit:
                            return error('media_too_large', 413)
                        digest.update(chunk)
                        if check_mpf and not has_mpf:
                            has_mpf = b'MPF\0' in chunk or b'MPF\0' in tail + chunk[:3]
                            tail = (tail + chunk[-3:])[-3:]
                        if content_digest is not None:
                            content_digest.update(chunk)
                        if wire_digest is not None:
                            enc = carry + chunk
                            full = len(enc)//3*3
                            wire_digest.update(base64.b64encode(enc[:full]))
                            carry = enc[full:]
                        f.write(chunk)
            if not size:
                return error('invalid_media', 400)
            if request.content_length is not None and size != upload_limit:
                return error('invalid_media', 400)
            key = digest.hexdigest()
            lookup_key = expected
            if wire_digest is not None:
                wire_digest.update(base64.b64encode(carry))
                lookup_key = wire_digest.hexdigest()
                if expected and not hmac.compare_digest(lookup_key, expected):
                    return error('invalid_media_digest', 400)
            if (response := self.reuse_upload(key, lookup_key)) is not None:
                return response
            if cache_candidate:
                source = (content_digest.hexdigest(), size) if content_digest is not None else None
                lease = await self.media_cache.get(lookup_key, scope, profile, mime, kind=self.args.kind,
                                                   allow_receipt=source is not None, source=source)
                if lease:
                    try:
                        if (response := self.reuse_upload(key, lookup_key)) is not None:
                            return response
                        job = self.restore_cached_job(lease, key, lookup_key, scope, profile, mime, path, reservation)
                        if job:
                            owned = True
                            self.counters['reused'] += 1
                            return web.json_response({'id': job.key}, status=202)
                    finally:
                        lease.close()
                if (response := self.reuse_upload(key, lookup_key)) is not None:
                    return response
            decode_bytes = 0
            if remote_image:
                # The timed child is the first process to parse remote image bytes.
                ceiling = REMOTE_PIXELS[profile]
                # Fixed-size fields only; the sandboxed codec checks this reservation
                # against its own dimensions before decoding any pixel buffer.
                with (path/'src').open('rb') as stream:
                    header = stream.read(24)
                if mime == 'image/png' and len(header) == 24 and header[12:16] == b'IHDR':
                    ceiling = min(ceiling, int.from_bytes(header[16:20], 'big') * int.from_bytes(header[20:24], 'big'))
                elif mime == 'image/gif' and len(header) >= 10:
                    ceiling = min(ceiling, int.from_bytes(header[6:8], 'little') * int.from_bytes(header[8:10], 'little'))
                ceiling = min(ceiling, (self.decode_budget - 64*MIB) // 16)
                decode_bytes = ceiling * 16 + 64 * MIB
                if decode_bytes > self.decode_budget:
                    return self.busy('decode_budget', busy_status)
            elif profile in REMOTE_VIDEOS | VIDEO_FRAME_PROFILES | {REMOTE_ANIM}:
                decode_bytes = self.decode_budget
            elif mime == 'image/avif' and not kimi_image:
                # Pillow's AVIF opener reads the entire file. Leave that work
                # in the bounded codec child, including for inline uploads.
                decode_bytes = min(self.decode_budget, DEEPSEEK_DECODE_MEMORY)
            elif deepseek:
                try:
                    decode_bytes = await asyncio.to_thread(deepseek_decode_bytes, path/'src', mime)
                except ValueError as exc:
                    return error('media_source_pixels_exceeded' if str(exc) == 'media_source_pixels_exceeded' else 'invalid_media',
                                 413 if str(exc) == 'media_source_pixels_exceeded' else 400)
                except Exception:
                    return error('invalid_media', 400)
            elif self.args.kind == 'image' and not kimi_image:
                # Charge generic and GLM codecs to the same pool, including resize and
                # format conversion. Keep authoritative format checks in the codec.
                try:
                    decode_bytes = await asyncio.to_thread(deepseek_decode_bytes, path/'src', mime)
                except Exception:
                    # Generic codec enforces its 12 MP cap before full decode.
                    decode_bytes = 256 * MIB
            # Final deduplication and all admission/ownership changes must be
            # atomic with respect to other uploads, including header probes.
            if (response := self.reuse_upload(key, lookup_key)) is not None:
                return response
            old = self.find_upload(key)
            if old is not None and self.args.kind != 'image':
                if old.readers:
                    return self.busy('jobs', busy_status)
                self.forget(old)
            if self.running + len(self.queue) >= admission_limit:
                return self.busy('admission', busy_status)
            self.make_room(0)
            if len(self.jobs) >= 2048:
                return self.busy('jobs', busy_status)
            if kimi_image:
                # The low-charge path may only verify and hardlink the input.
                native = mime in NATIVE_IMAGES and not has_mpf
                needed = size if native else kimi_workspace
                delta = needed - reservation
                if delta > 0:
                    self.make_room(delta)
                    if self.reserved + delta > self.max_spool:
                        return self.busy('spool', busy_status)
                self.reserved += delta
                reservation = needed
                # Disk and decode budgets are independent. Kimi shares the image
                # decode pool with DeepSeek: charge 512 MiB for a small native image
                # and 2 GiB otherwise. Full decoding runs in the worker process.
                decode_bytes = (DEEPSEEK_DECODE_MEMORY // 4 if native and size <= self.max_input
                                else DEEPSEEK_DECODE_MEMORY)
            now = time.monotonic()
            queue_seconds = KIMI_PROCESS_SECONDS if kimi_image else DEEPSEEK_QUEUE_SECONDS if deepseek else self.wait
            job = Job(self.new_job_id(key), mime, path, float('inf') if kimi and not kimi_image else now+queue_seconds,
                      reservation, now, profile, scope, decode_bytes=decode_bytes,
                      source_digest=content_digest.hexdigest() if content_digest is not None else '',
                      content_key=key if self.args.kind == 'image' else '')
            self.register_job(job, lookup_key)
            owned = True
            self.queue.append(job)
            self.available.set()
            if not kimi or kimi_image:
                job.expiry = asyncio.get_running_loop().call_later(queue_seconds, self.expire, job)
            self.max_queued = max(self.max_queued, max(0, self.running+len(self.queue)-self.args.workers))
            self.counters['accepted'] += 1
            return web.json_response({'id': job.key}, status=202)
        except asyncio.TimeoutError:
            return error('media_upload_timeout', 408)
        except OSError:
            return error('media_spool_unavailable', 503)
        finally:
            self.uploading -= 1
            if not owned:
                if path is not None:
                    self.release(path, reservation)
                else:
                    self.reserved -= reservation

    async def lookup(self, request):
        # Key lookup is restricted to the same trusted Shim context. In-flight
        # jobs can be joined; a cached transient error can be retried by POST.
        key = request.match_info['key']
        job = self.lookup_jobs.get(key)
        scope = request.headers.get('X-Media-Scope', '')
        profile = request.headers.get('X-Media-Profile')
        mime = request.headers.get('X-Media-Type')
        if (profile in REMOTE_STILLS and not self.remote_images) or (profile in REMOTE_VIDEOS | {REMOTE_ANIM} and not self.remote_animation):
            return error('media_url_requires_isolated_worker', 503)
        if not re.fullmatch(r'[a-f0-9]{64}', scope):
            return error('media_job_not_found', 404)
        if (job is None or job.status in RETRYABLE
                or job.native_image and self.media_cache is not None
                or self.expired(job, time.monotonic())
                or not hmac.compare_digest(job.scope, scope) or job.profile != profile or job.mime != mime):
            # Reference video is gated by the listener, even if an earlier
            # process stored a result under the same policy and cache root.
            if self.media_cache and (profile != GLM_FRAMES or getattr(self.args, 'reference_video', False)):
                lease = await self.media_cache.get(key, scope, profile, mime, kind=self.args.kind,
                                                   allow_receipt=request.query.get('skip_unchanged') == '1')
                if lease:
                    self.counters['lookup_hit'] += 1
                    self.counters['reused'] += 1
                    return await self.send_cached(request, key, lease)
            self.counters['lookup_miss'] += 1
            return error('media_job_not_found', 404)
        response = await self.serve(request, job, reuse=True)
        if response.status == 404:
            self.counters['lookup_miss'] += 1
        else:
            self.counters['lookup_hit'] += 1
            self.counters['reused'] += 1
        return response

    async def send_cached(self, request, key, lease):
        try:
            if not lease.changed and request.query.get('skip_unchanged') == '1':
                return web.Response(status=204, headers={'X-Media-Type': lease.mime})
            if lease.receipt:
                return error('media_job_not_found', 404)
            resp = web.StreamResponse(headers={'Content-Type': lease.mime, 'X-Media-Changed': '1' if lease.changed else '0',
                                               'Content-Length': str(lease.size)})
            await resp.prepare(request)
            data = lease.first
            offset = 0
            while data:
                await resp.write(data)
                offset += len(data)
                if offset == lease.size:
                    break
                read = asyncio.create_task(asyncio.to_thread(os.pread, lease.file.fileno(),
                                                              min(READ_CHUNK, lease.size - offset), offset))
                try:
                    data = await asyncio.shield(read)
                    if not data:
                        raise OSError('truncated image cache result')
                except OSError:
                    # Headers are already on the wire. Invalidate the truncated file
                    # and close the stream so a subsequent lookup can fall back to POST.
                    self.media_cache.invalidate(key, lease.created)
                    if request.transport:
                        request.transport.close()
                    return resp
                except asyncio.CancelledError:
                    # The executor still owns the file when the client disconnects.
                    with suppress(OSError):
                        await read
                    raise
            await resp.write_eof()
            return resp
        finally:
            lease.close()

    async def result(self, request):
        key = request.match_info['key']
        job = self.find_job(key)
        if job is None or not hmac.compare_digest(job.scope.encode(), request.headers.get('X-Media-Scope', '').encode()):
            return error('media_job_not_found', 404)
        return await self.serve(request, job)

    async def serve(self, request, job, *, reuse=False):
        job.readers += 1
        try:
            if not job.finished and request.query.get('wait') == '1':
                with suppress(asyncio.TimeoutError):
                    wait_seconds = (None if job.profile in KIMI_JOBS else
                                    DEEPSEEK_QUEUE_SECONDS + DEEPSEEK_PROCESS_SECONDS + .3
                                    if job.profile in DEEPSEEK_IMAGE_PROFILES else self.wait + self.timeout + .3)
                    async with timeout(wait_seconds):
                        await job.done.wait()
            response = await self.send_result(request, job)
            if (not job.retired and response.status in (200, 204)
                    and self.media_cache and job.cache_created is not None):
                if reuse or job.cache_served:
                    key = receipt_key(job.lookup_key) if job.native_image else job.lookup_key
                    expires = self.media_cache.touch(key, job.cache_created, job.cache_expires)
                    if expires is not None:
                        job.cache_expires = expires
                job.cache_served = True
            return response
        finally:
            self.end_read(job)

    def invalidate_restored(self, job):
        if not job.native_image:
            self.media_cache.invalidate(job.lookup_key, job.cache_created)
        if not job.retired:
            self.forget(job)

    async def send_result(self, request, job):
        if not job.finished:
            return web.json_response({'state':'working'}, status=202)
        if job.status != 200:
            return error(job.value, job.status)
        skip = not job.changed and request.query.get('skip_unchanged') == '1'
        expected_size = job.restored_size
        with ExitStack() as stack:
            if not skip or expected_size is not None:
                try:
                    # Read-ahead can hide a truncation between HTTP writes.
                    out = job.path/'out'
                    if job.native_image:
                        f = stack.enter_context(self.open_native(out))
                        self.check_native_file(job, f)
                        size = expected_size
                    else:
                        f = stack.enter_context(out.open('rb', buffering=0 if expected_size is not None else -1))
                        size = os.fstat(f.fileno()).st_size
                    if expected_size is not None and size != expected_size:
                        raise OSError('invalid restored media result size')
                except OSError:
                    if expected_size is None:
                        raise
                    self.invalidate_restored(job)
                    return error('media_job_not_found', 404)
            if skip:
                return web.Response(status=204, headers={'X-Media-Type':job.value})
            resp = web.StreamResponse(headers={'Content-Type':job.value,
                'X-Media-Changed':'1' if job.changed else '0',
                'X-Media-Queue-Ms':f'{(job.started_at-job.queued_at)*1000 if job.started_at else 0:.3f}',
                'X-Media-Convert-Ms':f'{(job.finished-job.started_at)*1000 if job.started_at else 0:.3f}',
                'Content-Length':str(size)})
            await resp.prepare(request)
            remaining = size
            while remaining:
                count = min(65536, remaining)
                try:
                    data = f.read(count)
                    if expected_size is not None and len(data) != count:
                        raise OSError('truncated restored media result')
                    if job.native_image and remaining == count:
                        self.check_native_file(job, f)
                except OSError:
                    if expected_size is None:
                        raise
                    self.invalidate_restored(job)
                    # The status is already on the wire; fail the incomplete body.
                    if request.transport:
                        request.transport.close()
                    return resp
                if not data:
                    break
                remaining -= len(data)
                await resp.write(data)
            await resp.write_eof()
            return resp

    async def health(self, request):
        return web.json_response({'kind':self.args.kind,'workers':self.args.workers,'queue_limit':self.args.queue,
            'remote_images':self.remote_images,
            'cleanup_pending':len(self.pending_cleanup), 'running':self.running,'queued':max(0,self.running+len(self.queue)-self.args.workers),'uploading':self.uploading,
            'max_running':self.max_running,'max_queued':self.max_queued,'reserved_bytes':self.reserved,
            'decode_reserved_bytes':self.decode_bytes,'max_decode_reserved_bytes':self.max_decode_bytes,
            'decode_budget_bytes':self.decode_budget,
            'waiting_for_decode_budget':sum(j.decode_bytes > self.decode_budget - self.decode_bytes for j in self.queue),
            **self.counters, **(self.media_cache.health() if self.media_cache else {})},
            headers={'X-Media-Remote-Images': '1' if self.remote_images else '0',
                     'X-Media-Remote-Videos': '1' if self.remote_animation else '0'})


def manage_media_cache(app, cache, services):
    maintenance = None

    async def maintain():
        while True:
            await cache.maintain()
            await asyncio.sleep(1)

    async def start(_):
        nonlocal maintenance
        try:
            # Validate image and video spool filesystems before enabling cache.
            if any(svc.spool.stat().st_dev != services[0].spool.stat().st_dev for svc in services):
                raise OSError('media spools must share a filesystem for the persistent cache')
            await cache.start(services[0].spool)
        except (OSError, RuntimeError, sqlite3.Error):
            log.warning('Persistent media cache unavailable; using the transient spool', exc_info=True)
            with suppress(Exception):
                await cache.close()
        else:
            for svc in services:
                svc.media_cache = cache
            maintenance = asyncio.create_task(maintain())

    async def stop(_):
        if maintenance is None:
            return
        maintenance.cancel()
        await asyncio.gather(maintenance, return_exceptions=True)
        try:
            await cache.close()
        except (OSError, sqlite3.Error):
            log.warning('Could not close media cache cleanly', exc_info=True)

    # Start before the services, close after both services have joined saves.
    app.on_startup.insert(0, start)
    app.on_cleanup.append(stop)


def main():
    arg = argparse.ArgumentParser()
    arg.add_argument('--socket', required=True, type=Path)
    arg.add_argument('--spool', required=True, type=Path)
    arg.add_argument('--image-cache-dir', type=Path, default=os.getenv('SHIM_MEDIA_IMAGE_CACHE_DIR') or None)
    arg.add_argument('--image-cache-max-bytes', type=int, default=os.getenv('SHIM_MEDIA_IMAGE_CACHE_MAX_BYTES', str(DEFAULT_MAX_BYTES)))
    arg.add_argument('--image-cache-ttl-seconds', type=int, default=os.getenv('SHIM_MEDIA_IMAGE_CACHE_TTL_SECONDS', str(DEFAULT_TTL)))
    arg.add_argument('--reference-video', action='store_true', help='Enable offline GLM artifact jobs on this socket')
    arg.add_argument('--allow-remote-images', action='store_true',
                     help='Allow remote image re-encoding on an isolated worker')
    capacity = os.environ.get('SHIM_MEDIA_IMAGE_CAPACITY', '16')
    if capacity not in ('16', '64'):
        arg.error('SHIM_MEDIA_IMAGE_CAPACITY must be 16 or 64')
    capacity = int(capacity)
    image_decode_gib = os.getenv('SHIM_MEDIA_IMAGE_DECODE_GIB', '16')
    if image_decode_gib not in ('16', '32', '64') or (capacity != 64 and image_decode_gib != '16'):
        arg.error('image decode pool must be 16, 32 or 64 GiB; expansion requires 64 image slots')
    multiplier = os.getenv('SHIM_MEDIA_QUEUE_MULTIPLIER', '1')
    if multiplier not in ('1', '3') or (multiplier == '3' and capacity != 64):
        arg.error('SHIM_MEDIA_QUEUE_MULTIPLIER=3 requires image capacity 64; otherwise use 1')
    limits = {'image': (capacity, capacity // 2 * int(multiplier)),
              'video': (DEFAULT['video'][0], DEFAULT['video'][1] * int(multiplier))}
    for kind,(workers,queue) in limits.items():
        arg.add_argument('--'+kind+'-workers',type=int,default=workers)
        arg.add_argument('--'+kind+'-queue',type=int,default=queue)
    a = arg.parse_args()
    if a.allow_remote_images and capacity == 64:
        from .remote_isolation import verify_linux_sandbox
        verify_linux_sandbox()
    if not 0 <= a.image_cache_max_bytes <= (1 << 60) or not 0 < a.image_cache_ttl_seconds <= 365 * 86400:
        arg.error('invalid image cache capacity or TTL')
    cache_root = (a.image_cache_dir or (a.spool/'image-cache')).resolve()
    spool_root = a.spool.resolve()
    if a.image_cache_max_bytes and (spool_root.is_relative_to(cache_root) or any(
            cache_root.is_relative_to(spool_root / kind) for kind in DEFAULT)):
        arg.error('image cache directory must be separate from the transient image and video spool')
    a.spool.mkdir(mode=0o700, parents=True, exist_ok=True)
    # One worker instance owns each spool directory for the lifetime of this lock.
    import fcntl
    with (a.spool/'.lock').open('a') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        a.socket.parent.mkdir(mode=0o750, parents=True, exist_ok=True)
        if a.socket.exists():
            raise RuntimeError('socket path already exists; remove a stale socket after confirming no listener')
        os.umask(0o007)
        app = web.Application(client_max_size=VIDEO_INPUT, handler_args={'auto_decompress':False})
        services = []
        for kind,(max_workers,max_queue) in limits.items():
            workers,queue=getattr(a,kind+'_workers'),getattr(a,kind+'_queue')
            if not 1<=workers<=max_workers or not 1<=queue<=max_queue:
                arg.error('worker or queue limit exceeds the validated design cap')
            spool=a.spool/kind
            spool.mkdir(mode=0o700,exist_ok=True)
            for old in spool.glob('job-*'):
                if old.is_dir() and not old.is_symlink():shutil.rmtree(old)
            svc=Service(argparse.Namespace(kind=kind,workers=workers,queue=queue,
                                           reference_video=a.reference_video, image_capacity=capacity,
                                           image_decode_gib=int(image_decode_gib),
                                           remote_images=a.allow_remote_images),spool)
            services.append(svc)
            app.on_startup.append(svc.start)
            app.on_cleanup.append(svc.stop)
            prefix='/'+kind
            app.add_routes([web.post(prefix+'/v1/jobs',svc.submit),
                web.get(prefix+'/v1/jobs/{key:[a-f0-9]{64}}',svc.result),
                web.get(prefix+'/v1/lookup/{key:[a-f0-9]{64}}',svc.lookup),web.get(prefix+'/health',svc.health)])
        if a.image_cache_max_bytes:
            manage_media_cache(app, MediaCache(cache_root, a.image_cache_max_bytes, a.image_cache_ttl_seconds), services)
        try:
            web.run_app(app, path=str(a.socket), access_log=None, handler_cancellation=True, print=None)
        finally:
            a.socket.unlink(missing_ok=True)


if __name__ == '__main__':
    main()
