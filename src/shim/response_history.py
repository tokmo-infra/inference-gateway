"""Single-owner Responses history. All SQLite work runs outside the HTTP loop."""
import asyncio
from copy import deepcopy
import fcntl
import hashlib
import hmac
import ipaddress
import json
import os
from pathlib import Path
import re
import sqlite3
import time
from urllib.parse import urlsplit
from uuid import uuid4

from aiohttp import ClientError, ClientSession, ClientTimeout, web

CAPACITY = 96 * 1024**3
TTL_SECONDS = 24 * 60 * 60
MAX_HISTORY = 64 * 1024**2
PEER_PATH = '/_shim/internal/response-history/v1'
ID_PREFIX = 'resp_shim_'
NODE = re.compile(r'[a-z0-9]{1,16}\Z')
RESPONSE_ID = re.compile(r'resp_shim_([a-z0-9]{1,16})_([a-f0-9]{32})_([a-f0-9]{32})\Z')
HEX = re.compile(r'[a-f0-9]{64}\Z')


class HistoryError(Exception):
    def __init__(self, status, code, message, param=None):
        super().__init__(message)
        self.status, self.code, self.param = status, code, param


def unavailable():
    return HistoryError(503, 'history_unavailable', 'The response history owner is temporarily unavailable.')


def missing():
    return HistoryError(404, 'response_not_found', 'The previous response was not found or expired.', 'previous_response_id')


def too_large():
    return HistoryError(413, 'history_too_large', 'The conversation exceeds the response history size limit.', 'input')


def encode(data):
    return json.dumps(data, ensure_ascii=True, separators=(',', ':'), allow_nan=False).encode()


def initial_items(value):
    if value is None:
        return []
    if isinstance(value, str):
        return [{'role': 'user', 'content': value}]
    if isinstance(value, list):
        return value
    raise HistoryError(400, 'invalid_value', 'Expected a string or an array.', 'input')


def parse_id(value):
    if not isinstance(value, str) or len(value) > 100:
        return None
    return RESPONSE_ID.fullmatch(value)


def is_shim_id(value):
    # Reserve the entire namespace, including malformed or stale IDs. They
    # must never be sent to a backend's native history store.
    return isinstance(value, str) and value.startswith(ID_PREFIX)


def make_id(node, root):
    return f'resp_shim_{node}_{root}_{uuid4().hex}'


def secret(name):
    path = os.environ[name]
    with open(path, 'rb') as f:
        key = f.read(4097)
    if not 32 <= len(key) <= 4096:
        raise ValueError(f'{name} must point to a file of 32–4096 bytes')
    return key


class LocalHistory:
    def __init__(self, directory, capacity=CAPACITY, ttl=TTL_SECONDS, clock=time.time):
        self.directory = Path(directory)
        self.capacity, self.ttl, self.clock = capacity, ttl, clock
        self.db = None

    def dispatch(self, operation, *args):
        # Workers on one node share this shard. Serialize complete operations,
        # including read-before-write quota checks, outside every HTTP loop.
        # SQLite's transaction locks alone do not cover the whole operation.
        self.directory.mkdir(mode=0o700, parents=True, exist_ok=True)
        if self.directory.stat().st_mode & 0o077:
            raise ValueError('history directory must be private (0700)')
        fd = os.open(self.directory / 'responses.lock', os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX)
            return getattr(self, operation)(*args)
        finally:
            os.close(fd)

    def open(self):
        self.directory.mkdir(mode=0o700, parents=True, exist_ok=True)
        if self.directory.stat().st_mode & 0o077:
            raise ValueError('history directory must be private (0700)')
        fd = os.open(self.directory / 'responses.sqlite3', os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
        os.close(fd)
        self.db = sqlite3.connect(self.directory / 'responses.sqlite3', check_same_thread=False)
        self.db.execute('PRAGMA page_size=4096')
        self.db.execute('PRAGMA journal_mode=DELETE')
        self.db.execute('PRAGMA synchronous=FULL')
        self.db.execute('PRAGMA foreign_keys=ON')
        page_size, = self.db.execute('PRAGMA page_size').fetchone()
        # Reserve up to 1 GiB of the shard for transactions/filesystem overhead.
        pages = (self.capacity - min(self.capacity // 8, 1024**3)) // page_size
        if pages < 16:
            raise ValueError('history capacity is too small')
        actual, = self.db.execute(f'PRAGMA max_page_count={pages}').fetchone()
        if actual != pages:
            raise ValueError('history database already exceeds configured quota')
        self.db.executescript('''
          CREATE TABLE IF NOT EXISTS sessions (
            root TEXT PRIMARY KEY, scope TEXT NOT NULL, model TEXT NOT NULL, expires REAL NOT NULL,
            bytes INTEGER NOT NULL
          );
          CREATE INDEX IF NOT EXISTS session_expiry ON sessions(expires);
          CREATE TABLE IF NOT EXISTS turns (
            id TEXT PRIMARY KEY, root TEXT NOT NULL REFERENCES sessions(root) ON DELETE CASCADE,
            parent TEXT, input BLOB NOT NULL, output BLOB NOT NULL
          );
          CREATE INDEX IF NOT EXISTS turns_root ON turns(root);
        ''')

    def cleanup(self):
        with self.db:
            self.db.execute('DELETE FROM sessions WHERE root IN (SELECT root FROM sessions WHERE expires <= ? LIMIT 8)', (self.clock(),))

    def room(self, _value, _scope, _model):
        pages, = self.db.execute('PRAGMA page_count').fetchone()
        free, = self.db.execute('PRAGMA freelist_count').fetchone()
        limit, = self.db.execute('PRAGMA max_page_count').fetchone()
        size, = self.db.execute('PRAGMA page_size').fetchone()
        return (limit - pages + free) * size >= MAX_HISTORY + 1024**2

    def read(self, value, scope, model):
        root = parse_id(value)[2]
        session = self.db.execute('SELECT 1 FROM sessions WHERE root=? AND scope=? AND model=? AND expires>?',
                                  (root, scope, model, self.clock())).fetchone()
        if not session:
            raise missing()
        suffix, size = [], 0
        while value:
            row = self.db.execute('SELECT parent,input,output FROM turns WHERE id=? AND root=?', (value, root)).fetchone()
            if not row:
                raise missing()
            value, inp, out = row
            size += len(inp) + len(out)
            if size > MAX_HISTORY or len(suffix) >= 2048:
                raise too_large()
            suffix.append((inp, out))
        return [item for pair in reversed(suffix) for part in pair for item in json.loads(part)]

    def write(self, value, scope, model, parent, items, output):
        root = parse_id(value)[2]
        a, b = encode(items), encode(output)
        size = len(a) + len(b)
        if size > MAX_HISTORY:
            raise too_large()
        try:
            self.cleanup()
            now = self.clock()
            with self.db:
                if parent:
                    stats = self.db.execute('''SELECT bytes FROM sessions JOIN turns USING(root)
                        WHERE root=? AND scope=? AND model=? AND expires>? AND id=?''',
                        (root, scope, model, now, parent)).fetchone()
                    if not stats:
                        raise missing()
                    if stats[0] + size > MAX_HISTORY:
                        raise too_large()
                    self.db.execute('UPDATE sessions SET expires=?, bytes=bytes+? WHERE root=?', (now + self.ttl, size, root))
                else:
                    self.db.execute('INSERT INTO sessions VALUES(?,?,?,?,?)', (root, scope, model, now + self.ttl, size))
                self.db.execute('INSERT INTO turns VALUES(?,?,?,?,?)', (value, root, parent, a, b))
        except sqlite3.OperationalError as e:
            if getattr(e, 'sqlite_errorcode', None) == getattr(sqlite3, 'SQLITE_FULL', 13) or 'disk is full' in str(e):
                raise HistoryError(507, 'history_full', 'The conversation storage shard is full.') from e
            raise


class HistoryCluster:
    def __init__(self, local, node, shared_key, peer_node=None, peer_url=None, identity_key=None):
        if not NODE.fullmatch(node):
            raise ValueError('invalid history node name')
        if bool(peer_node) != bool(peer_url) or (peer_node and (not NODE.fullmatch(peer_node) or peer_node == node)):
            raise ValueError('peer requires a distinct valid node name and URL')
        if peer_url:
            url = urlsplit(peer_url)
            try:
                loopback = ipaddress.ip_address(url.hostname).is_loopback
            except ValueError:
                loopback = False
            if not url.hostname or url.username or url.password or url.query or url.fragment or url.path not in ('', '/') or not (
                url.scheme == 'https' or (url.scheme == 'http' and loopback)
            ):
                raise ValueError('peer URL must be HTTPS or an explicitly local HTTP tunnel')
        self.local, self.node, self.key, self.identity_key = local, node, shared_key, identity_key
        self.peer_node, self.peer_url = peer_node, peer_url.rstrip('/') if peer_url else None
        self.session = None
        self.lock = asyncio.Lock()
        self.peer_slots = asyncio.Semaphore(4)

    def digest(self, label, value):
        mac = hmac.new(self.key, label + b'\0', hashlib.sha256)
        mac.update(value)
        return mac.hexdigest()

    def scope(self, headers):
        if self.identity_key is not None:
            tenants = headers.getall('X-Shim-History-Tenant', [])
            proofs = headers.getall('X-Shim-History-Proof', [])
            tenant = tenants[0] if len(tenants) == 1 else ''
            proof = proofs[0] if len(proofs) == 1 else ''
            if not re.fullmatch(r'[A-Za-z0-9._:-]{1,128}', tenant) or not HEX.fullmatch(proof):
                raise HistoryError(401, 'history_identity_required', 'A verified tenant is required for response history.')
            expected = hmac.new(self.identity_key, b'shim-history-tenant/v1\0'+tenant.encode(), hashlib.sha256).hexdigest()
            if not hmac.compare_digest(expected, proof):
                raise HistoryError(401, 'history_identity_required', 'A verified tenant is required for response history.')
            return self.digest(b'tenant/v1', tenant.encode())
        # Only enable this mode if the ingress preserves a distinct, authenticated
        # bearer credential per tenant. Never use a shared relay/service token.
        authorization = headers.getall('Authorization', [])
        if len(authorization) == 1 and re.fullmatch(r'(?i:Bearer) [!-~]{16,4096}', authorization[0]):
            return self.digest(b'bearer/v1', authorization[0][7:].encode())
        raise HistoryError(401, 'history_identity_required', 'A tenant-specific credential is required for response history.')

    def new_id(self, previous):
        if previous:
            match = parse_id(previous)
            if not match or match[1] not in (self.node, self.peer_node):
                raise missing()
            owner, root = match[1], match[2]
        else:
            root = uuid4().hex
            nodes = sorted(filter(None, (self.node, self.peer_node)))
            owner = nodes[int(root, 16) % len(nodes)]
        return make_id(owner, root)

    async def allocate(self, previous, scope, model):
        value = self.new_id(previous)
        if previous is not None or self.peer_node is None:
            return value
        owner, root = parse_id(value).group(1, 2)
        alternate = make_id(self.peer_node if owner == self.node else self.node, root)
        for candidate in (value, alternate):
            try:
                if await asyncio.wait_for(self.call('room', candidate, scope, model), timeout=1.0) is True:
                    return candidate
            except (HistoryError, asyncio.TimeoutError):
                pass
        # A near-full shard may still fit this particular turn. No retry is
        # made after we have exposed an ID or attempted a write.
        return value

    async def local_call(self, op, *args):
        async with self.lock:
            # A disconnected HTTP handler must not release the lock while the
            # SQLite operation is still using the shared connection.
            task = asyncio.create_task(asyncio.to_thread(self.local.dispatch, op, *args))
            try:
                return await asyncio.shield(task)
            except asyncio.CancelledError:
                await asyncio.gather(task, return_exceptions=True)
                raise
            except (sqlite3.Error, OSError) as e:
                raise unavailable() from e

    async def call(self, op, value, scope, model, *args):
        match = parse_id(value)
        if not match:
            raise missing()
        if match[1] == self.node:
            return await self.local_call(op, value, scope, model, *args)
        if match[1] != self.peer_node or self.session is None:
            raise missing()
        payload = await asyncio.to_thread(encode, [op, value, scope, model, *args])
        if len(payload) > MAX_HISTORY + 8192:
            raise too_large()
        try:
            stamp = str(int(time.time()))
            tag = await asyncio.to_thread(self.digest, b'peer/v1:' + stamp.encode(), payload)
            headers = {'X-Shim-History-Peer': tag, 'X-Shim-History-Time': stamp, 'Content-Type': 'application/json'}
            async with self.session.post(self.peer_url + PEER_PATH, data=payload, headers=headers, allow_redirects=False) as r:
                if r.status == 404:
                    raise missing()
                if r.status == 413:
                    raise too_large()
                if r.status == 507:
                    raise HistoryError(507, 'history_full', 'The conversation storage shard is full.')
                if r.status != 200:
                    raise unavailable()
                output = bytearray()
                async for chunk in r.content.iter_chunked(65536):
                    output.extend(chunk)
                    if len(output) > MAX_HISTORY + 8192:
                        raise unavailable()
                return await asyncio.to_thread(json.loads, output)
        except (ClientError, asyncio.TimeoutError, ValueError) as e:
            raise unavailable() from e

    async def peer_request(self, request):
        if not self.peer_node:
            raise web.HTTPNotFound()
        tag = request.headers.get('X-Shim-History-Peer', '')
        stamp = request.headers.get('X-Shim-History-Time', '')
        if (not HEX.fullmatch(tag) or not re.fullmatch(r'[0-9]{1,12}', stamp)
                or abs(int(stamp) - time.time()) > 30
                or request.headers.get('Content-Encoding', 'identity') != 'identity'):
            raise web.HTTPNotFound()
        if self.peer_slots.locked():
            return web.Response(status=503)
        async with self.peer_slots:
            try:
                return await asyncio.wait_for(self._peer_request(request, tag, stamp), timeout=12)
            except asyncio.TimeoutError:
                return web.Response(status=503)

    async def _peer_request(self, request, tag, stamp):
        payload = bytearray()
        async for part in request.content.iter_chunked(65536):
            payload.extend(part)
            if len(payload) > MAX_HISTORY + 8192:
                return web.Response(status=413)
        expected = await asyncio.to_thread(self.digest, b'peer/v1:' + stamp.encode(), payload)
        if not hmac.compare_digest(tag, expected):
            raise web.HTTPNotFound()
        try:
            op, value, scope, model, *args = await asyncio.to_thread(json.loads, payload)
            m = parse_id(value)
            if (not m or m[1] != self.node or not isinstance(scope, str) or not HEX.fullmatch(scope)
                    or not isinstance(model, str) or not 0 < len(model) <= 256 or
                    not (op in ('read', 'room') and not args or op == 'write' and len(args) == 3)):
                raise ValueError
            if op == 'write':
                parent, items, output = args
                pm = parse_id(parent)
                if (parent is not None and (not pm or pm[1] != self.node or pm[2] != m[2])) or not (
                    isinstance(items, list) and isinstance(output, list)):
                    raise ValueError
            result = await self.local_call(op, value, scope, model, *args)
            encoded = await asyncio.to_thread(encode, result)
            return web.Response(body=encoded, content_type='application/json')
        except HistoryError as e:
            return web.Response(status=e.status)
        except (ValueError, TypeError):
            return web.Response(status=400)

    async def start(self, _app):
        await self.local_call('open')
        if self.peer_url:
            self.session = ClientSession(timeout=ClientTimeout(total=12, sock_connect=2), trust_env=False)
        self.sweeper = asyncio.create_task(self._sweep())

    async def _sweep(self):
        while True:
            await asyncio.sleep(30)
            try:
                await self.local_call('cleanup')
            except HistoryError:
                pass

    async def stop(self, _app):
        self.sweeper.cancel()
        await asyncio.gather(self.sweeper, return_exceptions=True)
        if self.session is not None:
            await self.session.close()
        async with self.lock:
            await asyncio.to_thread(self.local.db.close)


class HistoryTurn:
    def __init__(self, cluster, model, scope, response_id, previous, items, store):
        self.cluster, self.model, self.scope = cluster, model, scope
        self.id, self.previous, self.items, self.store = response_id, previous, items, store

    @classmethod
    async def prepare(cls, cluster, body, model, headers, *, trusted_scope=None):
        store = body.get('store', True)
        if type(store) is not bool:
            raise HistoryError(400, 'invalid_value', 'Expected a boolean.', 'store')
        previous = body.get('previous_response_id')
        if previous is not None and (not isinstance(previous, str) or not previous):
            raise HistoryError(400, 'invalid_value', 'Expected a non-empty response ID.', 'previous_response_id')
        # Explicit stateless calls need neither an identity nor storage.
        if not store and previous is None:
            return None
        for field in ('conversation', 'background', 'previous_input_messages', 'prompt'):
            value = body.get(field)
            if value is not None and not (field == 'background' and value is False) and not (
                    field == 'previous_input_messages' and value == []):
                raise HistoryError(400, 'unsupported_parameter', 'This parameter is not supported with Shim history.', field)
        body.pop('previous_input_messages', None)
        # Contract bindings already authenticate an ingress-isolated tenant and
        # partition by backend namespace/policy. Never derive this override from
        # unverified client headers; legacy callers still verify signed identity.
        scope = cluster.scope(headers) if trusted_scope is None else trusted_scope
        if not isinstance(scope, str) or not HEX.fullmatch(scope):
            raise ValueError('invalid trusted history scope')
        items = initial_items(body.get('input'))
        result = cls(cluster, model, scope, await cluster.allocate(previous, scope, model), previous, deepcopy(items), store)
        past = await cluster.call('read', previous, scope, model) if previous else []
        if len(await asyncio.to_thread(encode, past + result.items)) > MAX_HISTORY:
            raise too_large()
        body['input'] = past + items
        body.pop('previous_response_id', None)
        body['store'] = False
        # Previous instructions are not inherited; only chronological items are stored.
        return result

    def project(self, response):
        return {**response, 'id': self.id, 'previous_response_id': self.previous, 'store': self.store}

    async def persist(self, response):
        if not self.store or response.get('status') not in ('completed', 'incomplete'):
            return
        output = response.get('output')
        if not isinstance(output, list):
            raise unavailable()
        await self.cluster.call('write', self.id, self.scope, self.model, self.previous, self.items, output)


class HistoryEvents:
    """Pass deltas immediately; release a valid terminal response after commit."""
    def __init__(self, turn):
        self.turn = turn
        self.pending = bytearray()
        self.after = bytearray()
        self.completed = None
        self.failed = False

    def feed(self, chunk):
        self.pending.extend(chunk)
        if len(self.pending) > MAX_HISTORY + 8192:
            raise unavailable()
        output = bytearray()
        while True:
            sep = re.search(rb'\r?\n\r?\n', self.pending)
            if not sep:
                break
            frame = bytes(self.pending[:sep.start()])
            del self.pending[:sep.end()]
            data = b'\n'.join(line[5:].lstrip(b' ') for line in frame.splitlines() if line.startswith(b'data:'))
            if data and data != b'[DONE]':
                event = json.loads(data)
                kind = event.get('type')
                if isinstance(event.get('response'), dict):
                    event['response'] = self.turn.project(event['response'])
                if 'response_id' in event:
                    event['response_id'] = self.turn.id
                if kind in ('response.completed', 'response.incomplete'):
                    if self.completed is not None or self.failed or event.get('response', {}).get('status') != kind.removeprefix('response.'):
                        raise unavailable()
                    self.completed = event['response']
                elif kind in ('error', 'response.failed'):
                    if self.completed is not None:
                        raise unavailable()
                    self.failed = True
                frame = b'\n'.join(line for line in frame.splitlines() if not line.startswith(b'data:'))
                frame = (frame + b'\n' if frame else b'') + b'data: ' + encode(event)
            target = self.after if self.completed is not None else output
            target.extend(frame + b'\n\n')
            if len(self.after) > MAX_HISTORY + 8192:
                raise unavailable()
        return output

    async def finish(self):
        if self.pending.strip() or (self.completed is None and not self.failed):
            raise unavailable()
        if self.completed is not None:
            await self.turn.persist(self.completed)
        return self.after
