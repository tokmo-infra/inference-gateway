"""Durable history through the new HTTP binding, with no GPU dependency."""
import asyncio
from copy import deepcopy
import json
import socket

from aiohttp import web
from aiohttp.test_utils import TestClient, TestServer
import pytest

from shim import shim
from shim.response_history import HistoryCluster, HistoryError, LocalHistory
from test_dynamo_http import configure, DS, events
from test_response_history import CLUSTER_KEY, IDENTITY_KEY, listen_socket


@pytest.fixture
def binding_backend():
    calls = []
    output = [{"type": "function_call", "id": "fc_lookup", "call_id": "call_lookup",
               "name": "lookup", "arguments": "{}", "status": "completed"}]

    async def handle(request):
        body = await request.json()
        calls.append(body)
        assert body["store"] is False and "previous_response_id" not in body
        assert not any(k.lower().replace("_", "-").startswith("x-shim-history-") for k in request.headers)
        value = {"id": "resp_backend", "object": "response", "status": "completed",
                 "output": output, "created_at": 1.5,
                 "usage": {"input_tokens": 10, "output_tokens": 2, "total_tokens": 12,
                           "input_tokens_details": {"cached_tokens": 3}}}
        if body.get("stream"):
            response = web.StreamResponse(headers={"Content-Type": "text/event-stream"})
            await response.prepare(request)
            frames = [
                {"type": "response.created", "response": {"id": "resp_backend", "status": "in_progress"}},
                {"type": "response.output_text.delta", "response_id": "resp_backend", "delta": "OK"},
                {"type": "response.completed", "response": value}]
            for frame in frames:
                wire = ("event: " + frame["type"] + "\r\ndata: " + json.dumps(frame) + "\r\n\r\n").encode()
                for start in range(0, len(wire), 13):
                    await response.write(wire[start:start + 13])
            return response
        return web.json_response(value)

    app = web.Application()
    app.router.add_post("/v1/responses", handle)
    return app, calls, output


@pytest.mark.parametrize("stream", (False, True))
def test_binding_history_cross_node_restart_and_isolation(tmp_path, monkeypatch, binding_backend, stream):
    async def run():
        app, calls, output = binding_backend
        async with TestServer(app) as backend:
            configure(tmp_path, monkeypatch, {"url": str(backend.make_url('/')).rstrip('/')}, history_store="shared")
            sock_a, sock_b = [listen_socket('127.0.0.1', 0, socket.AF_INET) for _ in range(2)]
            port_a, port_b = [s.getsockname()[1] for s in (sock_a, sock_b)]
            a = HistoryCluster(LocalHistory(tmp_path / 'a'), 'a', CLUSTER_KEY, 'b', f'http://127.0.0.1:{port_b}', IDENTITY_KEY)
            b = HistoryCluster(LocalHistory(tmp_path / 'b'), 'b', CLUSTER_KEY, 'a', f'http://127.0.0.1:{port_a}', IDENTITY_KEY)
            # Force the first session onto a: continuation via b must use the
            # authenticated peer API, rather than accidentally reading locally.
            from shim.response_history import make_id
            a.new_id = lambda previous: make_id('a', '1' * 32)
            async with TestClient(TestServer(shim.create_app(history=a), port=port_a, socket_factory=lambda *_: sock_a)) as ca:
                async with TestClient(TestServer(shim.create_app(history=b), port=port_b, socket_factory=lambda *_: sock_b)) as cb:
                    body = {"model": DS, "input": "remember CEDAR", "instructions": "one turn only", "stream": stream}
                    reply = await ca.post('/v1/responses', json=body, headers={
                        "X-Shim-History-Tenant": "untrusted", "X-Shim-History-Proof": "fake"})
                    raw = await reply.text()
                    assert reply.status == 200, raw
                    frames = events(raw) if stream else []
                    value = frames[-1]['response'] if stream else json.loads(raw)
                    rid = value['id']
                    assert rid.startswith('resp_shim_a_') and value['store'] is True
                    if stream:
                        assert frames[0]['response']['id'] == frames[1]['response_id'] == rid
                    assert value['usage']['input_tokens_details']['cached_tokens'] == 3
                    assert len(a.local.db.execute('SELECT id FROM turns').fetchall()) == 1
                    assert not b.local.db.execute('SELECT id FROM turns').fetchall()
                    # Reopen the owner DB before the other gateway continues.
                    async with a.lock:
                        await asyncio.to_thread(a.local.db.close)
                        await asyncio.to_thread(a.local.open)
                    continuation = {"model": DS, "input": [{"type": "function_call_output",
                        "call_id": "call_lookup", "output": "42"}], "previous_response_id": rid, "store": False}
                    reply = await cb.post('/v1/responses', json=continuation)
                    child = await reply.json()
                    assert reply.status == 200, child
                    assert child['previous_response_id'] == rid and child['store'] is False
                    assert calls[-1]['input'] == [{"role": "user", "content": "remember CEDAR"}, *output, *continuation['input']]
                    assert 'instructions' not in calls[-1]
                    saved = await cb.post('/v1/responses', json={**continuation, 'store': True})
                    assert saved.status == 200, await saved.text()
                    saved_value = await saved.json()
                    assert saved_value['id'].startswith('resp_shim_a_')
                    assert len(a.local.db.execute('SELECT id FROM turns').fetchall()) == 2
                    assert not b.local.db.execute('SELECT id FROM turns').fetchall()
                    before = len(calls)
                    missing = await cb.post('/v1/responses', json={**continuation, 'previous_response_id': child['id']})
                    assert missing.status == 404, await missing.text()
                    await missing.read()
                    gateway = cb.server.app[shim.CONTRACT]
                    gateway.tenant = 'other-isolated-tenant'
                    denied = await cb.post('/v1/responses', json=continuation, headers={'X-Tenant-ID':'isolated-test-tenant'})
                    assert denied.status == 404, await denied.text()
                    await denied.read()
                    gateway.tenant = 'isolated-test-tenant'
                    rules = deepcopy(shim.rules())
                    rules['backend_bindings'][DS]['version'] = 'different-policy'
                    monkeypatch.setattr(shim, 'rules', lambda: rules)
                    denied = await cb.post('/v1/responses', json=continuation)
                    assert denied.status == 404, await denied.text()
                    await denied.read()
                    rules['backend_bindings'][DS]['responses_history'] = 'backend'
                    rules['backend_bindings'][DS].update(target='router-contract', router_media_disabled=True, measured_usage=False)
                    denied = await cb.post('/v1/responses', json=continuation)
                    assert denied.status == 404, await denied.text()
                    await denied.read()
                    assert len(calls) == before
    asyncio.run(run())


@pytest.mark.parametrize("stream", (False, True))
def test_binding_persistence_failure_never_reports_success(tmp_path, monkeypatch, binding_backend, stream):
    async def run():
        app, calls, _ = binding_backend
        async with TestServer(app) as backend:
            configure(tmp_path, monkeypatch, {"url": str(backend.make_url('/')).rstrip('/')}, history_store="shared")
            local = LocalHistory(tmp_path / 'history')
            def full(*args):
                raise HistoryError(507, 'history_full', 'The conversation storage shard is full.')
            monkeypatch.setattr(local, 'write', full)
            history = HistoryCluster(local, 'a', CLUSTER_KEY, identity_key=IDENTITY_KEY)
            async with TestClient(TestServer(shim.create_app(history=history))) as client:
                reply = await client.post('/v1/responses', json={'model': DS, 'input':'hi', 'stream':stream})
                raw = await reply.text()
                if stream:
                    assert reply.status == 200 and 'response.output_text.delta' in raw
                    assert 'response.completed' not in raw and '[DONE]' not in raw
                    assert events(raw)[-1]['code'] == 'history_full'
                else:
                    assert reply.status == 507 and json.loads(raw)['error']['code'] == 'history_full'
                assert len(calls) == 1 and not local.db.execute('SELECT id FROM turns').fetchall()
                # Explicit stateless calls still work without committing storage.
                reply = await client.post('/v1/responses', json={'model': DS, 'input':'hi', 'store':False})
                assert reply.status == 200 and (await reply.json())['store'] is False
    asyncio.run(run())


def test_binding_deadline_includes_history_lookup(tmp_path, monkeypatch, binding_backend):
    async def run():
        app, calls, _ = binding_backend
        async with TestServer(app) as backend:
            configure(tmp_path, monkeypatch, {"url": str(backend.make_url('/')).rstrip('/')},
                      history_store="shared", timeout_seconds=0.02)
            history = HistoryCluster(LocalHistory(tmp_path / 'history'), 'a', CLUSTER_KEY)
            async def slow_allocate(*args):
                await asyncio.sleep(5)
                raise AssertionError('history lookup must be cancelled by the deadline')
            monkeypatch.setattr(history, 'allocate', slow_allocate)
            async with TestClient(TestServer(shim.create_app(history=history))) as client:
                reply = await client.post('/v1/responses', json={'model': DS, 'input': 'hi'})
                assert reply.status == 504, await reply.text()
                assert (await reply.json())['error']['code'] == 'upstream_timeout'
                assert not calls
    asyncio.run(run())
