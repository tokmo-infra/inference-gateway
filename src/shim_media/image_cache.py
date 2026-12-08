"""Best-effort, host-local cache for image and video Worker results."""
import asyncio
import base64
from collections import Counter, OrderedDict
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

from .media_formats import policy_version, upload_digest


DEFAULT_MAX_BYTES = 128 * 2**30
DEFAULT_TTL = 24 * 60 * 60
FREE_FLOOR = 16 * 2**30
BATCH = 64
BLOCK = 4096
LOOKUP_TIMEOUT = 0.050
NATIVE_VERIFY_BYTES_PER_SECOND = 128 * 2**20  # Budget for streaming the full blob.
READ_CHUNK = 256 * 1024
MAX_LEASES = 64
MAX_VERIFIED_IMAGES = 2048


def verify_native_image(fd, key, scope, profile, mime, size):
    digest = upload_digest('image', profile, scope, mime)
    # Only the last block may add Base64 padding.
    block = READ_CHUNK - READ_CHUNK % 3
    first = b''
    for offset in range(0, size, block):
        count = min(block, size - offset)
        data = os.pread(fd, count, offset)
        if len(data) != count:
            raise OSError('truncated native image result')
        if offset == 0:
            first = data
        digest.update(base64.b64encode(data))
    if not hmac.compare_digest(key, digest.hexdigest()):
        raise OSError('invalid native image result')
    return first


class Lease:
    def __init__(self, file, path, mime, size, created, expires, changed, release):
        self.file, self.path, self.mime, self.size, self.release = file, path, mime, size, release
        self.created, self.expires, self.first = created, expires, None
        self.changed = changed

    def close(self):
        if not self.file.closed:
            try:
                self.file.close()
            finally:
                self.release()


class MediaCache:
    def __init__(self, root, capacity, ttl, *, free_floor=FREE_FLOOR):
        self.root = Path(root)
        self.capacity = capacity
        self.ttl_ns = int(ttl * 1e9)
        self.free_floor = free_floor
        self.pool = ThreadPoolExecutor(max_workers=1, thread_name_prefix='media-cache')
        self.readers = {kind: ThreadPoolExecutor(max_workers=4, thread_name_prefix=f'media-cache-{kind}')
                        for kind in ('image', 'video')}
        self.lookups = set()
        self.closing = False
        self.writer = asyncio.Lock()
        self.db = self.lock = None
        self.used = self.entries = 0
        self.touches = {}
        self.saving = Counter()
        self.leases = {}
        self.lease_count = 0
        self.invalid = {}
        self.verified_images = OrderedDict()
        self.lease_lock = threading.Lock()
        self.counters = dict(disk_cache_hits=0, disk_cache_misses=0, disk_cache_writes=0,
                             disk_cache_evicted=0, disk_cache_expired=0, disk_cache_errors=0,
                             disk_cache_skipped=0, disk_cache_evicted_bytes=0,
                             disk_cache_lookup_timeouts=0, disk_cache_invalidated=0)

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
                charge INTEGER NOT NULL, expires INTEGER NOT NULL, used INTEGER NOT NULL,
                policy TEXT NOT NULL DEFAULT '', created INTEGER NOT NULL DEFAULT 0,
                kind TEXT NOT NULL DEFAULT 'image', changed INTEGER NOT NULL DEFAULT 1
            );
            CREATE INDEX IF NOT EXISTS expiry ON entries(expires, key);
            CREATE INDEX IF NOT EXISTS lru ON entries(used, key);
        ''')
        columns = {row[1] for row in self.db.execute('PRAGMA table_info(entries)')}
        if 'policy' not in columns:
            # Opaque wire keys alone can't prove which policy produced an old row.
            with self.db:
                self.db.execute("ALTER TABLE entries ADD COLUMN policy TEXT NOT NULL DEFAULT ''")
                self.db.execute('UPDATE entries SET expires=0')
        if 'created' not in columns:
            # Expiry now moves independently of the identity of a cached file.
            self.db.execute('ALTER TABLE entries ADD COLUMN created INTEGER NOT NULL DEFAULT 0')
        if 'kind' not in columns:
            self.db.execute("ALTER TABLE entries ADD COLUMN kind TEXT NOT NULL DEFAULT 'image'")
        if 'changed' not in columns:
            self.db.execute('ALTER TABLE entries ADD COLUMN changed INTEGER NOT NULL DEFAULT 1')
        self.used, self.entries = self.db.execute(
            'SELECT coalesce(sum(charge), 0), count(*) FROM entries').fetchone()

    async def close(self):
        self.closing = True
        try:
            # Timed-out lookups can still own a file and report read failures to SQLite.
            await asyncio.gather(*(asyncio.shield(task) for task in self.lookups), return_exceptions=True)
            await self.run(self._close)
        finally:
            for pool in self.readers.values():
                pool.shutdown(wait=False)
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

    def touch(self, key, created, expires):
        """Renew an existing generation from the hit time without a sync SQLite write."""
        identity = (key, created)
        with self.lease_lock:
            now = time.time_ns()
            pending = self.touches.get(identity)
            if self.invalid.get(key) == created or (pending[2] if pending else expires) <= now:
                return None
            if pending and pending[1] >= now:
                return pending[2]
            if pending is None and len(self.touches) >= 16384:
                self.counters['disk_cache_skipped'] += 1
                return expires
            deadline = now + self.ttl_ns
            self.touches[identity] = (pending[0] if pending else now, now, deadline)
            return deadline

    @property
    def pending(self):
        return len(self.lookups)

    async def get(self, key, scope, profile, source_mime, *, kind='image'):
        if self.closing or self.pending >= BATCH:
            self.counters['disk_cache_skipped'] += 1
            return None
        verify_budget = asyncio.get_running_loop().create_future()
        task = asyncio.create_task(self._lookup(key, scope, profile, source_mime, kind, verify_budget))
        self.lookups.add(task)
        task.add_done_callback(self.lookups.discard)
        try:
            done, _ = await asyncio.wait((task, verify_budget), timeout=LOOKUP_TIMEOUT,
                                         return_when=asyncio.FIRST_COMPLETED)
            if task in done:
                lease = task.result()
            elif verify_budget in done:
                lease = await asyncio.wait_for(asyncio.shield(task), verify_budget.result())
            else:
                raise asyncio.TimeoutError
            if lease:
                deadline = self.touch(key, lease.created, lease.expires)
                if deadline is None:
                    lease.close()
                    lease = None
                else:
                    lease.expires = deadline
            if lease:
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

    @staticmethod
    def _abandon(task):
        if not task.cancelled() and task.exception() is None and (lease := task.result()):
            lease.close()

    async def _lookup(self, key, scope, profile, source_mime, kind, verify_budget):
        lease = await self.run(self._get, key, scope, profile, source_mime, kind)
        if lease is None:
            return None
        try:
            # The index lane pinned this file. Keep the pin through the first read,
            # even if get() timed out, and keep stalled video reads away from images.
            if kind == 'image' and not lease.changed:
                if lease.mime != source_mime:
                    raise OSError('invalid native image result type')
                # Keep the metadata lookup deadline, but large originals can
                # need more time for a full byte check than a first-block read.
                verify_budget.set_result(max(LOOKUP_TIMEOUT, lease.size / NATIVE_VERIFY_BYTES_PER_SECOND))
                lease.first = await self.read(kind, self.check_native_image, lease.file, key, scope,
                                              profile, source_mime, lease.size, True)
            else:
                lease.first = await self.read(kind, self._read_first, lease)
            return lease
        except OSError:
            self.invalidate(key, lease.created)
        except TypeError:
            self.counters['disk_cache_errors'] += 1
            return None
        finally:
            if lease.first is None:
                lease.close()
        try:
            await self.run(self._remove_generation, key, lease.created)
        except (OSError, sqlite3.Error):
            self.counters['disk_cache_errors'] += 1
        return None

    async def read(self, kind, fn, *args):
        pool = self.readers['video' if kind == 'video' else 'image']
        read = asyncio.get_running_loop().run_in_executor(pool, fn, *args)
        try:
            return await asyncio.shield(read)
        except asyncio.CancelledError:
            # The caller must keep the file open until the read has ended.
            await asyncio.gather(read, return_exceptions=True)
            raise

    @staticmethod
    def _native_file_state(fd, size):
        info = os.fstat(fd)
        if not size or info.st_size != size or not stat.S_ISREG(info.st_mode):
            raise OSError('invalid native image result size or file type')
        return info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns

    def check_native_image(self, file, key, scope, profile, mime, size, read_first=False):
        """Memoize a full wire-key check only for the same file state in this process."""
        fd = file.fileno()
        before = self._native_file_state(fd, size)
        with self.lease_lock:
            verified = self.verified_images.get(key) == before
            if verified:
                self.verified_images.move_to_end(key)
        if verified:
            first = self._read_block(fd, min(READ_CHUNK, size), 0) if read_first else None
            state = self._native_file_state(fd, size)
            if state == before:
                return first
            before = state
        for _ in range(2):
            first = verify_native_image(fd, key, scope, profile, mime, size)
            after = self._native_file_state(fd, size)
            if before == after:
                with self.lease_lock:
                    self.verified_images[key] = after
                    self.verified_images.move_to_end(key)
                    if len(self.verified_images) > MAX_VERIFIED_IMAGES:
                        self.verified_images.popitem(last=False)
                return first
            if before[:-1] != after[:-1]:
                break
            # A hard link can change only ctime. Retry once, but never accept
            # the digest unless file state held still throughout the check.
            before = after
        raise OSError('native image changed during verification')

    @staticmethod
    def _read_first(lease):
        # Validate the first read before an HTTP 200 is committed.
        return MediaCache._read_block(lease.file.fileno(), min(READ_CHUNK, lease.size), 0)

    @staticmethod
    def _read_block(fd, size, offset):
        data = os.pread(fd, size, offset)
        if len(data) != size:
            raise OSError('truncated media cache result')
        return data

    def _get(self, key, scope, profile, source_mime, kind):
        try:
            row = self.db.execute('''SELECT scope, profile, source_mime, mime, size, expires, policy, charge,
                                            created, kind, changed
                                         FROM entries WHERE key=?''', (key,)).fetchone()
            if (not row or not hmac.compare_digest(row[0], scope)
                    or row[1:3] != (profile, source_mime) or row[9] != kind):
                return None
            created = row[8]
            with self.lease_lock:
                pending = self.touches.get((key, created))
                expires = pending[2] if pending else row[5]
                if expires <= time.time_ns():
                    return None
                invalid = self.invalid.get(key) == created
                if not invalid and self.lease_count >= MAX_LEASES:
                    self.counters['disk_cache_skipped'] += 1
                    return None
            if invalid or row[6] != policy_version(profile, kind):
                self._remove([(key, row[7])], 'disk_cache_invalidated')
                return None
            path = self.path(key)
            try:
                file = self._open_result(path, row[4])
            except OSError:
                self.invalidate(key, created)
                self._remove([(key, row[7])], 'disk_cache_invalidated')
                return None
            with self.lease_lock:
                self.leases[key] = self.leases.get(key, 0) + 1
                self.lease_count += 1
            return Lease(file, path, row[3], row[4], created, expires, bool(row[10]),
                         lambda: self._release(key))
        except (OSError, sqlite3.Error, TypeError):
            self.counters['disk_cache_errors'] += 1
        return None

    @staticmethod
    def _open_result(path, size):
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        try:
            info = os.fstat(fd)
            if not stat.S_ISREG(info.st_mode) or info.st_size != size or not size:
                raise OSError('invalid image cache result')
            return os.fdopen(fd, 'rb', buffering=0)
        except BaseException:
            os.close(fd)
            raise

    def invalidate(self, key, created):
        # Mark the precise generation unreadable even when a response pins it.
        with self.lease_lock:
            self.verified_images.pop(key, None)
            if len(self.invalid) < MAX_LEASES * 2 or key in self.invalid:
                self.invalid[key] = created

    def _release(self, key):
        with self.lease_lock:
            self.lease_count -= 1
            n = self.leases[key] - 1
            if n:
                self.leases[key] = n
            else:
                del self.leases[key]

    def _flush_touches(self):
        with self.lease_lock:
            touches = self.touches.copy()
            saving = self.saving.keys() & touches.keys()
        # Maintenance can run while save() waits for fsync. Keep renewals for
        # unpublished generations so a later flush can apply them to the new row.
        for identity in saving:
            if self.db.execute('SELECT 1 FROM entries WHERE key=? AND created=?', identity).fetchone() is None:
                del touches[identity]
        if touches:
            with self.db:
                # The first hit must have occurred before the on-disk expiry.
                # Later hits in the batch can use that first hit's renewal.
                self.db.executemany('''UPDATE entries SET used=max(used,?), expires=?
                    WHERE key=? AND created=? AND expires>?''',
                    ((used, expires, key, created, first)
                     for (key, created), (first, used, expires) in touches.items()))
            with self.lease_lock:
                for identity, snapshot in touches.items():
                    if self.touches.get(identity) is snapshot:
                        del self.touches[identity]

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
            with self.lease_lock:
                for key, _ in removed:
                    self.invalid.pop(key, None)
                    self.verified_images.pop(key, None)
            self.counters[counter] += len(removed)
            if counter == 'disk_cache_evicted':
                self.counters['disk_cache_evicted_bytes'] += freed
        return len(removed)

    def _remove_generation(self, key, created):
        # The writer may replace this key after the read releases its pin.
        rows = self.db.execute('SELECT key, charge FROM entries WHERE key=? AND created=?',
                               (key, created)).fetchall()
        self._remove(rows, 'disk_cache_invalidated')

    def _expire(self, target=None):
        # Only reap entries expired at this cutoff. Hits arriving after the
        # flush snapshot can renew live entries, but none already expired here.
        now = time.time_ns()
        self._flush_touches()
        with self.lease_lock:
            limit = BATCH + len(self.leases)
            invalid = list(self.invalid.items())
        invalid_rows = [row for k, created in invalid for row in self.db.execute(
            'SELECT key, charge FROM entries WHERE key=? AND created=?', (k, created))]
        removed = self._remove(invalid_rows, 'disk_cache_invalidated')
        if target is not None and self.used <= target:
            return removed
        return removed + self._remove_batch('expires', 'disk_cache_expired', target, limit, now=now)

    def _remove_batch(self, order, counter, target, limit, *, now=None):
        # Both sort keys have order indexes. Read at most one batch plus the
        # number of pinned keys; an I/O failure never makes a charge disappear.
        where, args = ('WHERE expires<=?', (now,)) if now is not None else ('', ())
        rows = self.db.execute(f'SELECT key, charge FROM entries {where} ORDER BY {order}, key LIMIT ?',
                               (*args, limit)).fetchall()
        candidates, remaining = [], 0 if target is None else self.used - target
        with self.lease_lock:
            for key, charge in rows:
                if key not in self.leases:
                    candidates.append((key, charge))
                    remaining -= charge
                    if len(candidates) >= BATCH or target is not None and remaining <= 0:
                        break
        return self._remove(candidates, counter)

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
        return self._remove_batch('used', 'disk_cache_evicted', target, limit)

    async def _trim(self, target):
        while self.used > target and await self.run(self._expire, target):
            pass
        while self.used > target:
            if not await self.run(self._evict, target):
                return False
        return True

    def _prepare(self, source):
        info = source.stat()
        # Account for small-file allocation and index overhead, not just payload.
        return info.st_size, max(info.st_blocks * 512, (info.st_size + BLOCK - 1) // BLOCK * BLOCK) + BLOCK

    def _check_save(self, key, scope, profile, source_mime, created, kind):
        now = time.time_ns()
        if created + self.ttl_ns <= now:
            return 'skip'
        path = self.path(key)
        row = self.db.execute('''SELECT charge, expires, size, scope, profile, source_mime, policy, created, kind
                                 FROM entries WHERE key=?''', (key,)).fetchone()
        expires = 0
        invalid = False
        if row:
            with self.lease_lock:
                pending = self.touches.get((key, row[7]))
                expires = pending[2] if pending else row[1]
                invalid = self.invalid.get(key) == row[7]
        if (row and not invalid and expires > now
                and row[3:7] == (scope, profile, source_mime, policy_version(profile, kind)) and row[8] == kind):
            try:
                with self._open_result(path, row[2]):
                    return 'duplicate'
            except OSError:
                pass
        if row and not self._remove([(key, row[0])], 'disk_cache_expired' if expires <= now
                                    else 'disk_cache_invalidated'):
            return 'skip'
        return 'write' if self._has_space() else 'skip'

    def _has_space(self):
        disk = os.statvfs(self.root)
        return disk.f_bavail * disk.f_frsize >= self.free_floor

    @staticmethod
    def _sync_source(source):
        with source.open('rb') as f:
            os.fsync(f.fileno())

    def _put(self, source, key, scope, profile, source_mime, mime, created, size, charge, kind, changed):
        now = time.time_ns()
        if created + self.ttl_ns <= now or not self._has_space():
            return False
        if self.used + charge > self.capacity:
            return False
        path = self.path(key)
        if not path.parent.exists():
            path.parent.mkdir(mode=0o700)
            self._sync_directory(self.root)
        # Index first, then link the completed spool inode without copying it.
        # The single executor makes publication atomic to cache readers.
        with self.db:
            self.db.execute('''INSERT INTO entries
                (key, scope, profile, source_mime, mime, size, charge, expires, used, policy, created, kind, changed)
                VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)''',
                            (key, scope, profile, source_mime, mime, size, charge,
                             created + self.ttl_ns, now, policy_version(profile, kind), created, kind, changed))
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

    async def save(self, source, key, scope, profile, source_mime, mime, created, *, kind='image', changed=True):
        identity = (key, created)
        with self.lease_lock:
            self.saving[identity] += 1
        try:
            async with self.writer:
                action = await self.run(self._check_save, key, scope, profile, source_mime, created, kind)
                if action != 'write':
                    if action == 'skip':
                        self.counters['disk_cache_skipped'] += 1
                    return
                size, charge = await self.run(self._prepare, source)
                low = self.capacity - (self.capacity + 9) // 10
                if charge <= low:
                    # A large video fsync must not occupy the SQLite/lookup lane.
                    # The writer lock still limits source sync to one at a time.
                    await asyncio.to_thread(self._sync_source, source)
                    if self.used + charge > self.capacity:
                        # Remove enough that the new result still leaves 10% headroom.
                        if not await self._trim(low - charge):
                            self.counters['disk_cache_skipped'] += 1
                            return
                    if await self.run(self._put, source, key, scope, profile, source_mime, mime,
                                      created, size, charge, kind, changed):
                        return
                self.counters['disk_cache_skipped'] += 1
        except (OSError, sqlite3.Error):
            self.counters['disk_cache_errors'] += 1
        finally:
            with self.lease_lock:
                self.saving[identity] -= 1
                if not self.saving[identity]:
                    del self.saving[identity]
