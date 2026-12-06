"""Record raw request targets AFTER the old delegated edge or the unified WG source gate."""
import json
import os
import threading
from contextlib import ExitStack
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import pytest

from test_glm_cache_legacy import delegated_edges
from test_ingress_candidate import candidate_ingress, digest, request, upstream

KIMI = 'kimi-k3.1-pro'
CHAT, RESP, MSG, COUNT = ['/v1/'+p for p in ('chat/completions','responses','messages','messages/count_tokens')]
RAW = '%62eta=tr%75e&beta=false&beta=%74rue'
OLD_WIRE = 'beta=true&beta=false&beta=true'
BODY = {'model': KIMI, 'messages': [{'role':'user','content':'fixture'}], 'max_tokens': 8}


@pytest.fixture
def lab(tmp_path, request):
    if not os.getenv('RUST_SHIM_BINARY'):
        pytest.skip('set RUST_SHIM_BINARY')
    seen = []
    mode = getattr(request, 'param', 'wg')

    class Origin(BaseHTTPRequestHandler):
        def log_message(self, *_): pass

        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers['content-length'])))
            seen.append((self.path, body['model'], self.headers.get('Authorization')))
            path = self.path.partition('?')[0]
            value = {MSG: {'type':'message','content':[]}, COUNT: {'input_tokens':3},
                     CHAT: {'choices':[]}, RESP: {'id':'resp_fixture','output':[],'status':'completed'}}[path]
            data = json.dumps(value).encode()
            self.send_response(200); self.send_header('Content-Type','application/json')
            self.send_header('Content-Length',str(len(data))); self.end_headers(); self.wfile.write(data)

    with ExitStack() as stack:
        server = stack.enter_context(ThreadingHTTPServer(('127.0.0.1',0), Origin))
        thread = threading.Thread(target=server.serve_forever, kwargs={'poll_interval':.02}, daemon=True)
        thread.start(); stack.callback(thread.join); stack.callback(server.shutdown)
        cfg = tmp_path/'candidate'; cfg.mkdir()
        base = Path(__file__).resolve().parents[1]/'configs/backend-bindings.loopback.json'
        binding = json.loads(base.read_text())['backend_bindings'][KIMI]
        if mode == 'restricted':
            binding['endpoints'].remove('messages/count_tokens')
        (cfg/'rules.json').write_text(json.dumps({'model_routes':{KIMI:f'http://127.0.0.1:{server.server_port}'},
                                                 'backend_bindings':{KIMI:binding}}))
        common = dict(paths=[CHAT, RESP, MSG, COUNT], models=[KIMI], src_cidrs=['127.0.0.1/32'])
        policy = dict(common, plain_source_compat=True, listeners=['plain'])
        env = {}
        if mode == 'keyed':
            policy = dict(common, key_sha256=[digest('plain-fixture')], listeners=['plain'])
        elif mode == 'restricted':
            policy['paths'] = [COUNT]
        elif mode == 'wg-cache':
            policy['legacy_binding_cache'] = True
            env = dict(SHIM_LEGACY_CACHE_BINDING_TENANT='historical-fixture',
                       SHIM_LEGACY_CACHE_BINDING_KEY_FILE=str(tmp_path/'old-binding-key'))
        (cfg/'callers.json').write_text(json.dumps({'callers':{
            'wg': policy,
            'tls': dict(common, key_sha256=[digest('fixture')], listeners=['tls'])}}))
        (tmp_path/'old-binding-key').write_bytes(b'synthetic-fixture-key-'*2)
        (tmp_path/'old-binding-key').chmod(0o600)
        plain,tls,trust = stack.enter_context(candidate_ingress(tmp_path, extra_env=env))
        yield plain,tls,trust,seen


def test_old_python_private_raw_target(tmp_path, monkeypatch, lab):
    _,_,trust,seen = lab
    with ExitStack() as stack:
        default, fallback = upstream(stack)
        direct, standalone = upstream(stack)
        old = stack.enter_context(delegated_edges(tmp_path, [KIMI], trust, monkeypatch,
            default_port=int(default.rsplit(':',1)[1]), standalone_port=int(direct.rsplit(':',1)[1])))
        for path in (CHAT, RESP, MSG, COUNT):
            body = {'model':KIMI,'input':'fixture','store':False} if path==RESP else BODY
            for query, observed in [('beta=true','beta=true'),(RAW,OLD_WIRE),
                                    ('flag=a%2Fb&flag=c','flag=a/b&flag=c')]:
                assert request(old['http'],path+'?'+query,body=body)[0] == 200
                assert seen[-1] == (path+'?'+observed,KIMI,None)
        for model, records in [('unknown-fixture',fallback),('kimi-k3',standalone)]:
            assert request(old['http'],CHAT+'?flag=first&flag=last',body={**BODY,'model':model})[0] == 200
            assert [item[0] for item in records] == [CHAT+'?flag=first&flag=last']
            assert request(lab[0],CHAT+'?flag=first&flag=last',body={**BODY,'model':model})[0] == 404
        assert len(seen) == 12 and len(fallback) == len(standalone) == 1


@pytest.mark.parametrize('lab', ['wg','wg-cache'], indirect=True)
def test_wg_preserves_ordinary_raw_query(lab):
    plain,tls,trust,seen = lab
    variants = ('','?'+RAW,'?flag=a%2Fb&flag=%2fc&opaque=one+two&empty=&bare',
                '?beta=other&&long='+'a'*520, '?ref=https%3A%2F%2Fexample.invalid%2Fdoc%3Fa%3Db%26c%3Dd',
                '?store=false&future_field=a%25b', '?field%2520name=ok&display%26label=on')
    for path in (CHAT, RESP, MSG, COUNT):
        body = {'model':KIMI,'input':'fixture','store':False} if path==RESP else BODY
        for query in variants:
            assert request(plain,path+query,body=body)[0] == 200
            assert seen[-1] == (path+query,KIMI,None)
        assert request(tls,path+'?'+RAW,'fixture',body,trust)[0] == 200
        assert seen[-1] == (path,KIMI,None)
    assert len(seen) == 4*(1+len(variants))


@pytest.mark.parametrize('lab', ['keyed'], indirect=True)
def test_keyed_plain_stays_path_only(lab):
    plain,_,_,seen = lab
    assert request(plain,MSG+'?beta=true','plain-fixture',BODY)[0] == 200
    assert seen == [(MSG,KIMI,None)]


@pytest.mark.parametrize('lab', ['restricted'], indirect=True)
def test_beta_needs_both_path_acl_and_model_endpoint(lab):
    plain,_,_,seen = lab
    for path in (MSG,COUNT):
        assert request(plain,path+'?beta=true',body=BODY)[0] == 404
    assert seen == []


def test_query_does_not_grant_capabilities(lab):
    plain,_,_,seen = lab
    for path,query,status in [(RESP,'store=true',400), (CHAT,'model=fixture',400),
                              (MSG,'beta=true&previous_response_id=test',404), (MSG,'api_key=test',400),
                              (COUNT,'beta=true&%73tore=true',400), (MSG,'flag=a;store=true',400),
                              (CHAT,'kv_transfer_params=test',400), (RESP,'background=true',400),
                              (CHAT,'upstream_url=fixture',400), (COUNT,'X-Tenant-ID=fixture',400),
                              (RESP,'store=false&store=true',400), (MSG,'%2573tore=true',400),
                              (MSG,'session_params%5Bid%5D=fixture',400)]:
        code,raw = request(plain,path+'?'+query,body={'model':KIMI,'input':'fixture'} if path==RESP else BODY)
        assert code == status, (path,query,code)
        assert query.encode() not in raw
    # The query cannot create a new method, path, permitted model or usable credential.
    assert request(plain,MSG+'?beta=true')[0] == 405
    assert request(plain,'/v1/responses/resp_fixture?beta=true',body=BODY)[0] == 404
    assert request(plain,'/metrics?flag=ordinary')[0] == 404
    assert request(plain,MSG+'?beta=true',body={**BODY,'model':'not-granted'})[0] == 404
    assert request(plain,MSG+'?beta=true','fixture',BODY)[0] == 403
    assert request(plain,RESP,body={'model':KIMI,'input':'fixture','store':True})[0] == 400
    assert request(plain,RESP,body={'model':KIMI,'input':'fixture','previous_response_id':'resp_fixture'})[0] == 404
    assert seen == []
