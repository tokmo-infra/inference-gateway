"""Best-effort, host-local cache for image and video Worker results."""
import asyncio
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
import errno
import fcntl
import hashlib
import hmac
import json
import os
from pathlib import Path
import re
import sqlite3
import stat
import threading
import time

from .media_formats import KIMI_INPUT, policy_version


DEFAULT_MAX_BYTES = 128 * 2**30
DEFAULT_TTL = 24 * 60 * 60
FREE_FLOOR = 16 * 2**30
BATCH = 64
BLOCK = 4096
LOOKUP_TIMEOUT = 0.050
READ_CHUNK = 256 * 1024
MAX_LEASES = 64
MAX_RECEIPT_LEASES = 8
RECEIPT_VERSION = 1
MAX_RECEIPT_BYTES = 1024
RECEIPT_KIND = 'image-receipt'


def receipt_key(wire_key):
    # Old workers address only hex wire keys. Keep receipts in the same LRU
    # with an unreachable key, directory and kind, without changing SQLite.
    return 'r' + wire_key


def _receipt_bytes(key, scope, profile, mime, created, digest, size):
    payload = json.dumps(dict(version=RECEIPT_VERSION, kind='image', key=key, scope=scope,
                              profile=profile, mime=mime, policy=policy_version(profile, 'image'),
                              created=created, digest=digest, size=size),
                         sort_keys=True, separators=(',', ':')).encode()
    return hashlib.sha256(payload).digest() + payload


def _read_receipt(data, key, scope, profile, mime, created, source):
    # The directory is private; the checksum detects damage, including within
    # a same-size record. The contents must also bind to this index generation.
    checksum, payload = data[:32], data[32:]
    if not hmac.compare_digest(checksum, hashlib.sha256(payload).digest()):
        raise OSError('invalid image validation receipt checksum')
    try:
        fields = json.loads(payload)
        digest, size = fields['digest'], fields['size']
        if (not isinstance(digest, str) or not re.fullmatch(r'[a-f0-9]{64}', digest)
                or type(size) is not int or not 0 < size <= KIMI_INPUT
                or data != _receipt_bytes(key, scope, profile, mime, created, digest, size)
                or (source is not None and (digest, size) != source)):
            raise ValueError('validation receipt does not match its source')
    except (ValueError, KeyError, TypeError, RecursionError) as exc:
        raise OSError('invalid image validation receipt') from exc
    return size


class Lease:
    def __init__(self, file, path, mime, size, created, expires, changed, release, *, receipt=False):
        self.file, self.path, self.mime, self.size, self.release = file, path, mime, size, release
        self.created, self.expires, self.first = created, expires, None
        self.changed = changed
        self.receipt = receipt
        self.source_size = None  # Filled only by a successfully checked receipt read.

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
        self.readers = {kind: ThreadPoolExecutor(max_workers=workers, thread_name_prefix=f'media-cache-{kind}')
                        for kind, workers in (('image', 4), ('video', 4), (RECEIPT_KIND, 2))}
        self.lookups = set()
        self.closing = False
        self.writer = asyncio.Lock()
        self.db = self.lock = None
        self.used = self.entries = 0
        self.touches = {}
        self.saving = Counter()
        self.leases = {}
        self.lease_count = 0
        self.receipt_lease_count = 0
        self.invalid = {}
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

    async def get(self, key, scope, profile, source_mime, *, kind='image', allow_receipt=False, source=None):
        if self.closing or self.pending >= BATCH:
            self.counters['disk_cache_skipped'] += 1
            return None
        task = asyncio.create_task(self._lookup(key, scope, profile, source_mime, kind, allow_receipt, source))
        self.lookups.add(task)
        task.add_done_callback(self.lookups.discard)
        try:
            lease = await asyncio.wait_for(asyncio.shield(task), LOOKUP_TIMEOUT)
            if lease:
                deadline = self.touch(lease.path.name, lease.created, lease.expires)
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

    async def _lookup(self, key, scope, profile, source_mime, kind, allow_receipt, source):
        lease = await self.run(self._get, key, scope, profile, source_mime, kind, allow_receipt)
        if lease is None:
            return None
        try:
            # A timed-out read still owns the pin. The separate receipt lane
            # keeps converted images and videos available while that read finishes.
            pool = self.readers[RECEIPT_KIND if lease.receipt else kind]
            read = asyncio.get_running_loop().run_in_executor(pool, self._read_first, lease)
            try:
                data = await asyncio.shield(read)
            except asyncio.CancelledError:
                await asyncio.gather(read, return_exceptions=True)
                raise
            if lease.receipt:
                lease.source_size = _read_receipt(data, key, scope, profile, source_mime, lease.created, source)
            lease.first = data
            return lease
        except OSError:
            self.invalidate(lease.path.name, lease.created)
        except TypeError:
            self.counters['disk_cache_errors'] += 1
            return None
        finally:
            if lease.first is None:
                lease.close()
        try:
            await self.run(self._remove_generation, lease.path.name, lease.created)
        except (OSError, sqlite3.Error):
            self.counters['disk_cache_errors'] += 1
        return None

    @staticmethod
    def _read_first(lease):
        # Validate the first read before an HTTP 200 is committed.
        size = min(READ_CHUNK, lease.size)
        first = os.pread(lease.file.fileno(), size, 0)
        if len(first) != size or (lease.receipt and os.fstat(lease.file.fileno()).st_size != lease.size):
            raise OSError('truncated media cache result')
        return first

    def _get(self, key, scope, profile, source_mime, kind, allow_receipt):
        try:
            internal_key = receipt_key(key) if kind == 'image' and allow_receipt else key
            row = self.db.execute('''SELECT scope, profile, source_mime, mime, size, expires, policy, charge,
                                            created, kind, changed, key
                                         FROM entries WHERE key IN (?,?) ORDER BY key LIMIT 1''',
                                  (key, internal_key)).fetchone()
            if not row:
                return None
            storage_key = row[11]
            receipt = storage_key != key
            if (not hmac.compare_digest(row[0], scope)
                    or row[1:3] != (profile, source_mime) or row[9] != (RECEIPT_KIND if receipt else kind)):
                return None
            created = row[8]
            with self.lease_lock:
                pending = self.touches.get((storage_key, created))
                expires = pending[2] if pending else row[5]
                if expires <= time.time_ns():
                    return None
                invalid = self.invalid.get(storage_key) == created
                if not invalid and (self.lease_count >= MAX_LEASES
                                    or receipt and self.receipt_lease_count >= MAX_RECEIPT_LEASES):
                    self.counters['disk_cache_skipped'] += 1
                    return None
            if (invalid or row[6] != policy_version(profile, kind)
                    or (receipt and (row[10] or row[3] != source_mime or not 32 < row[4] <= MAX_RECEIPT_BYTES))
                    or (kind == 'image' and not receipt and not row[10])):
                self._remove([(storage_key, row[7])], 'disk_cache_invalidated')
                return None
            path = self.path(storage_key)
            try:
                file = self._open_result(path, row[4])
            except OSError:
                self.invalidate(storage_key, created)
                self._remove([(storage_key, row[7])], 'disk_cache_invalidated')
                return None
            with self.lease_lock:
                self.leases[storage_key] = self.leases.get(storage_key, 0) + 1
                self.lease_count += 1
                self.receipt_lease_count += receipt
            return Lease(file, path, row[3], row[4], created, expires, bool(row[10]),
                         lambda: self._release(storage_key, receipt), receipt=receipt)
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
            if len(self.invalid) < MAX_LEASES * 2 or key in self.invalid:
                self.invalid[key] = created

    def _release(self, key, receipt):
        with self.lease_lock:
            self.lease_count -= 1
            self.receipt_lease_count -= receipt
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
        # number of pinned keys. Keep charges for entries whose removal failed.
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

    def _check_save(self, key, scope, profile, source_mime, created, kind, receipt):
        now = time.time_ns()
        if created + self.ttl_ns <= now:
            return 'skip'
        path = self.path(key)
        row = self.db.execute('''SELECT charge, expires, size, scope, profile, source_mime, policy, created, kind, changed
                                 FROM entries WHERE key=?''', (key,)).fetchone()
        expires = 0
        invalid = False
        if row:
            with self.lease_lock:
                pending = self.touches.get((key, row[7]))
                expires = pending[2] if pending else row[1]
                invalid = self.invalid.get(key) == row[7]
        # A codec-produced receipt is already small and trusted. Replace any
        # older receipt without a potentially stalled file read on the index lane.
        if (receipt is None and row and not invalid and expires > now
                and (kind != 'image' or row[9]) and row[8] == kind
                and row[3:7] == (scope, profile, source_mime, policy_version(profile, kind))):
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

    def _put(self, source, key, scope, profile, source_mime, mime, created, size, charge, kind, changed, receipt):
        now = time.time_ns()
        if created + self.ttl_ns <= now or not self._has_space():
            return False
        if self.used + charge > self.capacity:
            return False
        path = self.path(key)
        if not path.parent.exists():
            path.parent.mkdir(mode=0o700)
            self._sync_directory(self.root)
        # Index first, then link the finished result or write the small receipt.
        # The single executor makes publication atomic to cache readers.
        with self.db:
            self.db.execute('''INSERT INTO entries
                (key, scope, profile, source_mime, mime, size, charge, expires, used, policy, created, kind, changed)
                VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)''',
                            (key, scope, profile, source_mime, mime, size, charge, created + self.ttl_ns,
                             now, policy_version(profile, 'image' if receipt is not None else kind),
                             created, kind, changed))
        self.used += charge
        self.entries += 1
        try:
            if receipt is not None:
                with path.open('xb') as f:
                    f.write(receipt)
                    f.flush()
                    os.fsync(f.fileno())
            else:
                os.link(source, path)
            self._sync_directory(path.parent)
        except OSError:
            self._remove([(key, charge)], 'disk_cache_expired')
            raise
        self.counters['disk_cache_writes'] += 1
        return True

    async def save(self, source, key, scope, profile, source_mime, mime, created, *, kind='image', changed=True):
        if kind == 'image' and not changed:
            return  # Unchanged images use validation receipts instead of cached originals.
        await self._save(source, key, scope, profile, source_mime, mime, created, kind, changed, None)

    async def save_receipt(self, key, scope, profile, mime, created, digest, size):
        receipt = _receipt_bytes(key, scope, profile, mime, created, digest, size)
        if 0 < size <= KIMI_INPUT and len(receipt) <= MAX_RECEIPT_BYTES:
            await self._save(None, receipt_key(key), scope, profile, mime, mime, created, RECEIPT_KIND, False, receipt)

    async def _save(self, source, key, scope, profile, source_mime, mime, created, kind, changed, receipt):
        identity = (key, created)
        with self.lease_lock:
            self.saving[identity] += 1
        try:
            async with self.writer:
                action = await self.run(self._check_save, key, scope, profile, source_mime, created, kind, receipt)
                if action != 'write':
                    if action == 'skip':
                        self.counters['disk_cache_skipped'] += 1
                    return
                size, charge = (await self.run(self._prepare, source) if receipt is None
                                else (len(receipt), 2 * BLOCK))
                low = self.capacity - (self.capacity + 9) // 10
                if charge <= low:
                    # Run video fsync separately to keep SQLite lookups responsive.
                    # The writer lock still limits source sync to one at a time.
                    if receipt is None:
                        await asyncio.to_thread(self._sync_source, source)
                    if self.used + charge > self.capacity:
                        # Remove enough that the new result still leaves 10% headroom.
                        if not await self._trim(low - charge):
                            self.counters['disk_cache_skipped'] += 1
                            return
                    if await self.run(self._put, source, key, scope, profile, source_mime, mime,
                                      created, size, charge, kind, changed, receipt):
                        return
                self.counters['disk_cache_skipped'] += 1
        except (OSError, sqlite3.Error):
            self.counters['disk_cache_errors'] += 1
        finally:
            with self.lease_lock:
                self.saving[identity] -= 1
                if not self.saving[identity]:
                    del self.saving[identity]
