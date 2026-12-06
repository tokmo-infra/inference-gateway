"""TLS source and keyed callers: prefix sharing is independent of request authorization.
Optional crossover uses the actual historical Python TLS source and core binary from disk.
"""
from contextlib import ExitStack, closing, contextmanager
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import threading

import pytest

from test_plain_source_compat import lab, request, wait, write

DS, K, G, GF = 'deepseek-v4.1-flash-1017', 'kimi-k3.1-pro', 'glm-5.3', 'glm-5.3-flash'
MODELS = [DS, K, G, GF]
CHAT, RESP = '/v1/chat/completions', '/v1/responses'
BIN = os.getenv('RUST_SHIM_BINARY')
OLD = os.getenv('OLD_RUST_SHIM_BINARY')
OLD_TLS = os.getenv('OLD_PYTHON_TLS_DIR')  # historical shim.py, apply_patch_grammar.py, responses_tools.py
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


def test_tls_shared_prefix_has_no_history_or_media_authority(lab, tmp_path):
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
            assert len(scopes) == base+4 and len(set(scopes[-4:])) == 3 and scopes[-4] == scopes[-1]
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


def ports(n):
    with ExitStack() as stack:
        sockets = [stack.enter_context(closing(socket.socket())) for _ in range(n)]
        for s in sockets: s.bind(('127.0.0.1',0))
        return [s.getsockname()[1] for s in sockets]


@contextmanager
def process(argv, root, env):
    with (root/'process.log').open('w') as log:
        p = subprocess.Popen(argv, cwd=root,env={'PATH':'/usr/bin:/bin','PYTHONDONTWRITEBYTECODE':'1',**env},
                             stdout=log,stderr=subprocess.STDOUT)
        try: yield p
        finally:
            if p.poll() is None:
                p.terminate()
                try: p.wait(5)
                except subprocess.TimeoutExpired: p.kill();p.wait()


@pytest.mark.skipif(not OLD or not OLD_TLS, reason='requires local historical TLS source and core')
def test_first_rust_request_after_authenticated_python_tls(lab, tmp_path):
    gateway, _, tls, trust, _, _ = lab
    prefixes, calls = set(), []
    class Origin(BaseHTTPRequestHandler):
        def log_message(self,*args): pass
        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
            chat = self.path == CHAT
            traffic = (body['model'], self.path, json.dumps(body['messages' if chat else 'input'],sort_keys=True),
                       self.headers.get('x-tenant-id'), body.get('cache_salt'), self.headers.get('x-dynamo-session-id'),
                       body.get('prompt_cache_key'))
            hit = int(traffic in prefixes); prefixes.add(traffic); calls.append((traffic,hit))
            assert self.headers.get('Authorization') is None
            usage = dict(prompt_tokens=2, completion_tokens=1, total_tokens=3, prompt_tokens_details={'cached_tokens':hit}) if chat else dict(input_tokens=2,output_tokens=1,total_tokens=3,input_tokens_details={'cached_tokens':hit})
            reply = dict(id='chat_synthetic',object='chat.completion',choices=[],usage=usage) if chat else dict(id='resp_synthetic',object='response',status='completed',output=[],store=False,usage=usage)
            raw=json.dumps(reply).encode();self.send_response(200);self.send_header('Content-Type','application/json');self.send_header('Content-Length',str(len(raw)));self.end_headers();self.wfile.write(raw)

    with ExitStack() as stack:
        origin = ThreadingHTTPServer(('127.0.0.1',0),Origin)
        threading.Thread(target=origin.serve_forever,daemon=True).start()
        stack.callback(origin.server_close);stack.callback(origin.shutdown)
        env = configure(tmp_path,f'http://127.0.0.1:{origin.server_port}')
        core, old_tls, old_mgmt = ports(3)
        cd, ed = tmp_path/'core', tmp_path/'edge';cd.mkdir();ed.mkdir()
        stack.enter_context(process([OLD],cd,dict(SHIM_BINDING_TENANT='old-core',SHIM_BINDING_KEY_FILE=str(tmp_path/'old-binding'),
            SHIM_RULES_PATH=str(tmp_path/'rules'),SHIM_HOST='127.0.0.1',SHIM_PORT=str(core),SHIM_HISTORY_ENABLE='0',
            SHIM_MEDIA_ENABLE='0',SHIM_FAILURE_LOG_ENABLE='0',SHIM_RUNTIME_THREADS='2',SHIM_SHUTDOWN_SECONDS='1')))
        wait(lambda:request(core,'/shim_health')[0]==200)
        helpers=Path(__file__).resolve().parents[1]/'deploy'/'legacy_edge'
        subprocess.run([sys.executable,'-B',str(helpers/'patch.py'),'tls',str(Path(OLD_TLS)/'shim.py'),str(ed/'shim.py')],check=True)
        for name in ['responses_tools.py','apply_patch_grammar.py']: shutil.copyfile(Path(OLD_TLS)/name,ed/name)
        shutil.copyfile(helpers/'delegation.py',ed/'delegation.py')
        (ed/'sign').write_bytes(os.urandom(32));(ed/'ledger').mkdir(mode=0o700)
        write(ed/'rules',dict(delegated_models=MODELS,canonical_models=MODELS,model_routes=dict.fromkeys(MODELS,f'http://127.0.0.1:{core}')))
        stack.enter_context(process([sys.executable,'-B',str(ed/'shim.py')],ed,dict(SHIM_RULES=str(ed/'rules'),
            SHIM_CALLERS=str(tmp_path/'callers'),SHIM_DELEGATION_IDENTITY_KEY_FILE=str(ed/'sign'),SHIM_LEDGER_DIR=str(ed/'ledger'),
            SHIM_TLS_BIND='127.0.0.1',SHIM_TLS_PORT=str(old_tls),SHIM_MGMT_ADDR=f'127.0.0.1:{old_mgmt}',
            SHIM_TLS_CERT=str(tmp_path/'cert'),SHIM_TLS_KEY=str(tmp_path/'tls.key'))))
        wait(lambda: request(old_tls,'/v1/models',headers=headers('a'),trust=trust)[0]==200)
        stack.enter_context(gateway(BIN,extra_env=env))
        for model in MODELS:
            for path in [CHAT,RESP]:
                for actor in ['a',None]:
                    prefix = f'complete prefix for {actor}'
                    body = dict(model=model,prompt_cache_key='logical-key')
                    if actor is not None: body['cache_salt']='user-subpartition'
                    if path==CHAT: body.update(messages=[{'role':'user','content':prefix}])
                    else: body.update(input=prefix,store=False)
                    def send(port,caller):
                        before=len(calls);status, raw=request(port,path,body,headers(caller),trust)
                        assert status==200, raw
                        assert len(calls)==before+1
                        wire,count=calls[-1]
                        detail='prompt_tokens_details' if path==CHAT else 'input_tokens_details'
                        assert json.loads(raw)['usage'][detail]['cached_tokens']==count
                        return wire,count
                    old, cold = send(old_tls,actor)
                    assert cold==0
                    assert send(tls,actor)==(old,1)  # no Rust warm-up
                    assert send(old_tls,actor)==(old,1)
                    assert send(tls,'b')==(old,1)
                    isolated, count=send(tls,'off')
                    assert isolated != old and count == 0
                    if model in (G,GF):
                        assert old[3:6]==(None,body.get('cache_salt'),None)
                    assert old[6]=='logical-key'
