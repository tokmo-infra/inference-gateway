"""Real Rust gateway and isolated media Worker for HTTP contract tests."""
import asyncio
from contextlib import asynccontextmanager
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile

import aiohttp
from aiohttp import web
from aiohttp.test_utils import TestServer
import pytest


def binding(target='router-contract', namespace='one', **values):
    return dict(target=target, namespace=namespace, profile='compat-v1', version='1',
        endpoints=['chat/completions','responses','messages'], router_media_disabled=True,
        responses_history='shim' if target=='dynamo-contract' else 'stateless',
        measured_usage=target=='dynamo-contract', **values)


def encode_event(event, value):
    prefix = f"event: {event}\n" if event else ""
    data = value if isinstance(value, str) else json.dumps(value, ensure_ascii=False, separators=(",", ":"))
    return (prefix + "data: " + data + "\n\n").encode()


@asynccontextmanager
async def worker(tmp):
    sock = str(tmp / 'm.sock')
    child = await asyncio.create_subprocess_exec(os.environ.get('SHIM_MEDIA_BIN') or str(Path(os.environ['RUST_SHIM_BINARY']).with_name('shim-media')),
        '--socket', sock, '--spool', str(tmp / 'spool'), '--image-workers', '1', '--video-workers', '1',
        stderr=asyncio.subprocess.PIPE, env={**os.environ, 'PYTHONDONTWRITEBYTECODE': '1'})
    try:
        for _ in range(100):
            if os.path.exists(sock):
                break
            if child.returncode is not None:
                raise AssertionError((await child.stderr.read()).decode())
            await asyncio.sleep(.02)
        assert os.path.exists(sock)
        yield sock
    finally:
        if child.returncode is None:
            child.terminate()
        await asyncio.wait_for(child.communicate(), 5)


class RustClient:
    def __init__(self, rules=None, *, request_memory_mib=2048, tenant=None, history_dir=None, media_socket=None, connections=100):
        self.connections = connections
        self.history_dir = history_dir
        self.media_socket = media_socket
        self.rules = rules
        self.request_memory_mib = request_memory_mib
        self.tenant = tenant

    async def __aenter__(self):
        if not os.getenv('RUST_SHIM_BINARY'):
            pytest.skip('set RUST_SHIM_BINARY to the compiled gateway')
        self.temp = tempfile.TemporaryDirectory(prefix='shim-rust-http-')
        self.proc = self.log = self.session = None
        try:
            return await self._start(Path(self.temp.name))
        except BaseException:
            await self.__aexit__()
            raise

    async def _start(self, root):
        rules = self.rules if self.rules is not None else json.loads(Path(os.environ['SHIM_RULES_PATH']).read_text())
        (root / 'rules.json').write_text(json.dumps(rules))
        (root / 'cluster.key').write_bytes(b'c' * 32)
        with socket.socket() as sock:
            sock.bind(('127.0.0.1', 0))
            port = sock.getsockname()[1]
        env = {**os.environ, 'SHIM_HOST':'127.0.0.1', 'SHIM_PORT':str(port),
            'SHIM_WORKERS':'4', 'SHIM_RULES_PATH':str(root / 'rules.json'),
            'SHIM_HISTORY_ENABLE':'1', 'SHIM_HISTORY_NODE':'local', 'SHIM_HISTORY_IDENTITY':'bearer',
            'SHIM_HISTORY_DIR':str(self.history_dir or root / 'history'), 'SHIM_HISTORY_CLUSTER_KEY_FILE':str(root / 'cluster.key'),
            'SHIM_REQUEST_MEMORY_MIB':str(self.request_memory_mib), 'SHIM_STREAM_MEMORY_MIB':'256'}
        if self.media_socket:
            (root / 'scope.key').write_bytes(b's' * 32)
            env.update(SHIM_BINDING_TENANT='wire-test', SHIM_BINDING_KEY_FILE=str(root / 'scope.key'),
                       SHIM_MEDIA_ENABLE='1', SHIM_MEDIA_ENABLE_VIDEO='1', SHIM_MEDIA_SOCKET=self.media_socket)
        if self.tenant is not None:
            env['SHIM_BINDING_TENANT'] = self.tenant
        for name in ('SHIM_PEER_PORT','SHIM_HISTORY_PEER_NODE','SHIM_HISTORY_PEER_URL','SHIM_MEDIA_LINK_BPS'):
            env.pop(name, None)
        self.log = (root / 'server.log').open('w+')
        self.proc = subprocess.Popen([os.environ['RUST_SHIM_BINARY']], env=env, stdout=self.log, stderr=subprocess.STDOUT)
        self.session = aiohttp.ClientSession(connector=aiohttp.TCPConnector(limit=self.connections),
                                             cookie_jar=aiohttp.DummyCookieJar(), base_url=f'http://127.0.0.1:{port}', timeout=aiohttp.ClientTimeout(total=30))
        for _ in range(150):
            if self.proc.poll() is not None:
                self.log.seek(0)
                raise AssertionError(self.log.read())
            try:
                async with self.session.get('/shim_health') as response:
                    assert (await response.json())['runtime'] == 'rust'
                    return self
            except aiohttp.ClientError:
                await asyncio.sleep(.02)
        raise AssertionError('Rust startup deadline')

    async def __aexit__(self, *args):
        if self.session is not None:
            await self.session.close()
        if self.proc is not None and self.proc.poll() is None:
            self.proc.terminate()
            try:
                await asyncio.wait_for(asyncio.to_thread(self.proc.wait), 5)
            except asyncio.TimeoutError:
                self.proc.kill()
                await asyncio.to_thread(self.proc.wait)
        if self.log is not None:
            self.log.close()
        self.temp.cleanup()

    async def post(self, path, **kwargs):
        return await self.session.post(path, **kwargs)

    async def get(self, path, **kwargs):
        return await self.session.get(path, **kwargs)



async def capture_wire(sock, model, endpoint, body, *, dynamo=False, **options):
    """Capture one real gateway dispatch while keeping model traffic on loopback."""
    calls = []

    async def backend(request):
        calls.append({'path': request.path, 'body': await request.json(),
                      'headers': {k: v for k, v in request.headers.items()
                                  if k.lower() in ('x-tenant-id', 'x-dynamo-session-id')}})
        # The wire contract ends here. Return an explicit sentinel to the caller.
        return web.json_response({'error': {'message': 'Captured for test'}}, status=400)

    app = web.Application(client_max_size=256 << 20)
    app.router.add_post('/v1/' + endpoint, backend)
    async with TestServer(app) as upstream:
        binding = dict(target='dynamo-contract' if dynamo else 'router-contract',
                       namespace='wire-test', profile='official-first-v1' if model=='kimi-k3.1-pro' else 'compat-v1',
                       version='1', endpoints=[endpoint], router_media_disabled=True, media_owner='worker',
                       responses_history='shim' if dynamo else 'stateless', measured_usage=dynamo, **options)
        rules = {'model_routes': {model: str(upstream.make_url('/')).rstrip('/')},
                 'backend_bindings': {model: binding}}
        async with RustClient(rules, media_socket=sock) as client:
            reply = await client.post('/v1/' + endpoint, json=dict(body, model=model),
                                      headers={'X-Tenant-ID': 'untrusted'})
            text = await reply.text()
            assert reply.status == 400 and len(calls) == 1, (reply.status, text)
            return calls[0]
