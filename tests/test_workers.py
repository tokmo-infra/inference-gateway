"""Real spawned workers: shared history, affinity, and supervisor lifecycle."""
import asyncio
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import time

import pytest
from aiohttp import ClientSession, TCPConnector, web
from aiohttp.test_utils import TestServer

from test_transport import configure, DS, KIMI, MODELS


def test_workers_share_history_and_affinity_then_fail_as_a_group(tmp_path, monkeypatch):
    async def run():
        calls = []

        async def upstream(request):
            body = await request.json()
            calls.append((body, dict(request.headers)))
            return web.json_response({'id': 'resp_backend', 'object': 'response', 'created_at': 1,
                'status': 'completed', 'output': [{'type': 'message', 'role': 'assistant',
                    'content': [{'type': 'output_text', 'text': 'OK', 'annotations': []}]}],
                'usage': {'input_tokens': 10, 'output_tokens': 1, 'total_tokens': 11,
                          'input_tokens_details': {'cached_tokens': 3}}})

        app = web.Application()
        app.router.add_post('/v1/responses', upstream)
        clients = []
        async with TestServer(app) as backend:
            rules, key = configure(tmp_path, monkeypatch, str(backend.make_url('/')).rstrip('/'))
            with socket.socket() as sock:
                sock.bind(('127.0.0.1', 0))
                port = sock.getsockname()[1]
            env = {k: v for k, v in os.environ.items() if not k.startswith('SHIM_')}
            env.update(SHIM_HOST='127.0.0.1', SHIM_PORT=str(port), SHIM_WORKERS='2',
                SHIM_RULES_PATH=str(rules), SHIM_BINDING_TENANT='test-tenant', SHIM_BINDING_KEY_FILE=str(key),
                SHIM_HISTORY_ENABLE='1', SHIM_HISTORY_NODE='test', SHIM_HISTORY_DIR=str(tmp_path / 'history'),
                SHIM_HISTORY_CLUSTER_KEY_FILE=str(key), SHIM_HISTORY_IDENTITY='tenant-bearer',
                SHIM_HISTORY_LEGACY_MODELS='', SHIM_SHUTDOWN_SECONDS='1')
            with (tmp_path / 'workers.log').open('w') as log:
                proc = subprocess.Popen([sys.executable, '-m', 'shim.server'], env=env, stdout=log, stderr=log)
                try:
                    selected = {}
                    deadline = time.monotonic() + 15
                    while len(selected) < 2 and time.monotonic() < deadline:
                        assert proc.poll() is None, (tmp_path / 'workers.log').read_text()
                        client = ClientSession(connector=TCPConnector(limit=1))
                        clients.append(client)
                        try:
                            async with client.get(f'http://127.0.0.1:{port}/shim_health') as r:
                                pid = (await r.json())['worker_pid']
                            if pid not in selected:
                                selected[pid] = client
                            else:
                                await client.close()
                        except OSError:
                            await client.close()
                        await asyncio.sleep(.03)
                    assert len(selected) == 2, (tmp_path / 'workers.log').read_text()
                    first, second = selected.values()
                    for model in MODELS:
                        headers = {'Authorization': 'Bearer test-tenant-long-enough', 'X-Session-ID': 'same-session'}
                        async with first.post(f'http://127.0.0.1:{port}/v1/responses', json={
                                'model': model, 'input': 'remember CEDAR', 'store': True}, headers=headers) as r:
                            initial = await r.json()
                            assert r.status == 200, initial
                        rid = initial['id']
                        assert rid.startswith('resp_shim_test_')
                        async with second.post(f'http://127.0.0.1:{port}/v1/responses', json={
                                'model': model, 'input': 'continue', 'previous_response_id': rid,
                                'store': True}, headers=headers) as r:
                            child = await r.json()
                            assert r.status == 200, child
                            assert child['previous_response_id'] == rid
                        assert calls[-1][0]['input'][0]['content'] == 'remember CEDAR'
                        if model == DS:
                            a, b = [entry[1]['X-Dynamo-Session-ID'] for entry in calls[-2:]]
                            assert a == b and a != 'same-session'
                    # Losing a worker must not silently leave a half-capacity service.
                    os.kill(next(iter(selected)), signal.SIGTERM)
                    code = await asyncio.to_thread(proc.wait, timeout=10)
                    assert code != 0
                    for pid in selected:
                        with pytest.raises(ProcessLookupError):
                            os.kill(pid, 0)
                finally:
                    for client in clients:
                        await client.close()
                    if proc.poll() is None:
                        proc.send_signal(signal.SIGTERM)
                        await asyncio.to_thread(proc.wait, timeout=10)
    asyncio.run(run())


def test_multiworker_rejects_process_local_history(monkeypatch):
    from shim.server import validate_history
    monkeypatch.setenv('SHIM_WORKERS', '2')
    with pytest.raises(ValueError, match='shared Responses history'):
        validate_history({'backend_bindings': {'any-model': {'history_store': 'local'}}})


@pytest.mark.skipif(not sys.platform.startswith('linux'), reason='Linux SO_REUSEPORT connection distribution')
def test_linux_listeners_distribute_connections():
    """A busy shared accept queue must not erase the benefit of more workers."""
    from shim.server import _listen
    import selectors

    listeners = []
    clients = []
    try:
        listeners.append(_listen('127.0.0.1', 0, reuse_port=True))
        port = listeners[0].getsockname()[1]
        listeners.extend(_listen('127.0.0.1', port, reuse_port=True) for _ in range(7))
        clients = [socket.create_connection(('127.0.0.1', port), timeout=2) for _ in range(256)]
        counts = {listener.fileno(): 0 for listener in listeners}
        with selectors.DefaultSelector() as selector:
            for listener in listeners:
                selector.register(listener, selectors.EVENT_READ)
            deadline = time.monotonic() + 5
            while sum(counts.values()) < len(clients) and time.monotonic() < deadline:
                for key, _ in selector.select(timeout=.1):
                    try:
                        while True:
                            accepted, _ = key.fileobj.accept()
                            accepted.close()
                            counts[key.fd] += 1
                    except BlockingIOError:
                        pass
        assert sum(counts.values()) == 256
        assert all(value > 0 for value in counts.values()), counts
    finally:
        for sock in clients + listeners:
            sock.close()
