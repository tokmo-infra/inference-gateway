"""Python-compatible WG history over real loopback TCP, with a synthetic origin."""

import http.client
import json
import os
from pathlib import Path

import pytest

from test_plain_source_compat import lab, write


PATH = '/v1/responses'
DS = 'deepseek-v4.1-flash-1017'
DS1214 = 'deepseek-v4.1-flash-1214'
WG_MODELS = (DS, DS1214, 'kimi-k3.1-pro')
GLM_MODELS = ('glm-5.3', 'glm-5.3-flash')
A, B, UNCONFIGURED = ('127.0.0.1', '127.0.0.2', '127.0.0.3')


@pytest.mark.skipif(not os.getenv('RUST_SHIM_BINARY'), reason='requires built gateway')
def test_wg_python_history(lab, tmp_path):
    gateway, port, _, _, seen, _ = lab
    origin = json.loads((tmp_path / 'rules').read_text())['model_routes']['native']
    rules = json.loads((Path(__file__).resolve().parents[1] /
                        'configs/backend-bindings.loopback.json').read_text())
    bindings = rules['backend_bindings']
    bindings[DS1214] = dict(bindings[DS], namespace='ds41-loopback-1214', version='20261214-t01')
    for model in WG_MODELS:
        bindings[model].update(responses_history='shim', history_store='shared', history_require_identity=True)
    for model in GLM_MODELS:
        bindings[model] = dict(target='legacy', namespace=model, profile='test', version='1',
                               endpoints=['responses'], responses_history='stateless')
    # Explicit text-only worker policy is required when the template sets global media limits.
    bindings['glm-5.3-flash'].update(media_owner='remote-images-worker', media_inputs={'responses': {}})
    rules['model_routes'] = dict.fromkeys(bindings, origin)
    write(tmp_path / 'rules', rules)

    callers = {}
    for name, peer in [('wg-a', A), ('wg-b', B), ('no-opt-in', UNCONFIGURED)]:
        row = dict(plain_source_compat=True, listeners=['plain'], src_cidrs=[peer + '/32'],
                   paths=[PATH], models=[*WG_MODELS, *GLM_MODELS])
        if peer != UNCONFIGURED:
            row['wg_python_history_compat'] = True
        callers[name] = row
    write(tmp_path / 'callers', {'callers': callers})

    def post(peer, model, *, headers=None, parent=None, status=200, text='follow', **fields):
        payload = dict(model=model, input=text, **fields)
        if parent is not None:
            payload['previous_response_id'] = parent
        before = len(seen)
        conn = http.client.HTTPConnection('127.0.0.1', port, source_address=(peer, 0), timeout=5)
        try:
            conn.connect()
            assert conn.sock.getsockname()[0] == peer
            conn.request('POST', PATH, json.dumps(payload), {'Content-Type': 'application/json', **(headers or {})})
            reply = conn.getresponse()
            raw = reply.read()
            assert reply.status == status, (peer, model, text, status, reply.status, raw)
        finally:
            conn.close()
        body = json.loads(raw)
        assert len(seen) == before + int(status == 200)
        if status == 404:
            assert body['error']['code'] == 'response_not_found'
        if status == 200:
            wire, forwarded = seen[-1]
            assert wire['store'] is False and 'previous_response_id' not in wire
            assert not {'authorization', 'x-tokmo-caller-key', 'x-api-key'}.intersection(forwarded)
        return body

    def continue_from(peer, model, root, root_text, headers):
        child = post(peer, model, headers=headers, parent=root)
        assert child['store'] is True and child['previous_response_id'] == root
        wire = json.dumps(seen[-1][0]['input'])
        assert root_text in wire and 'follow' in wire
        return child['id']

    auth = {'Authorization': 'Bearer shared-fixture'}
    old_id = 'resp_shim_shim61_' + 'a' * 32 + '_' + 'b' * 32
    with gateway(os.environ['RUST_SHIM_BINARY'], SHIM_WG_HISTORY_ENABLE='1',
                 SHIM_HISTORY_DIR=str(tmp_path / 'generation'), SHIM_HISTORY_NODE='wgnewpython'):
        for model in WG_MODELS:
            root = post(A, model, text='authorization-root', headers={
                **auth, 'X-Tokmo-Caller-Key': 'ignored-caller', 'X-Api-Key': 'ignored-api',
            })
            assert root['store'] is True and root['id'].startswith('resp_shim_wgnewpython_')
            parent = root['id']
            if model in (DS, DS1214):
                other = DS if model == DS1214 else DS1214
                post(B, other, headers=auth, parent=parent, status=404)
            child = continue_from(B, model, parent, 'authorization-root', auth)
            for headers in (
                {'Authorization': 'Bearer different-fixture', 'X-Api-Key': auth['Authorization']},
                {'Authorization': 'bearer shared-fixture'},
                {'X-Api-Key': 'shared-fixture'},
            ):
                post(B, model, headers=headers, parent=parent, status=404)

            # All slots share a raw credential namespace, including non-Bearer Authorization.
            raw_credential = 'Basic Zml4dHVyZQ=='
            fallback = post(A, model, text='fallback-root', headers={
                'X-Tokmo-Caller-Key': raw_credential, 'X-Api-Key': 'ignored-api',
            })['id']
            api_key = {'X-Api-Key': raw_credential}
            continue_from(B, model, fallback, 'fallback-root', api_key)
            continue_from(B, model, fallback, 'fallback-root', {'Authorization': raw_credential})
            post(B, model, headers={**api_key, 'X-Tokmo-Caller-Key': 'other'}, parent=fallback, status=404)

            anonymous = post(A, model, text='anonymous-root')['id']
            continue_from(A, model, anonymous, 'anonymous-root', {'X-Forwarded-For': B})
            post(B, model, headers={'X-Forwarded-For': A}, parent=anonymous, status=404)
            post(A, model, parent=parent, status=404)

            assert post(UNCONFIGURED, model, headers=auth)['store'] is False
            post(UNCONFIGURED, model, headers=auth, store=True, status=400)
            post(UNCONFIGURED, model, headers=auth, parent=parent, status=404)

            unstored = post(A, model, headers=auth, parent=child, store=False)
            assert unstored['store'] is False and unstored['previous_response_id'] == child
            post(A, model, headers=auth, parent=unstored['id'], status=404)
            post(A, model, headers=auth, parent=old_id, status=404)

        for model in GLM_MODELS:
            glm = post(A, model, headers=auth)
            assert glm['store'] is False
            post(A, model, headers=auth, store=True, status=400)
            post(A, model, headers=auth, parent=glm['id'], status=404)


        saved = post(A, DS1214, text='retiring-model', headers=auth)['id']

    # The rollout list gates new roots. Previous IDs still require the same scope.
    with gateway(os.environ['RUST_SHIM_BINARY'], SHIM_WG_HISTORY_ENABLE='1',
                 SHIM_HISTORY_DIR=str(tmp_path / 'generation'), SHIM_HISTORY_NODE='wgnewpython',
                 SHIM_HISTORY_MODELS=DS):
        post(A, DS1214, headers=auth, status=503)
        post(A, DS1214, headers={'Authorization': 'Bearer wrong'}, parent=saved, status=404)
        continue_from(B, DS1214, saved, 'retiring-model', auth)
        assert post(A, DS1214, headers=auth, parent=saved, store=False)['store'] is False
