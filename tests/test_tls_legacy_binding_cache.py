"""TLS prefix sharing is independent of authorization and history ownership."""
from contextlib import closing
import hashlib
import hmac
from http.client import HTTPSConnection
import json
import os

import pytest

from test_plain_source_compat import lab, request, wait, write

DS, K, G, GF = 'deepseek-v4.1-flash-1017', 'kimi-k3.1-pro', 'glm-5.3', 'glm-5.3-flash'
MODELS = [DS, K, G, GF]
CHAT, RESP = '/v1/chat/completions', '/v1/responses'
BIN = os.getenv('RUST_SHIM_BINARY')
pytestmark = pytest.mark.skipif(not BIN, reason='requires built Rust gateway')


def policy(token=None, *, shared=True):
    row = dict(listeners=['tls'], src_cidrs=['127.0.0.1/32'], paths=[CHAT, RESP, '/v1/models'], models=MODELS)
    if shared:
        row['legacy_binding_cache'] = True
    if token is None:
        row['allow_keyless_src'] = True
    else:
        row['key_sha256'] = [hashlib.sha256(token.encode()).hexdigest()]
    return row


def configure(root, url=None):
    rules = json.loads((root/'rules').read_bytes())
    bindings = rules['backend_bindings']
    template = bindings['glm-5.3-flash']
    for model in MODELS:
        binding = dict(bindings['dynamo'] if model == DS else template if model == K else bindings['native'])
        binding.update(namespace=model, responses_history='shim' if model in (DS, K) else 'stateless',
                       profile='official-first-v1' if model != DS else 'performance-default-v1')
        bindings[model] = binding
    endpoint = url or rules['model_routes']['native']
    write(root/'rules', dict(canonical_models=MODELS, model_routes=dict.fromkeys(MODELS, endpoint),
                             backend_bindings={m:bindings[m] for m in MODELS}))
    callers = {'a': policy('key-a'), 'b': policy('key-b'), 'source': policy(), 'off': policy('key-off', shared=False)}
    write(root/'callers', {'callers':callers})
    (root/'old-binding').write_bytes(b'old-binding-fixture-'*3)
    return dict(SHIM_LEGACY_CACHE_BINDING_TENANT='old-core',SHIM_LEGACY_CACHE_BINDING_KEY_FILE=str(root/'old-binding'))


def headers(actor):
    return {'X-Session-ID':'same-affinity', **({'Authorization':'Bearer key-'+actor} if actor else {})}


def test_dynamo_prefix_rules_reload_without_repartitioning_history(lab, tmp_path):
    gateway, _, tls, trust, seen, _ = lab
    env = configure(tmp_path)
    callers = {'a': policy('key-a', shared=False), 'b': policy('key-b', shared=False),
               'legacy': policy('key-legacy')}
    write(tmp_path/'callers', {'callers': callers})
    path = tmp_path/'rules'
    rules = json.loads(path.read_bytes())
    binding = rules['backend_bindings'][DS]
    flag = 'isolate_prefix_cache_per_caller'
    binding[flag] = False
    write(path, rules)
    inline = dict(model=DS, input='shared bytes', store=False)

    def opaque(key, purpose, *parts):
        data = json.dumps(['shim-binding/v1', purpose, *parts], separators=(',', ':')).encode()
        return 'v1.' + hmac.new(key, data, hashlib.sha256).hexdigest()

    active_key = (tmp_path/'key').read_bytes()
    old_key = (tmp_path/'old-binding').read_bytes()
    shared = opaque(active_key, 'cache-namespace', 'fixture', DS)
    old = opaque(old_key, 'cache-namespace', 'old-core', DS)
    tenants = {a: opaque(active_key, 'ingress-channel/v1', 'fixture', a) for a in callers}
    private = {a: opaque(active_key, 'cache-namespace', t, DS) for a, t in tenants.items()}
    logical = '["x-session-id","same-affinity"]'
    def check(actor, expected, namespace=DS):
        hdr = {**headers(actor), 'X-Tenant-ID':'spoof', 'X-Dynamo-Session-ID':'spoof'}
        status, data = request(tls, RESP, inline, hdr, trust)
        assert status == 200, data
        body, wire = seen[-1]
        assert body['store'] is False and 'cache_salt' not in body
        key, tenant = (old_key, 'old-core') if actor == 'legacy' else (active_key, tenants[actor])
        assert wire['x-tenant-id'] == expected
        assert wire['x-dynamo-session-id'] == opaque(key, 'session', tenant, namespace, logical)

    def history(root):
        follow = dict(inline, previous_response_id=root)
        before = len(seen)
        assert request(tls, RESP, follow, headers('b'), trust)[0] == 404
        assert len(seen) == before
        assert request(tls, RESP, follow, headers('a'), trust)[0] == 200
        assert 'owner-only' in json.dumps(seen[-1][0]['input'])

    def reload(marker):
        log = tmp_path/'log'
        before = log.read_text().count(marker)
        write(path, rules)  # rename a complete document over the running process's file
        wait(lambda: log.read_text().count(marker) > before)

    with gateway(BIN, extra_env=env):
        check('a', shared); check('b', shared); check('legacy', old)
        status, data = request(tls, RESP, dict(inline, input='owner-only', store=True), headers('a'), trust)
        assert status == 200, data
        root = json.loads(data)['id']
        history(root)

        # 100 Continue is emitted when the handler polls the body, after it took its rules snapshot.
        with closing(HTTPSConnection('127.0.0.1', tls, context=trust, timeout=8)) as conn:
            raw = json.dumps(inline).encode()
            conn.putrequest('POST', RESP)
            for name, value in {**headers('a'), 'Content-Type':'application/json',
                                'Expect':'100-continue', 'Content-Length':str(len(raw))}.items():
                conn.putheader(name, value)
            conn.endheaders()
            with conn.sock.makefile('rb') as interim:
                assert interim.readline().split()[1] == b'100' and interim.readline() == b'\r\n'
            binding[flag] = True
            reload('rules reloaded and validated')
            for actor in callers:
                check(actor, private[actor])
            conn.send(raw)
            reply = conn.getresponse()
            assert reply.status == 200, reply.read()
            reply.read()
            assert seen[-1][1]['x-tenant-id'] == shared
        history(root)

        binding[flag] = 'false'  # invalid type; no field of this candidate may be installed
        binding['namespace'] = 'wrong-namespace'
        reload('rules reload rejected')
        for actor in callers:
            check(actor, private[actor])
        history(root)

        # A valid namespace change takes effect too, including on the legacy session path.
        namespace = 'reloaded-namespace'
        binding.update({flag: True, 'namespace': namespace})
        reload('rules reloaded and validated')
        for actor in callers:
            check(actor, opaque(active_key, 'cache-namespace', tenants[actor], namespace), namespace)

        del binding[flag]
        binding['namespace'] = DS
        reload('rules reloaded and validated')
        check('b', shared); check('a', shared); check('legacy', old)
        history(root)


def test_tls_callers_share_prefix_and_media_conversions_but_not_history(lab, tmp_path):
    gateway, plain, tls, trust, seen, scopes = lab
    env = configure(tmp_path)
    with gateway(BIN, extra_env=env):
        for model in (K, DS):
            body = dict(model=model,input='parent-only-content',store=True)
            status, data = request(tls, RESP, body, headers('a'), trust)
            assert status == 200, data
            root = json.loads(data)['id']
            assert root.startswith('resp_shim_') and seen[-1][0]['store'] is False
            follow = dict(model=model,input='follow-content',previous_response_id=root,store=False)
            start = len(seen)
            for other in ['b', None]:
                assert request(tls, RESP, follow, headers(other), trust)[0] == 404
            assert len(seen) == start
            assert request(tls, RESP, follow, headers('a'), trust)[0] == 200
            assert 'parent-only-content' in json.dumps(seen[-1][0]['input'])
            base = len(scopes)
            image = {'type':'image_url','image_url':{'url':'data:image/png;base64,YQ=='}}
            chat = dict(model=model,messages=[{'role':'user','content':[image]}],session_params={'session_id':'untrusted'},
                        agent_hint={'session_id':'untrusted'}, kv_transfer_params={'transfer_id':'untrusted'})
            salts = []
            for actor in ['a','b',None,'a']:
                status, data = request(tls, CHAT, chat, headers(actor), trust)
                assert status == 200, data
                wire,h = seen[-1]
                assert 'untrusted' not in json.dumps([wire,h])
                salts.append(h.get('x-tenant-id',wire.get('cache_salt')))
            assert len(set(salts)) == 1 and salts[0]
            assert len(scopes) == base+4 and len(set(scopes[base:])) == 1
        start = len(seen)
        for model in MODELS:
            assert request(tls,RESP,dict(model=model,input=[{'type':'item_reference','id':'missing'}],store=False),headers('a'),trust)[0] == 404
        assert request(tls,CHAT,dict(model=DS,messages=[]),headers('unknown'),trust)[0] == 403
        assert request(tls,CHAT,dict(model='outside',messages=[]),headers('a'),trust)[0] == 404
        assert request(plain,CHAT,dict(model=DS,messages=[]),headers('a'))[0] == 403
        assert len(seen) == start


def test_preexisting_tls_owner_survives_opt_in_and_opt_out(lab, tmp_path):
    gateway, _, tls, trust, seen, scopes = lab
    env = configure(tmp_path)
    path = tmp_path/'callers'
    selected = json.loads(path.read_bytes())
    disabled = json.loads(path.read_bytes())
    for row in disabled['callers'].values(): row.pop('legacy_binding_cache', None)
    image = {'type':'image_url','image_url':{'url':'data:image/png;base64,YQ=='}}
    media = dict(model=K, messages=[{'role':'user','content':[image]}])
    write(path, disabled)
    with gateway(BIN):
        status, raw = request(tls, RESP, dict(model=K,input='created-before-opt-in',store=True),headers('a'),trust)
        assert status == 200, raw
        root = json.loads(raw)['id']
        assert request(tls, CHAT, media, headers('a'), trust)[0] == 200
        scope = scopes[-1]
    for rows, extra in [(selected, env), (disabled, {})]:
        write(path, rows)
        with gateway(BIN,extra_env=extra):
            follow = dict(model=K,input='follow',previous_response_id=root,store=False)
            start = len(seen)
            assert request(tls, RESP, follow, headers('b'), trust)[0] == 404
            assert len(seen) == start
            assert request(tls, RESP, follow, headers('a'), trust)[0] == 200
            assert 'created-before-opt-in' in json.dumps(seen[-1][0]['input'])
            assert request(tls, CHAT, media, headers('a'), trust)[0] == 200
            assert scopes[-1] == scope
