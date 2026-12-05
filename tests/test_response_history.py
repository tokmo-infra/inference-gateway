import asyncio
from collections import Counter
import hashlib
import hmac
import json
import socket

from aiohttp import web
from aiohttp.test_utils import TestClient, TestServer
import pytest

from shim import shim
from shim.response_history import (CAPACITY, HistoryCluster, HistoryError, HistoryEvents,
                                   HistoryTurn, LocalHistory, PEER_PATH, TTL_SECONDS, make_id)

MODEL = 'glm-5.3-flash'
CLUSTER_KEY = b'c' * 32
IDENTITY_KEY = b'i' * 32


def identity(tenant):
    proof = hmac.new(IDENTITY_KEY, b'shim-history-tenant/v1\0' + tenant.encode(), hashlib.sha256).hexdigest()
    return {'X-Shim-History-Tenant': tenant, 'X-Shim-History-Proof': proof}


def listen_socket(host, port, family):
    sock = socket.socket(family)
    sock.bind((host, port))
    return sock


@pytest.mark.parametrize('model', [MODEL, 'kimi-k3.1-pro', 'deepseek-v4.1-flash-1017', 'future-model'])
@pytest.mark.parametrize('terminal_status', ['completed', 'incomplete'])
def test_two_shims_share_one_copy_and_keep_tool_history(tmp_path, monkeypatch, model, terminal_status):
    # The global default is under test, regardless of a developer's local overrides.
    monkeypatch.delenv('SHIM_HISTORY_MODELS', raising=False)
    async def test():
        rules_path = tmp_path / 'rules.json'
        monkeypatch.setattr(shim, 'RULES_PATH', str(rules_path))
        monkeypatch.setattr(shim, '_rc', {'mtime': 0.0, 'rules': {}})
        upstream_requests = []
        input_one = [{'type': 'message', 'role': 'user', 'content': [{'type': 'input_text', 'text': 'first'}]}]
        tool = {'type': 'function_call', 'id': 'fc_1', 'call_id': 'call_1', 'name': 'lookup',
                'arguments': '{}', 'status': 'completed'}
        tool_result = {'type': 'function_call_output', 'call_id': 'call_1', 'output': '42'}
        answer = {'type': 'message', 'role': 'assistant', 'content': [{'type': 'output_text', 'text': 'OK', 'annotations': []}]}

        async def upstream(request):
            body = await request.json()
            upstream_requests.append(body)
            assert body['model'] == model
            assert body['store'] is False and 'previous_response_id' not in body
            assert not any(name.lower().startswith('x-shim-history-') for name in request.headers)
            output = [tool] if len(upstream_requests) == 1 else [answer]
            final = {'id': 'resp_backend', 'status': terminal_status, 'output': output, 'usage': {'input_tokens': 2}}
            if terminal_status == 'incomplete':
                final['incomplete_details'] = {'reason': 'max_output_tokens'}
            if body.get('stream'):
                response = web.StreamResponse(headers={'Content-Type': 'text/event-stream'})
                await response.prepare(request)
                events = [('response.created', {'response': {'id': 'resp_backend', 'status': 'in_progress'}}),
                          ('response.output_text.delta', {'response_id': 'resp_backend', 'delta': 'OK'}),
                          ('response.' + terminal_status, {'response': final})]
                for kind, value in events:
                    wire = ('event: %s\ndata: %s\n\n' % (kind, json.dumps({'type': kind, **value}))).encode()
                    await response.write(wire[:13]); await response.write(wire[13:])
                return response
            return web.json_response(final)

        target = web.Application()
        target.router.add_post('/v1/responses', upstream)
        sock_a = listen_socket('127.0.0.1', 0, socket.AF_INET)
        sock_b = listen_socket('127.0.0.1', 0, socket.AF_INET)
        port_a, port_b = sock_a.getsockname()[1], sock_b.getsockname()[1]
        a = HistoryCluster(LocalHistory(tmp_path / 'shard-a'), 'a', CLUSTER_KEY, 'b', f'http://127.0.0.1:{port_b}', IDENTITY_KEY)
        b = HistoryCluster(LocalHistory(tmp_path / 'shard-b'), 'b', CLUSTER_KEY, 'a', f'http://127.0.0.1:{port_a}', IDENTITY_KEY)
        async with TestServer(target) as backend:
            rules_path.write_text(json.dumps({'responses_adapt_for': [MODEL], 'default_route': str(backend.make_url('/')).rstrip('/')}))
            async with TestClient(TestServer(shim.create_app(history=a), host='127.0.0.1', port=port_a, socket_factory=lambda *_: sock_a)) as ca:
                async with TestClient(TestServer(shim.create_app(history=b), host='127.0.0.1', port=port_b, socket_factory=lambda *_: sock_b)) as cb:
                    one = await ca.post('/v1/responses', headers=identity('alice'), json={'model': model, 'input': input_one, 'instructions': 'temporary'})
                    assert one.status == 200, await one.text()
                    first = await one.json()
                    rid = first['id']
                    assert rid.startswith('resp_shim_') and first['store'] and first['usage']['input_tokens'] == 2
                    bad = await cb.post('/v1/responses', headers=identity('bob'), json={'model': model,'previous_response_id': rid, 'input': 'steal'})
                    assert bad.status == 404 and (await bad.json())['error']['param'] == 'previous_response_id'
                    wrong_model = await cb.post('/v1/responses', headers=identity('alice'), json={'model': 'different-model', 'previous_response_id': rid})
                    assert wrong_model.status == 404
                    forged = await cb.post('/v1/responses', headers={'X-Shim-History-Tenant':'alice','X-Shim-History-Proof':'0'*64}, json={'model': model,'previous_response_id': rid})
                    assert forged.status == 401
                    peer_forged = await cb.post(PEER_PATH, json=['read', rid, '0'*64, MODEL])
                    assert peer_forged.status == 404
                    two = await cb.post('/v1/responses', headers=identity('alice'), json={'model': model, 'input': [tool_result], 'previous_response_id': rid, 'stream': True})
                    assert two.status == 200
                    events = [json.loads(line[6:]) for line in (await two.text()).splitlines() if line.startswith('data: ')]
                    second = events[-1]['response']
                    assert second['previous_response_id'] == rid and events[0]['response']['id'] == second['id'] == events[1]['response_id']
                    assert upstream_requests[1]['input'] == [*input_one, tool, tool_result]
                    assert 'instructions' not in upstream_requests[1]
                    branch = await ca.post('/v1/responses', headers=identity('alice'), json={'model': model,'previous_response_id': rid,'input': 'branch', 'store': False})
                    assert branch.status == 200
                    branch_id = (await branch.json())['id']
                    lost = await cb.post('/v1/responses', headers=identity('alice'), json={'model': model,'previous_response_id': branch_id, 'input': 'try'})
                    assert lost.status == 404
                    await ca.post('/v1/responses', json={'model': model, 'input': 'stateless', 'store': False})
                    assert upstream_requests[-1]['input'] == 'stateless'
                    rows = [cluster.local.db.execute('SELECT id,parent,input FROM turns ORDER BY parent').fetchall() for cluster in (a, b)]
                    owner = 0 if rid.split('_')[2] == 'a' else 1
                    assert not rows[1-owner] and len(rows[owner]) == 2
                    assert rows[owner][1][:2] == (second['id'], rid)
                    assert json.loads(rows[owner][1][2]) == [tool_result]
                    choices = Counter(a.new_id(None).split('_')[2] for _ in range(1024))
                    assert all(384 < choices[node] < 640 for node in ('a','b'))
    asyncio.run(test())


def test_native_deepseek_id_stays_on_previous_route(tmp_path, monkeypatch):
    model = 'deepseek-v4.1-flash-1017'
    monkeypatch.delenv('SHIM_HISTORY_MODELS', raising=False)
    monkeypatch.delenv('SHIM_HISTORY_LEGACY_MODELS', raising=False)
    rules_path = tmp_path / 'rules.json'
    monkeypatch.setattr(shim, 'RULES_PATH', str(rules_path))
    monkeypatch.setattr(shim, '_rc', {'mtime': 0.0, 'rules': {}})
    received = []

    async def upstream(request):
        received.append(await request.json())
        return web.json_response({'id': 'resp_native_next', 'status': 'completed', 'output': []})

    async def run():
        target = web.Application()
        target.router.add_post('/v1/responses', upstream)
        async with TestServer(target) as backend:
            rules_path.write_text(json.dumps({'model_routes': {model: str(backend.make_url('/')).rstrip('/')},
                'model_alias': {'deepseek-4.1-flash': model}}))
            history = HistoryCluster(LocalHistory(tmp_path / 'shard'), 'a', CLUSTER_KEY, identity_key=IDENTITY_KEY)
            async with TestClient(TestServer(shim.create_app(history=history))) as client:
                data = {'model': 'deepseek-4.1-flash', 'input': 'continue', 'previous_response_id': 'resp_native_old'}
                old = await client.post('/v1/responses', json=data)
                assert old.status == 200 and (await old.json())['id'] == 'resp_native_next'
                assert received == [{**data, 'model': model}]
                assert not history.local.db.execute('SELECT id FROM turns').fetchall()
                invalid = await client.post('/v1/responses', headers=identity('alice'),
                                            json={**data, 'previous_response_id': 'resp_shim_bad'})
                assert invalid.status == 404 and len(received) == 1
                new = await client.post('/v1/responses', headers=identity('alice'),
                                        json={'model': 'deepseek-4.1-flash', 'input': 'start'})
                assert new.status == 200 and (await new.json())['id'].startswith('resp_shim_')
                assert received[-1]['store'] is False and 'previous_response_id' not in received[-1]
    asyncio.run(run())


def test_expiry_renewal_restart_and_capacity(tmp_path):
    from uuid import uuid4
    directory = tmp_path / 'history'
    now = [100.0]
    history = LocalHistory(directory, capacity=256*1024, clock=lambda: now[0])
    assert CAPACITY == 96 * 1024**3 and TTL_SECONDS == 86400
    history.open()
    root = uuid4().hex
    first, second = make_id('a', root), make_id('a', root)
    history.write(first, 'tenant', MODEL, None, [{'role': 'user', 'content': 'hi'}], [])
    now[0] += TTL_SECONDS - 1
    history.write(second, 'tenant', MODEL, first, [], [{'type': 'message'}])
    history.db.close()
    history.open()
    now[0] += 2
    assert len(history.read(second, 'tenant', MODEL)) == 2
    with pytest.raises(HistoryError) as full:
        history.write(make_id('a', uuid4().hex), 'tenant', MODEL, None, ['x'*240000], [])
    assert full.value.status == 507 and len(history.read(second, 'tenant', MODEL)) == 2
    now[0] += TTL_SECONDS
    with pytest.raises(HistoryError) as expired:
        history.read(first, 'tenant', MODEL)
    assert expired.value.status == 404
    history.cleanup()
    assert history.db.execute('SELECT count(*) FROM turns').fetchone() == (0,)
    history.write(make_id('a', uuid4().hex), 'tenant', MODEL, None, ['x'*120000], [])
    history.db.close()



@pytest.mark.parametrize('terminal_status', ['completed', 'incomplete'])
def test_success_is_held_until_persist_and_truncated_stream_is_not_saved(terminal_status):
    from uuid import uuid4

    class Writer:
        def __init__(self):
            self.writes = []

        async def call(self, *args):
            self.writes.append(args)
            raise HistoryError(507, 'history_full', 'The shard is full.')

    async def run():
        writer = Writer()
        turn = HistoryTurn(writer, MODEL, 'scope', make_id('a', uuid4().hex), None, [], True)
        event = HistoryEvents(turn)
        delta = b'data: {"type":"response.output_text.delta","delta":"first"}\n\n'
        assert b'first' in event.feed(delta)
        with pytest.raises(HistoryError, match='temporarily unavailable'):
            await event.finish()
        assert not writer.writes

        event = HistoryEvents(turn)
        final = ('data: ' + json.dumps({'type': 'response.' + terminal_status,
                 'response': {'status': terminal_status, 'output': []}}) + '\n\n').encode()
        assert event.feed(final) == b'' and not writer.writes
        with pytest.raises(HistoryError) as error:
            await event.finish()
        assert error.value.status == 507 and len(writer.writes) == 1
    asyncio.run(run())
