"""Best-effort, host-local cache of successful still-image conversions."""
import asyncio
from concurrent.futures import ThreadPoolExecutor
import errno
import fcntl
import hmac
import os
from pathlib import Path
import sqlite3
import stat
import threading
import time


DEFAULT_MAX_BYTES = 128 * 2**30
DEFAULT_TTL = 24 * 60 * 60
FREE_FLOOR = 16 * 2**30
BATCH = 64
BLOCK = 4096
LOOKUP_TIMEOUT = 0.050


class Lease:
    def __init__(self, file, path, mime, size, release):
        self.file, self.path, self.mime, self.size, self.release = file, path, mime, size, release

    def close(self):
        if not self.file.closed:
            try:
                self.file.close()
            finally:
                self.release()


class ImageCache:
    def __init__(self, root, capacity, ttl, *, free_floor=FREE_FLOOR):
        self.root = Path(root)
        self.capacity = capacity
        self.ttl_ns = int(ttl * 1e9)
        self.free_floor = free_floor
        self.pool = ThreadPoolExecutor(max_workers=1, thread_name_prefix='image-cache')
        self.writer = asyncio.Lock()
        self.db = self.lock = None
        self.used = self.entries = self.pending = 0
        self.touches = {}
        self.touch_lock = threading.Lock()
        self.leases = {}
        self.lease_lock = threading.Lock()
        self.counters = dict(disk_cache_hits=0, disk_cache_misses=0, disk_cache_writes=0,
                             disk_cache_evicted=0, disk_cache_expired=0, disk_cache_errors=0,
                             disk_cache_skipped=0, disk_cache_evicted_bytes=0,
                             disk_cache_lookup_timeouts=0)

    async def run(self, fn, *args):
        return await asyncio.get_running_loop().run_in_executor(self.pool, fn, *args)

    async def start(self, spool=None):
        await self.run(self._start, spool)

    def _start(self, spool):
        self.root.mkdir(mode=0o700, parents=True, exist_ok=True)
        info = self.root.lstat()
        if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.geteuid() or info.st_mode & 0o077:
            raise PermissionError('image cache directory must be private and owned by the Worker user')
        if spool is not None and info.st_dev != spool.stat().st_dev:
            raise OSError('image cache and spool must reside on the same filesystem')
        self.lock = (self.root / '.lock').open('a')
        fcntl.flock(self.lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        self.db = sqlite3.connect(self.root / 'index-v1.sqlite3')
        self.db.execute('PRAGMA journal_mode=WAL')
        self.db.execute('PRAGMA synchronous=FULL')
        self.db.executescript('''
            CREATE TABLE IF NOT EXISTS entries (
                key TEXT PRIMARY KEY, scope TEXT NOT NULL, profile TEXT NOT NULL,
                source_mime TEXT NOT NULL, mime TEXT NOT NULL, size INTEGER NOT NULL,
                charge INTEGER NOT NULL, expires INTEGER NOT NULL, used INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS expiry ON entries(expires, key);
            CREATE INDEX IF NOT EXISTS lru ON entries(used, key);
        ''')
        self.used, self.entries = self.db.execute(
            'SELECT coalesce(sum(charge), 0), count(*) FROM entries').fetchone()

    async def close(self):
        try:
            await self.run(self._close)
        finally:
            self.pool.shutdown(wait=False)

    def _close(self):
        try:
            if self.db is not None:
                try:
                    self._flush_touches()
                finally:
                    self.db.close()
                    self.db = None
        finally:
            if self.lock is not None:
                self.lock.close()

    def health(self):
        return {'disk_cache_bytes': self.used, 'disk_cache_entries': self.entries,
                'disk_cache_max_bytes': self.capacity, 'disk_cache_ttl_seconds': self.ttl_ns // 10**9,
                **self.counters}

    def path(self, key):
        return self.root / key[:1] / key

    def touch(self, key, now=None):
        with self.touch_lock:
            # Bound the write buffer if the filesystem stops responding.
            if len(self.touches) < 16384 or key in self.touches:
                self.touches[key] = now if now is not None else time.time_ns()

    async def get(self, key, scope, profile, source_mime):
        if self.pending >= BATCH:
            self.counters['disk_cache_skipped'] += 1
            return None
        self.pending += 1
        task = asyncio.create_task(self.run(self._get, key, scope, profile, source_mime))
        task.add_done_callback(self._query_done)
        try:
            lease = await asyncio.wait_for(asyncio.shield(task), LOOKUP_TIMEOUT)
            if lease:
                self.touch(key)
                self.counters['disk_cache_hits'] += 1
            else:
                self.counters['disk_cache_misses'] += 1
            return lease
        except asyncio.TimeoutError:
            task.add_done_callback(self._abandon)
            self.counters['disk_cache_lookup_timeouts'] += 1
            return None
        except asyncio.CancelledError:
            task.add_done_callback(self._abandon)
            raise

    def _query_done(self, task):
        self.pending -= 1

    @staticmethod
    def _abandon(task):
        if not task.cancelled() and task.exception() is None and (lease := task.result()):
            lease.close()

    def _get(self, key, scope, profile, source_mime):
        try:
            row = self.db.execute('''SELECT scope, profile, source_mime, mime, size, expires
                                         FROM entries WHERE key=?''', (key,)).fetchone()
            now = time.time_ns()
            if row and row[5] > now and hmac.compare_digest(row[0], scope) and row[1:3] == (profile, source_mime):
                path = self.path(key)
                try:
                    file = path.open('rb')
                except FileNotFoundError:
                    pass  # Incomplete publication after a crash: treat it as a miss.
                else:
                    keep = False
                    try:
                        if os.fstat(file.fileno()).st_size == row[4]:
                            with self.lease_lock:
                                self.leases[key] = self.leases.get(key, 0) + 1
                            keep = True
                            return Lease(file, path, row[3], row[4], lambda: self._release(key))
                    finally:
                        if not keep:
                            file.close()
        except (OSError, sqlite3.Error, TypeError):
            self.counters['disk_cache_errors'] += 1
        return None

    def _release(self, key):
        with self.lease_lock:
            n = self.leases[key] - 1
            if n:
                self.leases[key] = n
            else:
                del self.leases[key]

    def _flush_touches(self):
        with self.touch_lock:
            touches, self.touches = self.touches, {}
        if touches:
            with self.db:
                self.db.executemany('UPDATE entries SET used=max(used,?) WHERE key=?',
                                    ((used, key) for key, used in touches.items()))

    @staticmethod
    def _sync_directory(path):
        fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
        try:
            # Some filesystems (e.g. macOS APFS) do not support directory fsync.
            try:
                os.fsync(fd)
            except OSError as e:
                if e.errno not in (errno.EINVAL, errno.ENOTSUP):
                    raise
        finally:
            os.close(fd)

    def _remove(self, rows, counter):
        removed, dirs = [], set()
        for key, charge in rows:
            with self.lease_lock:
                if key in self.leases:
                    continue
            path = self.path(key)
            try:
                path.unlink()
                dirs.add(path.parent)
            except FileNotFoundError:
                if path.parent.is_dir():
                    dirs.add(path.parent)
            except OSError:
                self.counters['disk_cache_errors'] += 1
                continue
            removed.append((key, charge))
        if removed:
            # Keep rows charged until unlink is durable. A crash can leave a
            # row without its blob, but should not leave an unindexed blob.
            for directory in dirs:
                self._sync_directory(directory)
            with self.db:
                self.db.executemany('DELETE FROM entries WHERE key=?', ((k,) for k, _ in removed))
            freed = sum(charge for _, charge in removed)
            self.used -= freed
            self.entries -= len(removed)
            self.counters[counter] += len(removed)
            if counter == 'disk_cache_evicted':
                self.counters['disk_cache_evicted_bytes'] += freed
        return len(removed)

    def _expire(self):
        self._flush_touches()
        with self.lease_lock:
            limit = BATCH + len(self.leases)
        rows = self.db.execute('''SELECT key, charge FROM entries WHERE expires<=?
                                  ORDER BY expires, key LIMIT ?''', (time.time_ns(), limit)).fetchall()
        with self.lease_lock:
            candidates = [(k, c) for k, c in rows if k not in self.leases][:BATCH]
        return self._remove(candidates, 'disk_cache_expired')

    async def maintain(self):
        try:
            for _ in range(4):
                if await self.run(self._expire) < BATCH:
                    break
            if self.used > self.capacity:
                async with self.writer:
                    await self._trim(self.capacity - (self.capacity + 9) // 10)
        except (OSError, sqlite3.Error):
            self.counters['disk_cache_errors'] += 1

    def _evict(self, target):
        self._flush_touches()
        with self.lease_lock:
            limit = BATCH + len(self.leases)
        rows = self.db.execute('SELECT key, charge FROM entries ORDER BY used, key LIMIT ?', (limit,))
        candidates = []
        remaining = self.used - target
        with self.lease_lock:
            for key, charge in rows:
                if key not in self.leases:
                    candidates.append((key, charge))
                    remaining -= charge
                    if len(candidates) >= BATCH or remaining <= 0:
                        break
        return self._remove(candidates, 'disk_cache_evicted')

    async def _trim(self, target):
        while self.used > target:
            if not await self.run(self._evict, target):
                return False
        return True

    def _prepare(self, source):
        info = source.stat()
        # Account for small-file allocation and index overhead, not just payload.
        return info.st_size, max(info.st_blocks * 512, (info.st_size + BLOCK - 1) // BLOCK * BLOCK) + BLOCK

    def _put(self, source, key, scope, profile, source_mime, mime, created, size, charge):
        now = time.time_ns()
        if created + self.ttl_ns <= now:
            return False
        path = self.path(key)
        row = self.db.execute('SELECT key, charge, expires, size FROM entries WHERE key=?', (key,)).fetchone()
        if row and row[2] > now:
            try:
                if path.stat().st_size == row[3]:
                    return True
            except FileNotFoundError:
                pass
        if row and not self._remove([row[:2]], 'disk_cache_expired'):
            return False
        if self.used + charge > self.capacity:
            return False
        disk = os.statvfs(self.root)
        if disk.f_bavail * disk.f_frsize < self.free_floor:
            return False
        if not path.parent.exists():
            path.parent.mkdir(mode=0o700)
            self._sync_directory(self.root)
        with source.open('rb') as f:
            os.fsync(f.fileno())
        # Index first, then link the completed spool inode without copying it.
        # The single executor makes publication atomic to cache readers.
        with self.db:
            self.db.execute('INSERT INTO entries VALUES (?,?,?,?,?,?,?,?,?)',
                            (key, scope, profile, source_mime, mime, size, charge,
                             created + self.ttl_ns, now))
        self.used += charge
        self.entries += 1
        try:
            os.link(source, path)
            self._sync_directory(path.parent)
        except OSError:
            self._remove([(key, charge)], 'disk_cache_expired')
            raise
        self.counters['disk_cache_writes'] += 1
        return True

    async def save(self, source, key, scope, profile, source_mime, mime, created):
        try:
            async with self.writer:
                size, charge = await self.run(self._prepare, source)
                low = self.capacity - (self.capacity + 9) // 10
                if charge <= low:
                    if self.used + charge > self.capacity:
                        # Remove enough that the new result still leaves 10% headroom.
                        await self.run(self._expire)
                        if not await self._trim(low - charge):
                            self.counters['disk_cache_skipped'] += 1
                            return
                    if await self.run(self._put, source, key, scope, profile, source_mime, mime,
                                      created, size, charge):
                        return
                self.counters['disk_cache_skipped'] += 1
        except (OSError, sqlite3.Error):
            self.counters['disk_cache_errors'] += 1
