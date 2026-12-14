"""Real gateway restart, SQLite owner, and synthetic local backend. No historical DB import."""
import hashlib
import json
import os
import secrets
import sqlite3
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import pytest
from test_plain_source_compat import lab, request, write

DS = 'deepseek-v4.1-flash-1017'
DS1214 = 'deepseek-v4.1-flash-1214'
K = 'kimi-k3.1-pro'
STORED_MODELS = (DS, DS1214, K)
GLMS = ['glm-5.3', 'glm-5.3-flash']
BIN = os.environ.get('RUST_SHIM_BINARY')
pytestmark = pytest.mark.skipif(not BIN, reason='requires built gateway')


def test_exclusive_channel_fresh_owner_restart(lab, tmp_path):
    gateway, port, _, _, _, _ = lab
    tokens = {name: secrets.token_hex(32) for name in ['A', 'B', 'replacement', 'unknown']}
    def digest(name): return hashlib.sha256(tokens[name].encode()).hexdigest()
    acl = json.loads((tmp_path/'callers').read_text())
    row = acl['callers']['source']; row['models'] = [*STORED_MODELS, *GLMS]
    row['legacy_binding_cache'] = True
    row['wg_history_channels'] = {'first': [digest('A')], 'second': [digest('B')]}
    write(tmp_path/'callers', acl)
    store = tmp_path/'generation-1'
    env = dict(SHIM_WG_HISTORY_ENABLE='1', SHIM_HISTORY_DIR=str(store), SHIM_HISTORY_NODE='wgnewfixture',
               SHIM_LEGACY_CACHE_BINDING_TENANT='synthetic-cache', SHIM_LEGACY_CACHE_BINDING_KEY_FILE='key')
    calls = []
    class Mock(BaseHTTPRequestHandler):
        def log_message(self,*_): pass
        def do_POST(self):
            b = json.loads(self.rfile.read(int(self.headers['Content-Length']))); calls.append(b)
            assert 'authorization' not in self.headers and b['store'] is False and 'previous_response_id' not in b
            response = {'id':'resp_native','model':b['model'],'object':'response','status':'completed',
                        'output':[{'role':'assistant','type':'message','content':[{'type':'output_text','text':'fixture-answer'}]}],
                        'usage':{'input_tokens':7,'output_tokens':1,'total_tokens':8,'input_tokens_details':{'cached_tokens':0}}}
            if b.get('stream'):
                data = ('event: response.completed\ndata: '+json.dumps({'type':'response.completed','response':response})+'\n\n').encode();typ='text/event-stream'
            else: data=json.dumps(response).encode();typ='application/json'
            self.send_response(200);self.send_header('Content-Type',typ);self.send_header('Content-Length',str(len(data)));self.end_headers();self.wfile.write(data)
    def post(who, model, text='follow', status=200, headers=None, **fields):
        auth={'Authorization':'Bearer '+tokens[who]} if who else {}
        n=len(calls);code,raw=request(port,'/v1/responses',dict(model=model,input=text,**fields),{**auth,**(headers or {})})
        assert code==status,(who,model,code,raw[:300]);assert len(calls)==n+int(code==200)
        if fields.get('stream') and code==200:
            completed=[json.loads(l[6:])['response'] for l in raw.splitlines() if l.startswith(b'data: ')];assert len(completed)==1;return completed[0]
        return json.loads(raw)
    def stored():
        with sqlite3.connect(f'file:{store}/responses.sqlite3?mode=ro',uri=True) as con:
            return dict(con.execute('SELECT id, parent FROM turns'))
    old=tmp_path/'old';old.mkdir(mode=0o700);legacy=old/'responses.sqlite3'
    old_id='resp_shim_oldowner_'+'a'*32+'_'+'b'*32
    with sqlite3.connect(legacy) as old_db:
        old_db.execute('CREATE TABLE turns(id TEXT PRIMARY KEY, output BLOB)')
        old_db.execute('INSERT INTO turns VALUES(?,?)',(old_id,b'private fixture sentinel'))
    old_db.close(); old_digest=hashlib.sha256(legacy.read_bytes()).digest()
    with gateway(BIN,ready=False,**{**env,'SHIM_HISTORY_DIR':str(old)}) as p: assert p.wait(5)!=0
    assert hashlib.sha256(legacy.read_bytes()).digest()==old_digest and not (old/'responses.lock').exists()
    with ThreadingHTTPServer(('127.0.0.1',0),Mock) as backend:
        threading.Thread(target=backend.serve_forever,daemon=True).start()
        try:
            template=json.loads((Path(__file__).resolve().parents[1]/'configs/backend-bindings.loopback.json').read_text())
            bindings=template['backend_bindings'];bindings[K].update(responses_history='shim',history_require_identity=True,history_store='shared');bindings[DS]['history_require_identity']=True
            bindings[DS1214] = dict(bindings[DS], namespace='ds41-loopback-1214', version='20261214-t01')
            for g in GLMS:bindings[g]=dict(target='legacy',namespace=g,profile='test',version='1',endpoints=['responses'],responses_history='stateless')
            bindings['glm-5.3-flash'].update(media_owner='remote-images-worker', media_inputs={'responses': {}})
            template['model_routes']={m:f'http://127.0.0.1:{backend.server_port}' for m in bindings};write(tmp_path/'rules',template)
            parents={}
            with gateway(BIN,**env) as p:
                for model in STORED_MODELS:
                    a=post('A',model,'first-'+model,stream=model==K);assert a['store'] is True and a['previous_response_id'] is None and a['id'].startswith('resp_shim_wgnewfixture_');parents[model]=a['id']
                    b=post('B',model,'separate',store=True);assert b['store'] is True;post('A',model,previous_response_id=b['id'],status=404)
                    post('A',model,previous_response_id=old_id,status=404)
                    for principal in ('B','unknown',None):post(principal,model,previous_response_id=a['id'],status=404)
                    for hdr in [{'x-api-key':'ambiguous'},{'Connection':'Authorization'},{'X-Shim-History-Tenant':'first'}]:
                        post('A' if 'X-Shim-History-Tenant' not in hdr else 'unknown',model,previous_response_id=a['id'],status=404,headers=hdr)
                    post(None,model,store=True,status=400);assert post('unknown',model)['store'] is False
                for model in GLMS:
                    assert post('A',model)['store'] is False;post('A',model,store=True,status=400);post('A',model,previous_response_id=parents[DS],status=404)
                assert len(stored()) == 2 * len(STORED_MODELS)
                # A second writer must fail even before attempting public bind.
                with gateway(BIN,ready=False,**env) as other:assert other.wait(5)!=0
                assert 'writer already active' in (tmp_path/'log').read_text()
            assert p.returncode==0
            # Credential rotation is scoped to the same explicitly assigned channel label.
            row['wg_history_channels']['first']=[digest('replacement')];write(tmp_path/'callers',acl)
            with gateway(BIN,**env):
                for model,parent in parents.items():
                    post('A',model,previous_response_id=parent,status=404);post('B',model,previous_response_id=parent,status=404)
                    for other in STORED_MODELS:
                        if other != model:
                            post('replacement', other, previous_response_id=parent, status=404)
                    child=post('replacement',model,previous_response_id=parent);assert child['previous_response_id']==parent and child['store'] is True
                    wire=json.dumps(calls[-1]['input']);assert 'first-'+model in wire and 'fixture-answer' in wire and 'follow' in wire
                    assert stored()[child['id']]==parent
                    no=post('replacement',model,store=False,previous_response_id=child['id']);assert no['store'] is False and no['id'] not in stored();post('replacement',model,previous_response_id=no['id'],status=404)
                assert len(stored()) == 3 * len(STORED_MODELS)
            with gateway(BIN,ready=False,**{**env,'SHIM_HISTORY_NODE':'wgnewother'}) as p: assert p.wait(5)!=0
            assert set(parents.values())<=stored().keys() and hashlib.sha256(legacy.read_bytes()).digest()==old_digest
        finally:backend.shutdown()


def test_grants_require_enabled_domain_and_unique_digests(lab, tmp_path):
    gateway, _, _, _, _, _ = lab
    acl=json.loads((tmp_path/'callers').read_text())
    row=acl['callers']['source']; key='e'*64
    row['wg_history_channels']={'first':[key]}
    domain=tmp_path/'domain'
    env=dict(SHIM_WG_HISTORY_ENABLE='1',SHIM_HISTORY_DIR=str(domain),SHIM_HISTORY_NODE='wgnewfixture')
    for grants,settings,reason in [({'first':[key]}, {}, 'fresh local history domain'),
                                   ({'first':[key],'second':[key]}, env, 'duplicate WG history credential'),
                                   ({'first':acl['callers']['channel']['key_sha256']}, env, 'cannot also be a caller key'),
                                   ({'first':[key]},dict(env,SHIM_HISTORY_PEER_URL='http://127.0.0.1:1'),'no peer')]:
        row['wg_history_channels']=grants;write(tmp_path/'callers',acl)
        with gateway(BIN,ready=False,**settings) as p: assert p.wait(5)!=0
        assert reason in (tmp_path/'log').read_text() and not domain.exists()
