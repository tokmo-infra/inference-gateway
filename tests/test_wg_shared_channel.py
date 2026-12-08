"""Two kernel loopback peers, one local writer, real HTTP and an offline Responses origin."""
from contextlib import closing
import hashlib
import json
from pathlib import Path
import secrets
import sqlite3

import pytest

import test_primary_standby as ps
from test_plain_source_compat import lab

DS, K = 'deepseek-v4.1-flash-1017', 'kimi-k3.1-pro'


@pytest.mark.skipif(not (ps.BINARY and ps.TEST_BINARY), reason='requires both built gateway binaries')
def test_shared_channel_across_peers_and_restart(lab, tmp_path, request):
    # Use only the synthetic HTTP origin from lab. The multi-listener harness binds
    # both loopbacks at once; it fakes inventory and origin routing, not caller IPs.
    _, _, _, _, seen, _ = lab
    origin = json.loads((tmp_path/'rules').read_text())['model_routes']['native']
    gw = ps.PrimaryStandby()
    request.addfinalizer(gw.doCleanups)
    gw.setUp()
    gw.serving_fixture()
    gw.write('addresses', gw.interfaces[0])
    a, b, other = gw.anchor, gw.wg, '192.0.2.77'
    rules = json.loads((Path(__file__).resolve().parents[1]/'configs/backend-bindings.loopback.json').read_text())
    for model in (DS, K):
        rules['model_routes'][model] = ps.BACKEND
        rules['backend_bindings'][model].update(responses_history='shim', history_store='shared',
                                                history_require_identity=True)
    gw.write('rules', rules)
    tokens = {who: secrets.token_hex(32) for who in ('shared', 'different', 'local-a', 'local-b', 'unknown')}

    def digests(who):
        return [hashlib.sha256(tokens[who].encode()).hexdigest()]

    def source(cidr):
        return dict(plain_source_compat=True, listeners=['plain'], src_cidrs=[cidr],
                    paths=['/v1/responses'], models=[DS, K])

    callers = {'a': source(a+'/32'), 'b': source(b+'/128'), 'third': source(other+'/32')}
    for row in ('a', 'b'):
        callers[row]['wg_history_channels'] = {'channel': digests('local-'+row)}
    grants = {label: dict(sources=[a, b], bearer_sha256=digests(principal))
              for label, principal in [('channel', 'shared'), ('other-channel', 'different')]}
    policy = dict(callers=callers, wg_history_shared_channels=grants)
    gw.write('callers', policy)
    directory = gw.root/'generation'
    env = dict(gw.serving_env(0), SHIM_TEST_BACKEND_PROXY=origin.removeprefix('http://'),
               SHIM_HISTORY_ENABLE='1', SHIM_WG_HISTORY_ENABLE='1', SHIM_HISTORY_NODE='wgnewfixture',
               SHIM_HISTORY_DIR=str(directory), SHIM_HISTORY_IDENTITY='bearer',
               SHIM_HISTORY_CLUSTER_KEY_FILE=str(gw.root/'binding'))

    def post(peer, principal, model, text='follow', parent=None, status=200, headers=None, **fields):
        auth = {'Authorization': 'Bearer '+tokens[principal]} if principal else {}
        payload = dict(model=model, input=text, **fields)
        if parent is not None:
            payload['previous_response_id'] = parent
        before = len(seen)
        with closing(gw.connection(gw.http, peer)) as conn:
            conn.connect()
            assert conn.sock.getsockname()[0] == peer
            conn.request('POST', '/v1/responses', json.dumps(payload),
                         {'Content-Type': 'application/json', **auth, **(headers or {})})
            reply = conn.getresponse()
            body = json.loads(reply.read())
            assert reply.status == status, (peer, principal, status, reply.status, body)
        assert len(seen) == before + int(status == 200)
        if status == 404:
            assert body['error']['code'] == 'response_not_found'
        if status == 200:
            wire, forwarded = seen[-1]
            assert wire['store'] is False and 'previous_response_id' not in wire and 'authorization' not in forwarded
        return body

    def saved():
        with closing(sqlite3.connect(f'file:{directory}/responses.sqlite3?mode=ro', uri=True)) as db:
            return dict(db.execute('SELECT id, parent FROM turns'))

    roots, children, expected = {}, {}, {}
    with gw.listening(env):
        for model in (DS, K):
            root = post(a, 'shared', model, 'root-'+model)
            assert root['store'] is True and root['previous_response_id'] is None
            roots[model] = root['id']
            child = post(b, 'shared', model, 'second-'+model, parent=root['id'])
            assert child['store'] is True and child['previous_response_id'] == root['id']
            assert 'root-'+model in json.dumps(seen[-1][0]['input'])
            children[model] = child['id']
            expected.update({root['id']: None, child['id']: root['id']})
        # Three partitions all called 'channel': the two row-local grants and the global grant.
        local_a = post(a, 'local-a', DS)['id']
        local_b = post(b, 'local-b', DS)['id']
        different = post(b, 'different', DS)['id']
        expected.update({local_a: None, local_b: None, different: None})
        post(b, 'local-b', DS, parent=local_a, status=404)
        post(b, 'shared', DS, parent=local_a, status=404)
        post(a, 'local-a', DS, parent=local_b, status=404)
        post(a, 'shared', DS, parent=different, status=404)
        assert saved() == expected

    # listening() killed and reaped the first process; reopen the same SQLite generation.
    with gw.listening(env):
        assert post(a, 'different', DS, parent=different, store=False)['previous_response_id'] == different
        for model in (DS, K):
            grandchild = post(a, 'shared', model, parent=children[model])
            assert grandchild['previous_response_id'] == children[model] and grandchild['store'] is True
            wire = json.dumps(seen[-1][0]['input'])
            assert 'root-'+model in wire and 'second-'+model in wire
            expected[grandchild['id']] = children[model]
            for peer, local in ((a, 'local-a'), (b, 'local-b')):
                for who in (local, 'different', 'unknown', None):
                    post(peer, who, model, parent=roots[model], status=404)
                post(peer, None, model, parent=roots[model], status=404,
                     headers={'X-Shim-History-Tenant': 'channel', 'X-Forwarded-For': a})
                assert post(peer, None, model)['store'] is False
            post(b, 'shared', K if model == DS else DS, parent=roots[model], status=404)
        assert saved() == expected

    # Keep B admitted for ordinary inference but revoke its shared-channel grant.
    # C is a reviewed candidate row only: no connection to its documentation address.
    grants['channel']['sources'] = [a, other]
    gw.write('callers', policy)
    with gw.listening(env):
        for model in (DS, K):
            post(b, 'shared', model, parent=roots[model], status=404, headers={'X-Forwarded-For': a})
            post(b, 'shared', model, store=True, status=400)
            assert post(b, None, model)['store'] is False
            assert post(a, 'shared', model, parent=roots[model], store=False)['store'] is False
        assert saved() == expected
