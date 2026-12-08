"""Loopback public Rust handlers, actual wire after preparation, synthetic history/media only."""
from contextlib import ExitStack, contextmanager
import hashlib
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import socket
from socketserver import UnixStreamServer
import sqlite3
import ssl
import subprocess
import tempfile
import threading
import time

import pytest


MODEL_NAMES = ['glm-5.3-flash', 'native', 'dynamo']
PATHS = ['/v1/models', '/v1/responses', '/v1/chat/completions']
COMPAT = dict(plain_source_compat=True, listeners=['plain'], src_cidrs=['127.0.0.1/32'],
              paths=PATHS, models=MODEL_NAMES)
KEYED = dict(listeners=['tls'], src_cidrs=['127.0.0.1/32'], paths=PATHS, models=MODEL_NAMES,
             key_sha256=[hashlib.sha256(b'registered').hexdigest()])


def write(path, data):
    tmp = path.with_suffix('.tmp')
    tmp.write_text(json.dumps(data))
    tmp.replace(path)


def request(port, path, body=None, headers=None, trust=None):
    conn = (http.client.HTTPSConnection('127.0.0.1', port, context=trust, timeout=5) if trust else
            http.client.HTTPConnection('127.0.0.1', port, timeout=5))
    try:
        conn.request('GET' if body is None else 'POST', path, None if body is None else json.dumps(body),
                     {'content-type':'application/json', **(headers or {})})
        res = conn.getresponse()
        return res.status, res.read()
    finally:
        conn.close()


def wait(check):
    deadline = time.monotonic() + 8
    while time.monotonic() < deadline:
        try:
            if check(): return
        except OSError:
            pass
        time.sleep(.03)
    raise AssertionError('fixture deadline')


@pytest.fixture
def lab(tmp_path):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args): pass
        def reply(self, code, value, **headers):
            data = value if isinstance(value, bytes) else json.dumps(value).encode()
            self.send_response(code)
            for k, v in headers.items(): self.send_header(k, v)
            self.send_header('Content-Length', str(len(data)))
            self.end_headers(); self.wfile.write(data)
        def do_POST(self):
            if self.path == '/image/v1/jobs':
                scopes.append(self.headers['x-media-scope'])
                self.reply(202, {'id':'job'})
                return
            body = json.loads(self.rfile.read(int(self.headers['content-length'])))
            seen.append((body, {k.lower():v for k, v in self.headers.items()}))
            value = {'id':'resp_native_fixture','object':'response','status':'completed','output':[],
                     'store':True,'usage':{'input_tokens':2,'output_tokens':1,'total_tokens':3,'input_tokens_details':{'cached_tokens':0}}}
            if self.path.endswith('/chat/completions'):
                value = {'id':'chat_fixture','choices':[], 'usage':{'prompt_tokens':2,'completion_tokens':1,'total_tokens':3,'prompt_tokens_details':{'cached_tokens':0}}}
            if body.get('stream'):
                event = {'type':'response.completed','response':value}
                self.reply(200, ('event: response.completed\ndata: '+json.dumps(event)+'\n\n').encode(), **{'content-type':'text/event-stream'})
            else:
                self.reply(200, value, **{'content-type':'application/json'})
        def do_GET(self):
            assert self.path.startswith('/image/v1/jobs/job?')
            assert self.headers['x-media-scope'] == scopes[-1]
            self.reply(204, b'', **{'x-media-type':'image/png'})

    seen, scopes = [], []
    with ExitStack() as stack:
        # Portable short Unix socket name, even with deeply nested pytest temp directories.
        sockpath = Path(stack.enter_context(tempfile.TemporaryDirectory(dir='/tmp')))/'m'
        for server in [ThreadingHTTPServer(('127.0.0.1', 0), Handler), UnixStreamServer(str(sockpath), Handler)]:
            if isinstance(server, ThreadingHTTPServer): url = f'http://127.0.0.1:{server.server_port}'
            threading.Thread(target=server.serve_forever, daemon=True).start()
            stack.callback(server.server_close); stack.callback(server.shutdown)
        routes = {m:url for m in MODEL_NAMES}
        bindings = {m:dict(target=t, profile='test', namespace=m, version='1', endpoints=['chat/completions','responses'])
                    for m,t in zip(MODEL_NAMES, ['router-contract','legacy','dynamo-contract'])}
        bindings['glm-5.3-flash'].update(router_media_disabled=True,responses_history='shim')
        bindings['dynamo'].update(measured_usage=True,responses_history='shim',session_affinity_header='X-Session-ID')
        write(tmp_path/'rules', {'model_routes':routes,'backend_bindings':bindings})
        write(tmp_path/'callers', {'callers':{'source':COMPAT, 'channel':KEYED}})
        (tmp_path/'key').write_bytes(b'k'*32)
        (tmp_path/'ledger').mkdir(mode=0o700)
        (tmp_path/'cert.cnf').write_text('[req]\nprompt=no\ndistinguished_name=dn\nx509_extensions=ext\n[dn]\nCN=localhost\n[ext]\nsubjectAltName=IP:127.0.0.1\n')
        subprocess.run(['openssl','req','-config','cert.cnf','-x509','-newkey','rsa:2048','-nodes','-days','1',
                        '-keyout','tls.key','-out','cert'],cwd=tmp_path,capture_output=True,check=True)
        trust = ssl.create_default_context(cafile=str(tmp_path/'cert'))
        with ExitStack() as sockets:
            listeners = [sockets.enter_context(socket.socket()) for _ in range(3)]
            for s in listeners: s.bind(('127.0.0.1',0))
            plain,tls,mgmt = [s.getsockname()[1] for s in listeners]
        env = dict(SHIM_HOST='127.0.0.1',SHIM_PORT=str(plain),SHIM_TLS_PORT=str(tls),SHIM_MANAGEMENT_PORT=str(mgmt),
                   SHIM_TLS_BIND='127.0.0.1',SHIM_RUNTIME_THREADS='2',SHIM_REQUIRE_UNIFIED_INGRESS='1',SHIM_RULES_PATH='rules',
                   SHIM_BINDING_KEY_FILE='key',SHIM_TLS_CERT='cert',SHIM_TLS_KEY='tls.key',SHIM_BINDING_TENANT='fixture',
                   SHIM_INGRESS_CALLERS_PATH='callers',SHIM_LEDGER_DIR='ledger',SHIM_FAILURE_LOG_ENABLE='0',
                   SHIM_HISTORY_ENABLE='1',SHIM_HISTORY_DIR='history',SHIM_HISTORY_NODE='fixture',SHIM_HISTORY_IDENTITY='bearer',
                   SHIM_HISTORY_CLUSTER_KEY_FILE='key',SHIM_MEDIA_ENABLE='1',SHIM_MEDIA_SOCKET=str(sockpath))
        @contextmanager
        def gateway(binary, ready=True, extra_env=None, **overrides):
            with (tmp_path/'log').open('w') as log:
                proc = subprocess.Popen([binary],cwd=tmp_path,env={**env, **(extra_env or {}), **overrides},stdout=log,stderr=subprocess.STDOUT)
                try:
                    if ready: wait(lambda: proc.poll() is None and request(mgmt,'/shim_health')[0]==200)
                    yield proc
                finally:
                    if proc.poll() is None:
                        proc.terminate()
                        try: proc.wait(5)
                        except subprocess.TimeoutExpired: proc.kill(); proc.wait()
        yield gateway, plain, tls, trust, seen, scopes


@pytest.mark.skipif(not os.getenv('RUST_SHIM_BINARY'), reason='requires built gateway')
def test_real_plain_handler_is_ephemeral(lab, tmp_path):
    gateway, plain, tls, trust, seen, scopes = lab
    path='/v1/responses'
    hdr={'Authorization':'Bearer upstream-only','X-Api-Key':'compat','X-Tokmo-Caller-Key':'compat',
         'X-Prompt-Cache-Key':'client','X-Agent-Session-Id':'client','X-Claude-Code-Agent-Id':'client',
         'X-Dynamo-Prefill-Instance-Id':'99','Thread-Id':'client','X-Session-ID':'client',
         'X-Dynamo-Session-Id':'client','X-Tenant-Id':'client','X-Shim-History-Proof':'client'}
    replay=[{'type':'function_call','id':'fc_1','call_id':'call_1','name':'lookup','arguments':'{}'},
            {'type':'function_call_output','id':'out_1','call_id':'call_1','output':'result'}]
    with gateway(os.environ['RUST_SHIM_BINARY']):
        # Create an actual stored turn using the independent authenticated TLS policy.
        code,data=request(tls,path,{'model':'glm-5.3-flash','input':'keyed','store':True},{'X-Api-Key':'registered'},trust)
        assert code==200, data
        old=json.loads(data)['id']; assert old.startswith('resp_shim_')
        def rows():
            with sqlite3.connect(tmp_path/'history/responses.sqlite3') as db:
                return db.execute('select count(*) from turns').fetchone()[0]
        assert rows()==1
        before=len(seen)
        for model in MODEL_NAMES:
            for field in [{'previous_response_id':old,'store':True},{'previous_response_id':'resp_native_fixture'},
                          {'conversation':{'id':'conv'}},{'previous_input_messages':[]},
                          {'input':[{'type':'item_reference','id':'msg'}]}, {'input':[{'id':'msg'}]},
                          {'input':[{'type':'message','id':'msg','role':'assistant'}]},
                          {'input':[{'type':'message','id':'msg','content':[]}]},
                          {'input':[{'role':'user','content':[{'type':'item_reference','id':'msg'}]}]}]:
                status, data=request(plain,path,{'model':model,'input':'full',**field},hdr)
                assert status==404 and json.loads(data)['error']['code']=='response_not_found', data
            for field in [{'store':True},{'background':True},{'input':None},{'input':[]}]:
                assert request(plain,path,{'model':model,'input':'full',**field},hdr)[0]==400
        assert request(plain,path,{'model':'glm-5.3-flash','input':'full'},{**hdr,'X-Api-Key':'registered'})[0]==403
        assert request(plain,path+'/'+old)[0]==404
        assert request(tls,path,{'model':'glm-5.3-flash','input':'full'},hdr,trust)[0]==403
        assert len(seen)==before and rows()==1
        for model in MODEL_NAMES:
            body={'model':model,'input':replay,'prompt_cache_key':'client','cache_salt':'client','session_id':'client',
                  'nvext':{'prefill_worker_id':99,'cache_salt':'client'}}
            keys=[]; sessions=[]; prompt_keys=[]
            for headers in [hdr,hdr,{}]:
                status, data=request(plain,path,body,headers)
                assert status==200, data
                assert json.loads(data)['store'] is False
                wire,h=seen[-1]
                assert wire['store'] is False and wire['input']==replay
                assert 'session_id' not in wire
                assert wire.get('nvext', {}) == ({'require_measured_usage':True} if model=='dynamo' else {})
                assert not any(k in h for k in ('authorization','x-api-key','x-tokmo-caller-key','x-prompt-cache-key',
                                                'x-agent-session-id','x-claude-code-agent-id','x-dynamo-prefill-instance-id',
                                                'thread-id','x-session-id','x-shim-history-proof'))
                keys.append(h['x-tenant-id'] if model=='dynamo' else wire['cache_salt'])
                if model=='dynamo': sessions.append(h['x-dynamo-session-id'])
                prompt_keys.append(wire['prompt_cache_key'])
            assert len(set(keys))==len(set(prompt_keys))==3 and 'client' not in keys+prompt_keys
            if model=='dynamo': assert len(set(sessions))==3 and 'client' not in sessions
        status,stream=request(plain,path,{'model':'glm-5.3-flash','input':'full','stream':True},hdr)
        assert status==200
        event,=[json.loads(l[5:]) for l in stream.splitlines() if l.startswith(b'data:')]
        assert event['response']['store'] is False
        for port, headers, context in [(plain,hdr,None), (plain,{},None), (tls,{'X-Api-Key':'registered'},trust)]:
            status,data=request(port,'/v1/chat/completions',{'model':'glm-5.3-flash','messages':[{'role':'user','content':[
                {'type':'image_url','image_url':{'url':'data:image/png;base64,YQ=='}}]}]},headers,context)
            assert status==200, data
        assert len(scopes)==3 and len(set(scopes))==1 and len(scopes[0])==64
        assert rows()==1


@pytest.mark.skipif(not os.getenv('RUST_SHIM_BINARY'), reason='requires built gateway')
def test_anonymous_chat_rejects_storage_before_dispatch(lab):
    gateway, plain, tls, trust, seen, scopes = lab
    path = '/v1/chat/completions'
    with gateway(os.environ['RUST_SHIM_BINARY']):
        for model in MODEL_NAMES:
            body = {'model': model, 'messages': [{'role': 'user', 'content': 'hello'}]}
            before = len(seen)
            for store in [True, 'true', 1, None]:
                status, data = request(plain, path, {**body, 'store': store})
                assert status == 400, data
                assert json.loads(data)['error']['param'] == 'store'
            assert len(seen) == before
            for fields in [{}, {'store': False}]:
                status, data = request(plain, path, {**body, **fields})
                assert status == 200, data
                wire, _ = seen[-1]
                if 'store' in fields:
                    assert wire['store'] is False
                else:
                    assert 'store' not in wire
            assert len(seen) == before + 2

        # An inline image must not reach the media worker on a denied request either.
        image = {'type': 'image_url', 'image_url': {'url': 'data:image/png;base64,YQ=='}}
        media_chat = {'model': 'glm-5.3-flash', 'messages': [{'role': 'user', 'content': [image]}], 'store': True}
        before = len(seen)
        assert request(plain, path, media_chat, {'Authorization': 'Bearer unverified'})[0] == 400
        assert not scopes and len(seen) == before

        keyed_chat = {'model': 'native', 'messages': [{'role': 'user', 'content': 'keyed'}], 'store': True}
        status, data = request(tls, path, keyed_chat, {'X-Api-Key': 'registered'}, trust)
        assert status == 200, data
        assert len(seen) == before + 1 and seen[-1][0]['store'] is True


@pytest.mark.skipif(not os.getenv('OLD_RUST_SHIM_BINARY'),reason='requires gateway built before plain_source_compat')
def test_old_binary_fails_closed_at_boot_and_reload(lab,tmp_path):
    gateway,plain,tls,trust,_,_=lab
    binary=os.environ['OLD_RUST_SHIM_BINARY']
    with gateway(binary,ready=False) as proc:
        assert proc.wait(5)!=0 and 'invalid caller policy' in (tmp_path/'log').read_text()
    write(tmp_path/'callers',{'callers':{'channel':KEYED}})
    with gateway(binary):
        write(tmp_path/'callers',{'callers':{'channel':KEYED,'source':COMPAT}})
        wait(lambda:'caller reload rejected' in (tmp_path/'log').read_text())
        assert request(plain,'/v1/models')[0]==403
        assert request(tls,'/v1/models',headers={'X-Api-Key':'registered'},trust=trust)[0]==200
