"""Optional pinned legacy edge differential; never load the snapshot's runtime config."""
from contextlib import ExitStack, contextmanager
import hashlib
import hmac
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import time
import json

import pytest

from test_glm_cache_wire import CHAT, RESP, MSG, ROUTES, candidate, matrix, send, rows
from test_ingress_candidate import request

HOOK = Path(__file__).resolve().parents[1] / 'deploy/legacy_edge'
PINS = {'http': '55c2468ea2731af591d62d26551fef851de71e3f9ba22be92492eecde74f2934',
        'tls': '57fcda4d8bdacc50d7f5bb5fea46364505ab5ec777f4def0639457afe9499c72'}


def port():
    with socket.socket() as s:
        s.bind(('127.0.0.1',0)); return s.getsockname()[1]


@contextmanager
def child(args, root, env, listen, trust=None):
    with (root/'fixture.log').open('wb') as log:
        proc = subprocess.Popen(args, cwd=root, env={'PATH':os.defpath,**env}, stdout=log, stderr=log)
        try:
            for _ in range(120):
                assert proc.poll() is None, (root/'fixture.log').read_text()[-600:]
                try:
                    if request(listen,'/shim_health',tls=trust)[0] == 200: break
                except OSError: pass
                time.sleep(.035)
            else: pytest.fail('loopback fixture did not become ready')
            yield listen
        finally:
            if proc.poll() is None: proc.terminate()
            try: proc.wait(4)
            except subprocess.TimeoutExpired: proc.kill(); proc.wait()


@pytest.fixture
def legacy(candidate, tmp_path, monkeypatch):
    origins, _, _, trust = candidate
    with delegated_edges(tmp_path, origins, trust, monkeypatch) as listen:
        yield listen


@contextmanager
def delegated_edges(tmp_path, models, trust, monkeypatch, *, default_port=None, standalone_port=None):
    snap, binary = os.getenv('SHIM_GLM_EDGE_SNAPSHOT'), os.getenv('OLD_RUST_SHIM_BINARY')
    if not (snap and binary): pytest.skip('requires both historical artifacts')
    monkeypatch.syspath_prepend(str(HOOK))
    from patch import patch
    helper = (HOOK/'delegation.py').read_bytes()
    assert hashlib.sha256(helper).hexdigest() == '0e1ec17ef6404ff96ca1222a5edf4afce1953fba940a7876464381b610657f46'
    owner = tmp_path/'legacy-owner'; owner.mkdir(); op = port()
    with ExitStack() as stack:
        stack.enter_context(child([binary], owner, dict(SHIM_HOST='127.0.0.1', SHIM_PORT=str(op),
            SHIM_BINDING_KEY_FILE=str(tmp_path/'old-binding-key'), SHIM_BINDING_TENANT='historical-fixture',
            SHIM_RULES_PATH=str(tmp_path/'candidate/rules.json'), SHIM_MEDIA_ENABLE='0', SHIM_HISTORY_ENABLE='0',
            SHIM_FAILURE_LOG_ENABLE='0', SHIM_RUNTIME_THREADS='2'), op))
        url = f'http://127.0.0.1:{op}'
        listen = {}
        for kind in PINS:
            src = Path(snap)/('shim' if kind == 'http' else 'shim-tls')
            dest = tmp_path/kind; dest.mkdir()
            code = patch((src/'shim.py').read_text(),kind).encode()
            assert hashlib.sha256(code).hexdigest() == PINS[kind]
            (dest/'edge.py').write_bytes(code); (dest/'delegation.py').write_bytes(helper)
            for name in ('responses_tools.py','apply_patch_grammar.py'): shutil.copyfile(src/name,dest/name)
            cfg = dest/'shim_rules.json'
            routes = dict.fromkeys(models,url)
            fallback = url
            if kind == 'http' and default_port is not None:
                fallback = f'http://127.0.0.1:{default_port}'
            if kind == 'http' and standalone_port is not None:
                routes['kimi-k3'] = f'http://127.0.0.1:{standalone_port}'
            cfg.write_text(json.dumps(dict(canonical_models=list(routes), default_route=fallback, model_routes=routes, delegated_models=list(models))))
            addr = port()
            env = dict(SHIM_UPSTREAM=url, SHIM_DELEGATION_IDENTITY_KEY_FILE=str(tmp_path/'binding-key'))
            if kind == 'http':
                args = [sys.executable,'-B','-c',f'from edge import app, web; web.run_app(app,host="127.0.0.1",port={addr},access_log=None)']
            else:
                (dest/'ledger').mkdir(mode=0o700)
                env.update(SHIM_TLS_BIND='127.0.0.1', SHIM_TLS_PORT=str(addr), SHIM_TLS_CERT=str(tmp_path/'cert.pem'),
                           SHIM_TLS_KEY=str(tmp_path/'tls.key'), SHIM_MGMT_ADDR=f'127.0.0.1:{port()}', SHIM_MGMT_ALLOW='127.0.0.1/32',
                           SHIM_RULES=str(cfg), SHIM_CALLERS=str(tmp_path/'candidate/callers.json'), SHIM_LEDGER_DIR=str(dest/'ledger'))
                args = [sys.executable,'-B','edge.py']
            listen[kind] = stack.enter_context(child(args, dest, env, addr, trust if kind == 'tls' else None))
        yield listen


@pytest.mark.parametrize('model', ROUTES)
def test_legacy_origin_usage(candidate, legacy, tmp_path, model):
    origins, _, _, trust = candidate
    matrix(origins[model], model, (CHAT,RESP), legacy['tls'], trust, 'alice', tmp_path/'tls/ledger', measured=False)
    matrix(origins[model], model, ROUTES[model], legacy['http'], None, None)
    _, _, tls, _ = candidate
    origins[model].cache = 9
    for port in (legacy['tls'],tls):
        w,_ = send(origins[model],port,model,CHAT,True,tls=trust,key='bob',include=False)
        assert w['stream_options']['include_usage'] is True and count(origins[model],CHAT) == 9
    before = len(origins[model].seen)
    assert request(legacy['tls'], MSG, 'alice', dict(model=model,messages=[]), trust)[0] != 200
    assert len(origins[model].seen) == before


@pytest.mark.parametrize('model', ROUTES)
@pytest.mark.parametrize('kind', ['tls','http'])
def test_python_warm_first_rust(candidate, legacy, model, kind):
    origins, plain, tls, trust = candidate
    s = origins[model]; s.cache = 'reuse'
    key = 'alice' if kind == 'tls' else None
    old = dict(key=key, tls=trust if key else None)
    for path in ((CHAT, RESP) if key else ROUTES[model]):
        for salt in (None, 'explicit-client-salt'):
            s.prefixes.clear()
            options = {} if salt is None else dict(cache_salt=salt)
            def post(port, **auth):
                body, _ = send(s,port,model,path,extra=options,**auth)
                u = s.seen[-1][2]['usage']
                hits = (u['cache_read_input_tokens'] if path == MSG else
                        u['prompt_tokens_details' if path == CHAT else 'input_tokens_details']['cached_tokens'])
                return body, hits
            w,p0 = post(legacy[kind], **old)
            assert ('cache_salt' in w) == (salt is not None) and w.get('cache_salt') == salt
            _, p1 = post(legacy[kind], **old)
            dest = tls if key else plain
            r,r0 = post(dest, **old); again,r1 = post(dest, **old)
            assert r['cache_salt'] != salt and r['cache_salt'].startswith('v1.')
            assert (p0,p1,r0,r1) == (0,9,0,9 if key else 0)
            assert (r['cache_salt'] == again['cache_salt']) == bool(key)


@pytest.mark.parametrize('model', ROUTES)
def test_operator_warm_scoped_first_rust(candidate, legacy, tmp_path, model):
    """Positive control: only an explicitly scoped Python warm can seed a private key."""
    origins, _, tls, trust = candidate
    s = origins[model]; s.cache = 'reuse'
    key = (tmp_path/'binding-key').read_bytes()  # disposable fixture key
    def scope(purpose, *parts):
        data = json.dumps(['shim-binding/v1', purpose, *parts], separators=(',',':')).encode()
        return 'v1.'+hmac.new(key, data, hashlib.sha256).hexdigest()
    alice = scope('ingress-channel/v1','isolated-fixture','alice')
    salt = scope('legacy-cache/v1',alice,model+'-20261205')
    for path in ROUTES[model]:
        s.prefixes.clear()
        # Ordinary old unsalted calls by *different* authenticated channels share a key.
        # Legacy TLS doesn't expose Messages; use the private Python path for that warm.
        if path != MSG:
            for caller, n in [('alice',0),('bob',9)]:
                w,_ = send(s,legacy['tls'],model,path,key=caller,tls=trust)
                assert 'cache_salt' not in w and count(s,path) == n
        w,_ = send(s,legacy['http'],model,path,extra=dict(cache_salt=salt))
        assert w['cache_salt'] == salt and count(s,path) == 0
        w,_ = send(s,tls,model,path,key='alice',tls=trust)
        assert w['cache_salt'] == salt and count(s,path) == 9
        w,_ = send(s,tls,model,path,key='bob',tls=trust)
        assert w['cache_salt'] != salt and count(s,path) == 0


def count(server, path):
    value = server.seen[-1][2]
    if isinstance(value, list):
        if path == CHAT: value = value[-2]
        elif path == RESP: value = value[-1]['response']
        else: value = value[-2]
    u = value['usage']
    if path == MSG: return u['cache_read_input_tokens']
    return u['prompt_tokens_details' if path == CHAT else 'input_tokens_details']['cached_tokens']


@pytest.mark.parametrize('candidate', [True], indirect=True)
@pytest.mark.parametrize('model', ROUTES)
def test_legacy_binding_cache_crosses_on_first_request(candidate, legacy, model, tmp_path):
    origins, plain, tls, trust = candidate
    s = origins[model]; s.cache = 'reuse'
    for path in ROUTES[model]:
        for salt in (None, 'explicit-client-salt'):
            s.prefixes.clear()
            hints = dict(prompt_cache_key='fixture-prefix')
            if salt is not None: hints['cache_salt'] = salt
            before = len(s.seen)
            # One unchanged origin, no Rust priming, retries, or cache reset between edges.
            for port, expected in ((legacy['http'],0),(plain,9),(legacy['http'],9),(plain,9)):
                w,uid = send(s,port,model,path,stream=(salt is None),extra=hints)
                assert w.get('cache_salt') == salt and ('cache_salt' in w) == (salt is not None)
                assert w.get('prompt_cache_key') == 'fixture-prefix'
                assert count(s,path) == expected
                if port == plain:
                    for _ in range(100):
                        records = [r for r in rows(tmp_path/'ledger') if r['model']==model and r['up_id']==uid]
                        if records: break
                        time.sleep(.01)
                    assert len(records) == 1
                    assert (records[0]['cached'], records[0]['cached_measured'], records[0]['usage_src']) == (9, 9, 'upstream')
            assert len(s.seen) == before+4
            for key in ('alice','bob'):
                w,_ = send(s,tls,model,path,key=key,tls=trust,extra=hints)
                assert w['cache_salt'] != salt and count(s,path) == 0
    # Only the prefix is shared: no native session or continuation is opened.
    w,_ = send(s,plain,model,CHAT,extra=dict(session_id='fixture',session_params={'id':'fixture'},routing_key='fixture'))
    assert not {'session_id','session_params','routing_key'} & w.keys()
    before = len(s.seen)
    for body, status in ((dict(store=True),400), (dict(previous_response_id='resp_fixture'),404)):
        assert request(plain, RESP, body=dict(model=model,input='fixed prefix',**body))[0] == status
    assert len(s.seen) == before
